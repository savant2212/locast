# Spec Delta

## ADDED Requirements

### Requirement: Serving continues from cache during library outage
The system SHALL serve a track from a Ready cache artifact without accessing its source file. When the chosen source is unreachable and no artifact exists for the requested quality rung, the system SHALL return a retryable service-unavailable error rather than not-found, so clients can skip to another track. During an outage, a requested rung without a cached artifact SHALL NOT be silently substituted with a different rung.

#### Scenario: Cached track plays while the mount is down
- **WHEN** a track whose default-quality artifact is cached is requested while its library root is unreachable
- **THEN** the artifact is served with the usual range/seek semantics without any source-file access

#### Scenario: Outage miss is retryable, not absent
- **WHEN** a track is requested with no cached artifact for the requested rung and its source is unreachable
- **THEN** the response is a retryable service-unavailable error, not not-found, and the track remains known to the system

#### Scenario: Requested rung is not substituted during outage
- **WHEN** a client requests a quality rung that has no cached artifact while the source is unreachable
- **THEN** the request fails retryably and the client advances to another track instead of receiving a different rung

#### Scenario: Normal operation is unchanged
- **WHEN** the source is reachable
- **THEN** serving behaves as before: a cache hit serves the artifact and a miss transcodes on demand