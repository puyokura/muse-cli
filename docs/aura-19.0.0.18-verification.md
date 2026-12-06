# Aura 19.0.0.18.147 独立検証（2026-12-06）

`docs/aura-19.0.0.18.md` の結論を、別の抽出条件で取り直して確かめた記録。

## 検証に使った範囲

- 基準: `apk/com.facebook.aura_18.0.0.8.161-1062301896_minAPI29(arm64-v8a)(nodpi)_apkmirror.com.apk`
- 対象: `apk/Muse from Meta_v19.0.0.18.147_apkpure.com.apk`（apk-dl で取得、SHA-1 は asset と一致）
- dex の文字列集合を集合差で比較し、経路はクラス名 `JarvisPath` / `StefiPath` を含むクラスの `const-string` から抽出した

## 変わった

- versionName `18.0.0.8.161` -> `19.0.0.18.147`、versionCode `1062301896` -> `1062401822`
- targetSdk `37` -> `36`
- 権限 69 -> 73（`FOREGROUND_SERVICE_CONNECTED_DEVICE`、`REQUEST_COMPANION_*` 3 件）
- service 40 -> 42、receiver 33 -> 34（companion と analytics2 の追加）
- 経路 literal 33 -> 87（追加 54、削除 0）。追加は `/hatch/auth/login_challenge/*`、`/hatch/teams`、`/hatch/wallet`、`api/connectors/*`、`api/idea-cards/*`、`api/feed/*` など
- `https://api.muse.ai/ssh-access/tokens` が削除（このクライアントは SSH バックエンド削除済みで未使用）

## 変わっていない

- クライアントが実際に呼ぶ 21 経路は 18.x と 19.x の両方に存在し、消えたものは 0 件
- `delta.*` イベント 24 種は増減なし
- `x-request-id`、`Accept-Language`、`Authorization`、`X-API-Version`（値 `1.0.0`）、`Referer` は両版に存在
- `api/peers/*` は 18.x の前方一致形式から 19.x の `{id}` テンプレート形式へ書き換わっただけで、機能ごと消えてはいない
- 手書き protobuf のフィールド名（`service`、`payload`、`reset`、`verb`、`framing`、`chunk_index`）は両版に存在

## 確認できていない

- 書き込み系（`chat` 送信、`fs write` / `rm`、`approvals decide`、OTP login）は実行していない。読み取りの互換判定で足りると判断した
- 18.x と 19.x のどちらにも literal が見えない `/api/goals`、`/api/hatch/vm/wake`、`/api/ping`、`/fs/mkdir`、`/fs/reads` は、APK ではなくサーバ側の ACL で判定される。実測では `/api/goals`、`wake`、`fs mkdir` は成功し、`GET /api/ping` は 403 `matched route missing from endpoint ACL` を返したが、`POST /api/ping` を使う `muse ping` は成功した

## 結論

`wire.rs` と `transport.rs` の更新は不要。`client.rs` / `http.rs` にも 19.x 由来の修正は要らない。既存実装のまま 19.0.0.18.147 のバックエンドで読み取り系が通る。
