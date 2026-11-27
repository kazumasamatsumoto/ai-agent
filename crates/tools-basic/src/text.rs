//! テキストの共通処理

/// 文字数で切り詰める（UTF-8 の文字の途中では切らない）
pub fn truncate_chars(s: &str, max: usize) -> (&str, bool) {
    match s.char_indices().nth(max) {
        Some((idx, _)) => (&s[..idx], true),
        None => (s, false),
    }
}

/// 先頭 8KB に NUL バイトがあればバイナリとみなす（git と同じ考え方）
pub fn looks_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8192).any(|&b| b == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_on_char_boundary() {
        assert_eq!(truncate_chars("あいうえお", 3), ("あいう", true));
        assert_eq!(truncate_chars("あい", 3), ("あい", false));
        assert_eq!(truncate_chars("", 3), ("", false));
    }

    #[test]
    fn detects_binary() {
        assert!(looks_binary(b"abc\0def"));
        assert!(!looks_binary("日本語".as_bytes()));
    }
}
