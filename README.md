# ai-agent

Rust製の業務向けAIエージェント集です。共通基盤（Tool trait＋ツール呼び出しのループ）の上に、業務ごとのエージェントを1本ずつ追加していきます。

## 設計方針
- 日付・数値・期限・資格などの判定はコードで確定させ、AIには説明と下書きだけを任せる
- 個人名・顧客名はローカルでマスクしてからAPIに送る。単価などの機微情報はAPIに送らない
- データはすべてダミー（実在の人物・企業は使わない）
- 出力は下書きであり、最終判断は人間が行う

## 予定しているエージェント
| # | エージェント | 依頼文 |
|---|---|---|
| 0 | 共通基盤（agent-core / privacy / sandbox-fs） | — |
| 1 | SES 案件×スキルシート マッチング | [docs/requests/01-ses-matching.md](docs/requests/01-ses-matching.md) |
| 2 | 介護記録 下書き | [docs/requests/02-care-records.md](docs/requests/02-care-records.md) |
| 3 | 建設現場 安全書類チェック | [docs/requests/03-safety-docs.md](docs/requests/03-safety-docs.md) |
| 4 | SES 案件進捗・スキルシート要約 | [docs/requests/04-ses-dashboard.md](docs/requests/04-ses-dashboard.md) |

## 状態
ステップ1 実装中（段階2: Claude Code（サブスクリプション）との接続・MCPでのツール公開・マスク処理 完了）。
