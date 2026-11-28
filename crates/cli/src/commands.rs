//! `/help` などのスラッシュコマンド

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Help,
    Tools,
    Clear,
    Cost,
    Exit,
    Unknown(String),
}

/// `/` で始まる入力ならコマンドとして解釈する。それ以外は `None`（AIへの入力）
pub fn parse(input: &str) -> Option<Command> {
    let input = input.trim();
    let name = input
        .strip_prefix('/')?
        .split_whitespace()
        .next()
        .unwrap_or("");
    Some(match name {
        "help" | "h" | "?" => Command::Help,
        "tools" => Command::Tools,
        "clear" | "reset" => Command::Clear,
        "cost" | "usage" => Command::Cost,
        "exit" | "quit" | "q" => Command::Exit,
        other => Command::Unknown(other.to_string()),
    })
}

pub const HELP: &str = "\
コマンド:
  /help    この一覧
  /tools   使えるツールと、実行前の確認の有無
  /clear   会話をリセットする（「常に許可」も取り消す）
  /cost    このセッションの使用状況
  /exit    終了（Ctrl+D でも終了）

操作:
  Ctrl+C   応答の途中で止める（入力中なら入力を取り消す）
  書き込み・コマンド実行の前に確認が出ます。y=実行 / N=実行しない / a=このセッション中は常に許可";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_commands() {
        assert_eq!(parse("/help"), Some(Command::Help));
        assert_eq!(parse("  /exit  "), Some(Command::Exit));
        assert_eq!(parse("/quit"), Some(Command::Exit));
        assert_eq!(parse("/clear now"), Some(Command::Clear));
        assert_eq!(parse("/foo"), Some(Command::Unknown("foo".into())));
        assert_eq!(parse("/"), Some(Command::Unknown("".into())));
    }

    #[test]
    fn normal_input_is_not_a_command() {
        assert_eq!(parse("src を説明して"), None);
        assert_eq!(parse("a/b のファイル"), None);
    }
}
