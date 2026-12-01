//! エージェントループのテスト。偽の通信で、APIの応答（SSE）をテストの中で組み立てて返す。

use std::io::{self, Read};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use agent_core::{
    ApprovalRequest, Approver, Backend, BackendError, BackendEvent, Interrupter, Permission, Tool,
    ToolError, ToolExecutor, ToolRegistry,
};
use backend_api::client::{Transport, TransportError, parse_http_error};
use backend_api::types::{ContentBlock, Message, Role};
use backend_api::{ApiBackend, ApiConfig, INTERRUPTED_NOTE};
use privacy::Masker;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

// ---------- 応答（SSE）を組み立てる ----------

fn sse(events: &[Value]) -> Vec<u8> {
    let mut out = String::new();
    for e in events {
        out.push_str(&format!(
            "event: {}\ndata: {e}\n\n",
            e["type"].as_str().unwrap()
        ));
    }
    out.into_bytes()
}

fn start() -> Value {
    json!({"type": "message_start", "message": {"model": "m", "usage": {"input_tokens": 10, "output_tokens": 1}}})
}

fn stop(reason: &str) -> [Value; 2] {
    [
        json!({"type": "message_delta", "delta": {"stop_reason": reason}, "usage": {"output_tokens": 5}}),
        json!({"type": "message_stop"}),
    ]
}

fn text_block(index: usize, text: &str) -> [Value; 3] {
    [
        json!({"type": "content_block_start", "index": index, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": index, "delta": {"type": "text_delta", "text": text}}),
        json!({"type": "content_block_stop", "index": index}),
    ]
}

fn tool_block(index: usize, id: &str, name: &str, input: Value) -> [Value; 3] {
    [
        json!({"type": "content_block_start", "index": index, "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}}),
        json!({"type": "content_block_delta", "index": index, "delta": {"type": "input_json_delta", "partial_json": input.to_string()}}),
        json!({"type": "content_block_stop", "index": index}),
    ]
}

/// テキスト（任意）＋ツール呼び出し（複数可）で、stop_reason = tool_use
fn tool_reply(text: Option<&str>, calls: &[(&str, &str, Value)]) -> Vec<u8> {
    let mut events = vec![start()];
    let mut index = 0;
    if let Some(t) = text {
        events.extend(text_block(0, t));
        index = 1;
    }
    for (i, (id, name, input)) in calls.iter().enumerate() {
        events.extend(tool_block(index + i, id, name, input.clone()));
    }
    events.extend(stop("tool_use"));
    sse(&events)
}

fn text_reply(text: &str) -> Vec<u8> {
    let mut events = vec![start()];
    events.extend(text_block(0, text));
    events.extend(stop("end_turn"));
    sse(&events)
}

// ---------- 偽の通信 ----------

enum Reply {
    Stream(Vec<u8>),
    /// 途中まで送って、その後は何も届かない（AIが考え込んでいる状態）
    Hang(Vec<u8>),
    Error(u16, &'static str),
}

#[derive(Clone, Default)]
struct FakeTransport {
    replies: Arc<Mutex<Vec<Reply>>>,
    sent: Arc<Mutex<Vec<Value>>>,
}

impl FakeTransport {
    fn sent(&self) -> Vec<Value> {
        self.sent.lock().unwrap().clone()
    }
}

/// 最初に中身を返し、その後は永遠に止まる（スレッドは置き去りになるが、テストなので許容）
struct Hanging(io::Cursor<Vec<u8>>);
impl Read for Hanging {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.0.read(buf)?;
        if n == 0 {
            std::thread::park();
        }
        Ok(n)
    }
}

impl Transport for FakeTransport {
    fn send(&self, body: &Value) -> Result<Box<dyn Read + Send>, TransportError> {
        self.sent.lock().unwrap().push(body.clone());
        let mut replies = self.replies.lock().unwrap();
        assert!(!replies.is_empty(), "用意した応答より多く API が呼ばれた");
        match replies.remove(0) {
            Reply::Stream(b) => Ok(Box::new(io::Cursor::new(b))),
            Reply::Hang(b) => Ok(Box::new(Hanging(io::Cursor::new(b)))),
            Reply::Error(status, body) => Err(parse_http_error(status, body)),
        }
    }
}

// ---------- テスト用のツール ----------

#[derive(Deserialize, JsonSchema)]
struct PathInput {
    path: String,
}

/// 読み取り専用。入力を記録して、決まった内容を返す
#[derive(Clone, Default)]
struct Read_ {
    seen: Arc<Mutex<Vec<String>>>,
    /// 実行したら中断を要求する（ツール実行中の Ctrl+C の再現）
    interrupt: Arc<Mutex<Option<Interrupter>>>,
}

impl Tool for Read_ {
    type Input = PathInput;
    const NAME: &'static str = "read_file";
    const DESCRIPTION: &'static str = "ファイルを読む";
    const PERMISSION: Permission = Permission::ReadOnly;
    fn summary(&self, i: &PathInput) -> String {
        format!("read_file {}", i.path)
    }
    fn call(&self, i: PathInput) -> Result<String, ToolError> {
        self.seen.lock().unwrap().push(i.path.clone());
        if let Some(int) = self.interrupt.lock().unwrap().as_ref() {
            int.interrupt();
        }
        Ok(format!("{} の中身: 担当 山田太郎", i.path))
    }
}

/// 確認が必要。実行回数を数える
#[derive(Clone, Default)]
struct Write_ {
    runs: Arc<AtomicUsize>,
}

impl Tool for Write_ {
    type Input = PathInput;
    const NAME: &'static str = "write_file";
    const DESCRIPTION: &'static str = "ファイルに書く";
    const PERMISSION: Permission = Permission::RequiresApproval;
    fn summary(&self, i: &PathInput) -> String {
        format!("write_file {}", i.path)
    }
    fn call(&self, _: PathInput) -> Result<String, ToolError> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        Ok("書きました".into())
    }
}

struct FixedApprover(bool);
impl Approver for FixedApprover {
    fn approve(&self, _: &ApprovalRequest) -> bool {
        self.0
    }
}

struct Setup {
    backend: ApiBackend,
    fake: FakeTransport,
    reader: Read_,
    writer: Write_,
}

fn setup(replies: Vec<Reply>, allow: bool, config: ApiConfig) -> Setup {
    let fake = FakeTransport {
        replies: Arc::new(Mutex::new(replies)),
        ..Default::default()
    };
    let reader = Read_::default();
    let writer = Write_::default();
    let mut registry = ToolRegistry::new();
    registry.register(reader.clone());
    registry.register(writer.clone());
    let mut masker = Masker::new();
    masker.add("山田太郎", "エンジニアA").unwrap();
    let executor = ToolExecutor::new(registry, Arc::new(FixedApprover(allow)), Arc::new(masker));
    let backend = ApiBackend::new(Box::new(fake.clone()), config).with_tools(Arc::new(executor));
    Setup {
        backend,
        fake,
        reader,
        writer,
    }
}

fn run(
    b: &mut ApiBackend,
    prompt: &str,
) -> (
    Result<agent_core::TurnOutcome, BackendError>,
    Vec<BackendEvent>,
) {
    let mut events = Vec::new();
    let r = b.run_turn(prompt, &mut |e| events.push(e));
    (r, events)
}

/// 次のリクエストがAPIに受け付けられる形か（user と assistant が交互で、
/// すべての tool_use の直後の user に、同じ id の tool_result があるか）
fn assert_valid_history(messages: &[Message]) {
    assert_eq!(messages.first().map(|m| m.role), Some(Role::User));
    for (i, pair) in messages.windows(2).enumerate() {
        assert_ne!(
            pair[0].role, pair[1].role,
            "{i} 番目で同じ役割が続いている: {messages:#?}"
        );
    }
    assert_eq!(
        messages.last().map(|m| m.role),
        Some(Role::Assistant),
        "入力の後が閉じていない"
    );
    for (i, m) in messages.iter().enumerate() {
        assert!(!m.content.is_empty(), "{i} 番目の中身が空");
        let ids: Vec<&str> = m
            .content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::ToolUse { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect();
        if ids.is_empty() {
            continue;
        }
        let next = messages.get(i + 1).expect("tool_use の後に結果がない");
        let result_ids: Vec<&str> = next
            .content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(ids, result_ids, "tool_use と tool_result の id が合わない");
    }
}

// ---------- テスト ----------

#[test]
fn runs_tool_and_sends_result_back() {
    let mut s = setup(
        vec![
            Reply::Stream(tool_reply(
                Some("見てみます"),
                &[("toolu_1", "read_file", json!({"path": "a.txt"}))],
            )),
            Reply::Stream(text_reply("担当はエンジニアAです")),
        ],
        true,
        ApiConfig::default(),
    );
    let (outcome, events) = run(&mut s.backend, "担当は？");
    let outcome = outcome.unwrap();
    assert!(!outcome.is_error);
    assert_eq!(outcome.text, "担当はエンジニアAです");
    assert_eq!(outcome.num_turns, 2);

    // 1回目のリクエストにツールの定義が入っている
    let sent = s.fake.sent();
    let tools = sent[0]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["read_file", "write_file"]);
    assert_eq!(
        tools[0]["input_schema"]["properties"]["path"]["type"],
        "string"
    );

    // 2回目のリクエストには、tool_use と、同じ id の tool_result（マスク済み）が入っている
    assert_eq!(
        sent[1]["messages"],
        json!([
            {"role": "user", "content": [{"type": "text", "text": "担当は？"}]},
            {"role": "assistant", "content": [
                {"type": "text", "text": "見てみます"},
                {"type": "tool_use", "id": "toolu_1", "name": "read_file", "input": {"path": "a.txt"}},
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": "a.txt の中身: 担当 エンジニアA"},
            ]},
        ])
    );
    assert!(
        !sent[1].to_string().contains("山田太郎"),
        "実名がAPIに送られた"
    );
    assert_eq!(*s.reader.seen.lock().unwrap(), ["a.txt"]);

    assert!(events.contains(&BackendEvent::ToolUse {
        name: "read_file".into(),
        input: json!({"path": "a.txt"})
    }));
    assert!(events.contains(&BackendEvent::ToolResult {
        is_error: false,
        text: "a.txt の中身: 担当 エンジニアA".into()
    }));
    assert_valid_history(s.backend.messages());
}

#[test]
fn tool_input_aliases_are_unmasked_before_running() {
    let mut s = setup(
        vec![
            Reply::Stream(tool_reply(
                None,
                &[("t", "read_file", json!({"path": "エンジニアA.md"}))],
            )),
            Reply::Stream(text_reply("ok")),
        ],
        true,
        ApiConfig::default(),
    );
    run(&mut s.backend, "x").0.unwrap();
    assert_eq!(*s.reader.seen.lock().unwrap(), ["山田太郎.md"]);
}

#[test]
fn denied_tool_is_not_run_and_error_result_is_returned() {
    let mut s = setup(
        vec![
            Reply::Stream(tool_reply(
                None,
                &[("toolu_w", "write_file", json!({"path": "b.txt"}))],
            )),
            Reply::Stream(text_reply("書き込みをやめました")),
        ],
        false,
        ApiConfig::default(),
    );
    let outcome = run(&mut s.backend, "書いて").0.unwrap();
    assert!(!outcome.is_error);
    assert_eq!(s.writer.runs.load(Ordering::SeqCst), 0);
    let result = &s.fake.sent()[1]["messages"][2]["content"][0];
    assert_eq!(result["tool_use_id"], "toolu_w");
    assert_eq!(result["is_error"], true);
    assert!(
        result["content"]
            .as_str()
            .unwrap()
            .contains("許可しませんでした")
    );
    assert_valid_history(s.backend.messages());
}

#[test]
fn multiple_tool_calls_in_one_reply_get_results_in_order() {
    let mut s = setup(
        vec![
            Reply::Stream(tool_reply(
                None,
                &[
                    ("t1", "read_file", json!({"path": "1.txt"})),
                    ("t2", "unknown_tool", json!({})),
                    ("t3", "read_file", json!({"wrong": 1})),
                ],
            )),
            Reply::Stream(text_reply("まとめ")),
        ],
        true,
        ApiConfig::default(),
    );
    run(&mut s.backend, "x").0.unwrap();
    let results = &s.fake.sent()[1]["messages"][2]["content"];
    let summary: Vec<(String, bool)> = results
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["tool_use_id"].as_str().unwrap().to_string(),
                r["is_error"] == true,
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            ("t1".into(), false),
            ("t2".into(), true),
            ("t3".into(), true)
        ],
        "不明なツール・不正な入力はエラーとして返し、ループは続ける"
    );
    assert_valid_history(s.backend.messages());
}

#[test]
fn stops_at_max_steps_with_valid_history() {
    let call = || {
        Reply::Stream(tool_reply(
            None,
            &[("t", "read_file", json!({"path": "a"}))],
        ))
    };
    let mut s = setup(
        vec![call(), call(), call()],
        true,
        ApiConfig {
            max_steps: 3,
            ..ApiConfig::default()
        },
    );
    let outcome = run(&mut s.backend, "x").0.unwrap();
    assert!(outcome.is_error);
    assert!(outcome.text.contains("3 回"), "{}", outcome.text);
    assert_eq!(s.fake.sent().len(), 3);
    assert_valid_history(s.backend.messages());
}

#[test]
fn interrupt_while_streaming_keeps_partial_text() {
    let mut partial = vec![start()];
    partial.push(json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}));
    partial.push(json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "途中まで"}}));
    let mut s = setup(
        vec![
            Reply::Hang(sse(&partial)),
            Reply::Stream(text_reply("次の回答")),
        ],
        true,
        ApiConfig::default(),
    );
    let interrupter = s.backend.interrupter();
    let mut events = Vec::new();
    let err = s
        .backend
        .run_turn("長い質問", &mut |e| {
            if matches!(e, BackendEvent::TextDelta(_)) {
                interrupter.interrupt();
            }
            events.push(e);
        })
        .unwrap_err();
    assert!(matches!(err, BackendError::Interrupted), "{err:?}");

    // 途中までのテキストは履歴に残る
    let last = s.backend.messages().last().unwrap();
    assert_eq!(last.text(), format!("途中まで\n{INTERRUPTED_NOTE}"));
    assert_valid_history(s.backend.messages());

    // 次の入力は普通に動く
    run(&mut s.backend, "続き").0.unwrap();
    assert_valid_history(s.backend.messages());
}

#[test]
fn interrupt_before_any_output_drops_the_prompt() {
    let mut s = setup(vec![Reply::Hang(Vec::new())], true, ApiConfig::default());
    let interrupter = s.backend.interrupter();
    let t = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(100));
        interrupter.interrupt()
    });
    let err = run(&mut s.backend, "x").0.unwrap_err();
    assert!(t.join().unwrap(), "応答中なので中断の要求が通る");
    assert!(matches!(err, BackendError::Interrupted));
    assert!(
        s.backend.messages().is_empty(),
        "何も起きていなければ入力ごと取り消す"
    );
}

#[test]
fn interrupt_during_tools_skips_remaining_and_closes_turn() {
    let mut s = setup(
        vec![Reply::Stream(tool_reply(
            None,
            &[
                ("t1", "read_file", json!({"path": "1.txt"})),
                ("t2", "read_file", json!({"path": "2.txt"})),
            ],
        ))],
        true,
        ApiConfig::default(),
    );
    *s.reader.interrupt.lock().unwrap() = Some(s.backend.interrupter());
    let err = run(&mut s.backend, "x").0.unwrap_err();
    assert!(matches!(err, BackendError::Interrupted));
    assert_eq!(
        *s.reader.seen.lock().unwrap(),
        ["1.txt"],
        "2つ目は実行しない"
    );
    assert_eq!(s.fake.sent().len(), 1, "中断後は API を呼ばない");

    let messages = s.backend.messages();
    let ContentBlock::ToolResult {
        is_error, content, ..
    } = &messages[2].content[1]
    else {
        panic!("{messages:#?}")
    };
    assert!(is_error);
    assert!(content.contains("中断"));
    assert_eq!(messages.last().unwrap().text(), INTERRUPTED_NOTE);
    assert_valid_history(messages);
}

#[test]
fn api_error_after_tools_keeps_what_was_done() {
    let mut s = setup(
        vec![
            Reply::Stream(tool_reply(
                None,
                &[("t1", "write_file", json!({"path": "a"}))],
            )),
            Reply::Error(
                529,
                r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
            ),
        ],
        true,
        ApiConfig::default(),
    );
    let err = run(&mut s.backend, "書いて").0.unwrap_err();
    assert!(
        matches!(&err, BackendError::Api(m) if m.contains("混み合って")),
        "{err:?}"
    );
    assert_eq!(s.writer.runs.load(Ordering::SeqCst), 1);
    // 書き込んだことをAIが忘れないよう、履歴は取り消さずに閉じる
    assert_eq!(s.backend.messages().len(), 4);
    assert_valid_history(s.backend.messages());
}

#[test]
fn no_tools_key_when_backend_has_no_tools() {
    let fake = FakeTransport {
        replies: Arc::new(Mutex::new(vec![Reply::Stream(text_reply("hi"))])),
        ..Default::default()
    };
    let mut b = ApiBackend::new(Box::new(fake.clone()), ApiConfig::default());
    run(&mut b, "x").0.unwrap();
    assert!(fake.sent()[0].get("tools").is_none());
}
