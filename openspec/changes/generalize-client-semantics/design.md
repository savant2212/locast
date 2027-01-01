# Design

## Context

The client-facing specs accumulated PWA-flavored wording as they were written around the PWA implementation: `offline-playback` (all 5 requirements), `audio-delivery` (browser-playable transcode target), `listen-history-import` (PWA upload action), `personal-sequencing` (one scenario example). The native Android client (next change) must satisfy the same basic semantics — playback behavior, server interaction, authentication — and the user's direction is that these stay identical across implementations, with other implementations possible.

`user-auth` was audited: already implementation-neutral (the ceremony contract, remembered-login semantics, and session isolation are written client-agnostically) — no delta needed.

## Goals / Non-Goals

**Goals:**

- One semantic baseline: any client implementation (PWA today, Android app next, possibly others) satisfies the same playback / server-interaction / auth requirements.
- Zero behavior change: the PWA satisfies the generalized text as written (the semantics were written from its behavior and drill-verified).

**Non-Goals:**

- No code changes (server or PWA); no drills — verification is validation + neutrality audit.
- No spec restructuring: capability names, requirement boundaries, and the `offline-playback` scope stay; only wording and PWA-flavored requirement names change.
- No PWA-specific requirements added (service worker, install prompt are implementation artifacts, not spec).

## Decisions

1. **Vocabulary**: actor term "the client" (replaces "the PWA" in requirement text and scenarios); "the platform" for device-level mechanisms ("media integration supported by the platform", "platform storage limits"); web-specific nouns dropped ("blob" → "cached track / cached copy"). "Client" was chosen over "app"/"application" because the baseline spans PWA, native, and any future implementation.
2. **Semantics are frozen**: every SHALL obligation, WHEN/THEN condition, ordering, default, and scope boundary is preserved verbatim — only actor/mechanism wording changes. The drill evidence behind the fallback requirement (probe convergence, deferred semantics, disable-setting scope) carries over unchanged.
3. **Requirement renames use REMOVED + ADDED**: archive matching is name-based — the validator refuses a MODIFIED block whose header is not found in the base spec ("Archive would refuse this delta … not found"). PWA-flavored names are therefore removed under the old header and re-added under the new one ("PWA plays…" → "Client plays…", "Users import their own ListenBrainz export from the PWA" → "Users import their own ListenBrainz export"), each REMOVED entry carrying the rename reason; semantics unchanged. Same-name requirements stay MODIFIED. Scenario names are neutralized within their blocks ("User uploads an export in the PWA" → "User uploads an export").
4. **Purpose lines are sync-time work**: the delta format covers requirements only — the three flavored purpose lines (offline-playback, audio-delivery, listen-history-import) are updated during the manual sync and recorded in the verification notes.
5. **Storage wording**: the PWA's "clamped to the browser's available quota" becomes "subject to the platform's available storage" — the user cap remains the enforced value on every platform; platform storage limits are the advisory outer bound (native file caches enforce the cap directly).

## Risks / Trade-offs

- **Duplication vs drift**: generalized text is one baseline, but a future semantic change must update it once and consider every implementation — accepted: that is the point of the baseline (and the PWA is effectively frozen in favor of native development).
- **Renames break external references**: nothing outside the specs references requirement names (no code comments or docs cite them) — checked by the neutrality audit's grep pass.
- **Wording-only change can hide intent shifts**: mitigated by the audit rule — any diff that changes a SHALL obligation, condition, number, or ordering is rejected, not just reworded.