//! AIの部分（Claude Code、Codex、Messages API など）を差し替えるための共通の形。
//!
//! 画面側（CLI）は [`Backend`] と [`BackendEvent`] だけを扱い、どのAIを使っているかを知らない。

use std::sync::{Arc, Mutex};

use serde_json::Value;

/// 1回の入力に対する処理の途中経過
#[derive(Debug, Clone, PartialEq)]
pub enum BackendEvent {
    /// セッションが始まった（または再開した）
    SessionStarted { session_id: String, model: String },
    /// 回答の文字列の断片（ストリーミング）
    TextDelta(String),
    /// 思考の文字列の断片（表示する設定のときだけ届く）
    ThinkingDelta(String),
    /// 回答（または思考）の1ブロックが終わった（改行を入れる目安）
    TextBlockEnd,
    /// AIがツールを呼んだ（入力はAIが書いたまま。仮名を含みうる）
    ToolUse { name: String, input: Value },
    /// ツールの結果がAIに返された
    ToolResult { is_error: bool, text: String },
    /// 1回のAPI呼び出しで使ったトークン数
    TokenUsage(TokenUsage),
    /// サブスクリプションの使用率（0.0〜1.0）
    Usage {
        five_hour: Option<f64>,
        seven_day: Option<f64>,
    },
}

/// トークン数。`+=` で合計できる
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenUsage {
    pub input: u64,
    pub output: u64,
    /// キャッシュから読んだ入力（通常の入力より安い）
    pub cache_read: u64,
    /// キャッシュに書き込んだ入力（通常の入力より少し高い）
    pub cache_write: u64,
}

impl std::ops::AddAssign for TokenUsage {
    fn add_assign(&mut self, other: Self) {
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
    }
}

/// 1回の入力の最終結果
#[derive(Debug, Clone, PartialEq)]
pub struct TurnOutcome {
    pub is_error: bool,
    /// 最終的な回答の全文
    pub text: String,
    pub num_turns: u32,
    pub duration_ms: u64,
    /// API料金で換算した場合の金額（サブスクリプションでは実際には請求されない）
    pub cost_usd: Option<f64>,
}

#[derive(Debug, thiserror::Error)]
pub enum BackendError {
    #[error("AIのプロセスを起動できません: {0}")]
    Spawn(#[source] std::io::Error),
    #[error("AIのプロセスとのやりとりに失敗しました: {0}")]
    Io(#[from] std::io::Error),
    #[error("安全のため中断しました: {0}")]
    Unsafe(String),
    #[error("準備に失敗しました: {0}")]
    Setup(String),
    #[error("AIのプロセスが結果を返さずに終了しました（終了コード {code:?}）\n{stderr}")]
    NoResult { code: Option<i32>, stderr: String },
    #[error("中断しました")]
    Interrupted,
    #[error("{0}")]
    Api(String),
}

/// 実行中の応答を外から止めるためのハンドル（Ctrl+C のハンドラから呼ぶ）。
///
/// `clone` しても同じ状態を共有する。
#[derive(Debug, Clone, Default)]
pub struct Interrupter {
    state: Arc<Mutex<InterruptState>>,
}

#[derive(Debug, Default)]
struct InterruptState {
    /// 実行中の子プロセスの ID
    running: Option<u32>,
    requested: bool,
}

impl Interrupter {
    /// 中断を要求する。実行中の応答があれば `true`
    pub fn interrupt(&self) -> bool {
        let mut s = self.lock();
        match s.running {
            Some(pid) => {
                s.requested = true;
                // libc に依存しないため外部コマンドを使う
                let _ = std::process::Command::new("kill")
                    .args(["-TERM", &pid.to_string()])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
                true
            }
            None => false,
        }
    }

    /// バックエンドが子プロセスを起動したときに呼ぶ
    pub fn started(&self, pid: u32) {
        let mut s = self.lock();
        s.running = Some(pid);
        s.requested = false;
    }

    /// バックエンドが子プロセスの終了を確認したときに呼ぶ。中断が要求されていたら `true`
    pub fn finished(&self) -> bool {
        let mut s = self.lock();
        s.running = None;
        std::mem::take(&mut s.requested)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, InterruptState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub trait Backend {
    /// 表示用の名前（例: `claude-code`）
    fn name(&self) -> &str;

    /// 実行中の応答を止めるためのハンドル
    fn interrupter(&self) -> Interrupter;

    /// 1回の入力を処理する。途中経過は `on_event` に順に渡す
    fn run_turn(
        &mut self,
        prompt: &str,
        on_event: &mut dyn FnMut(BackendEvent),
    ) -> Result<TurnOutcome, BackendError>;

    /// 会話をリセットする（`/clear`）
    fn reset(&mut self);
}
