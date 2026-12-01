# ai-agent

Rust製の対話型CLIエージェントです。Claude Code のように、ターミナルで会話しながらファイルの読み書きやコマンド実行を任せられます。

AIの部分には、**Claude のサブスクリプション（Pro / Max）でログイン済みの公式 `claude` コマンド**を使います。APIキーは不要で、従量課金もかかりません。この共通基盤の上に、業務ごとのエージェントを「モード」として追加していきます。

## 使い方

前提として、[Claude Code](https://code.claude.com) がインストールされ、サブスクリプションでログイン済みであること（`claude auth status` で `"authMethod": "claude.ai"` と表示される状態）。

```sh
cargo install --path crates/cli
cd 作業したいフォルダ
agent
```

```
> src/ の構成を説明して
⚙ list_dir src
⚙ read_file src/main.rs
（回答がストリーミングで表示される）

> README に使い方を追記して
⚙ edit_file README.md
? edit_file README.md（3行 → 8行）
  実行しますか [y/N/a(このセッション中は常に許可)] y
```

| 操作 | 内容 |
|---|---|
| `/help` `/tools` `/clear` `/cost` `/exit` | コマンド一覧 / ツール一覧 / 会話のリセット / 使用状況 / 終了 |
| Ctrl+C | 応答の途中で止める（中断した回答はAIの記憶に残らない） |
| `agent -p "質問"` | 1回だけ質問して終了（確認が必要なツールは実行しない） |

### API版（学習用・開発中）
エージェントループの仕組みを理解するため、Claude Code に頼らず Messages API を直接呼ぶバックエンドも作っています。**APIキーが必要で、従量課金です。**

```sh
export ANTHROPIC_API_KEY=...   # console.anthropic.com で発行（利用上限の設定を推奨）
agent --backend api                  # ツールも確認も Claude Code 版と同じように使える
agent --backend api --show-thinking  # AIの思考の要約も薄い色で表示
```

`claude -p` 版との違いは、ツールを MCP サーバー経由ではなく同じプロセスの中で直接呼ぶことと、Ctrl+C で中断した回答も「中断した」という注記つきで履歴に残ることです。`ANTHROPIC_BASE_URL` で送り先を変えられます（テスト用）。

## 安全のための設計

- **AIが使えるのは、このプログラムが公開したツールだけ**です。Claude Code の内蔵ツール（Read / Bash など）はすべて無効にし、ユーザーの設定・フック・プラグインも読み込みません。起動時に想定外のツールが1つでも有効になっていたら、その場で中断します。
- **作業フォルダの外には出られません**。`../` や外を指すシンボリックリンクは拒否します（`bash` だけは例外なので、毎回確認します）。
- **書き込み・コマンド実行は毎回確認**します。拒否した操作は実行されません。
- **APIキーを子プロセスに渡しません**。環境変数に `ANTHROPIC_API_KEY` があっても、サブスクリプションで動きます。
- ツールは `127.0.0.1` 限定・起動ごとのランダムなトークン付きの MCP サーバーとして、Claude Code に渡します。

### 業務モードの方針（これから追加）
- 日付・数値・期限・資格などの判定はコードで確定させ、AIには説明と下書きだけを任せる
- 個人名・顧客名は、AIに送る前にローカルで仮名（「エンジニアA」など）に置き換え、表示の直前に戻す
- 単価などの機微情報は `Sensitive<T>` 型に入れ、AIには送らない
- 業務モードでは汎用ツール（`read_file` や `bash`）を登録しない。生のファイルを読めると、マスクを迂回できてしまうため
- データはすべてダミー。出力は下書きであり、最終判断は人間が行う

### サブスクリプションの使い方について
Claude Code のログイン情報を取り出して API を直接呼ぶことは、Anthropic の規約で認められていません。このプログラムは公式の `claude` コマンドを非対話モード（`claude -p`）で呼び出すだけで、ログイン情報には触れません。自分のマシンで自分が使う前提です。規約は変わることがあるので、最新の内容を確認してください。

## 構成

| クレート | 役割 |
|---|---|
| `agent-core` | `Tool` trait、ツール一覧、作業フォルダの制限、AIの部分を差し替えるための `Backend` trait、ツール実行の安全策（`ToolExecutor`: 仮名の復元→確認→実行→マスク） |
| `tools-basic` | 汎用ツール: `read_file` / `list_dir` / `grep`（確認なし）、`write_file` / `edit_file` / `bash`（要確認） |
| `privacy` | 実名⇔仮名のマスク、ストリーミング中の復元、`Sensitive<T>` |
| `mcp-host` | ツールを MCP サーバーとして公開（実行は `ToolExecutor` を通す） |
| `backend-claude` | `claude -p` を安全な引数で起動し、出力（stream-json）を読む |
| `backend-api` | Messages API を直接呼ぶ。SSE のパース、ストリームからのメッセージ組み立て、会話履歴の管理、エージェントループ（ツール実行の繰り返し）を自前で行う |
| `cli` | `agent` コマンド本体（REPL、確認プロンプト、表示） |

## 開発

```sh
cargo test                                                   # APIもサブスクリプションも使わない
cargo test -p backend-claude --test live -- --ignored        # 本物の Claude Code で確認（使用量を消費する）
cargo test -p backend-api --test live -- --ignored --nocapture  # 本物の API で確認（従量課金）
```

テスト用の Claude Code の出力（`crates/backend-claude/tests/fixtures/`）は、実際の出力から環境情報を取り除いたものです。取り直すときは `scripts/sanitize-fixture.sh` を通してください。

## 予定している業務モード
| # | モード | 依頼文 |
|---|---|---|
| 1 | SES 案件×スキルシート マッチング | [docs/requests/01-ses-matching.md](docs/requests/01-ses-matching.md) |
| 2 | 介護記録 下書き | [docs/requests/02-care-records.md](docs/requests/02-care-records.md) |
| 3 | 建設現場 安全書類チェック | [docs/requests/03-safety-docs.md](docs/requests/03-safety-docs.md) |
| 4 | SES 案件進捗・スキルシート要約 | [docs/requests/04-ses-dashboard.md](docs/requests/04-ses-dashboard.md) |
