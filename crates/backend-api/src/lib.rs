//! Anthropic Messages API を直接呼ぶバックエンド。
//!
//! `claude -p` 版（backend-claude）では Claude Code の中に隠れていた
//! 「会話の保持」「ストリーミングの解釈」「ツール呼び出しのループ」を、ここで自分で行う。
//!
//! 段階1では、ツールなしの会話（ストリーミングで答える）まで。

pub mod assemble;
pub mod client;
pub mod sse;
pub mod types;

use std::io::Read;
use std::time::Instant;

use agent_core::{Backend, BackendError, BackendEvent, Interrupter, TurnOutcome};
use serde_json::{Value, json};

use assemble::{AssembledMessage, Assembler, StreamError};
use client::{Transport, TransportError};
use sse::SseParser;
use types::{Message, Role, StopReason};

pub const DEFAULT_MODEL: &str = "claude-opus-5-5";

#[derive(Debug, Clone)]
pub struct ApiConfig {
    pub model: String,
    pub max_tokens: u32,
    pub system_prompt: String,
    /// 思考の要約を受け取って表示する
    pub show_thinking: bool,
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            model: DEFAULT_MODEL.into(),
            max_tokens: 16_000,
            system_prompt: String::new(),
            show_thinking: false,
        }
    }
}

pub struct ApiBackend {
    transport: Box<dyn Transport>,
    config: ApiConfig,
    /// これまでの会話。毎回これをまるごと送る
    messages: Vec<Message>,
    interrupter: Interrupter,
}

impl ApiBackend {
    pub fn new(transport: Box<dyn Transport>, config: ApiConfig) -> Self {
        Self {
            transport,
            config,
            messages: Vec::new(),
            interrupter: Interrupter::default(),
        }
    }

    /// これまでの会話（テスト・デバッグ用）
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// API に送る本文を作る
    pub fn request_body(&self) -> Value {
        let mut thinking = json!({"type": "adaptive"});
        if self.config.show_thinking {
            thinking["display"] = json!("summarized");
        }
        let mut body = json!({
            "model": self.config.model,
            "max_tokens": self.config.max_tokens,
            "stream": true,
            "thinking": thinking,
            "messages": self.messages,
        });
        if !self.config.system_prompt.is_empty() {
            body["system"] = json!(self.config.system_prompt);
        }
        body
    }

    /// 1回APIを呼び、応答を組み立てる
    fn call(
        &self,
        on_event: &mut dyn FnMut(BackendEvent),
    ) -> Result<AssembledMessage, ApiCallError> {
        let mut reader = self.transport.send(&self.request_body())?;
        read_stream(&mut reader, self.config.show_thinking, on_event)
    }
}

/// SSE のバイト列を最後まで読み、1つのメッセージにする
pub fn read_stream(
    reader: &mut dyn Read,
    show_thinking: bool,
    on_event: &mut dyn FnMut(BackendEvent),
) -> Result<AssembledMessage, ApiCallError> {
    let mut parser = SseParser::new();
    let mut assembler = Assembler::new(show_thinking);
    let mut buf = [0u8; 8192];
    while !assembler.is_finished() {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break; // 相手が接続を閉じた
        }
        for event in parser
            .push(&buf[..n])
            .map_err(|e| StreamError::Malformed(e.to_string()))?
        {
            assembler.feed(&event, on_event)?;
        }
    }
    Ok(assembler.finish()?)
}

#[derive(Debug, thiserror::Error)]
pub enum ApiCallError {
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error(transparent)]
    Stream(#[from] StreamError),
    #[error("応答の読み込みに失敗しました: {0}")]
    Io(#[from] std::io::Error),
}

impl From<ApiCallError> for BackendError {
    fn from(e: ApiCallError) -> Self {
        BackendError::Api(e.to_string())
    }
}

impl Backend for ApiBackend {
    fn name(&self) -> &str {
        "api"
    }

    fn interrupter(&self) -> Interrupter {
        self.interrupter.clone()
    }

    fn run_turn(
        &mut self,
        prompt: &str,
        on_event: &mut dyn FnMut(BackendEvent),
    ) -> Result<TurnOutcome, BackendError> {
        let started = Instant::now();
        self.messages.push(Message::user_text(prompt));

        let reply = match self.call(on_event) {
            Ok(reply) => reply,
            Err(e) => {
                // 失敗した入力は履歴から外す。user が2つ続くと次のリクエストが不正になるため
                self.messages.pop();
                return Err(e.into());
            }
        };
        on_event(BackendEvent::TokenUsage(reply.usage.to_token_usage()));

        let text = Message {
            role: Role::Assistant,
            content: reply.content.clone(),
        }
        .text();
        let mut is_error = false;
        match reply.stop_reason {
            StopReason::EndTurn | StopReason::StopSequence => {}
            StopReason::MaxTokens => {
                on_event(BackendEvent::TextDelta(
                    "（出力の上限に達したため、回答が途中で切れています）".into(),
                ));
                on_event(BackendEvent::TextBlockEnd);
            }
            other => {
                // 拒否・ツール呼び出し（段階1では未対応）など。やりとりごと履歴から外す
                self.messages.pop();
                let reason = match other {
                    StopReason::Refusal => "AIが回答を控えました".to_string(),
                    StopReason::ToolUse => {
                        "AIがツールを呼ぼうとしました（このバックエンドはまだツールに未対応です）"
                            .into()
                    }
                    r => format!("想定外の理由で応答が終わりました（{r:?}）"),
                };
                return Ok(TurnOutcome {
                    is_error: true,
                    text: reason,
                    num_turns: 1,
                    duration_ms: started.elapsed().as_millis() as u64,
                    cost_usd: None,
                });
            }
        }

        if reply.content.is_empty() {
            // 空の assistant メッセージは送り返せないので、やりとりごと外す
            self.messages.pop();
            is_error = true;
        } else {
            self.messages.push(Message {
                role: Role::Assistant,
                content: reply.content,
            });
        }

        Ok(TurnOutcome {
            is_error,
            text,
            num_turns: 1,
            duration_ms: started.elapsed().as_millis() as u64,
            cost_usd: None,
        })
    }

    fn reset(&mut self) {
        self.messages.clear();
    }
}
