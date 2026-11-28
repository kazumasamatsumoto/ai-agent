//! 起動前の確認: `claude` が使えるか、サブスクリプションでログインしているか

use std::path::Path;
use std::process::Command;

use backend_claude::API_CREDENTIAL_ENV_VARS;
use serde_json::Value;

#[derive(Debug, PartialEq)]
pub struct AuthStatus {
    pub logged_in: bool,
    /// "claude.ai"（サブスクリプション）など
    pub method: Option<String>,
}

/// `claude auth status` の出力（JSON）を解釈する
pub fn parse_auth_status(json: &str) -> Option<AuthStatus> {
    let v: Value = serde_json::from_str(json).ok()?;
    Some(AuthStatus {
        logged_in: v["loggedIn"].as_bool()?,
        method: v["authMethod"].as_str().map(String::from),
    })
}

/// 問題があればユーザー向けのメッセージを返す。`Ok(Some(..))` は警告（続行できる）
pub fn check(binary: &Path) -> Result<Option<String>, String> {
    let mut cmd = Command::new(binary);
    cmd.args(["auth", "status"]);
    // 実際の実行と同じく、APIキーを外した状態で確かめる
    for var in API_CREDENTIAL_ENV_VARS {
        cmd.env_remove(var);
    }
    let output = cmd.output().map_err(|e| {
        format!(
            "`{}` を実行できません（{e}）。Claude Code をインストールしてください",
            binary.display()
        )
    })?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let status = parse_auth_status(&stdout).ok_or_else(|| {
        "`claude auth status` の結果を読み取れません。Claude Code を更新してください".to_string()
    })?;
    evaluate(&status)
}

pub fn evaluate(status: &AuthStatus) -> Result<Option<String>, String> {
    if !status.logged_in {
        return Err(
            "Claude Code にログインしていません。`claude` を起動して /login してください".into(),
        );
    }
    match status.method.as_deref() {
        Some("claude.ai") => Ok(None),
        other => Ok(Some(format!(
            "注意: Claude Code のログイン方法が「{}」です。サブスクリプション（claude.ai）ではないため、従量課金になる可能性があります",
            other.unwrap_or("不明")
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_output_shape() {
        let json = r#"{"loggedIn": true, "authMethod": "claude.ai", "apiProvider": "firstParty"}"#;
        assert_eq!(
            parse_auth_status(json),
            Some(AuthStatus {
                logged_in: true,
                method: Some("claude.ai".into())
            })
        );
        assert_eq!(parse_auth_status("not json"), None);
        assert_eq!(parse_auth_status("{}"), None);
    }

    #[test]
    fn subscription_is_ok() {
        let s = AuthStatus {
            logged_in: true,
            method: Some("claude.ai".into()),
        };
        assert_eq!(evaluate(&s), Ok(None));
    }

    #[test]
    fn other_method_is_warning() {
        let s = AuthStatus {
            logged_in: true,
            method: Some("console".into()),
        };
        assert!(evaluate(&s).unwrap().unwrap().contains("従量課金"));
    }

    #[test]
    fn not_logged_in_is_error() {
        let s = AuthStatus {
            logged_in: false,
            method: None,
        };
        assert!(evaluate(&s).unwrap_err().contains("/login"));
    }
}
