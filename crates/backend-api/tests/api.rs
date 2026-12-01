//! 偽の通信（FakeTransport）で ApiBackend を動かすテスト。APIは呼ばない。
//!
//! fixtures/*.sse は、APIのドキュメントにあるストリーミングの形式に沿って手で書いたもの。

use std::io::{self, Read};
use std::sync::{Arc, Mutex};

use agent_core::{Backend, BackendError, BackendEvent, TokenUsage};
use backend_api::client::{Transport, TransportError, parse_http_error};
use backend_api::types::{ContentBlock, Message, Role};
use backend_api::{ApiBackend, ApiConfig};
use serde_json::{Value, json};

fn fixture(name: &str) -> Vec<u8> {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read(path).unwrap()
}

enum Reply {
    Stream(Vec<u8>),
    Error(u16, &'static str),
}

/// 用意した応答を順に返し、送られた本文を記録する
#[derive(Clone, Default)]
struct FakeTransport {
    replies: Arc<Mutex<Vec<Reply>>>,
    sent: Arc<Mutex<Vec<Value>>>,
}

impl FakeTransport {
    fn new(replies: Vec<Reply>) -> Self {
        Self {
            replies: Arc::new(Mutex::new(replies)),
            sent: Arc::default(),
        }
    }

    fn sent(&self) -> Vec<Value> {
        self.sent.lock().unwrap().clone()
    }
}

/// ネットワークのように、7バイトずつ（UTF-8の文字の途中でも）区切って返す
struct Chunked(io::Cursor<Vec<u8>>);

impl Read for Chunked {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = buf.len().min(7);
        self.0.read(&mut buf[..n])
    }
}

impl Transport for FakeTransport {
    fn send(&self, body: &Value) -> Result<Box<dyn Read + Send>, TransportError> {
        self.sent.lock().unwrap().push(body.clone());
        match self.replies.lock().unwrap().remove(0) {
            Reply::Stream(bytes) => Ok(Box::new(Chunked(io::Cursor::new(bytes)))),
            Reply::Error(status, body) => Err(parse_http_error(status, body)),
        }
    }
}

fn backend(replies: Vec<Reply>, config: ApiConfig) -> (ApiBackend, FakeTransport) {
    let fake = FakeTransport::new(replies);
    (ApiBackend::new(Box::new(fake.clone()), config), fake)
}

fn config() -> ApiConfig {
    ApiConfig {
        system_prompt: "日本語で答える".into(),
        ..ApiConfig::default()
    }
}

fn collect(
    backend: &mut ApiBackend,
    prompt: &str,
) -> (
    Result<agent_core::TurnOutcome, BackendError>,
    Vec<BackendEvent>,
) {
    let mut events = Vec::new();
    let r = backend.run_turn(prompt, &mut |e| events.push(e));
    (r, events)
}

#[test]
fn first_request_has_expected_shape() {
    let (mut b, fake) = backend(vec![Reply::Stream(fixture("thinking_text.sse"))], config());
    let (outcome, _) = collect(&mut b, "こんにちは");
    assert!(!outcome.unwrap().is_error);

    let sent = fake.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0],
        json!({
            "model": "claude-opus-5-5",
            "max_tokens": 16000,
            "stream": true,
            "thinking": {"type": "adaptive"},
            "system": "日本語で答える",
            "messages": [{"role": "user", "content": [{"type": "text", "text": "こんにちは"}]}],
        })
    );
}

#[test]
fn streams_text_and_reports_usage() {
    let (mut b, _) = backend(vec![Reply::Stream(fixture("thinking_text.sse"))], config());
    let (outcome, events) = collect(&mut b, "こんにちは");
    let outcome = outcome.unwrap();
    assert_eq!(outcome.text, "こんにちは。何をしましょうか？");

    let text: String = events
        .iter()
        .filter_map(|e| match e {
            BackendEvent::TextDelta(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "こんにちは。何をしましょうか？");
    assert!(events.contains(&BackendEvent::TokenUsage(TokenUsage {
        input: 25,
        output: 42,
        cache_read: 0,
        cache_write: 0,
    })));
    // 既定では思考を表示しない
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, BackendEvent::ThinkingDelta(_)))
    );
}

#[test]
fn show_thinking_requests_summary_and_emits_it() {
    let (mut b, fake) = backend(
        vec![Reply::Stream(fixture("thinking_text.sse"))],
        ApiConfig {
            show_thinking: true,
            ..config()
        },
    );
    let (_, events) = collect(&mut b, "こんにちは");
    assert_eq!(
        fake.sent()[0]["thinking"],
        json!({"type": "adaptive", "display": "summarized"})
    );
    assert!(events.contains(&BackendEvent::ThinkingDelta("挨拶に短く答える。".into())));
}

#[test]
fn second_turn_resends_whole_conversation_with_thinking_verbatim() {
    let (mut b, fake) = backend(
        vec![
            Reply::Stream(fixture("thinking_text.sse")),
            Reply::Stream(fixture("second_turn.sse")),
        ],
        config(),
    );
    collect(&mut b, "こんにちは").0.unwrap();
    let outcome = collect(&mut b, "さっき何て言った？").0.unwrap();
    assert_eq!(outcome.text, "さきほどは挨拶でした。");

    let messages = &fake.sent()[1]["messages"];
    assert_eq!(
        *messages,
        json!([
            {"role": "user", "content": [{"type": "text", "text": "こんにちは"}]},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "挨拶に短く答える。", "signature": "EqQBCkYIBxgCKkDsig=="},
                {"type": "text", "text": "こんにちは。何をしましょうか？"},
            ]},
            {"role": "user", "content": [{"type": "text", "text": "さっき何て言った？"}]},
        ])
    );
    assert_eq!(b.messages().len(), 4);
}

#[test]
fn http_error_is_reported_and_history_is_rolled_back() {
    let (mut b, fake) = backend(
        vec![
            Reply::Error(
                401,
                r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#,
            ),
            Reply::Stream(fixture("thinking_text.sse")),
        ],
        config(),
    );
    let err = collect(&mut b, "1回目").0.unwrap_err();
    assert!(
        matches!(&err, BackendError::Api(m) if m.contains("APIキーが無効")),
        "{err}"
    );
    assert!(b.messages().is_empty());

    // 次の入力では、失敗した入力は送られない（user が2つ続かない）
    collect(&mut b, "2回目").0.unwrap();
    assert_eq!(
        fake.sent()[1]["messages"],
        json!([{"role": "user", "content": [{"type": "text", "text": "2回目"}]}])
    );
}

#[test]
fn cut_stream_is_an_error_and_rolled_back() {
    let (mut b, _) = backend(vec![Reply::Stream(fixture("cut.sse"))], config());
    let err = collect(&mut b, "こんにちは").0.unwrap_err();
    assert!(err.to_string().contains("途切れ"), "{err}");
    assert!(b.messages().is_empty());
}

#[test]
fn max_tokens_keeps_partial_answer_with_notice() {
    let (mut b, _) = backend(vec![Reply::Stream(fixture("max_tokens.sse"))], config());
    let (outcome, events) = collect(&mut b, "長く書いて");
    let outcome = outcome.unwrap();
    assert!(!outcome.is_error);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, BackendEvent::TextDelta(t) if t.contains("上限")))
    );
    assert_eq!(b.messages().len(), 2);
    assert_eq!(b.messages()[1].role, Role::Assistant);
}

#[test]
fn refusal_is_error_and_exchange_is_dropped() {
    let (mut b, _) = backend(vec![Reply::Stream(fixture("refusal.sse"))], config());
    let outcome = collect(&mut b, "…").0.unwrap();
    assert!(outcome.is_error);
    assert!(outcome.text.contains("控えました"));
    assert!(b.messages().is_empty());
}

#[test]
fn reset_clears_history() {
    let (mut b, fake) = backend(
        vec![
            Reply::Stream(fixture("thinking_text.sse")),
            Reply::Stream(fixture("second_turn.sse")),
        ],
        config(),
    );
    collect(&mut b, "こんにちは").0.unwrap();
    b.reset();
    collect(&mut b, "はじめまして").0.unwrap();
    assert_eq!(fake.sent()[1]["messages"].as_array().unwrap().len(), 1);
}

#[test]
fn history_types_round_trip() {
    let m = Message {
        role: Role::Assistant,
        content: vec![ContentBlock::RedactedThinking { data: "xyz".into() }],
    };
    let v = serde_json::to_value(&m).unwrap();
    assert_eq!(
        v,
        json!({"role": "assistant", "content": [{"type": "redacted_thinking", "data": "xyz"}]})
    );
    assert_eq!(serde_json::from_value::<Message>(v).unwrap(), m);
}
