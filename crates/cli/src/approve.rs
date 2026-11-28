//! 書き込み・コマンド実行の前に、ターミナルでユーザーに確認する。
//!
//! この確認は MCP サーバーのスレッドから呼ばれる。そのあいだ AI はツールの結果を待っているので、
//! 画面に他の出力が混ざることはない。

use std::collections::HashSet;
use std::io::{self, BufRead, IsTerminal, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use mcp_host::{ApprovalRequest, Approver};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Yes,
    No,
    /// このセッション中、このツールは常に許可する
    Always,
}

/// 入力された文字列を解釈する。空や不明な入力は「いいえ」（安全側）
pub fn parse_answer(input: &str) -> Answer {
    match input.trim().to_lowercase().as_str() {
        "y" | "yes" | "はい" => Answer::Yes,
        "a" | "always" => Answer::Always,
        _ => Answer::No,
    }
}

#[derive(Default)]
pub struct TerminalApprover {
    always: Mutex<HashSet<String>>,
    /// 同時に複数の確認が来ても、1つずつ聞く
    prompt_lock: Mutex<()>,
    pending: AtomicBool,
    cancelled: AtomicBool,
}

impl TerminalApprover {
    /// 確認の入力待ちの最中か
    pub fn is_pending(&self) -> bool {
        self.pending.load(Ordering::SeqCst)
    }

    /// Ctrl+C で応答を止めたときに呼ぶ。入力待ちの確認は、何と答えても拒否になる
    pub fn cancel_pending(&self) {
        if self.is_pending() {
            self.cancelled.store(true, Ordering::SeqCst);
        }
    }

    /// `/clear` で「常に許可」を取り消す
    pub fn forget(&self) {
        self.always
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub fn always_allowed(&self) -> Vec<String> {
        let mut v: Vec<_> = self
            .always
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect();
        v.sort();
        v
    }

    fn decide(
        &self,
        request: &ApprovalRequest,
        input: &mut dyn BufRead,
        out: &mut dyn Write,
    ) -> bool {
        if self
            .always
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&request.tool)
        {
            let _ = writeln!(out, "✓ {}（常に許可）", request.summary);
            return true;
        }

        let _guard = self.prompt_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.cancelled.store(false, Ordering::SeqCst);
        self.pending.store(true, Ordering::SeqCst);
        let _ = write!(
            out,
            "? {}\n  実行しますか [y/N/a(このセッション中は常に許可)] ",
            request.summary
        );
        let _ = out.flush();

        let mut line = String::new();
        let read = input.read_line(&mut line);
        self.pending.store(false, Ordering::SeqCst);

        if read.is_err() || self.cancelled.swap(false, Ordering::SeqCst) {
            let _ = writeln!(out, "  → 中断したため実行しません");
            return false;
        }
        match parse_answer(&line) {
            Answer::Yes => true,
            Answer::Always => {
                self.always
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(request.tool.clone());
                true
            }
            Answer::No => {
                let _ = writeln!(out, "  → 実行しません");
                false
            }
        }
    }
}

impl Approver for TerminalApprover {
    fn approve(&self, request: &ApprovalRequest) -> bool {
        let mut out = io::stdout();
        if !io::stdin().is_terminal() {
            let _ = writeln!(out, "✗ {}（対話できないため実行しません）", request.summary);
            return false;
        }
        self.decide(request, &mut io::stdin().lock(), &mut out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(tool: &str) -> ApprovalRequest {
        ApprovalRequest {
            tool: tool.into(),
            summary: format!("{tool} a.txt"),
        }
    }

    fn ask(approver: &TerminalApprover, tool: &str, input: &str) -> (bool, String) {
        let mut out = Vec::new();
        let ok = approver.decide(&req(tool), &mut input.as_bytes(), &mut out);
        (ok, String::from_utf8(out).unwrap())
    }

    #[test]
    fn parses_answers_safely() {
        assert_eq!(parse_answer("y\n"), Answer::Yes);
        assert_eq!(parse_answer(" YES "), Answer::Yes);
        assert_eq!(parse_answer("a"), Answer::Always);
        assert_eq!(parse_answer("n"), Answer::No);
        assert_eq!(parse_answer(""), Answer::No, "Enter だけなら拒否");
        assert_eq!(parse_answer("yy"), Answer::No, "あいまいな入力は拒否");
    }

    #[test]
    fn yes_and_no() {
        let a = TerminalApprover::default();
        let (ok, out) = ask(&a, "write_file", "y\n");
        assert!(ok);
        assert!(out.starts_with("? write_file a.txt\n"), "{out}");
        assert!(!ask(&a, "write_file", "\n").0);
        assert!(!a.is_pending());
    }

    #[test]
    fn always_is_per_tool_and_can_be_forgotten() {
        let a = TerminalApprover::default();
        assert!(ask(&a, "edit_file", "a\n").0);
        // 2回目は聞かれない（入力が空でも許可）
        let (ok, out) = ask(&a, "edit_file", "");
        assert!(ok);
        assert!(out.contains("常に許可"), "{out}");
        // 他のツールは聞かれる
        assert!(!ask(&a, "bash", "\n").0);
        assert_eq!(a.always_allowed(), ["edit_file"]);

        a.forget();
        assert!(!ask(&a, "edit_file", "\n").0);
    }

    #[test]
    fn eof_means_no() {
        let a = TerminalApprover::default();
        assert!(!ask(&a, "bash", "").0);
    }

    #[test]
    fn cancelled_while_pending_means_no_even_if_yes() {
        struct CancelOnRead<'a>(&'a TerminalApprover, &'a [u8]);
        impl io::Read for CancelOnRead<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                // 入力待ちの最中に Ctrl+C が押され、そのあと y が入力された
                assert!(self.0.is_pending());
                self.0.cancel_pending();
                self.1.read(buf)
            }
        }
        let a = TerminalApprover::default();
        let mut input = io::BufReader::new(CancelOnRead(&a, b"y\n"));
        let mut out = Vec::new();
        assert!(!a.decide(&req("bash"), &mut input, &mut out));
        assert!(String::from_utf8(out).unwrap().contains("中断したため"));
        // 次の確認には影響しない
        assert!(ask(&a, "bash", "y\n").0);
    }

    #[test]
    fn cancel_without_pending_does_nothing() {
        let a = TerminalApprover::default();
        a.cancel_pending();
        assert!(ask(&a, "bash", "y\n").0);
    }
}
