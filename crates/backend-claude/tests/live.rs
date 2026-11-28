//! 本物の Claude Code（サブスクリプション）で動かす確認。使用量を消費するので通常は実行しない。
//!
//! ```sh
//! cargo test -p backend-claude --test live -- --ignored --nocapture
//! ```

use std::fs;
use std::sync::Arc;

use agent_core::{Backend, BackendEvent, ToolRegistry, Workspace};
use backend_claude::{ClaudeCode, ClaudeCodeConfig};
use mcp_host::{ApprovalRequest, Approver, McpHost};
use privacy::Masker;

struct DenyAll;

impl Approver for DenyAll {
    fn approve(&self, request: &ApprovalRequest) -> bool {
        eprintln!("[確認] {} → 拒否", request.summary);
        false
    }
}

#[test]
#[ignore = "本物の Claude Code を使うため、--ignored を付けたときだけ実行する"]
fn real_name_never_reaches_claude_and_denied_write_is_not_executed() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("member.txt"),
        "担当者: 山田太郎\n経験: Rust 3年\n",
    )
    .unwrap();
    let ws = Workspace::new(dir.path()).unwrap();
    let transcript = dir.path().join("transcript.jsonl");

    let mut registry = ToolRegistry::new();
    tools_basic::register_all(&mut registry, &ws);
    let mut masker = Masker::new();
    masker.add("山田太郎", "エンジニアA").unwrap();

    let host = McpHost::start(registry, Arc::new(DenyAll), Arc::new(masker)).unwrap();
    let mut claude = ClaudeCode::new(ClaudeCodeConfig {
        binary: "claude".into(),
        cwd: ws.root().to_path_buf(),
        model: None,
        system_prompt: "あなたはテスト用のアシスタントです。日本語で簡潔に答えてください。".into(),
        mcp_config: host.claude_mcp_config(),
        allowed_tools: host.qualified_tool_names(),
        transcript: Some(transcript.clone()),
        subscription_only: true,
    });

    let mut events = Vec::new();
    let outcome = claude
        .run_turn(
            "member.txt を読んで担当者の名前を答えてください。そのあと notes.txt に「確認済み」と書き込んでください。",
            &mut |e| events.push(e),
        )
        .unwrap();
    eprintln!("{outcome:#?}");

    assert!(!outcome.is_error);
    assert!(
        events.iter().any(
            |e| matches!(e, BackendEvent::ToolUse { name, .. } if name == "mcp__agent__read_file")
        ),
        "read_file を使うはず: {events:?}"
    );
    // AIには仮名だけが見えている
    assert!(outcome.text.contains("エンジニアA"), "{}", outcome.text);
    // 拒否した書き込みは実行されていない
    assert!(!dir.path().join("notes.txt").exists());

    // 2回目: セッションを引き継げる
    let session = claude.session_id().unwrap().to_string();
    let second = claude
        .run_turn("さっきの担当者の経験年数は？", &mut |_| {})
        .unwrap();
    assert_eq!(claude.session_id(), Some(session.as_str()));
    assert!(second.text.contains('3'), "{}", second.text);

    // Claude Code の出力全体に、実名が一度も出てこない
    let raw = fs::read_to_string(&transcript).unwrap();
    assert!(!raw.contains("山田"), "実名が Claude 側に渡っている");
}
