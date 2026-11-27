//! 通常モードで使う汎用ツール。
//!
//! - 読み取り（確認なし）: `read_file` / `list_dir` / `grep`
//! - 書き込み・実行（毎回確認）: `write_file` / `edit_file` / `bash`
//!
//! 業務モードではこれらを登録しない。生のファイルを読めると、マスクや「送らないデータ」の
//! 仕組みを迂回できてしまうため。

mod bash;
mod fs_tools;
mod grep;
mod text;

pub use bash::Bash;
pub use fs_tools::{EditFile, ListDir, ReadFile, WriteFile};
pub use grep::Grep;

use agent_core::{ToolRegistry, Workspace};

/// 汎用ツールをすべて登録する
pub fn register_all(registry: &mut ToolRegistry, ws: &Workspace) {
    registry
        .register(ReadFile::new(ws.clone()))
        .register(ListDir::new(ws.clone()))
        .register(Grep::new(ws.clone()))
        .register(WriteFile::new(ws.clone()))
        .register(EditFile::new(ws.clone()))
        .register(Bash::new(ws.clone()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::Permission;

    #[test]
    fn registers_six_tools_with_expected_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::new(dir.path()).unwrap();
        let mut reg = ToolRegistry::new();
        register_all(&mut reg, &ws);

        let perm = |name| reg.get(name).unwrap().permission();
        assert_eq!(reg.len(), 6);
        assert_eq!(perm("read_file"), Permission::ReadOnly);
        assert_eq!(perm("list_dir"), Permission::ReadOnly);
        assert_eq!(perm("grep"), Permission::ReadOnly);
        assert_eq!(perm("write_file"), Permission::RequiresApproval);
        assert_eq!(perm("edit_file"), Permission::RequiresApproval);
        assert_eq!(perm("bash"), Permission::RequiresApproval);

        for def in reg.definitions() {
            assert_eq!(def["input_schema"]["type"], "object", "{}", def["name"]);
        }
    }
}
