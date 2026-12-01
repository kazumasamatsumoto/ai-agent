//! ストリーミングで届くイベントから、1つの assistant メッセージを組み立てる。
//!
//! 届く順番の例:
//!
//! ```text
//! message_start          { message: { model, usage } }
//! content_block_start    { index: 0, content_block: { type: "thinking" } }
//! content_block_delta    { index: 0, delta: { type: "thinking_delta", thinking: "…" } }
//! content_block_delta    { index: 0, delta: { type: "signature_delta", signature: "…" } }
//! content_block_stop     { index: 0 }
//! content_block_start    { index: 1, content_block: { type: "tool_use", id, name, input: {} } }
//! content_block_delta    { index: 1, delta: { type: "input_json_delta", partial_json: "{\"pa" } }
//! content_block_delta    { index: 1, delta: { type: "input_json_delta", partial_json: "th\": \"a\"}" } }
//! content_block_stop     { index: 1 }    ← ここで初めて引数の JSON が完成する
//! message_delta          { delta: { stop_reason: "tool_use" }, usage: { output_tokens } }
//! message_stop
//! ```

use agent_core::BackendEvent;
use serde::Deserialize;
use serde_json::Value;

use crate::sse::SseEvent;
use crate::types::{ApiUsage, ContentBlock, StopReason};

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum StreamError {
    #[error("ストリームの形式が想定と違います: {0}")]
    Malformed(String),
    #[error("APIがエラーを返しました（{kind}）: {message}")]
    Api { kind: String, message: String },
    #[error("応答が途中で途切れました")]
    Incomplete,
}

/// 組み立て終わった応答
#[derive(Debug, Clone, PartialEq)]
pub struct AssembledMessage {
    pub model: String,
    pub content: Vec<ContentBlock>,
    pub stop_reason: StopReason,
    pub usage: ApiUsage,
}

/// 組み立て途中のブロック
#[derive(Debug)]
enum Partial {
    Text(String),
    Thinking {
        thinking: String,
        signature: String,
    },
    Redacted(String),
    /// 引数は JSON の断片として届くので、文字列のまま溜めておく
    ToolUse {
        id: String,
        name: String,
        json: String,
    },
}

#[derive(Debug, Default)]
pub struct Assembler {
    model: Option<String>,
    blocks: Vec<Partial>,
    /// 完成したブロック（`content_block_stop` 済み）
    done: Vec<Option<ContentBlock>>,
    stop_reason: Option<StopReason>,
    usage: ApiUsage,
    finished: bool,
    show_thinking: bool,
}

// --- 届く JSON の形（必要な項目だけ） ---

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Event {
    MessageStart {
        message: StartMessage,
    },
    ContentBlockStart {
        index: usize,
        content_block: Value,
    },
    ContentBlockDelta {
        index: usize,
        delta: Delta,
    },
    ContentBlockStop {
        index: usize,
    },
    MessageDelta {
        delta: MessageDeltaBody,
        #[serde(default)]
        usage: Option<ApiUsage>,
    },
    MessageStop,
    Ping,
    Error {
        error: ErrorBody,
    },
    /// APIに将来追加されるイベントは読み飛ばす
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
struct StartMessage {
    model: String,
    #[serde(default)]
    usage: ApiUsage,
}

// 名前は API の `text_delta` などに合わせている
#[allow(clippy::enum_variant_names)]
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Delta {
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        thinking: String,
    },
    SignatureDelta {
        signature: String,
    },
    InputJsonDelta {
        partial_json: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct MessageDeltaBody {
    stop_reason: Option<StopReason>,
}

#[derive(Deserialize)]
pub(crate) struct ErrorBody {
    #[serde(rename = "type")]
    pub kind: String,
    pub message: String,
}

impl Assembler {
    pub fn new(show_thinking: bool) -> Self {
        Self {
            show_thinking,
            ..Self::default()
        }
    }

    /// ここまでに届いた回答のテキスト（中断したときに履歴へ残す）
    pub fn partial_text(&self) -> String {
        self.blocks
            .iter()
            .filter_map(|b| match b {
                Partial::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect()
    }

    /// `message_stop` まで届いたか
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// イベントを1つ処理する。画面に出すべきものは `emit` に渡す
    pub fn feed(
        &mut self,
        event: &SseEvent,
        emit: &mut dyn FnMut(BackendEvent),
    ) -> Result<(), StreamError> {
        let parsed: Event = serde_json::from_str(&event.data)
            .map_err(|e| StreamError::Malformed(format!("{e}: {}", truncate(&event.data, 200))))?;
        match parsed {
            Event::MessageStart { message } => {
                emit(BackendEvent::SessionStarted {
                    session_id: String::new(),
                    model: message.model.clone(),
                });
                self.model = Some(message.model);
                self.usage = message.usage;
            }
            Event::ContentBlockStart {
                index,
                content_block,
            } => {
                if index != self.blocks.len() {
                    return Err(StreamError::Malformed(format!(
                        "ブロックの番号が飛んでいます（{index}、想定 {}）",
                        self.blocks.len()
                    )));
                }
                self.blocks.push(start_block(content_block)?);
                self.done.push(None);
            }
            Event::ContentBlockDelta { index, delta } => {
                let block = self.open_block(index)?;
                match (block, delta) {
                    (Partial::Text(buf), Delta::TextDelta { text }) => {
                        buf.push_str(&text);
                        emit(BackendEvent::TextDelta(text));
                    }
                    (Partial::Thinking { thinking, .. }, Delta::ThinkingDelta { thinking: t }) => {
                        thinking.push_str(&t);
                        if self.show_thinking {
                            emit(BackendEvent::ThinkingDelta(t));
                        }
                    }
                    (
                        Partial::Thinking { signature, .. },
                        Delta::SignatureDelta { signature: s },
                    ) => {
                        signature.push_str(&s);
                    }
                    (Partial::ToolUse { json, .. }, Delta::InputJsonDelta { partial_json }) => {
                        json.push_str(&partial_json);
                    }
                    (_, Delta::Other) => {}
                    (block, _) => {
                        return Err(StreamError::Malformed(format!(
                            "ブロック {index} の種類と差分の種類が合いません（{block:?}）"
                        )));
                    }
                }
            }
            Event::ContentBlockStop { index } => {
                let shown = self.show_thinking;
                let block = self.open_block(index)?;
                let finished = finish_block(block)?;
                let ends_visible_text = match &finished {
                    ContentBlock::Text { .. } => true,
                    ContentBlock::Thinking { thinking, .. } => shown && !thinking.is_empty(),
                    _ => false,
                };
                if ends_visible_text {
                    emit(BackendEvent::TextBlockEnd);
                }
                self.done[index] = Some(finished);
            }
            Event::MessageDelta { delta, usage } => {
                if let Some(reason) = delta.stop_reason {
                    self.stop_reason = Some(reason);
                }
                if let Some(u) = usage {
                    self.usage.merge(&u);
                }
            }
            Event::MessageStop => self.finished = true,
            Event::Ping | Event::Unknown => {}
            Event::Error { error } => {
                return Err(StreamError::Api {
                    kind: error.kind,
                    message: error.message,
                });
            }
        }
        Ok(())
    }

    /// 組み立てを終える。途中で途切れていたらエラー
    pub fn finish(self) -> Result<AssembledMessage, StreamError> {
        if !self.finished {
            return Err(StreamError::Incomplete);
        }
        let content = self
            .done
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .ok_or(StreamError::Incomplete)?;
        Ok(AssembledMessage {
            model: self.model.unwrap_or_default(),
            content,
            stop_reason: self.stop_reason.ok_or(StreamError::Incomplete)?,
            usage: self.usage,
        })
    }

    /// まだ終わっていないブロックを取り出す
    fn open_block(&mut self, index: usize) -> Result<&mut Partial, StreamError> {
        if self.done.get(index).is_some_and(Option::is_some) {
            return Err(StreamError::Malformed(format!(
                "ブロック {index} はすでに終わっています"
            )));
        }
        self.blocks
            .get_mut(index)
            .ok_or_else(|| StreamError::Malformed(format!("ブロック {index} がありません")))
    }
}

fn start_block(value: Value) -> Result<Partial, StreamError> {
    let kind = value["type"].as_str().unwrap_or("");
    let s = |key: &str| value[key].as_str().unwrap_or("").to_string();
    Ok(match kind {
        "text" => Partial::Text(s("text")),
        "thinking" => Partial::Thinking {
            thinking: s("thinking"),
            signature: s("signature"),
        },
        "redacted_thinking" => Partial::Redacted(s("data")),
        "tool_use" => Partial::ToolUse {
            id: s("id"),
            name: s("name"),
            json: String::new(),
        },
        other => {
            return Err(StreamError::Malformed(format!(
                "未対応のブロックの種類です: {other}"
            )));
        }
    })
}

fn finish_block(block: &Partial) -> Result<ContentBlock, StreamError> {
    Ok(match block {
        Partial::Text(text) => ContentBlock::Text { text: text.clone() },
        Partial::Thinking {
            thinking,
            signature,
        } => ContentBlock::Thinking {
            thinking: thinking.clone(),
            signature: signature.clone(),
        },
        Partial::Redacted(data) => ContentBlock::RedactedThinking { data: data.clone() },
        Partial::ToolUse { id, name, json } => {
            // 引数のないツールでは、差分が1つも届かないことがある
            let input = if json.trim().is_empty() {
                Value::Object(Default::default())
            } else {
                serde_json::from_str(json).map_err(|e| {
                    StreamError::Malformed(format!(
                        "ツール {name} の引数が JSON として不正です: {e}"
                    ))
                })?
            };
            ContentBlock::ToolUse {
                id: id.clone(),
                name: name.clone(),
                input,
            }
        }
    })
}

fn truncate(s: &str, max: usize) -> &str {
    match s.char_indices().nth(max) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run(
        events: &[Value],
        show_thinking: bool,
    ) -> (Result<AssembledMessage, StreamError>, Vec<BackendEvent>) {
        let mut a = Assembler::new(show_thinking);
        let mut emitted = Vec::new();
        for e in events {
            let ev = SseEvent {
                event: e["type"].as_str().unwrap().into(),
                data: e.to_string(),
            };
            if let Err(err) = a.feed(&ev, &mut |x| emitted.push(x)) {
                return (Err(err), emitted);
            }
        }
        (a.finish(), emitted)
    }

    fn start() -> Value {
        json!({"type": "message_start", "message": {"model": "m", "usage": {"input_tokens": 10, "output_tokens": 1}}})
    }

    fn stop(reason: &str) -> [Value; 2] {
        [
            json!({"type": "message_delta", "delta": {"stop_reason": reason}, "usage": {"output_tokens": 20}}),
            json!({"type": "message_stop"}),
        ]
    }

    #[test]
    fn assembles_text_and_emits_deltas() {
        let mut events = vec![
            start(),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "こん"}}),
            json!({"type": "ping"}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "にちは"}}),
            json!({"type": "content_block_stop", "index": 0}),
        ];
        events.extend(stop("end_turn"));
        let (msg, emitted) = run(&events, false);
        let msg = msg.unwrap();
        assert_eq!(
            msg.content,
            [ContentBlock::Text {
                text: "こんにちは".into()
            }]
        );
        assert_eq!(msg.stop_reason, StopReason::EndTurn);
        assert_eq!(msg.usage.input_tokens, Some(10));
        assert_eq!(msg.usage.output_tokens, Some(20));
        assert_eq!(
            emitted,
            [
                BackendEvent::SessionStarted {
                    session_id: "".into(),
                    model: "m".into()
                },
                BackendEvent::TextDelta("こん".into()),
                BackendEvent::TextDelta("にちは".into()),
                BackendEvent::TextBlockEnd,
            ]
        );
    }

    #[test]
    fn keeps_thinking_with_signature_and_hides_it_by_default() {
        let mut events = vec![
            start(),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "考え"}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "sig=="}}),
            json!({"type": "content_block_stop", "index": 0}),
        ];
        events.extend(stop("end_turn"));
        let thinking = ContentBlock::Thinking {
            thinking: "考え".into(),
            signature: "sig==".into(),
        };

        let (msg, emitted) = run(&events, false);
        assert_eq!(msg.unwrap().content, std::slice::from_ref(&thinking));
        assert_eq!(emitted.len(), 1, "思考は表示しない: {emitted:?}");

        let (msg, emitted) = run(&events, true);
        assert_eq!(msg.unwrap().content, [thinking]);
        assert_eq!(
            emitted[1..],
            [
                BackendEvent::ThinkingDelta("考え".into()),
                BackendEvent::TextBlockEnd
            ]
        );
    }

    #[test]
    fn assembles_tool_input_from_json_fragments() {
        let mut events = vec![
            start(),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "toolu_1", "name": "read_file", "input": {}}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"pa"}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "th\": \"日本.txt\"}"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "toolu_2", "name": "list_dir", "input": {}}}),
            json!({"type": "content_block_stop", "index": 1}),
        ];
        events.extend(stop("tool_use"));
        let (msg, emitted) = run(&events, false);
        let msg = msg.unwrap();
        assert_eq!(msg.stop_reason, StopReason::ToolUse);
        assert_eq!(
            msg.content,
            [
                ContentBlock::ToolUse {
                    id: "toolu_1".into(),
                    name: "read_file".into(),
                    input: json!({"path": "日本.txt"})
                },
                ContentBlock::ToolUse {
                    id: "toolu_2".into(),
                    name: "list_dir".into(),
                    input: json!({})
                },
            ]
        );
        // ツール呼び出しの表示は、実行する側（ループ）が行う
        assert_eq!(emitted.len(), 1);
    }

    #[test]
    fn broken_tool_json_is_an_error() {
        let events = [
            start(),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "t", "name": "x", "input": {}}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"a\":"}}),
            json!({"type": "content_block_stop", "index": 0}),
        ];
        assert!(matches!(
            run(&events, false).0,
            Err(StreamError::Malformed(_))
        ));
    }

    #[test]
    fn error_event_is_reported() {
        let events = [
            start(),
            json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}),
        ];
        assert_eq!(
            run(&events, false).0,
            Err(StreamError::Api {
                kind: "overloaded_error".into(),
                message: "Overloaded".into()
            })
        );
    }

    #[test]
    fn stream_cut_before_message_stop_is_incomplete() {
        let events = [
            start(),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "途中"}}),
        ];
        assert_eq!(run(&events, false).0, Err(StreamError::Incomplete));
    }

    #[test]
    fn rejects_out_of_order_and_mismatched_blocks() {
        let skipped = [
            start(),
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": ""}}),
        ];
        assert!(matches!(
            run(&skipped, false).0,
            Err(StreamError::Malformed(_))
        ));

        let mismatched = [
            start(),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{}"}}),
        ];
        assert!(matches!(
            run(&mismatched, false).0,
            Err(StreamError::Malformed(_))
        ));

        let after_stop = [
            start(),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "x"}}),
        ];
        assert!(matches!(
            run(&after_stop, false).0,
            Err(StreamError::Malformed(_))
        ));

        let unknown = [
            start(),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "mystery"}}),
        ];
        assert!(matches!(
            run(&unknown, false).0,
            Err(StreamError::Malformed(_))
        ));
    }
}
