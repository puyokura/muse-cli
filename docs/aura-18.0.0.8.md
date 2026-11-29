# Aura 18.0.0.8.161 — what changed for this client

Artifact: `com.facebook.aura_18.0.0.8.161-1062301896_minAPI29(arm64-v8a)(nodpi)_apkmirror.com.apk`

## Manifest

- versionName: 16.0.0.11.159 -> 18.0.0.8.161
- versionCode: 1062101792 -> 1062301896
- targetSdk: 36 -> 37
- permissions: 67 -> 69
  - added `android.permission.CHANGE_NETWORK_STATE`
  - added `android.permission.POST_PROMOTED_NOTIFICATIONS`
  - added `android.permission.QUERY_ADVANCED_PROTECTION_MODE`
  - removed `android.permission.USE_FINGERPRINT`
- activities: 21 -> 26
  - added `com.facebook.aura.accountlinking.nativelinker.NativeLinkingActivity`
  - added `com.facebook.aura.auth.login.nativeflow.NativeLoginRecoveryActivity`
  - added `com.facebook.aura.browser.InAppBrowserActivity`
  - added `com.facebook.aura.preloads.partnerlaunch.PartnerLaunchActivity`
  - added `com.facebook.aura.skills.connect.ConnectorOAuthAuthTabActivity`
  - added `com.google.android.play.agesignals.AgeSharingConsentWrapperActivity`
  - removed `com.meta.wearable.web.WowWebViewActivity`
- services: 38 -> 40
  - added `com.facebook.aura.auth.sso.systemaccount.AuraSystemAccountAuthenticatorService`
  - added `com.facebook.aura.nodes.NodeCommandService`
  - added `com.facebook.secure.usdid.signing.CrossSigningService`
  - removed `com.facebook.aura.gateway.service.NodeCommandService`
- receivers: 30 -> 33
  - added `com.facebook.aura.auth.deviceid.fdid.AuraPhoneIdRequestReceiver`
  - added `com.facebook.aura.watchhandoff.WatchAppInstallReceiver`
  - added `com.facebook.aura.widgets.homescreen.clock.ClockWidgetReceiver`
  - added `com.facebook.secure.usdid.signing.CrossSigningBroadcastReceiver`
  - removed `com.meta.foa.infra.fdid.FoaPhoneIdRequestReceiver`
- providers: 5 -> 6
  - added `com.facebook.aura.auth.deviceid.fdid.AuraPhoneIdProvider`
  - added `com.facebook.aura.avatarassets.share.AvatarShareProvider`
  - removed `com.meta.foa.infra.fdid.FoaPhoneIdProvider`

## Endpoint literals

107 -> 124 path literals in the dex string tables.

### Added

- `/api/search/destinations`
- `/hatch/attribution/device_identifiers`
- `/hatch/auth/password_recovery/complete`
- `/hatch/auth/password_recovery/confirm_code`
- `/hatch/auth/password_recovery/lrr_start`
- `/hatch/auth/password_recovery/send_code`
- `/hatch/auth/password_recovery/start`
- `/hatch/auth/silent_auth/result`
- `/hatch/auth/two_factor/security_key_options`
- `/hatch/cvm_loading_video`
- `/hatch/device-orders/v1/address-validations`
- `/hatch/feature_invites/link_code`
- `/hatch/feature_invites/mine`
- `/hatch/native-auth/linking-dialog`
- `/hatch/native-auth/linking-token`
- `/hatch/native-auth/linking-web-auth`
- `/hatch/preloads/advertising-id`
- `/hatch/vm_lease_attestation/challenge`

### Removed

- `/hatch/wearables/comms_consent`

## Verdict

Every route this client uses is still present, and the live gateway answered
ping, doctor --live, threads, fs ls, model, quota, approvals, history and wake
against the 18.0.0.8 backend. The additions are app-side (password recovery,
native account linking, checkout, feature invites) plus two VM routes this CLI
does not call: `/hatch/vm_lease_attestation/challenge` and
`/hatch/attribution/device_identifiers`.
