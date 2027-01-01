# android-app Specification

## Purpose

The Android client's platform requirements — passkey authentication with native ceremonies, Android Auto and media-control integration, background playback continuity, the native track cache, resilient cache fallback with its disable toggle, and server-endpoint configuration for self-hosted instances.

## Requirements

### Requirement: Android client authenticates with passkeys
The Android client SHALL authenticate users through platform passkey ceremonies — enrollment with an administrator-issued single-use token and login with a credential assertion — SHALL maintain a per-device remembered login, and SHALL establish and terminate server sessions. Passkey-provider mechanics SHALL be isolated behind a provider interface, with the GMS Credential Manager backport as the initial adapter, such that no feature outside the auth adapter depends on Google Play services. When no working passkey provider is present, the client SHALL surface a clear authentication-unavailable state instead of failing opaquely.

#### Scenario: Enrollment with a token
- **WHEN** a user enters a valid administrator-issued enrollment token and completes the platform passkey creation ceremony
- **THEN** the credential is registered, a session is established on the device, and the remembered login is stored

#### Scenario: Remembered-login zero-typing login
- **WHEN** a device with a remembered login initiates login
- **THEN** the platform scopes the assertion to that user's credentials and a single passkey assertion completes the login with no typing

#### Scenario: Authentication failure is indistinguishable
- **WHEN** a login fails (unknown credential or failed assertion)
- **THEN** the client surfaces an error that does not reveal which case occurred, per the user-auth baseline

#### Scenario: Passkey provider unavailable
- **WHEN** the device has no working passkey provider
- **THEN** the client explains that authentication is unavailable instead of failing opaquely

### Requirement: Android client plays the personal radio with Android Auto integration
The Android client SHALL play the user's continuous queue as discrete tracks with automatic advance per the offline-playback baseline, and SHALL expose current-track metadata (title, artist, album, and artwork where available) and transport controls (play, pause, next, previous) through the platform media session, so that Android Auto head units, lock screens, and notification surfaces operate playback. Per-track quality selection SHALL adapt to measured download throughput per the audio-delivery baseline.

#### Scenario: Head-unit controls playback
- **WHEN** a track is playing and the user operates the Android Auto transport controls (play, pause, next, previous)
- **THEN** the client applies the action — next advances the queue and previous follows the client's established track-navigation rule

#### Scenario: Head unit shows metadata
- **WHEN** a track starts playing
- **THEN** the connected Android Auto head unit shows the track's title, artist, album, and available artwork

#### Scenario: Lock-screen and notification controls
- **WHEN** a track is playing
- **THEN** lock-screen and notification media controls show the track metadata and allow play, pause, and skip

#### Scenario: Quality adapts to throughput
- **WHEN** measured download throughput changes
- **THEN** the next track's stream request selects the ladder rung accordingly, per the audio-delivery baseline

### Requirement: Android client keeps playback continuous in the background
The Android client SHALL continue playback while the app is in the background through a foreground media service, and SHALL apply the platform's audio-focus behavior for interruptions (e.g., navigation guidance), resuming playback appropriately when focus returns.

#### Scenario: Playback continues in the background
- **WHEN** the user leaves the app (screen off or another app in the foreground)
- **THEN** playback continues uninterrupted

#### Scenario: Navigation interruption
- **WHEN** an audio-priority application (e.g., navigation guidance) takes audio focus
- **THEN** playback is ducked or paused per platform convention and resumes appropriately when focus returns

### Requirement: Android client caches tracks on platform storage
The Android client SHALL implement the offline-playback cache baseline — prefetch of upcoming tracks, user pinning, a per-device cache cap (default 250 MB), pin-respecting eviction, and quality upgrade without downgrade — on native file storage subject to platform storage limits.

#### Scenario: Prefetch fills the native cache
- **WHEN** the user is online and playback is active
- **THEN** the client downloads the next 5 upcoming tracks into the native cache at the selected quality within the cap

#### Scenario: Cap governs eviction
- **WHEN** cached audio exceeds the configured cap
- **THEN** unpinned prefetched tracks are evicted first (oldest / least-likely-to-play-next) and pinned tracks are not evicted except under platform storage pressure

#### Scenario: Upgrade without downgrade
- **WHEN** measured throughput allows and an upcoming cached track is below the default quality
- **THEN** the client replaces it with the higher-quality copy only after the download completes successfully

### Requirement: Android client falls back to cache when the server is unavailable
The Android client SHALL implement the offline-playback fallback baseline: on any playback-path operation failure it SHALL probe server health; when the server is unreachable or failing it SHALL continue playback from the cached queue in the offline selection order; when the server is healthy it SHALL keep the normal skip/refresh path; it SHALL defer re-syncing the server queue until the current track's natural boundary (end or skip); it SHALL sync mirrored pending feedback when the server recovers; and it SHALL honor the per-device disable setting (default on) — when disabled it SHALL NOT fall back and SHALL surface honest error statuses while the cache, prefetch, and pin remain active.

#### Scenario: Fallback during an outage
- **WHEN** a playback-path operation fails, the server-health probe also fails, and the setting is enabled
- **THEN** playback continues from the cached queue in the offline selection order

#### Scenario: Deferred re-sync at the boundary
- **WHEN** the server recovers while the client is in fallback
- **THEN** the current track plays to its natural boundary (end or skip) before the server queue resumes

#### Scenario: Pending feedback syncs on recovery
- **WHEN** the server recovers
- **THEN** mirrored feedback events are delivered (server-side UUID dedupe makes replays idempotent)

#### Scenario: Disabled setting halts honestly
- **WHEN** the setting is disabled and the server becomes unavailable or unhealthy
- **THEN** the client halts with an error status instead of falling back, and prefetch, pin, and cache-first playback continue to work

### Requirement: Client is configured with a server endpoint
The client SHALL let the user configure the locast server endpoint (URL) of their self-hosted instance, SHALL use it for all API and stream traffic, and SHALL rely on platform-standard TLS validation. On first launch without a configured endpoint, the client SHALL prompt for one before authentication. Cached personal state SHALL be scoped to the configured endpoint and the authenticated user.

#### Scenario: First-launch configuration
- **WHEN** the app starts without a configured server
- **THEN** the user is prompted for the server URL before authentication

#### Scenario: Unreachable endpoint
- **WHEN** the configured endpoint cannot be reached
- **THEN** the client surfaces a clear connection error — during playback, the fallback baseline applies

#### Scenario: Personal state is endpoint-scoped
- **WHEN** the user switches to a different server endpoint
- **THEN** cached personal state (queue mirror, flags, audio cache) from the previous endpoint is not served for the new one until that user authenticates there

### Requirement: Native passkey enrollment is bound to the server by Digital Asset Links
The deployment of the configured endpoint SHALL serve Digital Asset Links (`/.well-known/assetlinks.json`) at its host, binding the Android client's package name and APK signing-certificate SHA-256 fingerprint to the relying-party ID, so the platform credential manager can validate the RP ID for native registration; the binding SHALL carry both the credential-delegation and URL-handling relations required for passkey creation. When the binding is missing or stale (for example after a signing-key change), the client SHALL surface the credential manager's rejection as a typed failure with a clear message, never an opaque crash.

#### Scenario: Enrollment proceeds when the DAL binding is valid
- **WHEN** the endpoint serves an assetlinks.json binding the installed app's package and signing fingerprint to the RP ID
- **THEN** the platform credential manager proceeds to the creation ceremony

#### Scenario: Missing binding fails with a clear diagnostic
- **WHEN** the endpoint serves no valid DAL binding for the installed app
- **THEN** the credential manager rejects the creation and the client surfaces the rejection reason rather than crashing

### Requirement: Android client enrolls by scanning the enrollment QR code
The Android client SHALL offer to capture the enrollment token by scanning the QR code the administrator CLI prints (the enrollment URL), SHALL parse the scanned URL and use its token for the passkey creation ceremony, and SHALL reject a QR whose enrollment URL host does not match the configured server endpoint with a clear error instead of spending the token against the wrong server. When camera access is unavailable or denied, the client SHALL surface a clear state and keep manual token entry available.

#### Scenario: Scanned enrollment URL fills the token
- **WHEN** the user scans a QR encoding the enrollment URL of the configured server
- **THEN** the token field is filled from the URL and the user proceeds with the creation ceremony explicitly

#### Scenario: QR from a different server is rejected
- **WHEN** the scanned enrollment URL's host differs from the configured endpoint
- **THEN** the client reports the mismatch and does not use the token

#### Scenario: Camera unavailable keeps manual entry
- **WHEN** camera access is denied or no camera is present
- **THEN** the client explains the state and manual token entry remains available