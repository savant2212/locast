# Spec Delta

## MODIFIED Requirements

### Requirement: Playback falls back to local cache when unavailable
The system SHALL keep playback available from local cache when the server is unavailable or unhealthy. When a playback-path operation fails — stream, skip feedback, queue advance, or queue fetch — the PWA SHALL probe server health and, if the server itself is unreachable or failing, continue playback from locally cached tracks, preferring pinned tracks, then prefetched upcoming tracks, then other cached tracks favoring liked / not-recently-played content without immediate repeats. When the server is healthy, a single failing track SHALL follow the normal skip/refresh path instead of the local fallback. Feedback events mirrored as pending SHALL be synced when the server recovers.

#### Scenario: Network loss during playback
- **WHEN** the network becomes unavailable while a cached track is available
- **THEN** the PWA continues playback from cached tracks without requiring server access

#### Scenario: Next track cannot be downloaded
- **WHEN** the PWA cannot download the next track from the server and the server-health probe also fails
- **THEN** the PWA fills the playing queue from locally cached tracks using the offline selection order (pinned first, then prefetched upcoming, then liked / not-recently-played cached tracks)

#### Scenario: Unhealthy server during playback
- **WHEN** a playback-path operation fails and the server-health probe fails (network error or server error)
- **THEN** the PWA continues playback from the cached queue and the mirrored feedback events are synced when the server recovers

#### Scenario: Healthy server keeps the normal path
- **WHEN** a track fails but the server-health probe succeeds
- **THEN** the PWA follows the normal skip/refresh path instead of falling back to the local cache

#### Scenario: Session expiry is not offline
- **WHEN** the server-health probe receives an authentication rejection
- **THEN** the PWA follows the authentication flow instead of the offline fallback

## ADDED Requirements

### Requirement: User can disable offline fallback
The system SHALL provide a per-device setting, enabled by default, that disables fallback to local cache when the server is unavailable or unhealthy. When disabled, the PWA SHALL NOT enter the offline fallback on any trigger: playback halts with an error status instead of falling back, preserving observability of server faults. The setting SHALL NOT disable the audio cache itself: prefetch, pin, and per-track cache-first playback remain active.

#### Scenario: Fallback disabled halts playback on server failure
- **WHEN** the setting is disabled and the server becomes unavailable or unhealthy during playback
- **THEN** the PWA halts playback with an error status instead of continuing from the local cache

#### Scenario: Cache remains active when fallback is disabled
- **WHEN** the setting is disabled
- **THEN** prefetch, pin, and cache-first playback of individual tracks continue to work