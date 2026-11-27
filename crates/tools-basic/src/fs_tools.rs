//! ファイルの読み書きツール

use std::fs;

use agent_core::{Permission, Tool, ToolError, Workspace};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::text::{looks_binary, truncate_chars};

const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
const DEFAULT_READ_LINES: usize = 2000;
const MAX_LINE_CHARS: usize = 2000;
const MAX_DIR_ENTRIES: usize = 1000;

fn read_text(ws: &Workspace, path: &str) -> Result<String, ToolError> {
    let resolved = ws.resolve(path)?;
    let meta = fs::metadata(&resolved)?;
    if meta.is_dir() {
        return Err(ToolError::Failed(format!(
            "{path} はディレクトリです。list_dir を使ってください"
        )));
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(ToolError::Failed(format!(
            "{path} は大きすぎます（{} bytes、上限 {MAX_FILE_BYTES} bytes）",
            meta.len()
        )));
    }
    let bytes = fs::read(&resolved)?;
    if looks_binary(&bytes) {
        return Err(ToolError::Failed(format!(
            "{path} はバイナリファイルのため読めません"
        )));
    }
    String::from_utf8(bytes)
        .map_err(|_| ToolError::Failed(format!("{path} は UTF-8 のテキストではありません")))
}

// ---------------------------------------------------------------- read_file

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadFileInput {
    /// 読むファイルのパス（作業フォルダからの相対パス）
    pub path: String,
    /// 読み始める行番号（1始まり）。省略時は1
    #[serde(default)]
    pub offset: Option<usize>,
    /// 読む行数。省略時は2000
    #[serde(default)]
    pub limit: Option<usize>,
}

pub struct ReadFile {
    ws: Workspace,
}

impl ReadFile {
    pub fn new(ws: Workspace) -> Self {
        Self { ws }
    }
}

impl Tool for ReadFile {
    type Input = ReadFileInput;
    const NAME: &'static str = "read_file";
    const DESCRIPTION: &'static str =
        "テキストファイルを行番号付きで読む。長いファイルは offset と limit で範囲を指定する。";
    const PERMISSION: Permission = Permission::ReadOnly;

    fn summary(&self, input: &ReadFileInput) -> String {
        format!("read_file {}", input.path)
    }

    fn call(&self, input: ReadFileInput) -> Result<String, ToolError> {
        let text = read_text(&self.ws, &input.path)?;
        let total = text.lines().count();
        let start = input.offset.unwrap_or(1).max(1);
        let limit = input.limit.unwrap_or(DEFAULT_READ_LINES).max(1);

        if total == 0 {
            return Ok("（空のファイルです）".to_string());
        }
        if start > total {
            return Err(ToolError::Failed(format!(
                "offset {start} がファイルの行数 {total} を超えています"
            )));
        }

        let mut out = String::new();
        let mut end = start - 1;
        for (i, line) in text.lines().enumerate().skip(start - 1).take(limit) {
            let (line, cut) = truncate_chars(line, MAX_LINE_CHARS);
            out.push_str(&format!(
                "{:>6}\t{}{}\n",
                i + 1,
                line,
                if cut { "…（以下省略）" } else { "" }
            ));
            end = i + 1;
        }
        if start > 1 || end < total {
            out.push_str(&format!("（全{total}行のうち {start}〜{end} 行目）\n"));
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------- list_dir

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListDirInput {
    /// 一覧を出すディレクトリ。省略時は作業フォルダ
    #[serde(default)]
    pub path: Option<String>,
}

pub struct ListDir {
    ws: Workspace,
}

impl ListDir {
    pub fn new(ws: Workspace) -> Self {
        Self { ws }
    }
}

impl Tool for ListDir {
    type Input = ListDirInput;
    const NAME: &'static str = "list_dir";
    const DESCRIPTION: &'static str =
        "ディレクトリの中身を一覧にする（サブディレクトリは末尾に / を付ける）。";
    const PERMISSION: Permission = Permission::ReadOnly;

    fn summary(&self, input: &ListDirInput) -> String {
        format!("list_dir {}", input.path.as_deref().unwrap_or("."))
    }

    fn call(&self, input: ListDirInput) -> Result<String, ToolError> {
        let path = input.path.as_deref().unwrap_or(".");
        let resolved = self.ws.resolve(path)?;
        if !resolved.is_dir() {
            return Err(ToolError::Failed(format!(
                "{path} はディレクトリではありません"
            )));
        }

        let mut names: Vec<String> = fs::read_dir(&resolved)?
            .filter_map(Result::ok)
            .map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                if is_dir { format!("{name}/") } else { name }
            })
            .collect();
        names.sort();

        if names.is_empty() {
            return Ok("（空のディレクトリです）".to_string());
        }
        let total = names.len();
        let mut out = names
            .into_iter()
            .take(MAX_DIR_ENTRIES)
            .collect::<Vec<_>>()
            .join("\n");
        if total > MAX_DIR_ENTRIES {
            out.push_str(&format!("\n（全{total}件のうち先頭 {MAX_DIR_ENTRIES} 件）"));
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------- write_file

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteFileInput {
    /// 書き込むファイルのパス。親ディレクトリがなければ作る
    pub path: String,
    /// ファイルの内容（全体を置き換える）
    pub content: String,
}

pub struct WriteFile {
    ws: Workspace,
}

impl WriteFile {
    pub fn new(ws: Workspace) -> Self {
        Self { ws }
    }
}

impl Tool for WriteFile {
    type Input = WriteFileInput;
    const NAME: &'static str = "write_file";
    const DESCRIPTION: &'static str = "ファイルを新規作成するか、内容全体を置き換える。既存ファイルの一部だけを変えるときは edit_file を使う。";
    const PERMISSION: Permission = Permission::RequiresApproval;

    fn summary(&self, input: &WriteFileInput) -> String {
        let exists = self
            .ws
            .resolve(&input.path)
            .map(|p| p.exists())
            .unwrap_or(false);
        let kind = if exists { "上書き" } else { "新規作成" };
        format!(
            "write_file {}（{kind}、{}行）",
            input.path,
            input.content.lines().count()
        )
    }

    fn call(&self, input: WriteFileInput) -> Result<String, ToolError> {
        let resolved = self.ws.resolve(&input.path)?;
        if resolved.is_dir() {
            return Err(ToolError::Failed(format!(
                "{} はディレクトリです",
                input.path
            )));
        }
        if let Some(parent) = resolved.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&resolved, &input.content)?;
        Ok(format!(
            "{} に書き込みました（{} bytes）",
            input.path,
            input.content.len()
        ))
    }
}

// ---------------------------------------------------------------- edit_file

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EditFileInput {
    /// 編集するファイルのパス
    pub path: String,
    /// 置き換える元の文字列。ファイル内でちょうど1箇所だけ一致する必要がある
    pub old_string: String,
    /// 置き換え後の文字列
    pub new_string: String,
}

pub struct EditFile {
    ws: Workspace,
}

impl EditFile {
    pub fn new(ws: Workspace) -> Self {
        Self { ws }
    }
}

impl Tool for EditFile {
    type Input = EditFileInput;
    const NAME: &'static str = "edit_file";
    const DESCRIPTION: &'static str = "既存ファイルの一部を置き換える。old_string はファイル内でちょうど1箇所だけ一致する必要がある（複数あるときは前後の行を含めて一意にする）。";
    const PERMISSION: Permission = Permission::RequiresApproval;

    fn summary(&self, input: &EditFileInput) -> String {
        format!(
            "edit_file {}（{}行 → {}行）",
            input.path,
            input.old_string.lines().count(),
            input.new_string.lines().count()
        )
    }

    fn call(&self, input: EditFileInput) -> Result<String, ToolError> {
        if input.old_string.is_empty() {
            return Err(ToolError::Failed("old_string が空です".to_string()));
        }
        if input.old_string == input.new_string {
            return Err(ToolError::Failed(
                "old_string と new_string が同じです".to_string(),
            ));
        }
        let text = read_text(&self.ws, &input.path)?;
        match text.matches(&input.old_string).count() {
            0 => Err(ToolError::Failed(format!(
                "{} に old_string が見つかりません。read_file で現在の内容を確認してください",
                input.path
            ))),
            1 => {
                let updated = text.replacen(&input.old_string, &input.new_string, 1);
                fs::write(self.ws.resolve(&input.path)?, updated)?;
                Ok(format!("{} を編集しました", input.path))
            }
            n => Err(ToolError::Failed(format!(
                "{} に old_string が {n} 箇所あります。前後の行を含めて1箇所に絞ってください",
                input.path
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, Workspace) {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        let ws = Workspace::new(dir.path()).unwrap();
        (dir, ws)
    }

    fn read(
        ws: &Workspace,
        path: &str,
        offset: Option<usize>,
        limit: Option<usize>,
    ) -> Result<String, ToolError> {
        ReadFile::new(ws.clone()).call(ReadFileInput {
            path: path.into(),
            offset,
            limit,
        })
    }

    #[test]
    fn read_file_numbers_lines() {
        let (_d, ws) = setup();
        assert_eq!(
            read(&ws, "a.txt", None, None).unwrap(),
            "     1\tone\n     2\ttwo\n     3\tthree\n"
        );
    }

    #[test]
    fn read_file_range() {
        let (_d, ws) = setup();
        let out = read(&ws, "a.txt", Some(2), Some(1)).unwrap();
        assert_eq!(out, "     2\ttwo\n（全3行のうち 2〜2 行目）\n");
    }

    #[test]
    fn read_file_offset_past_end() {
        let (_d, ws) = setup();
        assert!(matches!(
            read(&ws, "a.txt", Some(10), None),
            Err(ToolError::Failed(_))
        ));
    }

    #[test]
    fn read_file_rejects_binary_and_directory_and_outside() {
        let (d, ws) = setup();
        fs::write(d.path().join("bin"), b"\x00\x01\x02").unwrap();
        assert!(matches!(
            read(&ws, "bin", None, None),
            Err(ToolError::Failed(_))
        ));
        assert!(matches!(
            read(&ws, "sub", None, None),
            Err(ToolError::Failed(_))
        ));
        assert!(matches!(
            read(&ws, "../x", None, None),
            Err(ToolError::Workspace(_))
        ));
    }

    #[test]
    fn read_file_missing_is_io_error() {
        let (_d, ws) = setup();
        assert!(matches!(
            read(&ws, "nope.txt", None, None),
            Err(ToolError::Io(_))
        ));
    }

    #[test]
    fn list_dir_sorted_with_dir_marker() {
        let (_d, ws) = setup();
        let out = ListDir::new(ws).call(ListDirInput { path: None }).unwrap();
        assert_eq!(out, "a.txt\nsub/");
    }

    #[test]
    fn list_dir_rejects_outside() {
        let (_d, ws) = setup();
        let err = ListDir::new(ws)
            .call(ListDirInput {
                path: Some("..".into()),
            })
            .err()
            .unwrap();
        assert!(matches!(err, ToolError::Workspace(_)));
    }

    #[test]
    fn write_file_creates_parent_dirs() {
        let (d, ws) = setup();
        let tool = WriteFile::new(ws);
        let input = WriteFileInput {
            path: "new/dir/b.txt".into(),
            content: "hi".into(),
        };
        assert_eq!(
            tool.summary(&input),
            "write_file new/dir/b.txt（新規作成、1行）"
        );
        tool.call(input).unwrap();
        assert_eq!(
            fs::read_to_string(d.path().join("new/dir/b.txt")).unwrap(),
            "hi"
        );
    }

    #[test]
    fn write_file_summary_marks_overwrite() {
        let (_d, ws) = setup();
        let input = WriteFileInput {
            path: "a.txt".into(),
            content: "x".into(),
        };
        assert_eq!(
            WriteFile::new(ws).summary(&input),
            "write_file a.txt（上書き、1行）"
        );
    }

    #[test]
    fn write_file_rejects_outside() {
        let (_d, ws) = setup();
        let err = WriteFile::new(ws)
            .call(WriteFileInput {
                path: "../evil.txt".into(),
                content: "x".into(),
            })
            .err()
            .unwrap();
        assert!(matches!(err, ToolError::Workspace(_)));
    }

    fn edit(ws: &Workspace, old: &str, new: &str) -> Result<String, ToolError> {
        EditFile::new(ws.clone()).call(EditFileInput {
            path: "a.txt".into(),
            old_string: old.into(),
            new_string: new.into(),
        })
    }

    #[test]
    fn edit_file_replaces_unique_match() {
        let (d, ws) = setup();
        edit(&ws, "two", "2").unwrap();
        assert_eq!(
            fs::read_to_string(d.path().join("a.txt")).unwrap(),
            "one\n2\nthree\n"
        );
    }

    #[test]
    fn edit_file_rejects_missing_and_ambiguous_and_noop() {
        let (d, ws) = setup();
        assert!(matches!(edit(&ws, "four", "4"), Err(ToolError::Failed(_))));
        // "e" は one / three に含まれる → 一意でない
        assert!(matches!(edit(&ws, "e", "E"), Err(ToolError::Failed(_))));
        assert!(matches!(edit(&ws, "", "x"), Err(ToolError::Failed(_))));
        assert!(matches!(edit(&ws, "two", "two"), Err(ToolError::Failed(_))));
        // 失敗したときはファイルが変わっていない
        assert_eq!(
            fs::read_to_string(d.path().join("a.txt")).unwrap(),
            "one\ntwo\nthree\n"
        );
    }
}
