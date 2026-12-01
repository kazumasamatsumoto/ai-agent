//! 本物の Messages API で確かめる（従量課金。数円程度）。
//!
//! ANTHROPIC_API_KEY=... cargo test -p backend-api --test live -- --ignored --nocapture

use agent_core::{Backend, BackendEvent};
use backend_api::client::{ApiKey, HttpTransport};
use backend_api::{ApiBackend, ApiConfig};

#[test]
#[ignore = "本物のAPIを呼ぶ（従量課金）"]
fn two_turns_with_thinking_summary() {
    let key = ApiKey::from_env().expect("ANTHROPIC_API_KEY を設定してください");
    let mut b = ApiBackend::new(
        Box::new(HttpTransport::new(key)),
        ApiConfig {
            max_tokens: 2000,
            system_prompt: "日本語で、1文で答えてください。".into(),
            show_thinking: true,
            ..ApiConfig::default()
        },
    );

    let mut events = Vec::new();
    let first = b
        .run_turn(
            "私の好きな色は緑です。覚えておいてください。",
            &mut |e| events.push(e),
        )
        .unwrap();
    println!("1回目: {}", first.text);
    assert!(!first.is_error);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, BackendEvent::TokenUsage(u) if u.input > 0))
    );

    let second = b.run_turn("私の好きな色は？", &mut |_| {}).unwrap();
    println!("2回目: {}", second.text);
    assert!(
        second.text.contains("緑"),
        "会話の履歴が送られていない: {}",
        second.text
    );
    assert_eq!(b.messages().len(), 4);
}
