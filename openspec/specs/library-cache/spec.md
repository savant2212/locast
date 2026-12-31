# library-cache Specification

## Purpose

Keep a host-local warm set of default-quality transcoded renditions of the library so playback continues from local artifacts when a remotely mounted library is unreachable: filled by slow background batching within a bandwidth budget, and yielding space to newer library additions over older, seldom-listened tracks.

## Requirements

### Requirement: Default-quality renditions are warmed by slow background batching
The system SHALL proactively maintain warm cache artifacts at the configured default quality rung for catalog tracks within the cache budget. Fill work SHALL run as throttled background processing with bounded concurrency and a rate cap, SHALL be triggered by library discoveries and queue proximity rather than whole-library batches, and SHALL never delay or starve on-demand playback transcodes.

#### Scenario: New file is warmed in the background
- **WHEN** a scan discovers a new or changed audio file in a reachable library root
- **THEN** its default-quality rendition is queued for background warming and appears as a cached artifact when complete

#### Scenario: Playback outranks fill work
- **WHEN** a playback transcode is requested while fill work is pending
- **THEN** the playback job proceeds without waiting for fill work, and the fill work resumes afterward

#### Scenario: Backlog trickles instead of bursting
- **WHEN** the warm set is far from the warming target (initial fill or a large batch of additions)
- **THEN** warming proceeds at the configured throttle over time rather than saturating bandwidth in a single batch

### Requirement: Over-budget eviction yields to newer and better-listened tracks
When warm artifacts exceed the budget watermark, the system SHALL evict in ascending retention-score order until back under the watermark, where the score combines recency of library addition with decayed listening heat across users and a floor protecting recently warmed, not-yet-played tracks. Tracks in any user's queue, tracks with an active stream, and in-flight jobs SHALL NOT be evicted. Eviction SHALL remove a track's cached artifacts as a unit.

#### Scenario: New album pushes the warm set over budget
- **WHEN** renditions of newly added library files push warm usage above the watermark
- **THEN** the oldest, least-listened artifacts are evicted first to return under the watermark

#### Scenario: Old but loved track survives
- **WHEN** an old track with recent listening activity competes with an old, never-played track for retention
- **THEN** the never-played track is evicted first

#### Scenario: Freshly warmed track is protected
- **WHEN** a track was recently warmed and has no listening history yet
- **THEN** it is not among the first eviction candidates

#### Scenario: Queued and playing tracks are pinned
- **WHEN** eviction runs while a track is in a user's queue, actively streaming, or mid-transcode
- **THEN** that track's artifacts survive eviction regardless of score

### Requirement: Cached artifacts are tracked in a queryable registry
The system SHALL maintain a registry of cached artifacts — track, quality rung, source fingerprint, size, and state — that reflects the on-disk cache set. The registry SHALL answer playable-now queries for queue planning and cache statistics without directory scans, and SHALL support reclaiming artifacts orphaned by library changes.

#### Scenario: Registry mirrors the cache
- **WHEN** artifacts are warmed or evicted
- **THEN** the registry gains or loses the corresponding rows, and startup reconciliation repairs any drift between registry and disk

#### Scenario: Playable-now query is cheap
- **WHEN** queue planning or the status surface asks which tracks are playable from cache
- **THEN** the registry answers from database state without enumerating the cache directory

#### Scenario: Orphaned artifact is reclaimed
- **WHEN** a library file changes so that a cached artifact's source fingerprint no longer matches the catalog
- **THEN** the orphaned artifact is eventually reclaimed and its registry row removed

### Requirement: Warming and eviction freeze during library outage
When a library root is degraded (unreachable), the system SHALL pause fill work for that root and pause eviction of its cached artifacts, resuming both when the root recovers.

#### Scenario: Outage pauses maintenance
- **WHEN** a library root transitions to degraded
- **THEN** fill work for that root stops and its cached artifacts are not evicted

#### Scenario: Recovery resumes maintenance
- **WHEN** the root becomes healthy again
- **THEN** fill work for newly discovered or changed files resumes and eviction becomes active again