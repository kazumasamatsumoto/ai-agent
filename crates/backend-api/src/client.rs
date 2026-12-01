//! HTTP でAPIを呼ぶ部分。テストでは [`Transport`] を偽物に差し替える。

use std::fmt;
use std::io::Read;

use serde_json::Value;

use crate::assemble::ErrorBody;

pub const API_URL: &str = "https://api.anthropic.com/v1/messages";
pub const API_VERSION: &str = "2023-06-01";
pub const API_KEY_ENV: &str = "ANTHROPIC_API_KEY";
/// 送り先を変える環境変数（公式SDKと同じ名前）。例: `http://127.0.0.1:8080`
pub const BASE_URL_ENV: &str = "ANTHROPIC_BASE_URL";

/// `ANTHROPIC_BASE_URL` があれば、そこの `/v1/messages` を返す
pub fn url_from_env() -> Option<String> {
    let base = std::env::var(BASE_URL_ENV).ok()?;
    let base = base.trim().trim_end_matches('/');
    (!base.is_empty()).then(|| format!("{base}/v1/messages"))
}

/// APIキー。`Debug` で表示しても中身は出ない
#[derive(Clone)]
pub struct ApiKey(String);

impl ApiKey {
    pub fn new(key: impl Into<String>) -> Self {
        Self(key.into())
    }

    /// 環境変数 `ANTHROPIC_API_KEY` から読む
    pub fn from_env() -> Option<Self> {
        std::env::var(API_KEY_ENV)
            .ok()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .map(Self)
    }

    fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApiKey(****)")
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("APIに接続できません: {0}")]
    Connect(String),
    #[error("{}", http_message(*.status, .kind, .message))]
    Http {
        status: u16,
        kind: String,
        message: String,
    },
}

fn http_message(status: u16, kind: &str, message: &str) -> String {
    let hint = match status {
        401 => "APIキーが無効です。ANTHROPIC_API_KEY を確認してください",
        403 => "このAPIキーでは利用できません",
        429 => "利用の上限に達しました。少し待つか、コンソールで上限を確認してください",
        529 => "APIが混み合っています。少し待ってからやり直してください",
        500..=599 => "API側でエラーが起きました。少し待ってからやり直してください",
        _ => "リクエストが受け付けられませんでした",
    };
    format!("{hint}（HTTP {status} {kind}: {message}）")
}

/// リクエストを送り、ストリーミングの応答（SSE のバイト列）を返すもの
pub trait Transport: Send + Sync {
    fn send(&self, body: &Value) -> Result<Box<dyn Read + Send>, TransportError>;
}

pub struct HttpTransport {
    agent: ureq::Agent,
    url: String,
    key: ApiKey,
}

impl HttpTransport {
    pub fn new(key: ApiKey) -> Self {
        let agent = ureq::Agent::config_builder()
            // 4xx/5xx でも本文（エラーの詳細）を読みたいので、エラーにしない
            .http_status_as_error(false)
            .build()
            .new_agent();
        Self {
            agent,
            url: API_URL.to_string(),
            key,
        }
    }
}

impl HttpTransport {
    /// 送り先を変える（テストでローカルのサーバーに向けるため）
    pub fn with_url(mut self, url: impl Into<String>) -> Self {
        self.url = url.into();
        self
    }
}

impl Transport for HttpTransport {
    fn send(&self, body: &Value) -> Result<Box<dyn Read + Send>, TransportError> {
        let response = self
            .agent
            .post(&self.url)
            .header("x-api-key", self.key.expose())
            .header("anthropic-version", API_VERSION)
            .header("content-type", "application/json")
            .send(serde_json::to_vec(body).expect("JSON に変換できる値"))
            .map_err(|e| TransportError::Connect(e.to_string()))?;

        let status = response.status().as_u16();
        let body = response.into_body();
        if status == 200 {
            return Ok(Box::new(body.into_reader()));
        }
        let text = body
            .into_with_config()
            .limit(1 << 20)
            .read_to_string()
            .unwrap_or_default();
        Err(parse_http_error(status, &text))
    }
}

/// エラー応答の本文 `{"type":"error","error":{"type":..,"message":..}}` を読む
pub fn parse_http_error(status: u16, text: &str) -> TransportError {
    #[derive(serde::Deserialize)]
    struct Envelope {
        error: ErrorBody,
    }
    match serde_json::from_str::<Envelope>(text) {
        Ok(Envelope { error }) => TransportError::Http {
            status,
            kind: error.kind,
            message: error.message,
        },
        Err(_) => TransportError::Http {
            status,
            kind: "unknown".into(),
            message: text.chars().take(300).collect(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_key_is_not_shown_in_debug() {
        let key = ApiKey::new("sk-ant-secret");
        assert_eq!(format!("{key:?}"), "ApiKey(****)");
    }

    #[test]
    fn parses_error_body() {
        let e = parse_http_error(
            401,
            r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#,
        );
        let text = e.to_string();
        assert!(text.contains("APIキーが無効"), "{text}");
        assert!(text.contains("authentication_error"), "{text}");

        let e = parse_http_error(502, "<html>bad gateway</html>");
        assert!(e.to_string().contains("bad gateway"));
    }
}
