//! 公式の rmcp クライアントから実際に HTTP で接続して確かめる

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use agent_core::{Permission, Tool, ToolError, ToolRegistry};
use mcp_host::{ApprovalRequest, Approver, McpHost};
use privacy::Masker;
use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::service::RunningService;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{RoleClient, ServiceExt};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct TextInput {
    text: String,
}

/// 受け取った文字列を返す（確認不要）
struct Echo {
    /// ツールが実際に受け取った文字列（実名に戻っているかの確認用）
    seen: Arc<std::sync::Mutex<Vec<String>>>,
}

impl Tool for Echo {
    type Input = TextInput;
    const NAME: &'static str = "echo";
    const DESCRIPTION: &'static str = "文字列を返す";
    const PERMISSION: Permission = Permission::ReadOnly;

    fn call(&self, input: TextInput) -> Result<String, ToolError> {
        self.seen.lock().unwrap().push(input.text.clone());
        Ok(format!("受け取った: {}", input.text))
    }
}

/// 実行された回数を数える（確認が必要）
struct Danger {
    runs: Arc<AtomicUsize>,
}

impl Tool for Danger {
    type Input = TextInput;
    const NAME: &'static str = "danger";
    const DESCRIPTION: &'static str = "確認が必要な操作";
    const PERMISSION: Permission = Permission::RequiresApproval;

    fn summary(&self, input: &TextInput) -> String {
        format!("danger {}", input.text)
    }

    fn call(&self, _input: TextInput) -> Result<String, ToolError> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        Ok("実行しました".into())
    }
}

struct TestApprover {
    allow: AtomicBool,
    asked: std::sync::Mutex<Vec<String>>,
}

impl Approver for TestApprover {
    fn approve(&self, request: &ApprovalRequest) -> bool {
        self.asked
            .lock()
            .unwrap()
            .push(format!("{}: {}", request.tool, request.summary));
        self.allow.load(Ordering::SeqCst)
    }
}

struct Fixture {
    host: McpHost,
    seen: Arc<std::sync::Mutex<Vec<String>>>,
    runs: Arc<AtomicUsize>,
    approver: Arc<TestApprover>,
    rt: tokio::runtime::Runtime,
}

fn fixture() -> Fixture {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let runs = Arc::new(AtomicUsize::new(0));
    let approver = Arc::new(TestApprover {
        allow: AtomicBool::new(false),
        asked: Default::default(),
    });
    let mut masker = Masker::new();
    masker.add("山田太郎", "エンジニアA").unwrap();

    let mut registry = ToolRegistry::new();
    registry
        .register(Echo { seen: seen.clone() })
        .register(Danger { runs: runs.clone() });
    let host = McpHost::start(registry, approver.clone(), Arc::new(masker)).unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    Fixture {
        host,
        seen,
        runs,
        approver,
        rt,
    }
}

async fn connect(url: &str, token: Option<&str>) -> Result<RunningService<RoleClient, ()>, String> {
    let mut config = StreamableHttpClientTransportConfig::with_uri(url.to_string());
    if let Some(token) = token {
        config = config.auth_header(token.to_string());
    }
    let transport = StreamableHttpClientTransport::from_config(config);
    ().serve(transport).await.map_err(|e| e.to_string())
}

async fn call(
    client: &RunningService<RoleClient, ()>,
    name: &str,
    args: serde_json::Value,
) -> CallToolResult {
    let params = CallToolRequestParams::new(name.to_string())
        .with_arguments(args.as_object().unwrap().clone());
    client.call_tool(params).await.unwrap()
}

fn text_of(result: &CallToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|c| c.as_text().map(|t| t.text.clone()))
        .collect()
}

#[test]
fn lists_tools_with_schema() {
    let f = fixture();
    f.rt.block_on(async {
        let client = connect(f.host.url(), Some(f.host.token())).await.unwrap();
        let mut tools = client.list_all_tools().await.unwrap();
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        let names: Vec<_> = tools.iter().map(|t| t.name.to_string()).collect();
        assert_eq!(names, ["danger", "echo"]);
        assert_eq!(tools[1].input_schema.get("type"), Some(&json!("object")));
        assert_eq!(
            tools[1].input_schema.get("required"),
            Some(&json!(["text"]))
        );
    });
    assert_eq!(
        f.host.qualified_tool_names(),
        ["mcp__agent__echo", "mcp__agent__danger"]
    );
}

#[test]
fn unmasks_input_and_masks_output() {
    let f = fixture();
    f.rt.block_on(async {
        let client = connect(f.host.url(), Some(f.host.token())).await.unwrap();
        let result = call(&client, "echo", json!({"text": "エンジニアAの経歴"})).await;
        assert_ne!(result.is_error, Some(true));
        // AIに返る結果は仮名のまま
        assert_eq!(text_of(&result), "受け取った: エンジニアAの経歴");
    });
    // ツールは実名を受け取っている
    assert_eq!(*f.seen.lock().unwrap(), ["山田太郎の経歴"]);
}

#[test]
fn denied_tool_is_not_executed() {
    let f = fixture();
    f.rt.block_on(async {
        let client = connect(f.host.url(), Some(f.host.token())).await.unwrap();
        let result = call(&client, "danger", json!({"text": "エンジニアA"})).await;
        assert_eq!(result.is_error, Some(true));
        assert!(text_of(&result).contains("許可しませんでした"));
    });
    assert_eq!(f.runs.load(Ordering::SeqCst), 0);
    // 確認の表示はローカル向けなので実名
    assert_eq!(
        *f.approver.asked.lock().unwrap(),
        ["danger: danger 山田太郎"]
    );
}

#[test]
fn approved_tool_is_executed() {
    let f = fixture();
    f.approver.allow.store(true, Ordering::SeqCst);
    f.rt.block_on(async {
        let client = connect(f.host.url(), Some(f.host.token())).await.unwrap();
        let result = call(&client, "danger", json!({"text": "x"})).await;
        assert_ne!(result.is_error, Some(true));
        assert_eq!(text_of(&result), "実行しました");
    });
    assert_eq!(f.runs.load(Ordering::SeqCst), 1);
}

#[test]
fn read_only_tool_does_not_ask() {
    let f = fixture();
    f.rt.block_on(async {
        let client = connect(f.host.url(), Some(f.host.token())).await.unwrap();
        call(&client, "echo", json!({"text": "a"})).await;
    });
    assert!(f.approver.asked.lock().unwrap().is_empty());
}

#[test]
fn invalid_input_and_unknown_tool_are_errors() {
    let f = fixture();
    f.rt.block_on(async {
        let client = connect(f.host.url(), Some(f.host.token())).await.unwrap();
        let bad = call(&client, "echo", json!({"text": 1})).await;
        assert_eq!(bad.is_error, Some(true));
        assert!(
            text_of(&bad).starts_with("入力が不正です"),
            "{}",
            text_of(&bad)
        );

        let unknown = call(&client, "nope", json!({})).await;
        assert_eq!(unknown.is_error, Some(true));
        assert!(text_of(&unknown).contains("不明なツール"));
    });
    // 入力が不正なときは、確認も実行もしない
    assert!(f.approver.asked.lock().unwrap().is_empty());
}

#[test]
fn rejects_missing_or_wrong_token() {
    let f = fixture();
    f.rt.block_on(async {
        assert!(connect(f.host.url(), None).await.is_err());
        assert!(connect(f.host.url(), Some("wrong")).await.is_err());
    });
}

#[test]
fn listens_only_on_loopback() {
    let f = fixture();
    assert!(
        f.host.url().starts_with("http://127.0.0.1:"),
        "{}",
        f.host.url()
    );
    let config = f.host.claude_mcp_config();
    assert_eq!(config["mcpServers"]["agent"]["type"], "http");
    assert_eq!(
        config["mcpServers"]["agent"]["headers"]["Authorization"],
        format!("Bearer {}", f.host.token())
    );
}
