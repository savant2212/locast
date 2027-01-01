# Spec Delta

## ADDED Requirements

### Requirement: Library I/O is isolated from the request path
The system SHALL NOT allow library access to block request processing. Scanning, periodic recheck snapshots, audio probing, fingerprinting, and warm-set fill I/O run outside of request handling. When a library root is slow or temporarily unavailable, the library surface degrades (root health, degraded mode, cache-served playback) while the system continues to serve HTTP requests — liveness, static assets, authenticated API, degraded-mode responses — without waiting on library I/O.

#### Scenario: Requests are served during a scan of a slow mount
- **WHEN** a scan is in progress against a configured root served over a high-latency mount
- **THEN** HTTP requests are served without waiting for the scan; response latency is not coupled to library-I/O progress

#### Scenario: A slow root degrades indexing, not serving
- **WHEN** a configured root becomes slow but remains reachable
- **THEN** the system keeps serving requests while indexing the root in the background, and the scan completes without manual intervention or restart

#### Scenario: Periodic rechecks do not stall requests
- **WHEN** a scheduled or reactive recheck (directory snapshot, rescan, probe, or fingerprint pass) runs against a slow root
- **THEN** request handling is unaffected for the duration of the recheck