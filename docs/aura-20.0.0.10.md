# Aura 20.x (10.143, 12.143) — what changed for this client

Artifact: `Muse from Meta_v20.0.0.12.143_apkpure.com.apk` (baseline: `19.0.0.18.147`)
取得: `apk-dl get com.facebook.aura`（APKPure 経由、2026-12-13）

20.x は 10.143 と 12.143 の2本を確認した。10.143 から 12.143 への差分は次だけ。

- versionName `20.0.0.10.143` -> `20.0.0.12.143`、versionCode `1062501698` -> `1062501718`
- マニフェストは権限・activity・service・receiver・provider のいずれも増減なし
- 経路 literal 86 -> 86、追加も削除もなし
- `delta.*` 24 種、増減なし
- ヘッダとプロトコル定数、変化なし
- dex 全体の文字列差は 3 減・2 増で、実体は版数文字列と Telugu ロケール文言、`profile_unsupported` の削除だけ

12.143 は 10.143 の再ビルドに近く、クライアント側の対応は 10.143 と同じく不要。

## Changed

### Manifest

- versionName: `19.0.0.18.147` -> `20.0.0.10.143`
- versionCode: `1062401822` -> `1062501698`
- minSdk `29` -> `29`、targetSdk `36` -> `36`（変化なし）
- permissions: 73 -> 76
  - added `android.permission.ACCESS_LOCAL_NETWORK`
  - added `android.permission.CHANGE_WIFI_STATE`
  - added `android.permission.NEARBY_WIFI_DEVICES`
- activities: 26 -> 28
  - added `com.facebook.aura.preloads.partnerlaunch.PartnerLaunchInTaskActivity`
  - added `com.meta.harbor.internal.sheet.CheckoutSheetActivity`
  - added `com.meta.subway.pairing.SubwayPairingActivity`
  - removed `com.facebook.aura.bloks.activity.AuraCDSBloksActivity`
- services 42 -> 42、receivers 34 -> 34、providers 6 -> 6（いずれも変化なし）

### Path literals

`JarvisPath` / `StefiPath` 配下の経路 literal は 87 -> 86。削除 1 件、追加 0 件。

- removed `fs/thumbnail/`

`fs/thumbnail/` はこのクライアントが使っていない。`src/` に `thumbnail` の参照は無い。

## Unchanged

- クライアントが実際に呼ぶ 21 経路は 20.x にも存在し、消失 0 件
- ゲートウェイ経路（`chat/stream`、`chat/cancel`、`chat/history`、`fs/*`、`approvals/*`、`model`、`tasks`、`goals`、`api/session/list`）は両版に存在
- Stefi 経路（`/hatch/vm/wake`、`/hatch/viewer/profile`、`/hatch/viewer/name`、`/hatch/tos_status`、`/hatch/refresh_access_token`、`/hatch/feedback`、`/hatch/help_ticket`、`/hatch/activation_statuses`）は両版に存在
- `delta.*` ストリーミングイベント 24 種は増減なし
- ヘッダ定数（`x-request-id`、`Accept-Language`、`Authorization`、`X-API-Version` = `1.0.0`、`Referer`、`Content-Type`）と `/v1/noise` は両版に存在
- 手書き protobuf のフィールド名（`service`、`payload`、`reset`、`verb`、`framing`、`chunk_index`）は両版に存在
- wire 定義クラス（`JarvisProtocol` / `StefiProtocol` / `NoiseChunk` / `ServiceFrame` 系）は 59 対 59。差分は Kotlin 合成メソッドの番号（`$6` -> `$7`）だけで、その literal 集合は同一

## Live verification

2026-12-13、実アカウント（viewer 1352809671259466）で読み取り系を実測した。20.0.0.12.143 のバックエンドに対して、次の経路がすべて成功した。

- `status` / `doctor --live`（state, auth, gateway, model, sessions すべて ok、sessions は 122 件）
- `ping`、`model`（`auto/auto`）、`quota`、`usage`、`threads`
- `fs ls`、`fs stat /AGENTS.md`（`kind: file` と `modified_ms` を返す）
- `approvals list --pending-only`（`pending_count: 0`）
- `rpc GET /api/identity`、`/api/activity`、`/api/session/list`
- `history`、`wake`、`settings`

`fs stat /etc/os-release` は HTTP 404 `path not found` を返した。これは存在しないパスへの要求で、`/AGENTS.md` では成功するため経路の互換性問題ではない。

## Not verified

- 書き込み系（`chat` 送信、`fs write` / `rm`、`approvals decide`、OTP `login` の再実行）は未実行

## Verdict

`wire.rs`、`transport.rs`、`client.rs`、`http.rs` に 20.x 由来の変更は不要。クライアントが依存する経路・ヘッダ・イベント種別・wire 定義はすべて一致し、唯一の削除 `fs/thumbnail/` は未使用。読み取り系は 20.0.0.12.143 のバックエンドに対して実測で通った。
