# Proposal

## Why

The client-facing specs are written in PWA terms: `offline-playback` describes "a PWA" throughout (20 flavored spots across all 5 requirements), `audio-delivery` and `listen-history-import` reference browsers/PWAs, and `personal-sequencing` has one PWA-flavored scenario. The next change adds a native Android client (Android Auto mandatory, scope: core radio + full offline semantics) — and other implementations may follow. The basic parts — playback behavior, server interaction, authentication — must be identical across implementations; implementation-flavored wording forces each implementation to re-derive the same semantics and invites drift.

## What Changes

- **Generalize the client-facing requirements to implementation-neutral wording**: actor "PWA" → "the client"; browser-specific mechanisms → platform-neutral ("media integration supported by the platform", "subject to the platform's available storage"); web-specific nouns dropped ("blob" → "cached track/copy"). **Semantics stay exactly as drilled** — every SHALL obligation, WHEN/THEN condition, selection order, cap/pin/eviction policy, probe-fallback behavior, and disable-setting scope is unchanged; only actor/mechanism wording changes.
- **Requirement renames** where the name itself was PWA-flavored ("PWA plays the personal radio queue" → "Client plays the personal radio queue", etc.); the delta's MODIFIED blocks carry the new names.
- **Purpose lines** (offline-playback, audio-delivery, listen-history-import) neutralized at sync — the delta format covers requirements only.
- **No code changes**: the PWA already satisfies the generalized semantics (they were written from its behavior and drilled against it). `user-auth` is verified already implementation-neutral — no delta.

## Capabilities

### New Capabilities

(none)

### Modified Capabilities

- `offline-playback`: all 5 requirements + scenarios neutralized (actor, mechanisms, requirement renames).
- `audio-delivery`: "Server transcodes audio on the fly" — "browser-playable/compatible" → "client-playable".
- `listen-history-import`: "Users import their own ListenBrainz export from the PWA" → "Users import their own ListenBrainz export" (+ scenario neutralization).
- `personal-sequencing`: "System records per-user playback feedback" — scenario example "the PWA is closed mid-track" → "the client is closed mid-track".

## Impact

- Spec text only: no server or client code changes, no drills (behavior is unchanged by construction; verification is validation + a neutrality audit).
- Establishes the semantic baseline the `android-app` change implements against; future client implementations satisfy the same baseline.
- Recorded follow-ups unaffected (PWA implementation details like the service worker and install prompt are code, not spec, and stay).