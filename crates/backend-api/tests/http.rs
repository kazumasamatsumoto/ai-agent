//! 本物の HTTP（ureq）を通して、ローカルの簡易サーバーと通信するテスト。APIは呼ばない。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;

use agent_core::{Backend, BackendError};
use backend_api::client::{ApiKey, HttpTransport};
use backend_api::{ApiBackend, ApiConfig};

/// 1回だけリクエストを受けて、決まった応答を返す。受け取ったリクエスト（ヘッダーと本文）を返す
fn serve_once(status: &str, content_type: &str, body: Vec<u8>) -> (String, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1/messages", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    let status = status.to_string();
    let content_type = content_type.to_string();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut head = String::new();
        let mut length = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = v.trim().parse().unwrap();
            }
            if line == "\r\n" {
                break;
            }
            head.push_str(&line);
        }
        let mut req_body = vec![0; length];
        reader.read_exact(&mut req_body).unwrap();
        tx.send(format!("{head}\n{}", String::from_utf8(req_body).unwrap()))
            .unwrap();

        // 本文はチャンク転送で、少しずつ送る（ストリーミングの再現）
        write!(stream, "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n").unwrap();
        for chunk in body.chunks(50) {
            write!(stream, "{:x}\r\n", chunk.len()).unwrap();
            stream.write_all(chunk).unwrap();
            stream.write_all(b"\r\n").unwrap();
            stream.flush().unwrap();
        }
        stream.write_all(b"0\r\n\r\n").unwrap();
    });
    (url, rx)
}

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/tests/fixtures/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

#[test]
fn streams_over_real_http_with_required_headers() {
    let (url, rx) = serve_once("200 OK", "text/event-stream", fixture("thinking_text.sse"));
    let transport = HttpTransport::new(ApiKey::new("test-key-123")).with_url(url);
    let mut b = ApiBackend::new(Box::new(transport), ApiConfig::default());
    let outcome = b.run_turn("こんにちは", &mut |_| {}).unwrap();
    assert_eq!(outcome.text, "こんにちは。何をしましょうか？");

    let request = rx.recv().unwrap().to_ascii_lowercase();
    assert!(request.starts_with("post /v1/messages "), "{request}");
    assert!(request.contains("x-api-key: test-key-123"), "{request}");
    assert!(
        request.contains("anthropic-version: 2023-06-01"),
        "{request}"
    );
    assert!(
        request.contains("content-type: application/json"),
        "{request}"
    );
    assert!(request.contains(r#""stream":true"#), "{request}");
}

#[test]
fn http_error_body_is_read() {
    let body =
        br#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#.to_vec();
    let (url, _rx) = serve_once("429 Too Many Requests", "application/json", body);
    let transport = HttpTransport::new(ApiKey::new("k")).with_url(url);
    let mut b = ApiBackend::new(Box::new(transport), ApiConfig::default());
    let err = b.run_turn("x", &mut |_| {}).unwrap_err();
    let BackendError::Api(message) = err else {
        panic!("{err:?}")
    };
    assert!(message.contains("上限"), "{message}");
    assert!(message.contains("rate_limit_error: slow down"), "{message}");
}

#[test]
fn connection_refused_is_reported() {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let transport = HttpTransport::new(ApiKey::new("k"))
        .with_url(format!("http://127.0.0.1:{port}/v1/messages"));
    let mut b = ApiBackend::new(Box::new(transport), ApiConfig::default());
    let err = b.run_turn("x", &mut |_| {}).unwrap_err();
    assert!(err.to_string().contains("接続できません"), "{err}");
}
