//! Claude Code（`claude -p`）を AI として使うバックエンド。
//!
//! Claude のサブスクリプション（Pro / Max）でログイン済みの公式 CLI を子プロセスとして起動する。
//! ログイン情報には一切触れない。
//!
//! 安全のための決まりごと:
//! - Claude Code の内蔵ツール（Read / Bash など）はすべて無効にし（`--tools ""`）、
//!   こちらが MCP で公開したツールだけを使わせる（`--strict-mcp-config`）
//! - ユーザー・プロジェクトの設定（フックやプラグイン）は読み込まない（`--setting-sources ""`）
//! - 許可していないツールは確認なしで拒否する（`--permission-mode dontAsk`）
//! - 起動時に報告されたツール一覧に、許可していないものが1つでもあれば中断する
//! - 既定では `ANTHROPIC_API_KEY` などを子プロセスに渡さない（APIの従量課金ではなく、
//!   必ずサブスクリプションで動かすため）

mod parser;

use std::ffi::OsString;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;

use agent_core::{Backend, BackendError, BackendEvent, Interrupter, TurnOutcome};
use serde_json::Value;

pub use parser::{ParsedLine, StreamParser};

#[derive(Debug, Clone)]
pub struct ClaudeCodeConfig {
    /// `claude` コマンドの場所
    pub binary: PathBuf,
    /// 作業フォルダ（Claude Code のカレントディレクトリ）
    pub cwd: PathBuf,
    /// 省略時はサブスクリプションの既定のモデル
    pub model: Option<String>,
    pub system_prompt: String,
    /// `--mcp-config` に渡す JSON（[`mcp_host::McpHost::claude_mcp_config`]）
    pub mcp_config: Value,
    /// 使ってよいツール（`mcp__agent__read_file` など）
    pub allowed_tools: Vec<String>,
    /// Claude Code の生の出力（JSONL）を保存する先。調査用
    pub transcript: Option<PathBuf>,
    /// true なら、APIキーの環境変数を子プロセスから取り除き、サブスクリプションだけで動かす
    pub subscription_only: bool,
}

/// サブスクリプションではなくAPIの従量課金に切り替わってしまう環境変数
pub const API_CREDENTIAL_ENV_VARS: [&str; 2] = ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"];

pub struct ClaudeCode {
    config: ClaudeCodeConfig,
    session_id: Option<String>,
    interrupter: Interrupter,
}

impl ClaudeCode {
    pub fn new(config: ClaudeCodeConfig) -> Self {
        Self {
            config,
            session_id: None,
            interrupter: Interrupter::default(),
        }
    }

    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// `claude` に渡す引数。プロンプトは引数ではなく標準入力で渡す
    /// （長い入力に対応するためと、`ps` などで他人から見えないようにするため）
    pub fn build_args(&self) -> Vec<OsString> {
        let c = &self.config;
        let mut args: Vec<OsString> = [
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "--tools",
            "",
            "--strict-mcp-config",
            "--setting-sources",
            "",
            "--permission-mode",
            "dontAsk",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();

        args.push("--mcp-config".into());
        args.push(c.mcp_config.to_string().into());
        args.push("--allowedTools".into());
        args.push(c.allowed_tools.join(",").into());
        args.push("--system-prompt".into());
        args.push(c.system_prompt.clone().into());
        if let Some(model) = &c.model {
            args.push("--model".into());
            args.push(model.into());
        }
        if let Some(id) = &self.session_id {
            args.push("--resume".into());
            args.push(id.into());
        }
        args
    }
}

impl Backend for ClaudeCode {
    fn name(&self) -> &str {
        "claude-code"
    }

    fn interrupter(&self) -> Interrupter {
        self.interrupter.clone()
    }

    fn reset(&mut self) {
        self.session_id = None;
    }

    fn run_turn(
        &mut self,
        prompt: &str,
        on_event: &mut dyn FnMut(BackendEvent),
    ) -> Result<TurnOutcome, BackendError> {
        let mut command = Command::new(&self.config.binary);
        command
            .args(self.build_args())
            .current_dir(&self.config.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // 別のプロセスグループにする。ターミナルの Ctrl+C が直接届かないようにし、
            // 止めるかどうかはこちらで決める
            .process_group(0);
        if self.config.subscription_only {
            for var in API_CREDENTIAL_ENV_VARS {
                command.env_remove(var);
            }
        }
        let mut child = command.spawn().map_err(BackendError::Spawn)?;
        self.interrupter.started(child.id());

        {
            let mut stdin = child.stdin.take().expect("stdin は piped");
            stdin.write_all(prompt.as_bytes())?;
            // ここで stdin が閉じられ、Claude Code は入力の終わりを知る
        }

        let mut stderr_pipe = child.stderr.take().expect("stderr は piped");
        let stderr = thread::spawn(move || {
            let mut s = String::new();
            let _ = stderr_pipe.read_to_string(&mut s);
            s
        });

        let mut transcript = match &self.config.transcript {
            Some(path) => Some(File::options().create(true).append(true).open(path)?),
            None => None,
        };

        let allowed = &self.config.allowed_tools;
        let mut parser = StreamParser::default();
        let mut outcome = None;
        let mut failure = None;

        let stdout = BufReader::new(child.stdout.take().expect("stdout は piped"));
        for line in stdout.lines() {
            let line = line?;
            if let Some(f) = transcript.as_mut() {
                writeln!(f, "{line}")?;
            }
            match parser.parse_line(&line) {
                ParsedLine::Init {
                    session_id,
                    model,
                    tools,
                    mcp_servers,
                } => {
                    if let Some(bad) = tools.iter().find(|t| !allowed.contains(t)) {
                        failure = Some(BackendError::Unsafe(format!(
                            "許可していないツール「{bad}」が有効になっています"
                        )));
                        break;
                    }
                    if let Some((name, status)) = mcp_servers.iter().find(|(_, s)| s != "connected")
                    {
                        failure = Some(BackendError::Setup(format!(
                            "MCPサーバー「{name}」に接続できませんでした（{status}）"
                        )));
                        break;
                    }
                    self.session_id = Some(session_id.clone());
                    on_event(BackendEvent::SessionStarted { session_id, model });
                }
                ParsedLine::Events(events) => events.into_iter().for_each(&mut *on_event),
                ParsedLine::Result {
                    session_id,
                    outcome: o,
                } => {
                    if let Some(id) = session_id {
                        self.session_id = Some(id);
                    }
                    outcome = Some(o);
                }
                ParsedLine::Ignored => {}
            }
        }

        if failure.is_some() {
            let _ = child.kill();
        }
        let status = child.wait()?;
        let interrupted = self.interrupter.finished();
        let stderr = stderr.join().unwrap_or_default();

        if let Some(f) = failure {
            return Err(f);
        }
        if interrupted {
            return Err(BackendError::Interrupted);
        }
        outcome.ok_or(BackendError::NoResult {
            code: status.code(),
            stderr,
        })
    }
}
