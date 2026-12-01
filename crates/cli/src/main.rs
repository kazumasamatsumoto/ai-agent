//! `agent` — 対話型CLIエージェント
//!
//! 起動したフォルダを作業場所にして、Claude Code（サブスクリプション）と会話しながら
//! ファイルの読み書きやコマンド実行を行う。

mod approve;
mod commands;
mod preflight;
mod render;

use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use agent_core::{Backend, BackendError, Permission, ToolExecutor, ToolRegistry, Workspace};
use backend_api::client::{API_KEY_ENV, ApiKey, HttpTransport, url_from_env};
use backend_api::{ApiBackend, ApiConfig};
use backend_claude::{ClaudeCode, ClaudeCodeConfig};
use clap::{Parser, ValueEnum};
use mcp_host::McpHost;
use privacy::Masker;
use rustyline::error::ReadlineError;

use approve::TerminalApprover;
use commands::Command;
use render::Renderer;

#[derive(Parser)]
#[command(
    name = "agent",
    version,
    about = "対話型CLIエージェント（Claude Code のサブスクリプションで動く）"
)]
struct Args {
    /// 1回だけ質問して終了する（確認が必要なツールは実行しない）
    #[arg(short, long, value_name = "PROMPT")]
    print: Option<String>,
    /// 作業フォルダ（省略時はカレントディレクトリ）
    #[arg(long, value_name = "DIR")]
    cwd: Option<PathBuf>,
    /// AIの呼び出し方
    #[arg(long, value_enum, default_value_t = BackendKind::ClaudeCode)]
    backend: BackendKind,
    /// 使うモデル（省略時: claude-code はサブスクリプションの既定、api は claude-opus-5-5）
    #[arg(long)]
    model: Option<String>,
    /// AIの思考（要約）を薄い色で表示する（api のみ）
    #[arg(long)]
    show_thinking: bool,
    /// `claude` コマンドの場所
    #[arg(long, default_value = "claude", value_name = "PATH")]
    claude_bin: PathBuf,
    /// Claude Code の生の出力（JSONL）を保存する。調査用
    #[arg(long, value_name = "FILE")]
    transcript: Option<PathBuf>,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum BackendKind {
    /// Claude Code（`claude -p`）をサブスクリプションで使う
    ClaudeCode,
    /// Messages API を直接呼ぶ（ANTHROPIC_API_KEY が必要・従量課金）。エージェントループは自前
    Api,
}

const SYSTEM_PROMPT: &str = "\
あなたは、ユーザーのPC上の作業フォルダで動くCLIエージェントです。日本語で簡潔に答えてください。
- 使えるのは、与えられたツール（read_file / list_dir / grep / write_file / edit_file / bash）だけです。作業フォルダの外のファイルは扱えません。
- 既存ファイルの一部を変えるときは edit_file、新規作成や全体の書き換えは write_file を使ってください。
- write_file / edit_file / bash は、実行前にユーザーの確認が入ります。拒否されたら理由を推測せず、別の方法を提案するかユーザーに確認してください。
- 推測で事実を補わず、ファイルの内容やコマンドの結果に基づいて答えてください。分からないことは分からないと答えてください。";

fn main() -> ExitCode {
    match run(Args::parse()) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("エラー: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Args) -> Result<ExitCode, String> {
    let root = match &args.cwd {
        Some(dir) => dir.clone(),
        None => std::env::current_dir().map_err(|e| e.to_string())?,
    };
    let ws = Workspace::new(&root).map_err(|e| e.to_string())?;

    // 通常モードではマスクしない（業務モードで名簿などを登録する）
    let masker = Arc::new(Masker::new());
    let approver = Arc::new(TerminalApprover::default());

    let mut registry = ToolRegistry::new();
    tools_basic::register_all(&mut registry, &ws);
    let tool_list: Vec<(String, String, Permission)> = registry
        .iter()
        .map(|t| {
            (
                t.name().to_string(),
                t.description().to_string(),
                t.permission(),
            )
        })
        .collect();
    let system_prompt = format!("{SYSTEM_PROMPT}\n作業フォルダ: {}", ws.root().display());

    // MCP サーバーは backend が使い終わるまで生かしておく
    let mut _host: Option<McpHost> = None;
    let (mut backend, label): (Box<dyn Backend>, &str) = match args.backend {
        BackendKind::ClaudeCode => {
            if let Some(warning) = preflight::check(&args.claude_bin)? {
                eprintln!("{warning}");
            }
            let host = McpHost::start(registry, approver.clone(), masker.clone())
                .map_err(|e| e.to_string())?;
            let backend = ClaudeCode::new(ClaudeCodeConfig {
                binary: args.claude_bin.clone(),
                cwd: ws.root().to_path_buf(),
                model: args.model.clone(),
                system_prompt,
                mcp_config: host.claude_mcp_config(),
                allowed_tools: host.qualified_tool_names(),
                transcript: args.transcript.clone(),
                subscription_only: true,
            });
            _host = Some(host);
            (Box::new(backend), "Claude Code（サブスクリプション）")
        }
        BackendKind::Api => {
            let key = ApiKey::from_env().ok_or_else(|| {
                format!(
                    "--backend api には環境変数 {API_KEY_ENV} が必要です（console.anthropic.com で発行。従量課金です）"
                )
            })?;
            let mut config = ApiConfig {
                system_prompt,
                show_thinking: args.show_thinking,
                ..ApiConfig::default()
            };
            if let Some(model) = &args.model {
                config.model = model.clone();
            }
            // ツールは MCP を通さず、同じプロセスの中で直接呼ぶ
            let executor = ToolExecutor::new(registry, approver.clone(), masker.clone());
            let mut transport = HttpTransport::new(key);
            if let Some(url) = url_from_env() {
                eprintln!("注意: API の送り先を {url} に変更しています（ANTHROPIC_BASE_URL）");
                transport = transport.with_url(url);
            }
            let backend = ApiBackend::new(Box::new(transport), config)
                .with_tools(Arc::new(executor));
            (
                Box::new(backend),
                "Messages API（従量課金・自前のエージェントループ）",
            )
        }
    };

    // Ctrl+C: 応答の途中なら止める。確認の入力待ちなら、その確認は拒否扱いにする
    {
        let interrupter = backend.interrupter();
        let approver = approver.clone();
        ctrlc::set_handler(move || {
            approver.cancel_pending();
            interrupter.interrupt();
        })
        .map_err(|e| format!("Ctrl+C のハンドラを設定できません: {e}"))?;
    }

    let color = io::stdout().is_terminal();
    let mut renderer = Renderer::new(io::stdout(), masker.clone(), color);
    let mut session = Session::default();

    if let Some(prompt) = &args.print {
        let ok = run_turn(
            backend.as_mut(),
            &mut renderer,
            &mut session,
            prompt,
            &masker,
            &approver,
        );
        return Ok(if ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }

    println!(
        "agent {} ─ AI: {label} ─ 作業フォルダ: {}",
        env!("CARGO_PKG_VERSION"),
        ws.root().display()
    );
    let _ = renderer.note("/help でコマンド一覧、Ctrl+D で終了");

    let mut editor = rustyline::DefaultEditor::new().map_err(|e| e.to_string())?;
    let history = history_path();
    if let Some(path) = &history {
        let _ = editor.load_history(path);
    }

    loop {
        let line = match editor.readline("\n> ") {
            Ok(line) => line,
            Err(ReadlineError::Interrupted) => continue, // 入力中の Ctrl+C は入力の取り消し
            Err(ReadlineError::Eof) => break,
            Err(e) => return Err(e.to_string()),
        };
        let input = line.trim();
        if input.is_empty() {
            continue;
        }
        let _ = editor.add_history_entry(input);

        match commands::parse(input) {
            Some(Command::Exit) => break,
            Some(Command::Help) => println!("{}", commands::HELP),
            Some(Command::Tools) => {
                for (name, description, permission) in &tool_list {
                    let mark = match permission {
                        Permission::ReadOnly => "確認なし",
                        Permission::RequiresApproval => "要確認  ",
                    };
                    println!("  [{mark}] {name:<11} {description}");
                }
                let always = approver.always_allowed();
                if !always.is_empty() {
                    println!("  常に許可: {}", always.join(", "));
                }
            }
            Some(Command::Clear) => {
                backend.reset();
                approver.forget();
                session = Session::default();
                let _ = renderer.note("会話をリセットしました");
            }
            Some(Command::Cost) => println!("{}", session.report(backend.name(), &renderer)),
            Some(Command::Unknown(name)) => {
                let _ = renderer.error(&format!("不明なコマンドです: /{name}（/help で一覧）"));
            }
            None => {
                run_turn(
                    backend.as_mut(),
                    &mut renderer,
                    &mut session,
                    input,
                    &masker,
                    &approver,
                );
            }
        }
    }

    if let Some(path) = &history {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = editor.save_history(path);
    }
    Ok(ExitCode::SUCCESS)
}

/// 1回の入力を処理する。成功したら true
fn run_turn(
    backend: &mut dyn Backend,
    renderer: &mut Renderer<io::Stdout>,
    session: &mut Session,
    input: &str,
    masker: &Masker,
    approver: &TerminalApprover,
) -> bool {
    // 通常モードではマスクしないが、業務モードでも同じ経路を通るように常に mask を通す
    let masked = masker.mask(input);
    let result = backend.run_turn(&masked, &mut |event| {
        let _ = renderer.event(&event);
    });
    let _ = renderer.end_turn();

    // Ctrl+C で止めたとき、確認の入力待ちが残っていれば、Enter で片付けてもらう
    if approver.is_pending() {
        let _ = renderer.note("（確認待ちを取り消しました。Enter を押してください）");
        while approver.is_pending() {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    match result {
        Ok(outcome) => {
            session.record(&outcome);
            if outcome.is_error {
                let detail = if outcome.text.is_empty() {
                    "AIの処理がエラーで終了しました"
                } else {
                    &outcome.text
                };
                let _ = renderer.error(detail);
            }
            !outcome.is_error
        }
        Err(BackendError::Interrupted) => {
            let note = if backend.name() == "api" {
                "（中断しました。途中までの回答と「中断した」ことはAIの記憶に残ります）"
            } else {
                "（中断しました。中断した回答はAIの記憶に残りませんが、それより前の会話は続いています）"
            };
            let _ = renderer.note(note);
            false
        }
        Err(e) => {
            let _ = renderer.error(&e.to_string());
            false
        }
    }
}

#[derive(Default)]
struct Session {
    turns: u32,
    tool_rounds: u32,
    cost_usd: f64,
    duration_ms: u64,
}

impl Session {
    fn record(&mut self, outcome: &agent_core::TurnOutcome) {
        self.turns += 1;
        self.tool_rounds += outcome.num_turns;
        self.cost_usd += outcome.cost_usd.unwrap_or(0.0);
        self.duration_ms += outcome.duration_ms;
    }

    fn report<W: io::Write>(&self, backend: &str, renderer: &Renderer<W>) -> String {
        let head = format!(
            "モデル: {}\n入力: {}回（AIの内部ステップ {}回）、合計 {:.1}秒",
            renderer.model.as_deref().unwrap_or("（まだ未使用）"),
            self.turns,
            self.tool_rounds,
            self.duration_ms as f64 / 1000.0,
        );
        if backend == "api" {
            let t = renderer.tokens;
            return format!(
                "{head}\nトークン: 入力 {} ／ 出力 {} ／ キャッシュ読み込み {} ／ キャッシュ書き込み {}\n（従量課金です。料金はコンソールで確認してください）",
                t.input, t.output, t.cache_read, t.cache_write
            );
        }
        let pct = |v: Option<f64>| v.map_or("不明".to_string(), |v| format!("{:.0}%", v * 100.0));
        format!(
            "{head}\nサブスクリプション使用率: 5時間枠 {} ／ 7日枠 {}\n参考: API料金に換算すると ${:.3}（サブスクリプションでは請求されません）",
            pct(renderer.usage.0),
            pct(renderer.usage.1),
            self.cost_usd,
        )
    }
}

fn history_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join(".local/state/ai-agent/history.txt"))
}
