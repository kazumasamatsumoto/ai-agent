//! ツール一覧を MCP サーバーとして公開する。
//!
//! Claude Code（`claude -p`）などの外部のエージェントに、自分のツールだけを使わせるための仕組み。
//! サーバーは自分のプロセスの中で動くので、次のことをここで確実に行える。
//!
//! - AIが組み立てたツール入力の仮名を実名に戻してから実行する（[`privacy::Masker::unmask_json`]）
//! - 書き込み・コマンド実行は、実行前にユーザーの許可を取る（[`Approver`]）
//! - ツールの結果を仮名にしてから返す（[`privacy::Masker::mask`]）
//!
//! 待ち受けは 127.0.0.1 の空いているポートだけで、起動ごとにランダムなトークンを要求する。

use std::net::SocketAddr;
use std::sync::Arc;
use std::thread;

use agent_core::{Permission, ToolRegistry};
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::Response;
use privacy::Masker;
use rmcp::ErrorData as McpError;
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    InitializeResult, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig,
    Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::{StreamableHttpServerConfig, StreamableHttpService};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// 書き込みなど、確認が必要なツールを実行してよいかを決める
pub trait Approver: Send + Sync {
    /// `true` なら実行する。ユーザーに聞く場合はここでブロックしてよい
    fn approve(&self, request: &ApprovalRequest) -> bool;
}

#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    pub tool: String,
    /// 例: `edit_file README.md（3行 → 5行）`。実名のまま（ローカルでの表示用）
    pub summary: String,
}

#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error("MCPサーバーを起動できません: {0}")]
    Start(#[from] std::io::Error),
}

/// MCP サーバーの名前。Claude Code からはツールが `mcp__agent__read_file` のように見える
pub const SERVER_NAME: &str = "agent";

struct Core {
    registry: ToolRegistry,
    approver: Arc<dyn Approver>,
    masker: Arc<Masker>,
}

impl Core {
    /// 1回のツール呼び出し。同期処理（ファイル操作・コマンド実行・ユーザーへの確認）なので
    /// tokio の spawn_blocking の中で呼ぶ
    fn call(&self, name: &str, arguments: Value) -> CallToolResult {
        let Some(tool) = self.registry.get(name) else {
            return self.error(format!("不明なツールです: {name}"));
        };
        let arguments = self.masker.unmask_json(arguments);
        let prepared = match tool.prepare(arguments) {
            Ok(p) => p,
            Err(e) => return self.error(e.to_string()),
        };
        if prepared.permission == Permission::RequiresApproval {
            let request = ApprovalRequest {
                tool: name.to_string(),
                summary: prepared.summary.clone(),
            };
            if !self.approver.approve(&request) {
                return self.error(
                    "ユーザーが実行を許可しませんでした。別の方法を提案するか、ユーザーに確認してください".to_string(),
                );
            }
        }
        match prepared.run() {
            Ok(text) => CallToolResult::success(vec![ContentBlock::text(self.masker.mask(&text))]),
            Err(e) => self.error(e.to_string()),
        }
    }

    fn error(&self, message: String) -> CallToolResult {
        CallToolResult::error(vec![ContentBlock::text(self.masker.mask(&message))])
    }

    fn tool_list(&self) -> Vec<Tool> {
        self.registry
            .iter()
            .map(|t| {
                let schema = match t.input_schema() {
                    Value::Object(map) => map,
                    _ => serde_json::Map::new(),
                };
                Tool::new(t.name(), t.description(), schema)
            })
            .collect()
    }
}

#[derive(Clone)]
struct Handler {
    core: Arc<Core>,
}

impl ServerHandler for Handler {
    fn get_info(&self) -> ServerConfig {
        InitializeResult::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(SERVER_NAME, env!("CARGO_PKG_VERSION")))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(self.core.tool_list()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let core = self.core.clone();
        let name = request.name.to_string();
        let arguments = Value::Object(request.arguments.unwrap_or_default());
        let result = tokio::task::spawn_blocking(move || core.call(&name, arguments))
            .await
            .map_err(|e| {
                McpError::internal_error(format!("ツールの実行中に異常終了しました: {e}"), None)
            })?;
        Ok(result.into())
    }
}

/// 起動中の MCP サーバー。drop すると停止する
pub struct McpHost {
    url: String,
    token: String,
    tool_names: Vec<String>,
    cancel: CancellationToken,
    thread: Option<thread::JoinHandle<()>>,
}

impl McpHost {
    pub fn start(
        registry: ToolRegistry,
        approver: Arc<dyn Approver>,
        masker: Arc<Masker>,
    ) -> Result<Self, HostError> {
        let tool_names = registry.iter().map(|t| t.name().to_string()).collect();
        let core = Arc::new(Core {
            registry,
            approver,
            masker,
        });
        let token = uuid::Uuid::new_v4().simple().to_string();
        let cancel = CancellationToken::new();

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_io()
            .enable_time()
            .build()?;
        // ポートの確保だけは先に済ませ、失敗したらここでエラーにする
        let listener = runtime.block_on(tokio::net::TcpListener::bind(("127.0.0.1", 0)))?;
        let addr: SocketAddr = listener.local_addr()?;

        let config =
            StreamableHttpServerConfig::default().with_cancellation_token(cancel.child_token());
        let service = StreamableHttpService::new(
            move || Ok(Handler { core: core.clone() }),
            Arc::new(LocalSessionManager::default()),
            config,
        );
        let app = axum::Router::new().nest_service("/mcp", service).layer(
            middleware::from_fn_with_state(Arc::<str>::from(token.as_str()), require_token),
        );

        let shutdown = cancel.clone();
        let thread = thread::Builder::new()
            .name("mcp-host".into())
            .spawn(move || {
                runtime.block_on(async move {
                    let _ = axum::serve(listener, app)
                        .with_graceful_shutdown(async move { shutdown.cancelled().await })
                        .await;
                });
            })?;

        Ok(Self {
            url: format!("http://{addr}/mcp"),
            token,
            tool_names,
            cancel,
            thread: Some(thread),
        })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// Claude Code の `--mcp-config` に渡す JSON
    pub fn claude_mcp_config(&self) -> Value {
        serde_json::json!({
            "mcpServers": {
                SERVER_NAME: {
                    "type": "http",
                    "url": self.url,
                    "headers": { "Authorization": format!("Bearer {}", self.token) },
                }
            }
        })
    }

    /// Claude Code 側での名前（`mcp__agent__read_file` など）
    pub fn qualified_tool_names(&self) -> Vec<String> {
        self.tool_names
            .iter()
            .map(|n| format!("mcp__{SERVER_NAME}__{n}"))
            .collect()
    }
}

impl Drop for McpHost {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

async fn require_token(
    State(token): State<Arc<str>>,
    request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let expected = format!("Bearer {token}");
    let given = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    if given == Some(expected.as_str()) {
        Ok(next.run(request).await)
    } else {
        Err(StatusCode::UNAUTHORIZED)
    }
}
