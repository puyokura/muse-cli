# CHANGELOG

## 0.6.1

### 変更点

- REST と WebSocket の両方がプロキシ環境変数に従うようになった。HTTP 側だけが従っていた非対称を解消した
- TLS の信頼源を同梱の Mozilla ルートから OS の証明書ストアへ変えた。プロキシが証明書を差し替える環境で握手が通る
- WebSocket のプロキシ選択を curl と同じ優先順にした。`wss` は `HTTPS_PROXY`、`ws` は `HTTP_PROXY`、どちらも `ALL_PROXY` にフォールバックする
- ツリー全体に rustfmt をかけた

### 新機能

- 証明書ストアの上書きとして `SSL_CERT_FILE` と `SSL_CERT_DIR` を扱う（`rustls-native-certs` の挙動）
- `NO_PROXY` による除外。`*` と親ドメイン一致を含む

### 注意点

- 社内 CA などを OS に信頼させていないホストでは、これまで通り握手に失敗する。証明書を入れるか `SSL_CERT_FILE` で指定する
- 平文の `HTTP_PROXY` だけが設定されている場合、`wss://` はそれを使わない。必要なら `HTTPS_PROXY` か `ALL_PROXY` を設定する
- テストはホスト側ターゲットでのみ実行している。クロスビルドしたバイナリはビルド成功までを確認済み
- 利用には Muse アカウントでのログインが必要

## 0.6.0

### 変更点

- `muse exec` / `muse run` / `muse sys cat|ls|find|raw` を削除した。プロンプトを送ってシェルブロックを取り出すだけで、直接の API ではなかったため
- MCP の `muse_exec` / `muse_sys` も削除した。CLI と同じ実体を露出していた
- `src/sysfs.rs`（プロンプト組み立てと応答解析）と `sys raw --save` のステージング転送を削除した
- ゲートウェイの WebSocket 接続がプロキシ環境変数（`HTTPS_PROXY` / `ALL_PROXY`、`NO_PROXY`）に従うようになった。HTTP 側だけが従っていた非対称を解消した
- dial 失敗時の文言が原因の連鎖を含むようになった。プロキシの拒否理由が表示される

### 新機能

- プロキシ経由のゲートウェイ接続。`http://user:pass@host:port` の資格情報は `Proxy-Authorization` に変換する
- 配布物を `muse-<os>-<arch>.tar.gz`（Unix）と `.zip`（Windows）に変更し、他プロジェクトと同じ形に揃えた

### 注意点

- `exec` と `sys` を使っていたスクリプトは動かない。シェルでしか取れないものは `muse chat` でエージェントに頼む
- MCP ツールは 39 個から 37 個になった
- テストはホスト側ターゲットでのみ実行している。クロスビルドしたバイナリはビルド成功までを確認済み
- 利用には Muse アカウントでのログインが必要

## 0.5.0

### 変更点

- 承認を一括で裁定できるようになった（`--all` / `--subject` / `--dry-run`、MCP の `all_pending`）
- 任意の SSH バックエンドを削除した。この環境では到達できず、保守対象として残す価値が無かった

### 新機能

- 承認の一括裁定と、対象を絞る `--subject`
- 選択に意味の無いコマンドでは `--all` / `--subject` / `--dry-run` を拒否する

### 注意点

- `--ssh` と `MUSE_SSH_HOST` は無くなった
- 一括裁定は未フィルタの掃引で `--confirm` を要求する。`--dry-run` はプレビュー