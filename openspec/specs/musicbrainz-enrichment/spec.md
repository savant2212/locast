# musicbrainz-enrichment Specification

## Purpose

Provide canonical MusicBrainz-derived identities, genres, tags, and artist similarity hints for catalog tracks and imported listening history, cached locally in SQLite so sequencing never depends on external services.

## Requirements

### Requirement: Catalog and imported listens carry canonical MusicBrainz identifiers when available
The system SHALL store MusicBrainz identifiers (`recording_mbid`, `artist_mbid`, `release_mbid`, `release_group_mbid`) from file tags or known mappings on logical tracks and imported listening events, and SHALL use them as the preferred key for canonical matching before falling back to normalized metadata.

#### Scenario: Tagged file binds to a canonical recording identity
- **WHEN** an indexed audio file contains MusicBrainz recording/artist identifier tags
- **THEN** the system records those MBIDs on the logical track and uses them for metadata enrichment and identity matching

#### Scenario: MBID matches tracks with differing tag spelling
- **WHEN** two catalog tracks or listens carry the same `recording_mbid` but differ in artist/title capitalization or punctuation
- **THEN** the system treats them as the same canonical recording

### Requirement: External metadata enrichment is batched, unknown-only, and interval-throttled
The system SHALL obtain MusicBrainz-derived metadata exclusively through batched requests for sets of unknown or expired MBIDs that are not already present in the local cache, enforcing a mandatory minimum interval between external requests and retry/backoff on rate limits or transient failures.

#### Scenario: Batch of unknown MBIDs is enriched once
- **WHEN** newly indexed tracks or an imported history introduce unknown recording MBIDs
- **THEN** the system deduplicates them, submits them in batches to the configured metadata API, caches the returned canonical genres/tags and artist/release details, and does not re-request already cached MBIDs within the refresh TTL

#### Scenario: Mandatory request interval is respected
- **WHEN** multiple enrichment batches are pending
- **THEN** the system waits at least the configured minimum interval between consecutive external API requests and backs off on HTTP 429/5xx responses

#### Scenario: Enrichment failure does not disrupt playback or sequencing
- **WHEN** the external metadata API is unavailable, rate-limits requests, or times out
- **THEN** the system preserves cached data, records retryable job state, and continues serving the queue using local metadata

### Requirement: Enriched metadata is cached locally and feeds sequencing
The system SHALL store enriched MusicBrainz metadata (including canonical genre identifiers, genre/tag names, tag counts, artist credits, release year, and provenance/refresh timestamp) in SQLite, make it readable without external calls on the playback and sequencing path, and expose it to per-genre inclination, tag affinity, context-shift clusters, and discovery ranking.

#### Scenario: Canonical genres inform per-genre inclination
- **WHEN** a track has cached MusicBrainz genres
- **THEN** the sequencer uses those canonical genres when computing per-genre inclination and tag affinity

#### Scenario: Similar-artist hints inform discovery
- **WHEN** cached similar-artist hints are available for a user's preferred artists
- **THEN** discovery picks may prefer local tracks by similar artists while keeping the non-zero genre floor and artist share caps

#### Scenario: Manual dedupe decisions remain authoritative
- **WHEN** cached MusicBrainz metadata suggests a grouping that conflicts with an administrator's manual merge/split/override decision
- **THEN** the administrator's decision governs the catalog

### Requirement: Metadata provenance and licensing are tracked
The system SHALL record the source and refresh timestamp of cached external metadata and distinguish CC0 core data from CC BY-NC-SA licensed tags, genres, ratings, and annotations.

#### Scenario: Cached field records its source
- **WHEN** genre/tag data is stored from an external MusicBrainz-derived source
- **THEN** the record includes provenance and refresh timestamp so it can be refreshed, attributed, or removed
