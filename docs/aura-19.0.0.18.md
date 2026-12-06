# Aura 19.0.0.18.147 — what changed for this client

Artifact: `Muse from Meta_v19.0.0.18.147_apkpure.com.apk` (baseline: `18.0.0.8.161`)

## Changed

### Manifest

- versionName: `18.0.0.8.161` -> `19.0.0.18.147`
- versionCode: `1062301896` -> `1062401822`
- targetSdk: `37` -> `36`
- permissions: 69 -> 73
  - added `android.permission.FOREGROUND_SERVICE_CONNECTED_DEVICE`
  - added `android.permission.REQUEST_COMPANION_RUN_IN_BACKGROUND`
  - added `android.permission.REQUEST_COMPANION_USE_DATA_IN_BACKGROUND`
  - added `android.permission.REQUEST_OBSERVE_COMPANION_DEVICE_PRESENCE`
  - removed: none
- activities: 26 -> 26 (no diff)
- services: 40 -> 42
  - added `com.facebook.analytics2.fabric.onefabric.FFAlarmUploadJobService`
  - added `com.facebook.aura.lifecycle.companion.AuraCompanionDeviceService`
  - removed: none
- receivers: 33 -> 34
  - added `com.facebook.analytics2.fabric.onefabric.OneFabricUploadAlarmReceiver`
  - removed: none
- providers: 6 -> 6 (no diff)

### Endpoint literals and path tables

153 -> 180 matched path literals in the dex string tables (27 added, 0 removed).

- `JarvisPath`: 29 -> 29 unique routes (0 added, 0 removed)
- `StefiPath`: 12 -> 22 unique routes (10 added, 0 removed)

Added path literals:

- `/hatch/activation_statuses`
- `/hatch/age_confirmation/linking_web_auth`
- `/hatch/auth/`
- `/hatch/auth/login_challenge/confirm_code`
- `/hatch/auth/login_challenge/confirm_passkey`
- `/hatch/auth/login_challenge/confirm_password`
- `/hatch/auth/login_challenge/resend_code`
- `/hatch/auth/login_challenge/select_challenge`
- `/hatch/auth/login_challenge/start`
- `/hatch/auth/login_challenge/try_another_way`
- `/hatch/content/enable`
- `/hatch/cvm-chip-allowlist`
- `/hatch/cvm-replace-state`
- `/hatch/cvm_migration_status`
- `/hatch/device-orders/v1/orders/{id}`
- `/hatch/fetch_shared_url/{slug}`
- `/hatch/fetch_vms`
- `/hatch/latest_app_version/{id}`
- `/hatch/share/save/{shortcode}`
- `/hatch/subscription`
- `/hatch/subscription/change`
- `/hatch/teams`
- `/hatch/teams/`
- `/hatch/teams/{team_id}/session`
- `/hatch/vesta-auth/user-info`
- `/hatch/wallet/account-info`
- `/session`

Added `StefiPath` routes include `/muse/share/{id}` in addition to the `/hatch/*` entries above.

### Removed constants

- `https://api.muse.ai/ssh-access/tokens` (already unused in this client since the SSH backend was removed)

## Unchanged

- All 29 `JarvisPath` route signatures and their `const-string` sets are identical.
- Zero routes were removed from `StefiPath` or the dex path literal set.
- `delta.*` streaming event names have 0 additions and 0 removals.
- `x-hatch-waterfall-id`, `x-hatch-csrf-token`, `x-hatch-caa-reg-entry-point`, and `custom_reactions_facebook_thumbs_up_v1` header/capability string sets are identical.
- Live read-only checks against the current backend succeeded on 2026-12-06: `status`, `doctor --live`, `ping`, `model`, `quota`, `usage`, `threads`, `fs ls`, `fs stat`, `approvals`, `rpc GET /api/identity`, `rpc GET /api/activity`, and `rpc GET /api/session/list`.

## Not verified

- Mutating endpoints (`chat` send, `fs write` / `rm`, `approvals decide`, and OTP `login` flow) were not exercised during this read-only compatibility check.

## Verdict

No changes are required in `wire.rs` or `transport.rs` for `19.0.0.18.147`. Every route, header, and streaming event type this client relies on is unchanged, and read-only live gateway/REST checks pass.
