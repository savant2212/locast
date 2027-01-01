# Tasks

## 1. Deltas

- [x] 1.1 `offline-playback`: neutralize all 5 requirements + scenarios per the design vocabulary (actor "PWA" → "the client"; requirement renames "PWA …" → "Client …"; "media integration supported by the browser" → "… by the platform"; "clamped to the browser's available quota" → "subject to the platform's available storage"; "blob" → "cached track/copy"; "storage quota" → "platform storage limits"). Semantics preserved verbatim.
- [x] 1.2 Light-touch deltas: `audio-delivery` ("browser-playable/compatible" → "client-playable"), `listen-history-import` (requirement + scenario renames/neutralization), `personal-sequencing` (scenario example "the PWA is closed mid-track" → "the client is closed mid-track").
- [x] 1.3 Neutrality audit: no implementation-specific mechanism wording (PWA, IndexedDB, browser, blob, service worker) remains in any generalized requirement/scenario text; `user-auth` confirmed already neutral (no delta); diff review confirms no SHALL obligation, condition, number, or ordering changed.

## 2. Verification

- [x] 2.1 `openspec validate` green for the change; sync (manual merge incl. the three purpose-line updates) then `openspec validate --specs` green; record evidence in the change's verification notes.