//! 本物の Claude Code の出力を記録したファイル（tests/fixtures）と、
//! それをそのまま出力する偽の `claude` コマンドを使って確かめる。

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use std::time::{Duration, Instant};

use agent_core::{Backend, BackendError, BackendEvent};
use backend_claude::{ClaudeCode, ClaudeCodeConfig, ParsedLine, StreamParser};
use serde_json::json;

const SESSION: &str = "19e1f81f-3b3b-42c1-a067-8abe74ae7000";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn allowed_tools() -> Vec<String> {
    [
        "bash",
        "edit_file",
        "grep",
        "list_dir",
        "read_file",
        "write_file",
    ]
    .iter()
    .map(|n| format!("mcp__agent__{n}"))
    .collect()
}

/// 標準入力を `stdin.txt`、引数を `args.txt` に保存し、指定の記録を出力する偽の claude
fn fake_claude(dir: &Path, output: &Path, exit_code: i32) -> PathBuf {
    let script = dir.join("claude");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\ncat > '{d}/stdin.txt'\nprintf '%s\\n' \"$@\" > '{d}/args.txt'\necho \"${{ANTHROPIC_API_KEY-unset}}\" > '{d}/env.txt'\ncat '{o}'\necho 'some warning' >&2\nexit {exit_code}\n",
            d = dir.display(),
            o = output.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script
}

fn backend(binary: PathBuf, cwd: &Path) -> ClaudeCode {
    ClaudeCode::new(ClaudeCodeConfig {
        binary,
        cwd: cwd.to_path_buf(),
        model: None,
        system_prompt: "テスト".into(),
        mcp_config: json!({"mcpServers": {}}),
        allowed_tools: allowed_tools(),
        transcript: None,
        subscription_only: true,
    })
}

fn run(
    claude: &mut ClaudeCode,
    prompt: &str,
) -> (
    Result<agent_core::TurnOutcome, BackendError>,
    Vec<BackendEvent>,
) {
    let mut events = Vec::new();
    let result = claude.run_turn(prompt, &mut |e| events.push(e));
    (result, events)
}

fn streamed_text(events: &[BackendEvent]) -> String {
    events
        .iter()
        .filter_map(|e| match e {
            BackendEvent::TextDelta(t) => Some(t.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn parses_init_line() {
    let text = fs::read_to_string(fixture("turn1_tools.jsonl")).unwrap();
    let first = text.lines().next().unwrap();
    match StreamParser::default().parse_line(first) {
        ParsedLine::Init {
            session_id,
            model,
            tools,
            mcp_servers,
        } => {
            assert_eq!(session_id, SESSION);
            assert_eq!(model, "claude-opus-5-5");
            assert_eq!(tools, allowed_tools());
            assert_eq!(
                mcp_servers,
                [("agent".to_string(), "connected".to_string())]
            );
        }
        other => panic!("init のはず: {other:?}"),
    }
}

#[test]
fn ignores_garbage_lines() {
    let mut p = StreamParser::default();
    assert_eq!(p.parse_line("not json"), ParsedLine::Ignored);
    assert_eq!(p.parse_line(r#"{"type":"unknown"}"#), ParsedLine::Ignored);
}

#[test]
fn turn_with_tools() {
    let dir = tempfile::tempdir().unwrap();
    let mut claude = backend(
        fake_claude(dir.path(), &fixture("turn1_tools.jsonl"), 0),
        dir.path(),
    );
    let (result, events) = run(&mut claude, "member.txt を読んで");
    let outcome = result.unwrap();

    // プロンプトは標準入力で渡している
    assert_eq!(
        fs::read_to_string(dir.path().join("stdin.txt")).unwrap(),
        "member.txt を読んで"
    );

    assert!(!outcome.is_error);
    assert_eq!(outcome.num_turns, 4);
    assert!(
        outcome
            .text
            .starts_with("担当者の名前は**エンジニアA**です")
    );
    // ストリーミングで受け取った文字列をつなぐと、最終結果と一致する
    assert_eq!(streamed_text(&events), outcome.text);

    let tool_calls: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            BackendEvent::ToolUse { name, input } => Some((name.as_str(), input.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        tool_calls,
        [
            ("mcp__agent__read_file", json!({"path": "member.txt"})),
            ("mcp__agent__list_dir", json!({})),
            (
                "mcp__agent__write_file",
                json!({"path": "notes.txt", "content": "確認済み\n"})
            ),
        ]
    );

    let results: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            BackendEvent::ToolResult { is_error, text } => Some((*is_error, text.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 3);
    assert_eq!(
        results[0],
        (
            false,
            "     1\t担当者: エンジニアA\n     2\t経験: Rust 3年\n"
        )
    );
    assert!(results[2].0, "書き込みは拒否されたのでエラー");

    assert_eq!(
        events[0],
        BackendEvent::SessionStarted {
            session_id: SESSION.into(),
            model: "claude-opus-5-5".into()
        }
    );
    assert!(events.contains(&BackendEvent::Usage {
        five_hour: Some(0.05),
        seven_day: Some(0.31)
    }));
    assert_eq!(
        events
            .iter()
            .filter(|e| **e == BackendEvent::TextBlockEnd)
            .count(),
        1
    );
}

#[test]
fn second_turn_resumes_session() {
    let dir = tempfile::tempdir().unwrap();
    let mut claude = backend(
        fake_claude(dir.path(), &fixture("turn1_tools.jsonl"), 0),
        dir.path(),
    );

    run(&mut claude, "1回目").0.unwrap();
    let first_args = fs::read_to_string(dir.path().join("args.txt")).unwrap();
    assert!(!first_args.contains("--resume"), "1回目は新しいセッション");
    assert_eq!(claude.session_id(), Some(SESSION));

    let mut claude2 = claude;
    // 2回目の記録に差し替える
    fake_claude(dir.path(), &fixture("turn2_resume.jsonl"), 0);
    let (result, _) = run(&mut claude2, "2回目");
    assert_eq!(result.unwrap().text, "Rust 3年です。");
    let args: Vec<String> = fs::read_to_string(dir.path().join("args.txt"))
        .unwrap()
        .lines()
        .map(String::from)
        .collect();
    let pos = args
        .iter()
        .position(|a| a == "--resume")
        .expect("--resume があるはず");
    assert_eq!(args[pos + 1], SESSION);

    claude2.reset();
    assert_eq!(claude2.session_id(), None);
    assert!(!claude2.build_args().contains(&"--resume".into()));
}

#[test]
fn safety_flags_are_always_passed() {
    let dir = tempfile::tempdir().unwrap();
    let claude = backend("claude".into(), dir.path());
    let args: Vec<String> = claude
        .build_args()
        .into_iter()
        .map(|a| a.into_string().unwrap())
        .collect();

    let value_of = |flag: &str| {
        let pos = args
            .iter()
            .position(|a| a == flag)
            .unwrap_or_else(|| panic!("{flag} がない"));
        args[pos + 1].clone()
    };
    assert_eq!(value_of("--tools"), "", "内蔵ツールを無効にする");
    assert_eq!(
        value_of("--setting-sources"),
        "",
        "ユーザーの設定・フック・プラグインを読まない"
    );
    assert_eq!(value_of("--permission-mode"), "dontAsk");
    assert_eq!(value_of("--allowedTools"), allowed_tools().join(","));
    assert!(args.contains(&"--strict-mcp-config".to_string()));
    assert!(args.contains(&"-p".to_string()));
}

#[test]
fn aborts_when_unexpected_tool_is_enabled() {
    let dir = tempfile::tempdir().unwrap();
    // 内蔵の Bash が有効になってしまった、という記録を作る
    let original = fs::read_to_string(fixture("turn1_tools.jsonl")).unwrap();
    let tampered = original.replacen(r#""tools":["#, r#""tools":["Bash","#, 1);
    let out = dir.path().join("tampered.jsonl");
    fs::write(&out, tampered).unwrap();

    let mut claude = backend(fake_claude(dir.path(), &out, 0), dir.path());
    let (result, events) = run(&mut claude, "x");
    match result {
        Err(BackendError::Unsafe(msg)) => assert!(msg.contains("Bash"), "{msg}"),
        other => panic!("中断されるはず: {other:?}"),
    }
    // 中断したので、ツール呼び出しなどのイベントは画面に渡していない
    assert!(events.is_empty(), "{events:?}");
    assert_eq!(claude.session_id(), None);
}

#[test]
fn aborts_when_mcp_server_not_connected() {
    let dir = tempfile::tempdir().unwrap();
    let original = fs::read_to_string(fixture("turn1_tools.jsonl")).unwrap();
    let broken = original.replacen(r#""status":"connected""#, r#""status":"failed""#, 1);
    let out = dir.path().join("broken.jsonl");
    fs::write(&out, broken).unwrap();

    let mut claude = backend(fake_claude(dir.path(), &out, 0), dir.path());
    match run(&mut claude, "x").0 {
        Err(BackendError::Setup(msg)) => assert!(msg.contains("failed"), "{msg}"),
        other => panic!("準備エラーになるはず: {other:?}"),
    }
}

#[test]
fn reports_stderr_when_no_result() {
    let dir = tempfile::tempdir().unwrap();
    let empty = dir.path().join("empty.jsonl");
    fs::write(&empty, "").unwrap();
    let mut claude = backend(fake_claude(dir.path(), &empty, 1), dir.path());
    match run(&mut claude, "x").0 {
        Err(BackendError::NoResult { code, stderr }) => {
            assert_eq!(code, Some(1));
            assert_eq!(stderr.trim(), "some warning");
        }
        other => panic!("NoResult のはず: {other:?}"),
    }
}

#[test]
fn missing_binary_is_spawn_error() {
    let dir = tempfile::tempdir().unwrap();
    let mut claude = backend(dir.path().join("no-such-claude"), dir.path());
    assert!(matches!(
        run(&mut claude, "x").0,
        Err(BackendError::Spawn(_))
    ));
}

#[test]
fn api_key_is_not_passed_to_claude() {
    // このテストだけが ANTHROPIC_API_KEY を読む（偽の claude が env.txt に書き出す）
    // SAFETY: 他のテストはこの変数を読み書きしない
    unsafe { std::env::set_var("ANTHROPIC_API_KEY", "sk-test-should-not-leak") };
    let dir = tempfile::tempdir().unwrap();
    let mut claude = backend(
        fake_claude(dir.path(), &fixture("turn1_tools.jsonl"), 0),
        dir.path(),
    );
    run(&mut claude, "x").0.unwrap();
    let seen = fs::read_to_string(dir.path().join("env.txt")).unwrap();
    unsafe { std::env::remove_var("ANTHROPIC_API_KEY") };
    assert_eq!(
        seen.trim(),
        "unset",
        "サブスクリプションだけで動かすため、APIキーは渡さない"
    );
}

#[test]
fn interrupt_stops_running_turn() {
    let dir = tempfile::tempdir().unwrap();
    let init = fs::read_to_string(fixture("turn1_tools.jsonl"))
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_string();
    let script = dir.path().join("claude");
    // init を出したあと、応答の途中で止まっている状態をまねる
    let init_file = dir.path().join("init.jsonl");
    fs::write(&init_file, format!("{init}\n")).unwrap();
    // echo はバックスラッシュを解釈して JSON を壊すことがあるので、ファイルから cat する
    fs::write(
        &script,
        format!(
            "#!/bin/sh\ncat > /dev/null\ncat '{}'\nexec sleep 30\n",
            init_file.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

    let mut claude = backend(script, dir.path());
    let interrupter = claude.interrupter();
    assert!(!interrupter.interrupt(), "実行前は何もしない");

    let started = Instant::now();
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let r = claude.run_turn("x", &mut |e| {
            let _ = tx.send(e);
        });
        (r, claude)
    });
    // 応答が始まった（init を受け取った）ことを確認してから止める
    let first = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("init が届くはず");
    assert!(
        matches!(first, BackendEvent::SessionStarted { .. }),
        "{first:?}"
    );
    assert!(interrupter.interrupt(), "実行中なので止める");
    let (result, claude) = handle.join().unwrap();

    assert!(
        matches!(result, Err(BackendError::Interrupted)),
        "{result:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(10));
    // 中断してもセッションIDは残るので、次の入力はそれより前の会話の続きになる
    assert_eq!(claude.session_id(), Some(SESSION));
    assert!(!interrupter.interrupt(), "終わったあとは何もしない");
}
