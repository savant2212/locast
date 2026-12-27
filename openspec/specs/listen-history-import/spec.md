# listen-history-import Specification

## Purpose

Allow each authenticated user to import their own ListenBrainz listening history from the PWA to seed personal sequencing without a cold-start period.

## Requirements

### Requirement: Users import their own ListenBrainz export from the PWA
The system SHALL provide an authenticated PWA action for a user to upload a ListenBrainz export ZIP and SHALL scope the imported data strictly to the authenticated session user, ignoring any username or user ID contained in the archive. The administrator SHALL NOT have an import endpoint for another user's history.

#### Scenario: User uploads an export in the PWA
- **WHEN** an authenticated user selects and uploads a ListenBrainz export ZIP from the PWA
- **THEN** the system imports the listens into that user's private history and reports a summary of imported, library-matched, and taste-only listens

#### Scenario: Archive identity cannot override session identity
- **WHEN** an uploaded archive's `user.json` names a different user than the authenticated session
- **THEN** the system still attributes all imported listens to the authenticated session user

#### Scenario: Re-uploading the same export is idempotent
- **WHEN** a user uploads the same ListenBrainz export more than once
- **THEN** listens are deduplicated by `(listened_at, recording_msid)` and no duplicate signal is created

### Requirement: Imported listens are validated and stored safely
The system SHALL stream-parse `listens/**/*.jsonl` from the ZIP with limits on upload size, entry count, uncompressed bytes, and line length, require authentication and rate limiting, protect against cross-site requests, and mark import responses and stored personal data as private (`no-store`, never shared between users).

#### Scenario: Malformed or oversized archive is rejected
- **WHEN** an uploaded archive exceeds configured size/entry/uncompressed limits or contains malformed JSONL
- **THEN** the system rejects the import with a clear error without exhausting memory or affecting existing history

#### Scenario: Personal listening data stays private
- **WHEN** another user or an unauthenticated client requests an imported history or status
- **THEN** access is denied and authenticated responses are marked `no-store`

### Requirement: Imported listens seed preference signals without overriding explicit feedback
The system SHALL record each imported listen as an imported completed-play implicit positive signal that decays over time, never as an explicit like or dislike, and SHALL allow the user to clear or replace their imported history.

#### Scenario: Imported listens seed genre inclination
- **WHEN** a user imports historical listens
- **THEN** those listens contribute decayed positive signals to per-genre inclination, artist affinity, and discovery grounding, producing a personalized queue without requiring new feedback

#### Scenario: Explicit dislike still wins over imported history
- **WHEN** a user dislikes a track that appeared frequently in their imported listens
- **THEN** the explicit dislike excludes that track despite the imported positive signal

#### Scenario: User clears imported history
- **WHEN** a user clears or replaces imported listening data
- **THEN** the imported signals are removed and the sequencer recomputes from remaining data

### Requirement: Unmatched listens still contribute taste signals
The system SHALL match imported listens to logical tracks by `recording_mbid` first and normalized `(artist, title, duration)` second, and SHALL retain unmatched listens for inclination, affinity, and discovery while queueing unknown MBIDs for batched metadata enrichment.

#### Scenario: Listen matches a catalog track by MBID
- **WHEN** an imported listen's `recording_mbid` matches a catalog track or enriched MBID
- **THEN** the listen is linked to that logical track

#### Scenario: Listen with no local catalog match still shapes taste
- **WHEN** an imported listen has no corresponding file in the local library
- **THEN** its genre/artist metadata still contributes to the user's inclination and discovery preferences (steering toward new local bands in those genres) and its unknown MBID is queued for enrichment
