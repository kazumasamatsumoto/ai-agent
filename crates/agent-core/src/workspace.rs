//! 作業場所（エージェントを起動したフォルダ）の外に出ないためのパス解決。
//!
//! ファイルを扱うツールは、受け取ったパスを必ず [`Workspace::resolve`] に通してから使う。

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum WorkspaceError {
    #[error("作業フォルダの外のパスは扱えません: {0}")]
    Outside(String),
    #[error("パスを解決できません: {path} ({source})")]
    Io {
        path: String,
        #[source]
        source: io::Error,
    },
}

#[derive(Debug, Clone)]
pub struct Workspace {
    /// シンボリックリンクを解決済みの絶対パス（macOS の /tmp → /private/tmp なども解決済み）
    root: PathBuf,
}

impl Workspace {
    pub fn new(root: impl AsRef<Path>) -> Result<Self, WorkspaceError> {
        let root = root.as_ref();
        let root = root.canonicalize().map_err(|source| WorkspaceError::Io {
            path: root.display().to_string(),
            source,
        })?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// ユーザーやAIが指定したパスを、作業フォルダ内の絶対パスに変換する。
    ///
    /// - 相対パスは作業フォルダからの相対として扱う
    /// - `..` で外に出るパス、外を指すシンボリックリンクを経由するパスは拒否する
    /// - まだ存在しないパス（これから作るファイル）も、存在する一番深い親までを検証して許可する
    pub fn resolve(&self, input: &str) -> Result<PathBuf, WorkspaceError> {
        let outside = || WorkspaceError::Outside(input.to_string());

        let given = Path::new(input);
        let joined = if given.is_absolute() {
            given.to_path_buf()
        } else {
            self.root.join(given)
        };

        // 1. `.` と `..` を文字列の上で畳み込む
        let mut normalized = PathBuf::new();
        for component in joined.components() {
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    if !normalized.pop() {
                        return Err(outside());
                    }
                }
                other => normalized.push(other.as_os_str()),
            }
        }

        // 2. 実在する一番深い祖先を探す。
        //    exists() はリンク先をたどるので、リンク切れのシンボリックリンクを「存在しない」と
        //    誤判定してしまう。symlink_metadata() でリンクそのものの有無を見る。
        let mut existing = normalized.as_path();
        let mut missing: Vec<&std::ffi::OsStr> = Vec::new();
        while fs::symlink_metadata(existing).is_err() {
            match (existing.parent(), existing.file_name()) {
                (Some(parent), Some(name)) => {
                    missing.push(name);
                    existing = parent;
                }
                _ => return Err(outside()),
            }
        }

        // 3. 実在部分のシンボリックリンクを解決し、作業フォルダの中かを確かめる
        let mut resolved = existing
            .canonicalize()
            .map_err(|source| WorkspaceError::Io {
                path: input.to_string(),
                source,
            })?;
        if !resolved.starts_with(&self.root) {
            return Err(outside());
        }

        // 4. まだ存在しない部分をつなぐ（存在しないのでリンクは含まれない）
        for name in missing.into_iter().rev() {
            resolved.push(name);
        }
        Ok(resolved)
    }

    /// 表示用に、作業フォルダからの相対パスにする
    pub fn display(&self, path: &Path) -> String {
        match path.strip_prefix(&self.root) {
            Ok(rel) if rel.as_os_str().is_empty() => ".".to_string(),
            Ok(rel) => rel.display().to_string(),
            Err(_) => path.display().to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn setup() -> (tempfile::TempDir, tempfile::TempDir, Workspace) {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("sub")).unwrap();
        fs::write(root.path().join("sub/a.txt"), "a").unwrap();
        fs::write(outside.path().join("secret.txt"), "secret").unwrap();
        let ws = Workspace::new(root.path()).unwrap();
        (root, outside, ws)
    }

    #[test]
    fn resolves_existing_relative_path() {
        let (_r, _o, ws) = setup();
        let p = ws.resolve("sub/a.txt").unwrap();
        assert_eq!(p, ws.root().join("sub/a.txt"));
        assert_eq!(ws.display(&p), "sub/a.txt");
    }

    #[test]
    fn dot_is_root() {
        let (_r, _o, ws) = setup();
        assert_eq!(ws.resolve(".").unwrap(), ws.root());
        assert_eq!(ws.display(ws.root()), ".");
    }

    #[test]
    fn allows_parent_dir_that_stays_inside() {
        let (_r, _o, ws) = setup();
        assert_eq!(
            ws.resolve("sub/../sub/a.txt").unwrap(),
            ws.root().join("sub/a.txt")
        );
    }

    #[test]
    fn rejects_parent_dir_escape() {
        let (_r, _o, ws) = setup();
        assert!(matches!(
            ws.resolve("../x"),
            Err(WorkspaceError::Outside(_))
        ));
        assert!(matches!(
            ws.resolve("sub/../../x"),
            Err(WorkspaceError::Outside(_))
        ));
    }

    #[test]
    fn rejects_absolute_path_outside() {
        let (_r, outside, ws) = setup();
        let target = outside.path().join("secret.txt");
        assert!(matches!(
            ws.resolve(target.to_str().unwrap()),
            Err(WorkspaceError::Outside(_))
        ));
        assert!(matches!(
            ws.resolve("/etc/passwd"),
            Err(WorkspaceError::Outside(_))
        ));
    }

    #[test]
    fn allows_absolute_path_inside() {
        let (_r, _o, ws) = setup();
        let abs = ws.root().join("sub/a.txt");
        assert_eq!(ws.resolve(abs.to_str().unwrap()).unwrap(), abs);
    }

    #[test]
    fn allows_new_file_in_new_directory() {
        let (_r, _o, ws) = setup();
        let p = ws.resolve("new/dir/file.txt").unwrap();
        assert_eq!(p, ws.root().join("new/dir/file.txt"));
    }

    #[test]
    fn rejects_symlink_pointing_outside() {
        let (root, outside, ws) = setup();
        symlink(outside.path(), root.path().join("link")).unwrap();
        assert!(matches!(
            ws.resolve("link/secret.txt"),
            Err(WorkspaceError::Outside(_))
        ));
        // リンク経由で新しいファイルを作ることもできない
        assert!(matches!(
            ws.resolve("link/new.txt"),
            Err(WorkspaceError::Outside(_))
        ));
    }

    #[test]
    fn rejects_dangling_symlink_pointing_outside() {
        let (root, outside, ws) = setup();
        // リンク先がまだ存在しない（書き込むと外にファイルができてしまう）
        symlink(
            outside.path().join("not-yet.txt"),
            root.path().join("dangling"),
        )
        .unwrap();
        assert!(ws.resolve("dangling").is_err());
    }

    #[test]
    fn allows_symlink_pointing_inside() {
        let (root, _o, ws) = setup();
        symlink(root.path().join("sub"), root.path().join("sublink")).unwrap();
        assert_eq!(
            ws.resolve("sublink/a.txt").unwrap(),
            ws.root().join("sub/a.txt")
        );
    }
}
