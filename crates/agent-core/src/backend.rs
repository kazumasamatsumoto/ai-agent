//! AIの部分（Claude Code、Codex、Messages API など）を差し替えるための共通の形。
//!
//! 画面側（CLI）は [`Backend`] と [`BackendEvent`] だけを扱い、どのAIを使っているかを知らない。

use serde_json::Value;

/// 1回の入力に対する処理の途中経過
#[derive(Debug, Clone, PartialEq)]
pub enum BackendEvent {
    /// セッションが始まった（または再開した）
    SessionStarted { session_id: String, model: String },
    /// 回答の文字列の断片（ストリーミング）
    TextDelta(String),
    /// 回答の1ブロックが終わった（改行を入れる目安）
    TextBlockEnd,
    /// AIがツールを呼んだ（入力はAIが書いたまま。仮名を含みうる）
    ToolUse { name: String, input: Value },
    /// ツールの結果がAIに返された
    ToolResult { is_error: bool, text: String },
    /// サブスクリプションの使用率（0.0〜1.0）
    Usage {
        five_hour: Option<f64>,
        seven_day: Option<f64>,
    },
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
}

pub trait Backend {
    /// 表示用の名前（例: `claude-code`）
    fn name(&self) -> &str;

    /// 1回の入力を処理する。途中経過は `on_event` に順に渡す
    fn run_turn(
        &mut self,
        prompt: &str,
        on_event: &mut dyn FnMut(BackendEvent),
    ) -> Result<TurnOutcome, BackendError>;

    /// 会話をリセットする（`/clear`）
    fn reset(&mut self);
}
