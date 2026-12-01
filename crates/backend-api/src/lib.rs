//! Anthropic Messages API を直接呼ぶバックエンド。
//!
//! `claude -p` 版（backend-claude）では Claude Code の中に隠れていた
//! 「会話の保持」「ストリーミングの解釈」「ツール呼び出しのループ」を、ここで自分で行う。
//!
//! ```text
//! run_turn(入力)
//!   messages に user を足す
//!   loop {
//!     messages 全体を送る → 応答を組み立てる → messages に assistant を足す
//!     stop_reason == tool_use なら:
//!       ツールを実行 → 結果（tool_result）を user として足す → もう一度
//!     そうでなければ終わり
//!   }
//! ```

pub mod assemble;
pub mod client;
pub mod sse;
pub mod types;

use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use agent_core::{
    Backend, BackendError, BackendEvent, Interrupter, ToolExecutor, ToolOutput, TurnOutcome,
};
use serde_json::{Value, json};

use assemble::{AssembledMessage, Assembler, StreamError};
use client::{Transport, TransportError};
use sse::SseParser;
use types::{ContentBlock, Message, Role, StopReason};

pub const DEFAULT_MODEL: &str = "claude-opus-5-5";

/// 中断の要求を確認する間隔
const POLL_INTERVAL: Duration = Duration::from_millis(50);

pub const INTERRUPTED_NOTE: &str = "（ユーザーが中断しました）";

#[derive(Debug, Clone)]
pub struct ApiConfig {
    pub model: String,
    pub max_tokens: u32,
    pub system_prompt: String,
    /// 思考の要約を受け取って表示する
    pub show_thinking: bool,
    /// 1回の入力で API を呼ぶ回数の上限（ツールの繰り返しが止まらないときの安全装置）
    pub max_steps: u32,
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            model: DEFAULT_MODEL.into(),
            max_tokens: 16_000,
            system_prompt: String::new(),
            show_thinking: false,
            max_steps: 50,
        }
    }
}

pub struct ApiBackend {
    transport: Arc<dyn Transport>,
    config: ApiConfig,
    tools: Option<Arc<ToolExecutor>>,
    /// これまでの会話。毎回これをまるごと送る
    messages: Vec<Message>,
    interrupter: Interrupter,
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

/// 1回の API 呼び出しが成功しなかった理由
enum CallError {
    Interrupted { partial_text: String },
    Failed(ApiCallError),
}

impl<E: Into<ApiCallError>> From<E> for CallError {
    fn from(e: E) -> Self {
        CallError::Failed(e.into())
    }
}

/// 通信用のスレッドから届くもの
enum Chunk {
    Bytes(Vec<u8>),
    End,
    Failed(ApiCallError),
}

impl ApiBackend {
    pub fn new(transport: Box<dyn Transport>, config: ApiConfig) -> Self {
        Self {
            transport: Arc::from(transport),
            config,
            tools: None,
            messages: Vec::new(),
            interrupter: Interrupter::default(),
        }
    }

    /// AIが使えるツールを渡す。実行は必ず [`ToolExecutor`]（確認・マスク付き）を通る
    pub fn with_tools(mut self, tools: Arc<ToolExecutor>) -> Self {
        self.tools = Some(tools);
        self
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
        if let Some(tools) = self.tools.as_ref().filter(|t| !t.registry().is_empty()) {
            body["tools"] = json!(tools.registry().definitions());
        }
        body
    }

    /// 1回 API を呼び、応答を組み立てる。
    ///
    /// 通信（接続して読むところ）は別スレッドで行い、こちらは届いたバイト列を待ちながら
    /// 中断の要求を確認する。読み込みは途中で止められないため、こうしないと
    /// AIが考えている間（何も届かない間）に Ctrl+C が効かない。
    fn call(&self, on_event: &mut dyn FnMut(BackendEvent)) -> Result<AssembledMessage, CallError> {
        let rx = spawn_request(self.transport.clone(), self.request_body());
        let mut parser = SseParser::new();
        let mut assembler = Assembler::new(self.config.show_thinking);
        loop {
            if self.interrupter.is_requested() {
                return Err(CallError::Interrupted {
                    partial_text: assembler.partial_text(),
                });
            }
            match rx.recv_timeout(POLL_INTERVAL) {
                Ok(Chunk::Bytes(bytes)) => {
                    let events = parser
                        .push(&bytes)
                        .map_err(|e| StreamError::Malformed(e.to_string()))?;
                    for event in events {
                        assembler.feed(&event, on_event)?;
                    }
                    if assembler.is_finished() {
                        break;
                    }
                }
                Ok(Chunk::End) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Ok(Chunk::Failed(e)) => return Err(CallError::Failed(e)),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
        Ok(assembler.finish()?)
    }

    /// 1回の入力に対するループ本体。戻り値は（エラーか, 最後の回答, API を呼んだ回数）
    fn agent_loop(
        &mut self,
        turn_start: usize,
        on_event: &mut dyn FnMut(BackendEvent),
    ) -> Result<(bool, String, u32), BackendError> {
        for step in 1..=self.config.max_steps {
            let reply = match self.call(on_event) {
                Ok(reply) => reply,
                Err(CallError::Interrupted { partial_text }) => {
                    self.close_turn(turn_start, &partial_text, INTERRUPTED_NOTE);
                    return Err(BackendError::Interrupted);
                }
                Err(CallError::Failed(e)) => {
                    self.close_turn(turn_start, "", "（エラーのため、ここで中断しました）");
                    return Err(BackendError::Api(e.to_string()));
                }
            };
            on_event(BackendEvent::TokenUsage(reply.usage.to_token_usage()));
            let text = text_of(&reply.content);

            let calls: Vec<(String, String, Value)> = reply
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolUse { id, name, input } => {
                        Some((id.clone(), name.clone(), input.clone()))
                    }
                    _ => None,
                })
                .collect();

            match reply.stop_reason {
                StopReason::ToolUse if !calls.is_empty() => {
                    self.push_assistant(reply.content);
                    let results = self.run_tools(&calls, on_event);
                    self.messages.push(Message {
                        role: Role::User,
                        content: results,
                    });
                    if self.interrupter.is_requested() {
                        self.close_turn(turn_start, "", INTERRUPTED_NOTE);
                        return Err(BackendError::Interrupted);
                    }
                }
                StopReason::EndTurn | StopReason::StopSequence | StopReason::ToolUse => {
                    self.push_assistant(reply.content);
                    return Ok((false, text, step));
                }
                StopReason::MaxTokens => {
                    on_event(BackendEvent::TextDelta(
                        "（出力の上限に達したため、回答が途中で切れています）".into(),
                    ));
                    on_event(BackendEvent::TextBlockEnd);
                    // 結果を返していないツール呼び出しが残ると、次のリクエストが不正になる
                    let content = reply
                        .content
                        .into_iter()
                        .filter(|b| !matches!(b, ContentBlock::ToolUse { .. }))
                        .collect();
                    self.push_assistant(content);
                    return Ok((false, text, step));
                }
                StopReason::Refusal => {
                    self.close_turn(turn_start, "", "（AIが回答を控えました）");
                    return Ok((true, "AIが回答を控えました".into(), step));
                }
                StopReason::PauseTurn | StopReason::Other => {
                    self.close_turn(turn_start, "", "（想定外の理由で応答が終わりました）");
                    return Ok((
                        true,
                        format!(
                            "想定外の理由で応答が終わりました（{:?}）",
                            reply.stop_reason
                        ),
                        step,
                    ));
                }
            }
        }
        self.close_turn(
            turn_start,
            "",
            "（ステップ数の上限に達したため中断しました）",
        );
        Ok((
            true,
            format!(
                "ツールの呼び出しが {} 回に達したため止めました。続けるなら「続けて」と入力してください",
                self.config.max_steps
            ),
            self.config.max_steps,
        ))
    }

    /// 1回の応答に含まれるツール呼び出しを順に実行し、結果のブロックを返す
    fn run_tools(
        &self,
        calls: &[(String, String, Value)],
        on_event: &mut dyn FnMut(BackendEvent),
    ) -> Vec<ContentBlock> {
        let mut results = Vec::with_capacity(calls.len());
        for (id, name, input) in calls {
            // ツール呼び出し1つ1つに、必ず対応する結果を返す（返さないとAPIがエラーにする）
            let out = if self.interrupter.is_requested() {
                ToolOutput {
                    is_error: true,
                    text: "ユーザーが中断したため実行していません".into(),
                }
            } else {
                on_event(BackendEvent::ToolUse {
                    name: name.clone(),
                    input: input.clone(),
                });
                let out = match &self.tools {
                    Some(tools) => tools.call(name, input.clone()),
                    None => ToolOutput {
                        is_error: true,
                        text: "このセッションではツールを使えません".into(),
                    },
                };
                on_event(BackendEvent::ToolResult {
                    is_error: out.is_error,
                    text: out.text.clone(),
                });
                out
            };
            results.push(ContentBlock::ToolResult {
                tool_use_id: id.clone(),
                content: out.text,
                is_error: out.is_error,
            });
        }
        results
    }

    fn push_assistant(&mut self, mut content: Vec<ContentBlock>) {
        // 空の assistant メッセージは送り返せない
        if content.is_empty() {
            content.push(ContentBlock::Text {
                text: "（応答なし）".into(),
            });
        }
        self.messages.push(Message {
            role: Role::Assistant,
            content,
        });
    }

    /// 途中で終わった入力の履歴を、次のリクエストが正しい形になるように閉じる。
    ///
    /// - まだ何も起きていなければ（入力だけ）、入力ごと取り消す
    /// - ツールを実行した後などは、取り消すとAIが「何をしたか」を忘れてしまうので、
    ///   途中までのテキストと注記を assistant として足して閉じる
    fn close_turn(&mut self, turn_start: usize, partial_text: &str, note: &str) {
        let only_prompt = self.messages.len() == turn_start + 1;
        if only_prompt && partial_text.is_empty() {
            self.messages.truncate(turn_start);
            return;
        }
        let text = if partial_text.is_empty() {
            note.to_string()
        } else {
            format!("{partial_text}\n{note}")
        };
        self.push_assistant(vec![ContentBlock::Text { text }]);
    }
}

fn text_of(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// 別スレッドで送信し、届いたバイト列をチャネルで渡す
fn spawn_request(transport: Arc<dyn Transport>, body: Value) -> mpsc::Receiver<Chunk> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut reader = match transport.send(&body) {
            Ok(r) => r,
            Err(e) => {
                let _ = tx.send(Chunk::Failed(e.into()));
                return;
            }
        };
        let mut buf = [0u8; 8192];
        loop {
            let chunk = match reader.read(&mut buf) {
                Ok(0) => Chunk::End,
                Ok(n) => Chunk::Bytes(buf[..n].to_vec()),
                Err(e) => Chunk::Failed(e.into()),
            };
            let last = !matches!(chunk, Chunk::Bytes(_));
            // 受け手がいなくなった（中断された）ら、読むのをやめる
            if tx.send(chunk).is_err() || last {
                return;
            }
        }
    });
    rx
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
        self.interrupter.begin();
        let turn_start = self.messages.len();
        self.messages.push(Message::user_text(prompt));
        let result = self.agent_loop(turn_start, on_event);
        self.interrupter.finished();
        let (is_error, text, steps) = result?;
        Ok(TurnOutcome {
            is_error,
            text,
            num_turns: steps,
            duration_ms: started.elapsed().as_millis() as u64,
            cost_usd: None,
        })
    }

    fn reset(&mut self) {
        self.messages.clear();
    }
}
