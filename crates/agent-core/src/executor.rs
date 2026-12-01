//! AIから届いたツール呼び出しを、安全策を通して実行する。
//!
//! どのバックエンド（MCP 経由の Claude Code、自前ループの API 版）でも、ツールは必ずここを通る。
//!
//! 1. AIが書いた入力の仮名を実名に戻す
//! 2. 入力を検証する（[`DynTool::prepare`](crate::DynTool::prepare)）
//! 3. 確認が必要なツールなら、ユーザーに聞く（[`Approver`]）
//! 4. 実行し、結果を仮名にしてから返す

use std::sync::Arc;

use privacy::Masker;
use serde_json::Value;

use crate::{Permission, ToolRegistry};

/// 書き込みなど、確認が必要なツールを実行してよいかを決める
pub trait Approver: Send + Sync {
    /// `true` なら実行する。ユーザーに聞く場合はここでブロックしてよい
    fn approve(&self, request: &ApprovalRequest) -> bool;
}

#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    pub tool: String,
    /// 例: `edit_file README.md（3行 → 5行）`。実名のまま（ローカルでの表示用）
    pub summary: String,
}

/// AIに返す結果（仮名にした後）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutput {
    pub is_error: bool,
    pub text: String,
}

pub const DENIED_MESSAGE: &str =
    "ユーザーが実行を許可しませんでした。別の方法を提案するか、ユーザーに確認してください";

pub struct ToolExecutor {
    registry: ToolRegistry,
    approver: Arc<dyn Approver>,
    masker: Arc<Masker>,
}

impl ToolExecutor {
    pub fn new(registry: ToolRegistry, approver: Arc<dyn Approver>, masker: Arc<Masker>) -> Self {
        Self {
            registry,
            approver,
            masker,
        }
    }

    pub fn registry(&self) -> &ToolRegistry {
        &self.registry
    }

    /// 1回のツール呼び出し。失敗しても `is_error: true` の結果として返す（AIに伝えて直してもらう）
    pub fn call(&self, name: &str, arguments: Value) -> ToolOutput {
        let Some(tool) = self.registry.get(name) else {
            return self.error(format!("不明なツールです: {name}"));
        };
        let arguments = self.masker.unmask_json(arguments);
        let prepared = match tool.prepare(arguments) {
            Ok(p) => p,
            Err(e) => return self.error(e.to_string()),
        };
        if prepared.permission == Permission::RequiresApproval {
            let request = ApprovalRequest {
                tool: name.to_string(),
                summary: prepared.summary.clone(),
            };
            if !self.approver.approve(&request) {
                return self.error(DENIED_MESSAGE.to_string());
            }
        }
        match prepared.run() {
            Ok(text) => ToolOutput {
                is_error: false,
                text: self.masker.mask(&text),
            },
            Err(e) => self.error(e.to_string()),
        }
    }

    fn error(&self, message: String) -> ToolOutput {
        ToolOutput {
            is_error: true,
            text: self.masker.mask(&message),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Tool, ToolError};
    use schemars::JsonSchema;
    use serde::Deserialize;
    use serde_json::json;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Deserialize, JsonSchema)]
    struct Input {
        text: String,
    }

    /// 受け取った入力をそのまま返す。確認が必要
    #[derive(Default)]
    struct Save {
        runs: Arc<AtomicUsize>,
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl Tool for Save {
        type Input = Input;
        const NAME: &'static str = "save";
        const DESCRIPTION: &'static str = "保存する";
        const PERMISSION: Permission = Permission::RequiresApproval;
        fn summary(&self, input: &Input) -> String {
            format!("save {}", input.text)
        }
        fn call(&self, input: Input) -> Result<String, ToolError> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            self.seen.lock().unwrap().push(input.text.clone());
            Ok(format!("保存しました: {}", input.text))
        }
    }

    struct Fixed(bool, Mutex<Vec<String>>);
    impl Approver for Fixed {
        fn approve(&self, r: &ApprovalRequest) -> bool {
            self.1.lock().unwrap().push(r.summary.clone());
            self.0
        }
    }

    /// （実行器, 実行回数, ツールが受け取った入力, 確認役）
    type Fixture = (
        ToolExecutor,
        Arc<AtomicUsize>,
        Arc<Mutex<Vec<String>>>,
        Arc<Fixed>,
    );

    fn executor(allow: bool) -> Fixture {
        let tool = Save::default();
        let (runs, seen) = (tool.runs.clone(), tool.seen.clone());
        let mut registry = ToolRegistry::new();
        registry.register(tool);
        let mut masker = Masker::new();
        masker.add("山田太郎", "エンジニアA").unwrap();
        let approver = Arc::new(Fixed(allow, Mutex::default()));
        (
            ToolExecutor::new(registry, approver.clone(), Arc::new(masker)),
            runs,
            seen,
            approver,
        )
    }

    #[test]
    fn approved_call_unmasks_input_and_masks_output() {
        let (ex, runs, seen, approver) = executor(true);
        let out = ex.call("save", json!({"text": "エンジニアA"}));
        assert_eq!(
            out,
            ToolOutput {
                is_error: false,
                text: "保存しました: エンジニアA".into()
            }
        );
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        // ツールとユーザーの確認には実名で見える
        assert_eq!(*seen.lock().unwrap(), ["山田太郎"]);
        assert_eq!(*approver.1.lock().unwrap(), ["save 山田太郎"]);
    }

    #[test]
    fn denied_call_is_not_executed() {
        let (ex, runs, _, _) = executor(false);
        let out = ex.call("save", json!({"text": "x"}));
        assert!(out.is_error);
        assert_eq!(out.text, DENIED_MESSAGE);
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn unknown_tool_and_invalid_input_are_errors() {
        let (ex, runs, _, approver) = executor(true);
        assert!(ex.call("nope", json!({})).is_error);
        let bad = ex.call("save", json!({"text": 1}));
        assert!(bad.is_error);
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        assert!(
            approver.1.lock().unwrap().is_empty(),
            "不正な入力では確認も出さない"
        );
    }

    #[test]
    fn error_messages_are_masked() {
        let (ex, _, _, _) = executor(true);
        let out = ex.call("山田太郎のツール", json!({}));
        assert!(out.text.contains("エンジニアAのツール"), "{}", out.text);
    }
}
