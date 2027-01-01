# Spec Delta

## MODIFIED Requirements

### Requirement: Playback falls back to local cache when unavailable
The system SHALL keep playback available from local cache when the server is unavailable or unhealthy. When a playback-path operation fails — stream, skip feedback, queue advance, or queue fetch — the client SHALL probe server health and, if the server itself is unreachable or failing, continue playback from locally cached tracks, preferring pinned tracks, then prefetched upcoming tracks, then other cached tracks favoring liked / not-recently-played content without immediate repeats. When the server is healthy, a single failing track SHALL follow the normal skip/refresh path instead of the local fallback. Feedback events mirrored as pending SHALL be synced when the server recovers.

#### Scenario: Network loss during playback
- **WHEN** the network becomes unavailable while a cached track is available
- **THEN** the client continues playback from cached tracks without requiring server access

#### Scenario: Next track cannot be downloaded
- **WHEN** the client cannot download the next track from the server and the server-health probe also fails
- **THEN** the client fills the playing queue from locally cached tracks using the offline selection order (pinned first, then prefetched upcoming, then liked / not-recently-played cached tracks)

#### Scenario: Unhealthy server during playback
- **WHEN** a playback-path operation fails and the server-health probe fails (network error or server error)
- **THEN** the client continues playback from the cached queue and the mirrored feedback events are synced when the server recovers

#### Scenario: Healthy server keeps the normal path
- **WHEN** a track fails but the server-health probe succeeds
- **THEN** the client follows the normal skip/refresh path instead of falling back to the local cache

#### Scenario: Session expiry is not offline
- **WHEN** the server-health probe receives an authentication rejection
- **THEN** the client follows the authentication flow instead of the offline fallback

### Requirement: User can disable offline fallback
The system SHALL provide a per-device setting, enabled by default, that disables fallback to local cache when the server is unavailable or unhealthy. When disabled, the client SHALL NOT enter the offline fallback on any trigger: playback halts with an error status instead of falling back, preserving observability of server faults. The setting SHALL NOT disable the audio cache itself: prefetch, pin, and per-track cache-first playback remain active.

#### Scenario: Fallback disabled halts playback on server failure
- **WHEN** the setting is disabled and the server becomes unavailable or unhealthy during playback
- **THEN** the client halts playback with an error status instead of continuing from the local cache

#### Scenario: Cache remains active when fallback is disabled
- **WHEN** the setting is disabled
- **THEN** prefetch, pin, and cache-first playback of individual tracks continue to work

## ADDED Requirements

### Requirement: Client plays the personal radio queue
The system SHALL provide a client that authenticates a user, plays that user's continuous queue as discrete tracks, and exposes play, pause, skip, like, and dislike controls.

#### Scenario: User starts playback
- **WHEN** an authenticated user opens the client and starts playback
- **THEN** the client plays the current track from the user's queue and advances automatically when it ends

#### Scenario: User controls playback and feedback
- **WHEN** the user uses a play, pause, skip, like, or dislike control
- **THEN** the client applies the action and reports relevant feedback or playback events to the server when reachable

### Requirement: Client integrates with device media controls
The system SHALL expose current track metadata and basic playback controls through the device's media integration supported by the platform.

#### Scenario: Lock-screen controls reflect playback
- **WHEN** a track is playing in the client
- **THEN** the device media controls show track metadata and allow play, pause, and skip actions

### Requirement: Client caches tracks for offline playback
The system SHALL allow the client to automatically prefetch upcoming queue tracks and allow the user to pin tracks for local offline availability, subject to storage limits.

#### Scenario: Upcoming tracks are prefetched
- **WHEN** the user is online and playback is active
- **THEN** the client downloads the next 5 upcoming tracks into local cache at the selected quality within the user-settable audio cache cap (default 250 MB)

#### Scenario: User adjusts the cache cap
- **WHEN** the user changes the audio cache cap in the client's storage setting
- **THEN** the new per-device cap is applied to eviction (subject to the platform's available storage), and if it falls below the pinned total the user is warned and must unpin tracks

#### Scenario: Cached upcoming track is upgraded when traffic allows
- **WHEN** measured throughput allows and an upcoming cached track is below the default quality
- **THEN** the client downloads the higher-quality track and replaces the cached copy only after the download completes successfully, never downgrading

#### Scenario: User pins a track
- **WHEN** a user chooses to pin a track
- **THEN** the client retains that track in local cache for offline playback until the user unpins it or platform storage limits force removal

#### Scenario: Cache eviction respects pins
- **WHEN** cached audio exceeds the configured cap
- **THEN** the client removes unpinned prefetched tracks first (oldest / least-likely-to-play-next) and does not evict pinned tracks unless platform storage limits force it

## REMOVED Requirements

### Requirement: PWA plays the personal radio queue
Reason: renamed to "Client plays the personal radio queue" (implementation-neutral); semantics unchanged.

### Requirement: PWA integrates with device media controls
Reason: renamed to "Client integrates with device media controls" (implementation-neutral); semantics unchanged.

### Requirement: PWA caches tracks for offline playback
Reason: renamed to "Client caches tracks for offline playback" (implementation-neutral); semantics unchanged.