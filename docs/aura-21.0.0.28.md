# Aura 21.0.0.28.138 — what the version adds

Artifact: `Muse from Meta_v21.0.0.28.138_apkpure.com.apk`（基準: `20.0.0.12.143`）
取得: `apk-dl get com.facebook.aura`（APKPure 経由、2026-12-31）

## Manifest

- versionName `20.0.0.12.143` -> `21.0.0.28.138`、versionCode `1062501718` -> `1062601821`
- minSdk 29、targetSdk 36 は据え置き
- permissions 76 -> 80。`CREDENTIAL_MANAGER_SET_ORIGIN`、`SCHEDULE_EXACT_ALARM`、`USE_FULL_SCREEN_INTENT`、`WRITE_SETTINGS`
- activities 28 -> 28（`commands.alarm.AlarmRingActivity` 追加、`harbor.CheckoutSheetActivity` 削除）
- receivers 34 -> 37（`commands.timer.TimerFireReceiver`、`commands.alarm.ExactAlarmPermissionReceiver`、`push.fcm.TrustedFirebaseInstanceIdReceiver`）
- services 42、providers 6 は据え置き

## 追加されたパッケージ（新規クラス数）

21.0 で新しく現れたクラスをパッケージ別に数えた。ビルド間で難読化が変わるため、これは「この版で増えた領域」の目安として扱う。

| パッケージ | 新規クラス | 内容 |
|---|---|---|
| `widgets/museui` | 627 | a2ui のウィジェット定義（`/a2ui/catalogs/muse_ui_*` を参照） |
| `experiences` | 77 | 体験の予約（`EXPERIENCE_AVAILABILITY`、`EXPERIENCE_BOOK_BUTTON`、`EXPERIENCE_DETAILS`、`EXPERIENCE_TIME_CHIP`） |
| `navigation/key` | 46 | 画面遷移キー（`PeerSpaceCollaboratorsSheetKey`、`PeerSpaceMenuSheetKey` など） |
| `announcements/repo` | 44 | お知らせ |
| `gateway` | 40 | ゲートウェイ |
| `shopping/api` | 36 | 商品情報 |
| `commands/launch` | 28 | 端末側コマンド（アプリ起動） |
| `confidentialvm/vmswitch` | 26 | VM 切り替え |
| `partners/voice` | 21 | 音声パートナー |
| `commands/media` | 17 | 端末側コマンド（メディア） |
| `commands/timer` | 16 | 端末側コマンド（タイマー） |
| `share/sharedmessage` | 18 | 共有メッセージ |
| `auth/teams` | 18 | チーム認証 |
| `commands/devicesettings` | 13 | 端末側コマンド（設定画面を開く） |
| `localbrowser/connector` | 13 | ローカルブラウザ接続 |
| `skills/repo` / `skills/connect` | 23 | スキル |

## 端末側コマンド（エージェントの道具）

`commands/` 配下が増え、エージェントが端末を操作できる範囲が広がった。文字列から読み取れるもの。

- アラーム・タイマー・リマインダー: `ALARM_SET` / `ALARM_LIST` / `ALARM_DISMISS` / `ALARM_REREGISTER`、`TimerFireReceiver`
- 共有: `ShareContentHandler`、`share/sharedmessage`
- 起動・メディア・設定: `commands/launch`、`commands/media`、`commands/devicesettings`

これらは端末上で動くエージェントの道具で、CLI から叩く REST 経路ではない。

## 追加された API 経路と到達性

21.0 の dex に新しく現れた `api/` と `hatch/` の経路は 10 本。ログイン済みの実アカウントで読み取りを実測した。

| 経路 | 実測 |
|---|---|
| `api/peers` 系（既存） | 200。`api/peers/connections`、`invites`、`activity`、`shared`、`inbox` も 200 |
| `api/peers/{id}/pair-clip/{id}` | 400 `invalid muse id`（経路は存在。実 id が要る） |
| `api/experiences/availability` | 400 `missing field options_ref`（経路は存在） |
| `api/experiences/events` | 403 `matched route missing from endpoint ACL` |
| `api/avatar/asset-eligibility` | 200 `{"muse_charm": false}` |
| `api/models/list` | 404 `route not found`（GET / POST とも） |
| `api/models/select` | 404 |
| `api/shopping/product-summary` | 404 |
| `api/migration/export` / `import` | 404 |
| `api/peers/messages` | 403 ACL |

`api/models/list` はゲートウェイには無い。muse.ai の `web` 面で叩くと Next.js の HTML が返るため、アプリ内の経路定数は別の面を指している。この経路を根拠に CLI へコマンドを足すのは誤りで、実装した `muse models` は撤回した。

## クライアントへの反映

| 追加 | 経路 | 実測 |
|---|---|---|
| `muse peers` / `muse_peers` | `GET /api/peers` | 200。2 件、status=verified、trust=restricted |
| `muse peers inbox` | `GET /api/peers/inbox` | 200。`items` は空 |
| `muse peers invites` | `GET /api/peers/invites` | 200。3 件、いずれも revoked |
| `muse peers clip` / `muse_peers action=clip` | `POST /api/peers/{id}/pair-clip/{id}` | 403 ACL。`--confirm` 無しでは送信前に止まる |
| `muse avatar` / `muse_avatar` | `GET /api/avatar/asset-eligibility` | 200 `{"muse_charm": false}` |
| `muse experiences search` | `GET /api/search/destinations?query=` | 200。`results` は空 |
| `muse experiences details` | `GET /api/experiences/details?search_ref=&result_ref=` | 両方必須。片方だけなら 400 `missing field`、偽 ref は 404 `Experience search not found` |
| `muse experiences availability` | `GET /api/experiences/availability?options_ref=` | 偽 ref は 404 `Experience options not found` |

`experiences` の3段は、検索が空を返すため実データでの通し確認はできていない。パラメータ契約だけを実測で確定させた。`details` は `search_ref` と `result_ref` の両方を要求し、片方だけでは 400 になる。

`peers clip` は関係を変える操作なので `--confirm` を必須にした。実 id が無いため送信成功は未確認で、ACL の 403 を実測した段階で止めている。

## 未確定

21.0 の APK は dex 5 本・文字列 184,136 個で、20.12 の 8 本・308,673 個より小さい。クラス数も 51,153 対 83,109。この差は難読化と統合の違いを含むため、「21.0 に文字列が無い」を機能削除の証拠にしない。`/fs/search`、`/api/identity`、`/api/hatch/vm/wake` は 21.0 の dex から見えないが、サーバ側の存否は別問題で、実測では `/api/identity` は 200 を返した。
