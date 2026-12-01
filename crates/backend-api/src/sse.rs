//! Server-Sent Events（SSE）のパーサー。
//!
//! ストリーミングの応答は、次のような「空行で区切られたイベント」の連続として届く。
//!
//! ```text
//! event: content_block_delta
//! data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"こん"}}
//!
//! event: ping
//! data: {"type":"ping"}
//!
//! ```
//!
//! ネットワークからはバイト列が好きな位置で区切られて届く。行の途中や、
//! UTF-8 の1文字（日本語は3バイト）の途中で区切れることもあるので、
//! 改行が来るまでバイトのまま溜めてから文字列にする。

/// 1つのイベント
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    /// `event:` の値。省略されたら `"message"`
    pub event: String,
    /// `data:` の値。複数行あれば `\n` でつなぐ
    pub data: String,
}

#[derive(Debug, thiserror::Error)]
#[error("ストリームに UTF-8 として読めない行があります")]
pub struct InvalidUtf8;

#[derive(Debug, Default)]
pub struct SseParser {
    /// まだ改行が来ていないバイト列
    pending: Vec<u8>,
    event: Option<String>,
    data: Vec<String>,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// 届いたバイト列を渡す。完成したイベントを返す
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<SseEvent>, InvalidUtf8> {
        self.pending.extend_from_slice(bytes);
        let mut events = Vec::new();
        while let Some(pos) = self.pending.iter().position(|&b| b == b'\n') {
            // 改行までを取り出す（改行は捨てる）
            let mut line: Vec<u8> = self.pending.drain(..=pos).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            let line = String::from_utf8(line).map_err(|_| InvalidUtf8)?;
            if let Some(event) = self.line(&line) {
                events.push(event);
            }
        }
        Ok(events)
    }

    fn line(&mut self, line: &str) -> Option<SseEvent> {
        if line.is_empty() {
            // 空行 = イベントの区切り。data が1行もなければ何も起きない（仕様）
            let event = self.event.take();
            if self.data.is_empty() {
                return None;
            }
            return Some(SseEvent {
                event: event.unwrap_or_else(|| "message".into()),
                data: std::mem::take(&mut self.data).join("\n"),
            });
        }
        if line.starts_with(':') {
            return None; // コメント（接続維持用）
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "event" => self.event = Some(value.to_string()),
            "data" => self.data.push(value.to_string()),
            _ => {} // id, retry などは使わない
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_all(input: &str) -> Vec<SseEvent> {
        SseParser::new().push(input.as_bytes()).unwrap()
    }

    fn ev(event: &str, data: &str) -> SseEvent {
        SseEvent {
            event: event.into(),
            data: data.into(),
        }
    }

    #[test]
    fn parses_events_separated_by_blank_lines() {
        let events = parse_all("event: a\ndata: 1\n\nevent: b\ndata: 2\n\n");
        assert_eq!(events, [ev("a", "1"), ev("b", "2")]);
    }

    #[test]
    fn joins_multiline_data_and_defaults_event_name() {
        assert_eq!(
            parse_all("data: line1\ndata: line2\n\n"),
            [ev("message", "line1\nline2")]
        );
    }

    #[test]
    fn ignores_comments_unknown_fields_and_empty_events() {
        let events = parse_all(": keep-alive\n\nid: 7\nretry: 100\nevent: x\n\ndata: ok\n\n");
        // `event: x` だけで data のないイベントは捨てられ、次のイベントに持ち越さない
        assert_eq!(events, [ev("message", "ok")]);
    }

    #[test]
    fn handles_crlf_and_missing_space_after_colon() {
        assert_eq!(parse_all("event:a\r\ndata:{}\r\n\r\n"), [ev("a", "{}")]);
    }

    #[test]
    fn keeps_only_one_leading_space() {
        assert_eq!(parse_all("data:  x\n\n"), [ev("message", " x")]);
    }

    #[test]
    fn handles_chunks_split_anywhere_including_inside_utf8() {
        let input = "event: delta\ndata: {\"text\":\"日本語\"}\n\nevent: stop\ndata: {}\n\n";
        let bytes = input.as_bytes();
        // 1バイトずつ届いても、すべての区切り方で同じ結果になる
        for size in 1..=bytes.len() {
            let mut p = SseParser::new();
            let mut events = Vec::new();
            for chunk in bytes.chunks(size) {
                events.extend(p.push(chunk).unwrap());
            }
            assert_eq!(
                events,
                [ev("delta", "{\"text\":\"日本語\"}"), ev("stop", "{}")],
                "chunk size {size}"
            );
        }
    }

    #[test]
    fn incomplete_event_at_end_is_not_emitted() {
        let mut p = SseParser::new();
        assert!(p.push(b"event: a\ndata: 1\n").unwrap().is_empty());
        assert!(p.push(b"data: 2").unwrap().is_empty());
    }

    #[test]
    fn invalid_utf8_is_an_error() {
        assert!(SseParser::new().push(b"data: \xff\n\n").is_err());
    }
}
