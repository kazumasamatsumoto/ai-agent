//! `claude -p --output-format stream-json --include-partial-messages` の出力（1行1JSON）を解釈する

use std::collections::HashMap;

use agent_core::{BackendEvent, TurnOutcome};
use serde_json::Value;

#[derive(Debug, PartialEq)]
pub enum ParsedLine {
    /// 起動直後の情報。安全確認に使う
    Init {
        session_id: String,
        model: String,
        tools: Vec<String>,
        /// (サーバー名, 状態)。状態は "connected" など
        mcp_servers: Vec<(String, String)>,
    },
    Events(Vec<BackendEvent>),
    /// 1回の入力の処理が終わった
    Result {
        session_id: Option<String>,
        outcome: TurnOutcome,
    },
    Ignored,
}

/// 行をまたいだ状態（ストリーミング中のブロックの種類）を持つ
#[derive(Debug, Default)]
pub struct StreamParser {
    /// ブロック番号 → 種類（"text" / "tool_use" / "thinking" …）
    block_types: HashMap<u64, String>,
}

impl StreamParser {
    pub fn parse_line(&mut self, line: &str) -> ParsedLine {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return ParsedLine::Ignored;
        };
        match v["type"].as_str() {
            Some("system") if v["subtype"] == "init" => parse_init(&v),
            Some("stream_event") => self.parse_stream_event(&v["event"]),
            Some("assistant") => ParsedLine::Events(tool_uses(&v["message"]["content"])),
            Some("user") => ParsedLine::Events(tool_results(&v["message"]["content"])),
            Some("rate_limit_event") => parse_rate_limit(&v["rate_limit_info"]),
            Some("result") => parse_result(&v),
            _ => ParsedLine::Ignored,
        }
    }

    fn parse_stream_event(&mut self, event: &Value) -> ParsedLine {
        let index = event["index"].as_u64().unwrap_or(0);
        match event["type"].as_str() {
            Some("message_start") => {
                self.block_types.clear();
                ParsedLine::Ignored
            }
            Some("content_block_start") => {
                let kind = event["content_block"]["type"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                self.block_types.insert(index, kind);
                ParsedLine::Ignored
            }
            Some("content_block_delta") if event["delta"]["type"] == "text_delta" => {
                match event["delta"]["text"].as_str() {
                    Some(text) if !text.is_empty() => {
                        ParsedLine::Events(vec![BackendEvent::TextDelta(text.to_string())])
                    }
                    _ => ParsedLine::Ignored,
                }
            }
            Some("content_block_stop") => {
                if self.block_types.get(&index).map(String::as_str) == Some("text") {
                    ParsedLine::Events(vec![BackendEvent::TextBlockEnd])
                } else {
                    ParsedLine::Ignored
                }
            }
            _ => ParsedLine::Ignored,
        }
    }
}

fn str_of(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

fn parse_init(v: &Value) -> ParsedLine {
    let tools = v["tools"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let mcp_servers = v["mcp_servers"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|s| (str_of(&s["name"]), str_of(&s["status"])))
                .collect()
        })
        .unwrap_or_default();
    ParsedLine::Init {
        session_id: str_of(&v["session_id"]),
        model: str_of(&v["model"]),
        tools,
        mcp_servers,
    }
}

/// 完成したアシスタントのメッセージから、ツール呼び出しだけを取り出す
/// （文字列はストリーミングで受け取り済みなので、ここでは使わない）
fn tool_uses(content: &Value) -> Vec<BackendEvent> {
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == "tool_use")
        .map(|b| BackendEvent::ToolUse {
            name: str_of(&b["name"]),
            input: b["input"].clone(),
        })
        .collect()
}

fn tool_results(content: &Value) -> Vec<BackendEvent> {
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == "tool_result")
        .map(|b| BackendEvent::ToolResult {
            is_error: b["is_error"].as_bool().unwrap_or(false),
            text: content_text(&b["content"]),
        })
        .collect()
}

/// tool_result の content は、文字列のことも、ブロックの配列のこともある
fn content_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn parse_rate_limit(info: &Value) -> ParsedLine {
    let windows = &info["unifiedWindows"];
    ParsedLine::Events(vec![BackendEvent::Usage {
        five_hour: windows["five_hour"]["utilization"].as_f64(),
        seven_day: windows["seven_day"]["utilization"].as_f64(),
    }])
}

fn parse_result(v: &Value) -> ParsedLine {
    ParsedLine::Result {
        session_id: v["session_id"].as_str().map(String::from),
        outcome: TurnOutcome {
            is_error: v["is_error"].as_bool().unwrap_or(true),
            text: str_of(&v["result"]),
            num_turns: v["num_turns"].as_u64().unwrap_or(0) as u32,
            duration_ms: v["duration_ms"].as_u64().unwrap_or(0),
            cost_usd: v["total_cost_usd"].as_f64(),
        },
    }
}
