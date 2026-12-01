//! Messages API でやりとりする会話の型。
//!
//! モデルは会話を覚えていない。毎回この `Vec<Message>` をまるごと送り、
//! 返ってきた assistant のメッセージを末尾に足していくことで「会話」になる。

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Vec<ContentBlock>,
}

impl Message {
    pub fn user_text(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: vec![ContentBlock::Text { text: text.into() }],
        }
    }

    /// テキストのブロックだけをつなげたもの
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }
}

/// メッセージの中身の1ブロック。JSON では `"type"` の値で種類を見分ける
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    /// モデルの思考。次のリクエストで、署名ごと一字一句そのまま送り返す必要がある
    Thinking {
        thinking: String,
        signature: String,
    },
    /// 安全上の理由で暗号化された思考。これもそのまま送り返す
    RedactedThinking {
        data: String,
    },
    /// モデルからの「このツールをこの引数で呼んで」という依頼
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    /// ツールの結果（user のメッセージに入れて返す）
    ToolResult {
        tool_use_id: String,
        content: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        is_error: bool,
    },
}

/// 応答が終わった理由
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// 言い終えた
    EndTurn,
    /// ツールの結果を待っている
    ToolUse,
    /// 出力トークンの上限に達して途中で切れた
    MaxTokens,
    StopSequence,
    /// 安全上の理由で回答を拒否した
    Refusal,
    /// サーバー側のツールが長くかかっているので、続きを要求してほしい
    PauseTurn,
    /// このプログラムが知らない値（APIの将来の追加に備える）
    #[serde(other)]
    Other,
}

/// API が返すトークン数。値が `null` や省略のこともある
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub struct ApiUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
}

impl ApiUsage {
    /// `message_delta` の値で上書きする（届いた項目だけ）
    pub fn merge(&mut self, newer: &ApiUsage) {
        fn take(dst: &mut Option<u64>, src: Option<u64>) {
            if src.is_some() {
                *dst = src;
            }
        }
        take(&mut self.input_tokens, newer.input_tokens);
        take(&mut self.output_tokens, newer.output_tokens);
        take(
            &mut self.cache_creation_input_tokens,
            newer.cache_creation_input_tokens,
        );
        take(
            &mut self.cache_read_input_tokens,
            newer.cache_read_input_tokens,
        );
    }

    pub fn to_token_usage(self) -> agent_core::TokenUsage {
        agent_core::TokenUsage {
            input: self.input_tokens.unwrap_or(0),
            output: self.output_tokens.unwrap_or(0),
            cache_read: self.cache_read_input_tokens.unwrap_or(0),
            cache_write: self.cache_creation_input_tokens.unwrap_or(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn blocks_serialize_in_api_shape() {
        let blocks = vec![
            ContentBlock::Text { text: "a".into() },
            ContentBlock::ToolResult {
                tool_use_id: "t1".into(),
                content: "ok".into(),
                is_error: false,
            },
            ContentBlock::ToolResult {
                tool_use_id: "t2".into(),
                content: "ng".into(),
                is_error: true,
            },
        ];
        assert_eq!(
            serde_json::to_value(&blocks).unwrap(),
            json!([
                {"type": "text", "text": "a"},
                {"type": "tool_result", "tool_use_id": "t1", "content": "ok"},
                {"type": "tool_result", "tool_use_id": "t2", "content": "ng", "is_error": true},
            ])
        );
    }

    #[test]
    fn text_block_ignores_extra_fields_from_api() {
        let b: ContentBlock =
            serde_json::from_value(json!({"type": "text", "text": "a", "citations": null}))
                .unwrap();
        assert_eq!(b, ContentBlock::Text { text: "a".into() });
    }

    #[test]
    fn unknown_stop_reason_is_other() {
        let r: StopReason = serde_json::from_value(json!("something_new")).unwrap();
        assert_eq!(r, StopReason::Other);
    }

    #[test]
    fn usage_merge_keeps_missing_fields() {
        let mut u: ApiUsage = serde_json::from_value(
            json!({"input_tokens": 10, "output_tokens": 1, "cache_read_input_tokens": null}),
        )
        .unwrap();
        u.merge(&serde_json::from_value(json!({"output_tokens": 30})).unwrap());
        assert_eq!(u.input_tokens, Some(10));
        assert_eq!(u.output_tokens, Some(30));
        assert_eq!(u.to_token_usage().cache_read, 0);
    }
}
