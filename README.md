# muse-cli

Muse のCLI/MCPクライアント。認証、チャット、履歴追跡、ワークスペースファイル、承認操作、アカウント設定をターミナルから扱う。

## インストール

```sh
cargo build --release
./target/release/muse help
```

## クイックスタート

```sh
muse login you@example.com JP
muse status --json
muse chat --thread lab "Hello"
```

## コマンド

`muse <command> [subcommand] [args] [--flags]` の形式で実行する。すべてのコマンドが `--json` を受け付け、結果を JSON で返す。

### チャットと履歴

| コマンド | 用途 |
|---|---|
| `muse chat [prompt...]` / `muse ask [prompt...]` | プロンプトを送って返答を表示する。`--stdin`、`--thread`、`--image`、`--file`、`--no-wait` に対応 |
| `muse relay <prompt...>` | DSH 連携ヘッダ付きで送る。`--muse-session`、`--dsh-session`、`--dsh-model`、`--stdin` |
| `muse history [--limit N]` | 履歴を表示する。`--thread`、`--session`、`--follow`、`--interval N`、`--until-idle N`、`--count N` |
| `muse cancel <session-id>` | 実行中のターンを停止する |
| `muse slash [--list] [CMD [args]]` | スラッシュコマンドを送る。`--timeout N` |
| `muse threads [--all]` | プライマリとサブチャットを一覧する |
| `muse thread <action> <name>` | `new`、`rename`、`pin`、`unpin`、`archive`、`unarchive`、`delete` |

### ファイルとアカウント

| コマンド | 用途 |
|---|---|
| `muse fs ls\|stat\|cat\|get\|put\|mkdir\|mv\|rm\|search\|library` | ワークスペースのファイルを操作する。`--offset`、`--len`、`--base64`、`--recursive`、`--ext`、`--preset`、`--confirm` |
| `muse login <contact> [region]` | 対話式 OTP ログイン。`--start`、`--finish` |
| `muse logout` | ログアウトする |
| `muse status` / `muse ping` / `muse model` / `muse avatar` | 認証・疎通・モデル・アバター情報を返す |
| `muse quota` / `muse usage` | 契約使用率・トークン使用量を返す |
| `muse doctor [--live]` / `muse wake` | 状態とゲートウェイを診断する・VM を起こす |
| `muse peers [list\|inbox\|invites]` / `muse peers clip <muse_id> <clip_id> --confirm` | ピア情報とクリップ送信 |
| `muse experiences search\|details\|availability` | 体験先の検索・詳細・空き確認 |
| `muse settings read\|set-voice\|set-tab-order` | アカウント設定を読み書きする |
| `muse goals list\|get\|create\|update\|delete` | ゴールを操作する |
| `muse approvals list\|show\|decide` | 承認を一覧・表示・裁定する。`--pending-only`、`--verbose`、`--all`、`--subject`、`--dry-run`、`--confirm` |

### 低レベル呼び出し

| コマンド | 用途 |
|---|---|
| `muse rpc <METHOD> <path>` | ゲートウェイのデーモンへ任意の要求を送る |
| `muse service <SERVICE> <METHOD> <path>` | 指定サービスのルートを呼ぶ |
| `muse web <METHOD> /api/...` | `muse.ai` のブラウザ API を呼ぶ。`--csrf` |
| `muse raw <path>` | バイナリ応答を保存する。`--method`、`--out`、`--timeout` |
| `muse call <tool>` / `muse tools` | MCP ツールを実行する・一覧する |
| `muse mcp` | stdio 上で MCP サーバーを起動する |

### 共通フラグと入出力

- `--json` は出力形式のスイッチ。エラーは stderr に `{"ok":false,"error":{"code":"...","message":"...","exit_code":N}}` で返る。
- `--state PATH` はセッションファイル、`--thread NAME` はサブチャット、`--session UUID` は会話を直接指定する。
- リクエスト本文は `--set key=value`、`--json-file PATH`、`--body JSON`、`--body -` で渡す。
- 破壊的操作は `--confirm` を要求する。承認の一括裁定は `--all` または `--subject` で選び、`--dry-run` で送信前に確認できる。
- `--stdin` は `chat` / `ask` / `relay` のプロンプトを stdin 全体から読む。位置引数との併用はエラーになる。

| 終了コード | 意味 |
|---|---|
| `0` | 成功 |
| `1` | ローカル I/O・状態・doctor の失敗 |
| `2` | 引数・入力バリデーション |
| `3` | 認証エラー |
| `4` | API・リモートエラー |
| `5` | ネットワーク・トランスポートエラー |
| `6` | 部分成功・結果不明 |

## 設定・認証

セッションの保存先は次の優先順で決まる。

1. `--state PATH`
2. `MUSE_MCP_STATE`
3. `MUSE_STATE`
4. `$XDG_CONFIG_HOME/muse-mcp/session.json`（Windows は `%APPDATA%\muse-mcp\session.json`）
5. `$HOME/.config/muse-mcp/session.json`

```sh
muse login you@example.com JP
muse login --start you@example.com JP
muse login --finish 123456
muse status
```

2 段階認証では、対話式の `muse login` が認証アプリまたは SMS のコードを追加で尋ねる。方式が複数あれば番号で選ぶ。`--finish` と MCP の `muse_login_verify` は 2 段階認証に対応せず、エラーで停止する。

### 環境変数

| 環境変数 | 対応フラグ | 用途 |
|---|---|---|
| `MUSE_MCP_STATE` | `--state` | セッションファイルのパスを上書き（優先） |
| `MUSE_STATE` | `--state` | セッションファイルのパスを上書き（上位が未設定時） |
| `MUSE_MCP_LOG` | なし | tracing フィルタ。例: `muse_mcp=debug` |
| `MUSE_SESSION_ID` | `--muse-session` | relay の Muse セッション ID |
| `DSH_SESSION_ID` | `--dsh-session` | relay の DSH セッション ID |
| `DSH_MODEL` | `--dsh-model` | relay のモデル名 |
| `HTTPS_PROXY` / `https_proxy` | なし | `wss` 接続のプロキシ |
| `HTTP_PROXY` / `http_proxy` | なし | `ws` 接続のプロキシ |
| `ALL_PROXY` / `all_proxy` | なし | プロキシのフォールバック |
| `NO_PROXY` / `no_proxy` | なし | プロキシの除外対象 |
| `XDG_CONFIG_HOME` | なし | Linux のセッション保存先ベース |
| `APPDATA` | なし | Windows のセッション保存先ベース |
| `HOME` | なし | 最終フォールバックのベース |

## MCP

`muse mcp` は stdio 上で MCP サーバーを起動する。`muse tools --json` で 40 個のツール名を確認できる。承認の裁定など一部の操作は `confirm=true` を要求する。
