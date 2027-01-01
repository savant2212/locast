# Design

## Context

webauthn-rs 0.6 validates `clientDataJSON.origin` against the builder's allowed origins (`origins_match`, `&Url`-based) and rejects anything else with `InvalidRPOrigin` — surfaced to users as the generic `registration failed`. Browser ceremonies always match (the page's https origin); native Android ceremonies never do, because Credential Manager stamps the app facet origin `android:apk-key-hash:<base64url(SHA-256 of the APK signing cert)>` instead. This is documented Android behavior (Google passkey guide: verify the facet origin, "compare it against an allow list of approved apps"; Authelia #12495 is the same failure mode) and explicitly contemplated by W3C WebAuthn L3 §13.4.9 ("a web application with a companion native application might allow [origin] to be an operating system dependent identifier").

## Goals / Non-Goals

**Goals:**

- Accept the companion app's facet origin by explicit configuration; keep web origin validation byte-identical.
- Use the mechanism webauthn-rs sanctions for exactly this (`append_allowed_origin` — "enabling use with iOS or Android native 'webauthn-like' APIs").
- Make the next provider/platform facet difference diagnosable without server redeployments.

**Non-Goals:**

- No origin-check bypass or per-ceremony relaxation (the check stays on for every client).
- No automatic facet-hash derivation (the server cannot know the APK cert; it is a deployment fact, like the DAL file).
- No iOS handling yet (same mechanism when an iOS client exists; its facet format differs).

## Decisions

1. **Config-shaped acceptance**: `webauthn.native_origins: Vec<String>` (serde default empty). Each entry is `Url::parse`d and appended to the allowed-origin list; validation is exact URL equality inside webauthn-rs. No wildcard/prefix matching — an unrecognized facet string is rejected like any other origin.
2. **Facet hash encoding**: base64url (unpadded) of the raw SHA-256 of the APK signing certificate, per Google's reference behavior; the value is computed from the same signing key the DAL file names (android-app design D11) — one trust statement, two enforcement points.
3. **Deploy ordering**: `deny_unknown_fields` means the old binary refuses the new config key — ship the binary first, add the config key, restart. (Sequencing recorded in the change's tasks.)
4. **App-side telemetry over server-side**: the provider-stamped origin is logged by the app before verify (logcat), because the server only sees the rejected credential inside webauthn-rs and the error carries no value; the app has the payload in memory. Keeps the server surface unchanged.

## Risks / Trade-offs

- **A misconfigured facet string is a silent no-op** (parsed but never matched) — mitigated by the app telemetry: the drill logcat shows exactly what the device stamped.
- **Multiple signing keys** (debug + future release): each facet hash must be listed; forgetting one reproduces this failure for that build. The DAL file already has the same multiplicity (android-app D11).
- **Future platform Credential Manager (API 34+, GMS-less path)** may stamp a different facet format — the telemetry exists precisely to catch that without guesswork.