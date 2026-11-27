//! ツールの定義。
//!
//! ツールを作る側は型付きの [`Tool`] を実装する。会話ループの側は、型を消した [`DynTool`] として
//! まとめて扱う（`Vec<Box<dyn DynTool>>`）。`impl<T: Tool> DynTool for T` があるので、
//! [`Tool`] を実装すれば自動的に [`DynTool`] にもなる。

use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde_json::Value;

/// ツールを実行する前に、ユーザーの確認が必要か
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permission {
    /// 読み取りだけ。確認なしで実行してよい
    ReadOnly,
    /// 書き込みやコマンド実行。毎回ユーザーに確認する
    RequiresApproval,
}

#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    /// AIが渡した入力がスキーマに合わない
    #[error("入力が不正です: {0}")]
    InvalidInput(String),
    #[error(transparent)]
    Workspace(#[from] crate::workspace::WorkspaceError),
    #[error("ファイル操作に失敗しました: {0}")]
    Io(#[from] std::io::Error),
    /// ツール固有の失敗（「置換対象が見つからない」など）
    #[error("{0}")]
    Failed(String),
}

/// 型付きのツール。入力の型 `Input` から、APIに渡す JSON Schema を自動生成する。
pub trait Tool: Send + Sync {
    /// 入力の型。`#[serde(deny_unknown_fields)]` を付けると、余計なフィールドも拒否できる
    type Input: DeserializeOwned + JsonSchema;

    const NAME: &'static str;
    const DESCRIPTION: &'static str;
    const PERMISSION: Permission;

    /// 確認プロンプトやログに表示する1行の要約（例: `edit_file README.md`）
    fn summary(&self, _input: &Self::Input) -> String {
        Self::NAME.to_string()
    }

    fn call(&self, input: Self::Input) -> Result<String, ToolError>;
}

/// 入力の検証が済み、あとは実行するだけの呼び出し。
///
/// 「検証 → ユーザーに確認 → 実行」と段階を分けるために使う。
/// 確認プロンプトには `summary` を表示し、許可されたら `run` を呼ぶ。
pub struct PreparedCall<'a> {
    pub summary: String,
    pub permission: Permission,
    run: Box<dyn FnOnce() -> Result<String, ToolError> + 'a>,
}

impl<'a> PreparedCall<'a> {
    pub fn run(self) -> Result<String, ToolError> {
        (self.run)()
    }
}

/// 型を消したツール。会話ループとツール一覧はこちらだけを扱う。
pub trait DynTool: Send + Sync {
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;
    fn permission(&self) -> Permission;
    /// APIの `tools[].input_schema` にそのまま渡せる JSON Schema
    fn input_schema(&self) -> Value;
    /// JSON の入力を型に変換して検証する。まだ実行はしない
    fn prepare(&self, input: Value) -> Result<PreparedCall<'_>, ToolError>;
}

impl<T: Tool> DynTool for T {
    fn name(&self) -> &'static str {
        T::NAME
    }

    fn description(&self) -> &'static str {
        T::DESCRIPTION
    }

    fn permission(&self) -> Permission {
        T::PERMISSION
    }

    fn input_schema(&self) -> Value {
        let mut schema = serde_json::to_value(schemars::schema_for!(T::Input))
            .expect("JSON Schema は必ず JSON に変換できる");
        // APIに不要なメタ情報を落とす
        if let Some(obj) = schema.as_object_mut() {
            obj.remove("$schema");
            obj.remove("title");
        }
        schema
    }

    fn prepare(&self, input: Value) -> Result<PreparedCall<'_>, ToolError> {
        let typed: T::Input =
            serde_json::from_value(input).map_err(|e| ToolError::InvalidInput(e.to_string()))?;
        Ok(PreparedCall {
            summary: self.summary(&typed),
            permission: T::PERMISSION,
            run: Box::new(move || self.call(typed)),
        })
    }
}

/// エージェントが使えるツールの一覧
#[derive(Default)]
pub struct ToolRegistry {
    tools: Vec<Box<dyn DynTool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 同じ名前のツールを二重に登録するとパニックする（設定ミスなので起動時に気づけるように）
    pub fn register(&mut self, tool: impl DynTool + 'static) -> &mut Self {
        assert!(
            self.get(tool.name()).is_none(),
            "ツール名が重複しています: {}",
            tool.name()
        );
        self.tools.push(Box::new(tool));
        self
    }

    pub fn get(&self, name: &str) -> Option<&dyn DynTool> {
        self.tools
            .iter()
            .find(|t| t.name() == name)
            .map(|t| t.as_ref())
    }

    pub fn iter(&self) -> impl Iterator<Item = &dyn DynTool> {
        self.tools.iter().map(|t| t.as_ref())
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// APIリクエストの `tools` に渡す定義の一覧
    pub fn definitions(&self) -> Vec<Value> {
        self.iter()
            .map(|t| {
                serde_json::json!({
                    "name": t.name(),
                    "description": t.description(),
                    "input_schema": t.input_schema(),
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use serde_json::json;

    #[derive(Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    struct EchoInput {
        /// 返す文字列
        text: String,
        #[serde(default)]
        repeat: Option<u32>,
    }

    struct Echo;

    impl Tool for Echo {
        type Input = EchoInput;
        const NAME: &'static str = "echo";
        const DESCRIPTION: &'static str = "文字列をそのまま返す";
        const PERMISSION: Permission = Permission::ReadOnly;

        fn summary(&self, input: &EchoInput) -> String {
            format!("echo {}", input.text)
        }

        fn call(&self, input: EchoInput) -> Result<String, ToolError> {
            Ok(input.text.repeat(input.repeat.unwrap_or(1) as usize))
        }
    }

    #[test]
    fn prepare_then_run() {
        let call = Echo.prepare(json!({"text": "ab", "repeat": 2})).unwrap();
        assert_eq!(call.summary, "echo ab");
        assert_eq!(call.permission, Permission::ReadOnly);
        assert_eq!(call.run().unwrap(), "abab");
    }

    #[test]
    fn rejects_missing_required_field() {
        let err = Echo.prepare(json!({"repeat": 2})).err().unwrap();
        assert!(matches!(err, ToolError::InvalidInput(_)), "{err}");
    }

    #[test]
    fn rejects_wrong_type() {
        let err = Echo.prepare(json!({"text": 123})).err().unwrap();
        assert!(matches!(err, ToolError::InvalidInput(_)), "{err}");
    }

    #[test]
    fn rejects_unknown_field() {
        let err = Echo
            .prepare(json!({"text": "a", "extra": true}))
            .err()
            .unwrap();
        assert!(matches!(err, ToolError::InvalidInput(_)), "{err}");
    }

    #[test]
    fn schema_is_api_ready() {
        let schema = Echo.input_schema();
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["required"], json!(["text"]));
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["properties"]["text"]["description"], "返す文字列");
        assert!(schema.get("$schema").is_none());
    }

    #[test]
    fn registry_lookup_and_definitions() {
        let mut reg = ToolRegistry::new();
        reg.register(Echo);
        assert_eq!(reg.len(), 1);
        assert!(reg.get("echo").is_some());
        assert!(reg.get("nope").is_none());
        let defs = reg.definitions();
        assert_eq!(defs[0]["name"], "echo");
        assert_eq!(defs[0]["input_schema"]["type"], "object");
    }

    #[test]
    #[should_panic(expected = "重複")]
    fn registry_rejects_duplicate_names() {
        let mut reg = ToolRegistry::new();
        reg.register(Echo);
        reg.register(Echo);
    }
}
