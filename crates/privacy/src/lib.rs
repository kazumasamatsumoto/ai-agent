//! APIに送る前のマスク処理と、「送らないデータ」の型。
//!
//! - [`Masker`] … 実名 ⇔ 仮名（「エンジニアA」など）の置き換え。送る前に `mask`、戻ってきたら `unmask`
//! - [`StreamUnmasker`] … ストリーミングで少しずつ届く文字列を、仮名の途中で切らずに戻す
//! - [`Sensitive`] … JSON にすると必ず `"[非送信]"` になる型。単価など、AIに見せない値を入れる

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum MaskError {
    #[error("空の文字列は登録できません")]
    Empty,
    #[error("「{0}」はすでに登録されています")]
    Duplicate(String),
    #[error("「{alias}」と「{real}」の一方が他方を含んでいるため、置き換えが曖昧になります")]
    Overlap { real: String, alias: String },
}

/// 実名と仮名の対応表
#[derive(Debug, Default, Clone)]
pub struct Masker {
    /// (実名, 仮名)
    pairs: Vec<(String, String)>,
}

impl Masker {
    pub fn new() -> Self {
        Self::default()
    }

    /// 名前の一覧に、`prefix` + A, B, …, Z, AA, AB, … の仮名を順に割り当てる
    pub fn with_auto_aliases<'a>(
        prefix: &str,
        names: impl IntoIterator<Item = &'a str>,
    ) -> Result<Self, MaskError> {
        let mut masker = Self::new();
        for (i, name) in names.into_iter().enumerate() {
            masker.add(name, format!("{prefix}{}", alphabet_label(i)))?;
        }
        Ok(masker)
    }

    pub fn add(
        &mut self,
        real: impl Into<String>,
        alias: impl Into<String>,
    ) -> Result<(), MaskError> {
        let (real, alias) = (real.into(), alias.into());
        if real.is_empty() || alias.is_empty() {
            return Err(MaskError::Empty);
        }
        for (r, a) in &self.pairs {
            if *r == real {
                return Err(MaskError::Duplicate(real));
            }
            if *a == alias {
                return Err(MaskError::Duplicate(alias));
            }
        }
        // 仮名の中に実名が含まれる（またはその逆）と、置き換えの結果が曖昧になる
        let all_reals = self
            .pairs
            .iter()
            .map(|(r, _)| r.as_str())
            .chain([real.as_str()]);
        let all_aliases: Vec<&str> = self
            .pairs
            .iter()
            .map(|(_, a)| a.as_str())
            .chain([alias.as_str()])
            .collect();
        for r in all_reals {
            for a in &all_aliases {
                if r.contains(a) || a.contains(r) {
                    return Err(MaskError::Overlap {
                        real: r.to_string(),
                        alias: a.to_string(),
                    });
                }
            }
        }
        self.pairs.push((real, alias));
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }

    pub fn aliases(&self) -> impl Iterator<Item = &str> {
        self.pairs.iter().map(|(_, a)| a.as_str())
    }

    /// 実名 → 仮名（APIに送る前）
    pub fn mask(&self, text: &str) -> String {
        replace_all(
            text,
            self.pairs.iter().map(|(r, a)| (r.as_str(), a.as_str())),
        )
    }

    /// 仮名 → 実名（AIから受け取ったあと）
    pub fn unmask(&self, text: &str) -> String {
        replace_all(
            text,
            self.pairs.iter().map(|(r, a)| (a.as_str(), r.as_str())),
        )
    }

    /// JSON の中の文字列（キーも値も）をすべて実名に戻す。AIが組み立てたツール入力に使う
    pub fn unmask_json(&self, value: Value) -> Value {
        map_json_strings(value, &|s| self.unmask(s))
    }

    /// JSON の中の文字列をすべて仮名にする
    pub fn mask_json(&self, value: Value) -> Value {
        map_json_strings(value, &|s| self.mask(s))
    }
}

impl AsRef<Masker> for Masker {
    fn as_ref(&self) -> &Masker {
        self
    }
}

/// 0 → A, 25 → Z, 26 → AA, 27 → AB …
fn alphabet_label(mut i: usize) -> String {
    let mut label = Vec::new();
    loop {
        label.push(b'A' + (i % 26) as u8);
        if i < 26 {
            break;
        }
        i = i / 26 - 1;
    }
    label.reverse();
    String::from_utf8(label).expect("ASCII")
}

/// 先頭から1回だけ走査して置き換える。各位置では一番長く一致するものを優先する。
/// （順番に `str::replace` を重ねると、置き換えた結果をさらに置き換えてしまうことがある）
fn replace_all<'a>(text: &str, pairs: impl Iterator<Item = (&'a str, &'a str)>) -> String {
    let mut pairs: Vec<(&str, &str)> = pairs.collect();
    if pairs.is_empty() {
        return text.to_string();
    }
    pairs.sort_by_key(|(from, _)| std::cmp::Reverse(from.len()));

    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    'outer: while !rest.is_empty() {
        for (from, to) in &pairs {
            if let Some(after) = rest.strip_prefix(from) {
                out.push_str(to);
                rest = after;
                continue 'outer;
            }
        }
        let ch = rest.chars().next().expect("rest は空でない");
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    out
}

fn map_json_strings(value: Value, f: &dyn Fn(&str) -> String) -> Value {
    match value {
        Value::String(s) => Value::String(f(&s)),
        Value::Array(items) => {
            Value::Array(items.into_iter().map(|v| map_json_strings(v, f)).collect())
        }
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, v)| (f(&k), map_json_strings(v, f)))
                .collect(),
        ),
        other => other,
    }
}

/// ストリーミングで届く文字列を、仮名の途中で切らずに実名へ戻す。
///
/// 「エンジ」「ニアAさん」のように仮名が2回に分かれて届いても、正しく「山田さん」に戻す。
///
/// `&Masker` でも `Arc<Masker>` でも受け取れる（`AsRef<Masker>` を実装していればよい）。
pub struct StreamUnmasker<M: AsRef<Masker>> {
    masker: M,
    pending: String,
}

impl<M: AsRef<Masker>> StreamUnmasker<M> {
    pub fn new(masker: M) -> Self {
        Self {
            masker,
            pending: String::new(),
        }
    }

    /// 届いた断片を渡すと、表示してよい部分を返す
    pub fn push(&mut self, chunk: &str) -> String {
        self.pending.push_str(chunk);
        let hold = self.held_suffix_len();
        let split = self.pending.len() - hold;
        let ready = self.masker.as_ref().unmask(&self.pending[..split]);
        self.pending.drain(..split);
        ready
    }

    /// 最後に残っている部分を返す
    pub fn finish(&mut self) -> String {
        let rest = self.masker.as_ref().unmask(&self.pending);
        self.pending.clear();
        rest
    }

    /// 末尾のうち、どれかの仮名の「途中まで」に一致している部分のバイト長
    fn held_suffix_len(&self) -> usize {
        let mut best = 0;
        for alias in self.masker.as_ref().aliases() {
            for (idx, _) in alias.char_indices().skip(1) {
                let prefix = &alias[..idx];
                if prefix.len() > best && self.pending.ends_with(prefix) {
                    best = prefix.len();
                }
            }
        }
        best
    }
}

/// AIに送らない値。JSON にすると必ず `"[非送信]"` になる。
///
/// 値を使うときは [`Sensitive::expose`] で明示的に取り出す（ローカルでの表示に使う）。
#[derive(Clone, PartialEq, Eq)]
pub struct Sensitive<T>(T);

pub const REDACTED: &str = "[非送信]";

impl<T> Sensitive<T> {
    pub fn new(value: T) -> Self {
        Self(value)
    }

    pub fn expose(&self) -> &T {
        &self.0
    }
}

impl<T> Serialize for Sensitive<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(REDACTED)
    }
}

/// ローカルのファイルから読むときは、普通の値として読む
impl<'de, T: Deserialize<'de>> Deserialize<'de> for Sensitive<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::deserialize(deserializer).map(Sensitive)
    }
}

/// `{:?}` でログに出しても値が漏れないようにする
impl<T> fmt::Debug for Sensitive<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn masker() -> Masker {
        let mut m = Masker::new();
        m.add("山田太郎", "エンジニアA").unwrap();
        m.add("山田", "エンジニアB").unwrap();
        m.add("株式会社サンプル", "顧客X").unwrap();
        m
    }

    #[test]
    fn mask_and_unmask_round_trip() {
        let m = masker();
        let original = "山田太郎さんと山田さんは株式会社サンプルの案件に参画中";
        let masked = m.mask(original);
        assert_eq!(
            masked,
            "エンジニアAさんとエンジニアBさんは顧客Xの案件に参画中"
        );
        assert!(!masked.contains("山田"));
        assert_eq!(m.unmask(&masked), original);
    }

    #[test]
    fn longest_match_wins() {
        // 「山田」が先に置き換わって「エンジニアB太郎」にならないこと
        assert_eq!(masker().mask("山田太郎"), "エンジニアA");
    }

    #[test]
    fn unmask_prefers_longer_alias() {
        // 仮名「エンジニアA」と「エンジニアAB」が両方あるとき、長いほうを先に戻す
        let names: Vec<String> = (0..28).map(|i| format!("社員{i:02}")).collect();
        let m = Masker::with_auto_aliases("エンジニア", names.iter().map(String::as_str)).unwrap();
        assert_eq!(m.mask("社員27"), "エンジニアAB");
        assert_eq!(m.unmask("エンジニアABとエンジニアA"), "社員27と社員00");
    }

    #[test]
    fn rejects_empty_duplicate_and_overlap() {
        let mut m = Masker::new();
        assert_eq!(m.add("", "A"), Err(MaskError::Empty));
        m.add("佐藤", "エンジニアA").unwrap();
        assert_eq!(
            m.add("佐藤", "エンジニアC"),
            Err(MaskError::Duplicate("佐藤".into()))
        );
        assert_eq!(
            m.add("鈴木", "エンジニアA"),
            Err(MaskError::Duplicate("エンジニアA".into()))
        );
        // 実名「エンジニア」が仮名「エンジニアA」に含まれる
        assert!(matches!(
            m.add("エンジニア", "顧客Y"),
            Err(MaskError::Overlap { .. })
        ));
        // 仮名「佐藤さん」が実名「佐藤」を含む
        assert!(matches!(
            m.add("田中", "佐藤さん"),
            Err(MaskError::Overlap { .. })
        ));
    }

    #[test]
    fn auto_aliases() {
        let m = Masker::with_auto_aliases("エンジニア", ["佐藤", "鈴木"]).unwrap();
        assert_eq!(m.mask("鈴木と佐藤"), "エンジニアBとエンジニアA");
        assert_eq!(alphabet_label(0), "A");
        assert_eq!(alphabet_label(25), "Z");
        assert_eq!(alphabet_label(26), "AA");
        assert_eq!(alphabet_label(27), "AB");
        assert_eq!(alphabet_label(26 * 27), "AAA");
    }

    #[test]
    fn empty_masker_is_identity() {
        let m = Masker::new();
        assert_eq!(m.mask("山田"), "山田");
        assert_eq!(m.unmask("エンジニアA"), "エンジニアA");
    }

    #[test]
    fn unmask_json_recursively() {
        let m = masker();
        let input = json!({"name": "エンジニアA", "list": ["顧客X", 1, null], "nested": {"エンジニアB": true}});
        assert_eq!(
            m.unmask_json(input),
            json!({"name": "山田太郎", "list": ["株式会社サンプル", 1, null], "nested": {"山田": true}})
        );
    }

    #[test]
    fn stream_unmask_across_chunks() {
        let m = masker();
        let mut s = StreamUnmasker::new(&m);
        let mut out = String::new();
        for chunk in [
            "候補は",
            "エンジ",
            "ニア",
            "Aさん",
            "と顧",
            "客Xです",
            "。エンジ",
        ] {
            out.push_str(&s.push(chunk));
        }
        // 「エンジ」で終わっているので、まだ出さずに持っている
        assert_eq!(out, "候補は山田太郎さんと株式会社サンプルです。");
        out.push_str(&s.finish());
        assert_eq!(out, "候補は山田太郎さんと株式会社サンプルです。エンジ");
    }

    #[test]
    fn stream_unmask_emits_immediately_when_no_alias_prefix() {
        let m = masker();
        let mut s = StreamUnmasker::new(&m);
        assert_eq!(s.push("こんにちは"), "こんにちは");
        assert_eq!(s.finish(), "");
    }

    #[derive(Serialize, Deserialize, Debug)]
    struct Contract {
        engineer: String,
        price: Sensitive<u32>,
    }

    #[test]
    fn sensitive_never_serializes_its_value() {
        let c: Contract =
            serde_json::from_value(json!({"engineer": "E001", "price": 750000})).unwrap();
        assert_eq!(*c.price.expose(), 750000);
        let sent = serde_json::to_string(&c).unwrap();
        assert_eq!(sent, r#"{"engineer":"E001","price":"[非送信]"}"#);
        assert!(!sent.contains("750000"));
        assert!(!format!("{c:?}").contains("750000"));
    }
}
