#!/usr/bin/env bash
# Claude Code の stream-json の記録から、公開してはいけない環境情報を取り除く。
#   - system/init はテストに必要な項目だけを残す（プラグイン・スキル・パスなどは消す）
#   - 認証の有効期限など、アカウントに関わる項目を消す
#   - ホームディレクトリや一時フォルダのパスを置き換える
# 使い方: scripts/sanitize-fixture.sh <入力.jsonl> > <出力.jsonl>
set -euo pipefail
in="$1"
jq -c '
  if .type == "system" and .subtype == "init" then
    {type, subtype, session_id, model, tools, mcp_servers, permissionMode, apiKeySource, cwd: "/workspace"}
  else
    del(.credential_expires_at, .uuid, .messaging_socket_path)
  end
' "$in" | sed -E \
  -e "s#${HOME}#/home/user#g" \
  -e 's#/private/var/folders/[^"\\ ]*#/tmp/workspace#g' \
  -e 's#/var/folders/[^"\\ ]*#/tmp/workspace#g'
