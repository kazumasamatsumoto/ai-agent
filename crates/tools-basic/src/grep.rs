//! 正規表現でファイルの中身を検索するツール

use std::fs;

use agent_core::{Permission, Tool, ToolError, Workspace};
use ignore::WalkBuilder;
use regex::RegexBuilder;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::text::{looks_binary, truncate_chars};

const MAX_MATCHES: usize = 200;
const MAX_FILE_BYTES: u64 = 1024 * 1024;
const MAX_LINE_CHARS: usize = 300;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GrepInput {
    /// 検索する正規表現（Rust の regex 構文）
    pub pattern: String,
    /// 検索するファイルまたはディレクトリ。省略時は作業フォルダ全体
    #[serde(default)]
    pub path: Option<String>,
    /// true なら大文字・小文字を区別しない
    #[serde(default)]
    pub case_insensitive: bool,
}

pub struct Grep {
    ws: Workspace,
}

impl Grep {
    pub fn new(ws: Workspace) -> Self {
        Self { ws }
    }
}

impl Tool for Grep {
    type Input = GrepInput;
    const NAME: &'static str = "grep";
    const DESCRIPTION: &'static str = "正規表現でファイルの中身を検索し、「パス:行番号: 行」の形で返す。.gitignore に書かれたファイルと隠しファイルは対象外。";
    const PERMISSION: Permission = Permission::ReadOnly;

    fn summary(&self, input: &GrepInput) -> String {
        format!(
            "grep {:?} {}",
            input.pattern,
            input.path.as_deref().unwrap_or(".")
        )
    }

    fn call(&self, input: GrepInput) -> Result<String, ToolError> {
        let re = RegexBuilder::new(&input.pattern)
            .case_insensitive(input.case_insensitive)
            .build()
            .map_err(|e| ToolError::InvalidInput(format!("正規表現が不正です: {e}")))?;
        let root = self.ws.resolve(input.path.as_deref().unwrap_or("."))?;

        let walker = WalkBuilder::new(&root)
            .require_git(false) // git リポジトリでなくても .gitignore を守る
            .follow_links(false) // リンクをたどって作業フォルダの外に出ない
            .build();

        let mut hits = Vec::new();
        let mut truncated = false;
        'files: for entry in walker.filter_map(Result::ok) {
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let path = entry.path();
            if entry
                .metadata()
                .map(|m| m.len() > MAX_FILE_BYTES)
                .unwrap_or(true)
            {
                continue;
            }
            let Ok(bytes) = fs::read(path) else { continue };
            if looks_binary(&bytes) {
                continue;
            }
            let Ok(text) = String::from_utf8(bytes) else {
                continue;
            };

            for (i, line) in text.lines().enumerate() {
                if re.is_match(line) {
                    if hits.len() == MAX_MATCHES {
                        truncated = true;
                        break 'files;
                    }
                    let (line, _) = truncate_chars(line.trim_end(), MAX_LINE_CHARS);
                    hits.push(format!("{}:{}: {}", self.ws.display(path), i + 1, line));
                }
            }
        }

        if hits.is_empty() {
            return Ok("一致する行はありません".to_string());
        }
        hits.sort(); // ファイルの走査順に左右されない出力にする
        let mut out = hits.join("\n");
        if truncated {
            out.push_str(&format!(
                "\n（{MAX_MATCHES}件で打ち切りました。pattern か path を絞ってください）"
            ));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, Grep) {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::create_dir_all(p.join("src")).unwrap();
        fs::create_dir_all(p.join("target")).unwrap();
        fs::write(
            p.join("src/main.rs"),
            "fn main() {\n    println!(\"Hello\");\n}\n",
        )
        .unwrap();
        fs::write(p.join("src/lib.rs"), "pub fn hello() {}\n").unwrap();
        fs::write(p.join("target/out.rs"), "fn hello_built() {}\n").unwrap();
        fs::write(p.join(".gitignore"), "target/\n").unwrap();
        fs::write(p.join("bin.dat"), b"hello\0world").unwrap();
        let ws = Workspace::new(p).unwrap();
        (dir, Grep::new(ws))
    }

    fn grep(tool: &Grep, pattern: &str, path: Option<&str>, ci: bool) -> Result<String, ToolError> {
        tool.call(GrepInput {
            pattern: pattern.into(),
            path: path.map(Into::into),
            case_insensitive: ci,
        })
    }

    #[test]
    fn finds_matches_and_respects_gitignore_and_skips_binary() {
        let (_d, tool) = setup();
        assert_eq!(
            grep(&tool, "hello", None, false).unwrap(),
            "src/lib.rs:1: pub fn hello() {}"
        );
    }

    #[test]
    fn case_insensitive() {
        let (_d, tool) = setup();
        assert_eq!(
            grep(&tool, "hello", Some("src"), true).unwrap(),
            "src/lib.rs:1: pub fn hello() {}\nsrc/main.rs:2:     println!(\"Hello\");"
        );
    }

    #[test]
    fn no_match_and_invalid_regex() {
        let (_d, tool) = setup();
        assert_eq!(
            grep(&tool, "zzz", None, false).unwrap(),
            "一致する行はありません"
        );
        assert!(matches!(
            grep(&tool, "(", None, false),
            Err(ToolError::InvalidInput(_))
        ));
    }

    #[test]
    fn rejects_outside_path() {
        let (_d, tool) = setup();
        assert!(matches!(
            grep(&tool, "x", Some(".."), false),
            Err(ToolError::Workspace(_))
        ));
    }

    #[test]
    fn caps_number_of_matches() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("many.txt"), "x\n".repeat(MAX_MATCHES + 10)).unwrap();
        let tool = Grep::new(Workspace::new(dir.path()).unwrap());
        let out = grep(&tool, "x", None, false).unwrap();
        assert_eq!(out.lines().count(), MAX_MATCHES + 1);
        assert!(out.ends_with("pattern か path を絞ってください）"));
    }
}
