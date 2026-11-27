//! シェルコマンドを実行するツール。
//!
//! 注意: コマンドの中身までは作業フォルダに閉じ込められない（`cat /etc/hosts` なども実行できる）。
//! そのため権限は RequiresApproval で、毎回ユーザーがコマンドを見て許可する。

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use agent_core::{Permission, Tool, ToolError, Workspace};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::text::truncate_chars;

const DEFAULT_TIMEOUT_SECS: u64 = 120;
const MAX_TIMEOUT_SECS: u64 = 600;
const MAX_OUTPUT_CHARS: usize = 30_000;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BashInput {
    /// 実行するコマンド。作業フォルダをカレントディレクトリとして bash -c で実行する
    pub command: String,
    /// タイムアウト秒数。省略時は120、最大600
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

pub struct Bash {
    ws: Workspace,
}

impl Bash {
    pub fn new(ws: Workspace) -> Self {
        Self { ws }
    }
}

impl Tool for Bash {
    type Input = BashInput;
    const NAME: &'static str = "bash";
    const DESCRIPTION: &'static str = "シェルコマンドを実行し、終了コード・標準出力・標準エラーを返す。対話的な入力が必要なコマンドは使えない。ファイルの読み書きには専用のツールを優先する。";
    const PERMISSION: Permission = Permission::RequiresApproval;

    fn summary(&self, input: &BashInput) -> String {
        format!("bash: {}", input.command)
    }

    fn call(&self, input: BashInput) -> Result<String, ToolError> {
        let timeout = Duration::from_secs(
            input
                .timeout_secs
                .unwrap_or(DEFAULT_TIMEOUT_SECS)
                .clamp(1, MAX_TIMEOUT_SECS),
        );

        let mut child = new_process_group(
            Command::new("bash")
                .arg("-c")
                .arg(&input.command)
                .current_dir(self.ws.root())
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        )
        .spawn()?;

        // 出力を読みながら待つ。読まずに待つと、出力が多いときにパイプが詰まって終わらなくなる
        let stdout = spawn_reader(child.stdout.take());
        let stderr = spawn_reader(child.stderr.take());

        let started = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break Some(status);
            }
            if started.elapsed() >= timeout {
                kill_process_group(&mut child);
                break None;
            }
            thread::sleep(Duration::from_millis(20));
        };

        let stdout = stdout.join().unwrap_or_default();
        let stderr = stderr.join().unwrap_or_default();
        let body = format_output(&stdout, &stderr);

        match status {
            Some(status) => {
                let code = status
                    .code()
                    .map_or("シグナルで終了".to_string(), |c| c.to_string());
                Ok(format!("exit code: {code}\n{body}"))
            }
            None => Err(ToolError::Failed(format!(
                "{} 秒でタイムアウトしたため停止しました\n{body}",
                timeout.as_secs()
            ))),
        }
    }
}

fn spawn_reader(pipe: Option<impl Read + Send + 'static>) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    })
}

/// 子プロセスを新しいプロセスグループで起動する。
/// タイムアウト時に、コマンドが起動した孫プロセスまでまとめて止めるため。
fn new_process_group(cmd: &mut Command) -> &mut Command {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0)
}

fn kill_process_group(child: &mut Child) {
    // `kill -KILL -<pgid>` でグループ全体を止める（libc に依存しないために外部コマンドを使う）
    let _ = Command::new("kill")
        .arg("-KILL")
        .arg(format!("-{}", child.id()))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = child.kill();
    let _ = child.wait();
}

fn format_output(stdout: &str, stderr: &str) -> String {
    let section = |label: &str, s: &str| {
        let (text, cut) = truncate_chars(s, MAX_OUTPUT_CHARS);
        let note = if cut {
            "\n…（出力が長いため省略）"
        } else {
            ""
        };
        format!("--- {label} ---\n{text}{note}")
    };
    let mut out = String::new();
    if !stdout.is_empty() {
        out.push_str(&section("stdout", stdout));
    }
    if !stderr.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&section("stderr", stderr));
    }
    if out.is_empty() {
        out.push_str("（出力なし）");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(
        command: &str,
        timeout_secs: Option<u64>,
    ) -> (tempfile::TempDir, Result<String, ToolError>) {
        let dir = tempfile::tempdir().unwrap();
        let tool = Bash::new(Workspace::new(dir.path()).unwrap());
        let result = tool.call(BashInput {
            command: command.into(),
            timeout_secs,
        });
        (dir, result)
    }

    #[test]
    fn captures_stdout_and_exit_code() {
        let (_d, r) = run("echo hello", None);
        assert_eq!(r.unwrap(), "exit code: 0\n--- stdout ---\nhello\n");
    }

    #[test]
    fn captures_stderr_and_nonzero_exit() {
        // 失敗したコマンドもツールのエラーではない。AIが出力を見て判断できるように Ok で返す
        let (_d, r) = run("echo out; echo err >&2; exit 3", None);
        assert_eq!(
            r.unwrap(),
            "exit code: 3\n--- stdout ---\nout\n\n--- stderr ---\nerr\n"
        );
    }

    #[test]
    fn runs_in_workspace_root() {
        let (d, r) = run("pwd", None);
        let expected = d.path().canonicalize().unwrap();
        assert_eq!(
            r.unwrap(),
            format!("exit code: 0\n--- stdout ---\n{}\n", expected.display())
        );
    }

    #[test]
    fn no_output() {
        let (_d, r) = run("true", None);
        assert_eq!(r.unwrap(), "exit code: 0\n（出力なし）");
    }

    #[test]
    fn times_out_and_kills_children() {
        let started = Instant::now();
        // 孫プロセス（sleep）が出力パイプを握ったままでも、グループごと止めて戻ってこられること
        let (_d, r) = run("echo before; sleep 30 & sleep 30", Some(1));
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
        match r {
            Err(ToolError::Failed(msg)) => {
                assert!(msg.starts_with("1 秒でタイムアウト"), "{msg}");
                assert!(msg.contains("before"), "{msg}");
            }
            other => panic!("タイムアウトになるはず: {other:?}"),
        }
    }

    #[test]
    fn truncates_long_output() {
        let (_d, r) = run(
            &format!(
                "head -c {} /dev/zero | tr '\\0' 'a'",
                MAX_OUTPUT_CHARS + 100
            ),
            None,
        );
        let out = r.unwrap();
        assert!(
            out.ends_with("…（出力が長いため省略）"),
            "{}",
            &out[out.len() - 50..]
        );
    }
}
