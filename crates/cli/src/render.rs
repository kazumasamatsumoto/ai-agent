//! バックエンドから届くイベントを画面に表示する。
//!
//! AIが書いた文字列には仮名が含まれるので、表示する直前に実名へ戻す。

use std::io::{self, Write};
use std::sync::Arc;

use agent_core::{BackendEvent, TokenUsage};
use privacy::{Masker, StreamUnmasker};
use serde_json::Value;

const DIM: &str = "\x1b[2m";
const RED: &str = "\x1b[31m";
const RESET: &str = "\x1b[0m";
const MAX_TOOL_ARG_CHARS: usize = 120;

pub struct Renderer<W: Write> {
    out: W,
    masker: Arc<Masker>,
    stream: StreamUnmasker<Arc<Masker>>,
    color: bool,
    at_line_start: bool,
    /// 思考を表示している途中か（薄い色で書く）
    in_thinking: bool,
    /// このセッションで使ったトークン数の合計（API版）
    pub tokens: TokenUsage,
    /// 直近のサブスクリプション使用率（5時間枠, 7日枠）
    pub usage: (Option<f64>, Option<f64>),
    pub model: Option<String>,
}

impl<W: Write> Renderer<W> {
    pub fn new(out: W, masker: Arc<Masker>, color: bool) -> Self {
        Self {
            out,
            stream: StreamUnmasker::new(masker.clone()),
            masker,
            color,
            at_line_start: true,
            in_thinking: false,
            tokens: TokenUsage::default(),
            usage: (None, None),
            model: None,
        }
    }

    pub fn event(&mut self, event: &BackendEvent) -> io::Result<()> {
        match event {
            BackendEvent::SessionStarted { model, .. } => self.model = Some(model.clone()),
            BackendEvent::TextDelta(text) => {
                if self.in_thinking {
                    self.end_block()?;
                }
                let ready = self.stream.push(text);
                self.write_text(&ready)?;
            }
            BackendEvent::ThinkingDelta(text) => {
                if !self.in_thinking {
                    self.end_block()?;
                    self.in_thinking = true;
                }
                let ready = self.stream.push(text);
                self.write_text(&ready)?;
            }
            BackendEvent::TextBlockEnd => self.end_block()?,
            BackendEvent::TokenUsage(u) => self.tokens += *u,
            BackendEvent::ToolUse { name, input } => {
                self.flush_stream()?;
                self.newline()?;
                let line = self.masker.unmask(&tool_line(name, input));
                self.styled(DIM, &format!("⚙ {line}"))?;
                writeln!(self.out)?;
            }
            BackendEvent::ToolResult {
                is_error: true,
                text,
            } => {
                let first = text.lines().next().unwrap_or("");
                let line = self.masker.unmask(&truncate(first, 200));
                self.styled(RED, &format!("  ✗ {line}"))?;
                writeln!(self.out)?;
            }
            BackendEvent::ToolResult {
                is_error: false, ..
            } => {}
            BackendEvent::Usage {
                five_hour,
                seven_day,
            } => self.usage = (*five_hour, *seven_day),
        }
        self.out.flush()
    }

    /// 1回の入力の処理が終わったとき（中断・エラーを含む）に呼ぶ
    pub fn end_turn(&mut self) -> io::Result<()> {
        self.flush_stream()?;
        self.newline()?;
        self.out.flush()
    }

    pub fn error(&mut self, message: &str) -> io::Result<()> {
        self.end_turn()?;
        self.styled(RED, message)?;
        writeln!(self.out)?;
        self.out.flush()
    }

    pub fn note(&mut self, message: &str) -> io::Result<()> {
        self.styled(DIM, message)?;
        writeln!(self.out)?;
        self.out.flush()
    }

    /// 回答（または思考）の1ブロックを終える
    fn end_block(&mut self) -> io::Result<()> {
        self.flush_stream()?;
        self.newline()?;
        self.in_thinking = false;
        Ok(())
    }

    fn flush_stream(&mut self) -> io::Result<()> {
        let rest = self.stream.finish();
        self.write_text(&rest)
    }

    fn write_text(&mut self, text: &str) -> io::Result<()> {
        if !text.is_empty() {
            if self.in_thinking {
                self.styled(DIM, text)?;
            } else {
                self.out.write_all(text.as_bytes())?;
            }
            self.at_line_start = text.ends_with('\n');
        }
        Ok(())
    }

    fn newline(&mut self) -> io::Result<()> {
        if !self.at_line_start {
            writeln!(self.out)?;
            self.at_line_start = true;
        }
        Ok(())
    }

    fn styled(&mut self, style: &str, text: &str) -> io::Result<()> {
        if self.color {
            write!(self.out, "{style}{text}{RESET}")
        } else {
            write!(self.out, "{text}")
        }
    }
}

/// `mcp__agent__read_file {"path": "a.txt"}` → `read_file a.txt`
pub fn tool_line(name: &str, input: &Value) -> String {
    let short = name.rsplit("__").next().unwrap_or(name);
    let arg = ["path", "command", "pattern"]
        .iter()
        .find_map(|key| input.get(key).and_then(Value::as_str))
        .map(|s| s.lines().next().unwrap_or("").to_string())
        .or_else(|| match input {
            Value::Object(map) if map.is_empty() => None,
            other => Some(other.to_string()),
        });
    match arg {
        Some(arg) => format!("{short} {}", truncate(&arg, MAX_TOOL_ARG_CHARS)),
        None => short.to_string(),
    }
}

fn truncate(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((idx, _)) => format!("{}…", &s[..idx]),
        None => s.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn renderer() -> Renderer<Vec<u8>> {
        let mut m = Masker::new();
        m.add("山田太郎", "エンジニアA").unwrap();
        Renderer::new(Vec::new(), Arc::new(m), false)
    }

    fn output(r: &Renderer<Vec<u8>>) -> String {
        String::from_utf8(r.out.clone()).unwrap()
    }

    #[test]
    fn tool_line_picks_main_argument() {
        assert_eq!(
            tool_line("mcp__agent__read_file", &json!({"path": "a.txt"})),
            "read_file a.txt"
        );
        assert_eq!(
            tool_line("mcp__agent__bash", &json!({"command": "ls -la\necho 2"})),
            "bash ls -la"
        );
        assert_eq!(
            tool_line(
                "mcp__agent__grep",
                &json!({"pattern": "fn main", "path": "src"})
            ),
            "grep src"
        );
        assert_eq!(tool_line("mcp__agent__list_dir", &json!({})), "list_dir");
        assert_eq!(tool_line("other", &json!({"x": 1})), r#"other {"x":1}"#);
        let long = "a".repeat(200);
        assert_eq!(
            tool_line("mcp__agent__read_file", &json!({ "path": long }))
                .chars()
                .count(),
            "read_file ".len() + 121
        );
    }

    #[test]
    fn unmasks_streamed_text_split_inside_alias() {
        let mut r = renderer();
        for chunk in ["担当は", "エンジ", "ニアA", "さんです"] {
            r.event(&BackendEvent::TextDelta(chunk.into())).unwrap();
        }
        r.event(&BackendEvent::TextBlockEnd).unwrap();
        assert_eq!(output(&r), "担当は山田太郎さんです\n");
    }

    #[test]
    fn tool_use_starts_on_new_line_and_is_unmasked() {
        let mut r = renderer();
        r.event(&BackendEvent::TextDelta("確認します".into()))
            .unwrap();
        r.event(&BackendEvent::ToolUse {
            name: "mcp__agent__grep".into(),
            input: json!({"pattern": "エンジニアA"}),
        })
        .unwrap();
        assert_eq!(output(&r), "確認します\n⚙ grep 山田太郎\n");
    }

    #[test]
    fn shows_only_failed_tool_results() {
        let mut r = renderer();
        r.event(&BackendEvent::ToolResult {
            is_error: false,
            text: "中身".into(),
        })
        .unwrap();
        r.event(&BackendEvent::ToolResult {
            is_error: true,
            text: "エンジニアAは見つかりません\n詳細".into(),
        })
        .unwrap();
        assert_eq!(output(&r), "  ✗ 山田太郎は見つかりません\n");
    }

    #[test]
    fn end_turn_flushes_held_text() {
        let mut r = renderer();
        // 仮名の途中（「エンジ」）で応答が中断された
        r.event(&BackendEvent::TextDelta("途中でエンジ".into()))
            .unwrap();
        assert_eq!(output(&r), "途中で");
        r.end_turn().unwrap();
        assert_eq!(output(&r), "途中でエンジ\n");
        // 2回呼んでも改行は増えない
        r.end_turn().unwrap();
        assert_eq!(output(&r), "途中でエンジ\n");
    }

    #[test]
    fn color_codes_only_when_enabled() {
        let mut plain = renderer();
        plain.note("メモ").unwrap();
        assert_eq!(output(&plain), "メモ\n");

        let mut colored = Renderer::new(Vec::new(), Arc::new(Masker::new()), true);
        colored.note("メモ").unwrap();
        assert_eq!(output(&colored), "\x1b[2mメモ\x1b[0m\n");
    }

    #[test]
    fn thinking_is_dim_and_separated_from_answer() {
        let mut r = Renderer::new(Vec::new(), Arc::new(Masker::new()), true);
        r.event(&BackendEvent::ThinkingDelta("考え".into()))
            .unwrap();
        r.event(&BackendEvent::TextDelta("答え".into())).unwrap();
        r.end_turn().unwrap();
        assert_eq!(output(&r), "\x1b[2m考え\x1b[0m\n答え\n");
    }

    #[test]
    fn sums_token_usage() {
        let mut r = renderer();
        let u = TokenUsage {
            input: 10,
            output: 5,
            cache_read: 2,
            cache_write: 1,
        };
        r.event(&BackendEvent::TokenUsage(u)).unwrap();
        r.event(&BackendEvent::TokenUsage(u)).unwrap();
        assert_eq!(
            r.tokens,
            TokenUsage {
                input: 20,
                output: 10,
                cache_read: 4,
                cache_write: 2
            }
        );
    }

    #[test]
    fn records_usage_and_model() {
        let mut r = renderer();
        r.event(&BackendEvent::SessionStarted {
            session_id: "s".into(),
            model: "claude-opus-5-5".into(),
        })
        .unwrap();
        r.event(&BackendEvent::Usage {
            five_hour: Some(0.1),
            seven_day: None,
        })
        .unwrap();
        assert_eq!(r.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(r.usage, (Some(0.1), None));
        assert_eq!(output(&r), "");
    }
}
