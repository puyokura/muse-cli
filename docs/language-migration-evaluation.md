# 移行候補の評価（実施はしない）

現行: Rust 単一バイナリ `muse` / crate `muse-cli` 0.4.1。
`src/` は 16 ファイル・11,869 行、直接依存は 5 クレート（tokio, tokio-tungstenite,
reqwest, serde、暗号 5 種: x25519-dalek / aes-gcm / sha2 / hmac / rand）。
`Cargo.lock` の総パッケージは 213。

このリポジトリの仕事は 3 層に分かれる。

1. **Noise + protobuf の自前実装** (`noise.rs` 428 / `transport.rs` 1249 / `wire.rs` 607)
   = 2,284 行。X25519 / AES-GCM / SHA-256 と、protobuf のフィールドを手で書いている。
2. **HTTP クライアント** (`http.rs` 757 / `client.rs` 1746) = 2,503 行。
   muse.ai の Cookie 認証、hatch-api の Bearer、gateway の JSON RPC。
3. **提示層** (`main.rs` 2174 / `tools.rs` 1608 / 残り) = 7,082 行。
   CLI 引数、整形、MCP の 39 ツール。

移行先を選ぶときの重い条件は 1 と 2。3 はどの言語でも書き直しになる。

## Go — 第一候補

この環境で実際にビルドして確認した。

- `github.com/flynn/noise` v1.1.0 が入る。`Noise_XX_25519_AESGCM_SHA256` と
  同じスイート（`DH25519` + `CipherAESGCM` + `HashSHA256`）で、XX ハンドシェイクが
  m1 32 / m2 96 / m3 64 バイトで完走し、双方向の transport 鍵が復号で一致した。
  Rust の `PROTOCOL = b"Noise_XX_25519_AESGCM_SHA256"` とそのまま噛み合う。
- `google.golang.org/protobuf` があり、`wire.rs` の手書きフィールドは消せる。
- `net/http` の Cookie jar で 2 の muse.ai 側が置き換わる。WebSocket は
  `nhooyr.io/websocket` 系。
- 単一バイナリ・クロスコンパイルが `GOOS=windows GOARCH=arm64` の一行。
- MCP は JSON-RPC over stdio なので `encoding/json` で足りる。
- 欠点: エラー処理の記述量が Rust より多い。`noise` ライブラリの利用が
  `ReadMessage(nil, msg)` のような引数順の罠を持つ（実測で踏んだ）。

## TypeScript (Bun / Node) — 第二候補

- `noise-protocol` 3.0.2 を npm で確認。WebSocket は組み込み、HTTP は `undici`。
- MCP 公式 SDK があり、39 ツールの定義をそのまま移せる。
- 欠点: 単一バイナリ化は `bun build --compile` か Node SEA で 33〜60 MB。
  Bun 1.3.14 / Node 24.14.1 はこのマシンにある。
- 既存の他プロジェクトが TS なので運用は揃えやすい。

## Python — 不向き

- Noise + async WebSocket + HTTP を同時に回す実装が重い。単一バイナリ化も
  30 MB 超で起動が遅く、常駐 MCP サーバーには不利。

## C# / .NET — 条件付き

- 品質の読めない Noise 実装に頼る可能性が高く、1 が自前実装に戻る。
- `dotnet` 11 preview はあるが、SDK が重い。

## Zig / C++ — 不向き

- Noise も protobuf も自前で書くことになり、2,284 行が減らない。
- Rust からメモリ安全性を捨てる理由がない。

## 結論

**Go** を第一候補、**TypeScript (Bun)** を第二候補。

決め手は「自前実装 2,284 行が実在のライブラリで置き換わるか」。Go と TS は置き換わる。
ただし現行の Rust 版が動いている以上、移行の動機は保守性か配布サイズのどちらかに
寄せる必要がある。動機が無いまま移すと、11,869 行を書き直すだけになる。

移行する場合の順序は、1 と 2 を先に置き換えて `muse ping` / `doctor --live` / `relay` の
3 経路を実測で通し、3 の提示層を後から足す。MCP 39 ツールの移植は最後。
