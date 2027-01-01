# library-indexing Specification

## Purpose

Provide a shared catalog of the local audio collection by scanning files and extracting metadata so tracks can be discovered, sequenced, and streamed.

## Requirements

### Requirement: Multiple configured library roots are scanned
The system SHALL scan all administrator-configured library roots (including local disks and network-attached storage) for ffmpeg-decodable audio files and create or update catalog entries for discovered files.

#### Scenario: Initial scan indexes audio files from all roots
- **WHEN** an administrator configures multiple library roots and a scan runs
- **THEN** the system records catalog entries for supported audio files found under every configured root

#### Scenario: Unsupported or corrupt files are skipped
- **WHEN** a scanned file cannot be decoded by ffmpeg/ffprobe
- **THEN** the system logs the failure, skips the file, and continues indexing the remaining library

### Requirement: Rescan is scheduled and reactive
The system SHALL run rescans on a configured schedule and in response to filesystem change notifications (such as new files appearing in a configured root), and SHALL support a manual admin-triggered rescan.

#### Scenario: Scheduled rescan reflects library changes
- **WHEN** a scheduled scan runs after files are added, removed, or changed under a configured root
- **THEN** the catalog adds new files, updates changed files, and marks removed files unavailable

#### Scenario: New files trigger a rescan
- **WHEN** new audio files appear in a watched directory and filesystem notifications are available
- **THEN** the system detects and indexes the new files without waiting for the next scheduled scan

### Requirement: Catalog stores playback-relevant metadata and file sources
The system SHALL store logical tracks with stable identities and, for each track, one or more file sources containing file location/encoding information and metadata needed for sequencing and playback (at minimum: duration and available tag values such as title, artist, album, genre, and year).

#### Scenario: Tagged file yields metadata and a source
- **WHEN** a scanned audio file contains tags
- **THEN** the catalog records its file source, duration, and extracted tag values on a logical track

#### Scenario: MusicBrainz identifiers in file tags are preserved
- **WHEN** a scanned audio file contains MusicBrainz identifier tags (recording, artist, release, or release-group MBIDs)
- **THEN** the catalog stores those identifiers on the logical track/file source for canonical matching and metadata enrichment

#### Scenario: Missing tags do not block indexing
- **WHEN** a scanned audio file is missing one or more tag values
- **THEN** the system still creates a playable entry with the available metadata and a usable display fallback

#### Scenario: Removed source does not discard other sources
- **WHEN** one encoding of a logical track is removed from disk while another encoding remains
- **THEN** the removed file source is marked unavailable and the logical track stays playable via the remaining source

### Requirement: Duplicate encodings are grouped with manual ambiguity resolution
The system SHALL group files as one logical track when normalized artist, album, and title match and duration is within a configured tolerance, and SHALL NOT automatically merge ambiguous cases; ambiguous candidates SHALL be surfaced for manual administrator resolution (merge, split, or override).

#### Scenario: Differently encoded copies of the same song are grouped
- **WHEN** two scanned files have matching normalized artist/album/title and durations within tolerance
- **THEN** the system represents them as one logical track with multiple file sources

#### Scenario: Ambiguous duplicates are not auto-merged
- **WHEN** two files share artist and title but differ in album or duration beyond tolerance, or have missing/conflicting tags
- **THEN** the system keeps them as separate playable entries and lists them for manual administrator resolution

#### Scenario: Manual resolution overrides automatic grouping
- **WHEN** an administrator uses the authenticated admin view to merge, split, or mark a group as never auto-group
- **THEN** the catalog reflects that decision and subsequent rescans preserve it

### Requirement: Catalog is shared across users
The system SHALL maintain a single shared library catalog that is available to all authenticated users.

#### Scenario: Indexed track is visible to any user
- **WHEN** a logical track has been indexed into the catalog
- **THEN** any authenticated user can be served that track through the system's playback and sequencing capabilities, subject to normal availability

### Requirement: Missing metadata is completed from library paths and filenames

The system SHALL complete catalog fields (artist, album, title) missing from an audio file's tags from the file's directory position and filename within the configured library root. Derivation SHALL fill only empty fields — tagged values always win — and SHALL leave a field empty rather than fabricate an unconfident value; such tracks remain indexed and playable.

#### Scenario: Untagged file under an artist/album structure is completed

- **WHEN** an untagged (or partially tagged) file is indexed at a path shaped like `Artist/…/Album dir/NN - Title.ext`
- **THEN** the catalog records artist from the directory structure, album from the album directory (structural directories such as numbered type labels, disc markers, and collection shelves skipped), and title from the filename with the leading track number stripped

#### Scenario: Tags always win over derivation

- **WHEN** a file's tags provide a field and its path suggests a different value for that field
- **THEN** the tagged value is stored unchanged

#### Scenario: Edition markers survive in derived titles

- **WHEN** a filename carries an edition marker (e.g. `01 Through Glass (Single Edit)`)
- **THEN** the derived title keeps the edition marker, so differently-edited copies of a song remain distinct catalog entries

#### Scenario: Conflicting filename split is not trusted

- **WHEN** filename parsing suggests an artist that conflicts with the artist derived from the directory structure
- **THEN** the filename is kept verbatim (minus the track number) as the title instead of applying the conflicting split

#### Scenario: Non-Latin and accented filenames parse

- **WHEN** a filename contains Cyrillic or accented characters (e.g. `04 - Вечная любовь`, `02 Nytt Land - Völuspá (…).mp3`)
- **THEN** the derived title and artist carry those characters through unchanged

#### Scenario: Existing incomplete rows heal on rescan

- **WHEN** a catalogued track has an empty artist, album, or title and a rescan re-probes its source file
- **THEN** the missing fields are completed from tags or derivation, and previously stored non-empty values are never rewritten

#### Scenario: Unparseable path leaves fields empty and the track playable

- **WHEN** neither tags, directory structure, nor filename yield a confident value for a field
- **THEN** that field remains empty, the track is still indexed, sequenced, and playable, and it appears on the administrator's incomplete-metadata review list

### Requirement: Administrator reviews and repairs tracks with incomplete metadata

The system SHALL provide an authenticated administrator page listing catalog tracks that are missing artist, album, or title, showing each track's known fields, its missing fields, and its source location. Each listed track SHALL be playable in place without affecting playback history, feedback signals, or queue state, and SHALL be editable by the administrator. Saved edits SHALL persist across rescans and SHALL NOT be overwritten by later tag probing or path derivation.

#### Scenario: Review list shows only incomplete tracks

- **WHEN** an administrator opens the incomplete-metadata page
- **THEN** it lists exactly the tracks with at least one empty artist/album/title field, each with its source path, known fields, missing fields marked, and a stable paginated order

#### Scenario: Administrator listens to a listed track in place

- **WHEN** the administrator starts playback of a listed track from the page
- **THEN** the track streams as a preview (lowest quality rung, nothing pre-transcoded until played) and no play-history, feedback, or queue state is recorded for it

#### Scenario: Administrator edits persist across rescans

- **WHEN** the administrator saves corrected artist/album/title values for a listed track and a later rescan re-probes the source file
- **THEN** the saved values remain in the catalog and are not replaced by tag or derived values

#### Scenario: Non-administrator is rejected

- **WHEN** a non-admin user requests the review page or the edit endpoint
- **THEN** the request is rejected without revealing catalog data

#### Scenario: Merged-away track cannot be edited

- **WHEN** the administrator submits an edit for a track that has been merged into another track
- **THEN** the edit is rejected with a conflict and the surviving track is unaffected

#### Scenario: Completed track leaves the list

- **WHEN** a listed track's last missing field is filled (by derivation on rescan or by an administrator edit)
- **THEN** the track no longer appears on the review list

### Requirement: Root unavailability never marks catalog entries unavailable
The system SHALL mark file sources under a library root unavailable only when the scan's enumeration of that root completed without read errors. If the root or any directory walked during the scan could not be enumerated, the scan SHALL leave all existing file sources of that root untouched, and genuinely removed files SHALL still be marked unavailable by the next error-free scan.

#### Scenario: Poll scan runs while the mount is offline
- **WHEN** a scheduled scan cannot enumerate the library root (mount offline, permission failure)
- **THEN** every existing file source of that root remains available and the scan reports the enumeration failure

#### Scenario: Walk hits a read error partway
- **WHEN** a directory below the library root fails to enumerate during a scan
- **THEN** no file sources of that root are marked unavailable by that scan

#### Scenario: Healthy walk still marks removed files
- **WHEN** a scan completes its enumeration of the root without errors and a previously catalogued file is no longer present
- **THEN** that file source is marked unavailable, as before

### Requirement: Re-discovery restores availability without re-probing
The system SHALL clear the unavailable flag of a file source when a later scan re-discovers its file, including when the file's size and modification time match the catalogued values; recovery SHALL NOT require the file to change or a metadata re-probe to run.

#### Scenario: Mount returns with unchanged files
- **WHEN** a previously unavailable root becomes reachable again and a scan re-discovers its files unchanged
- **THEN** the previously flagged file sources become available again and playback of their tracks resumes

#### Scenario: Recovery does not mass re-probe
- **WHEN** a recovery scan re-discovers a large number of flagged, unchanged files
- **THEN** only the availability flags are cleared, without re-running file probes

#### Scenario: Flagged file changed while unavailable
- **WHEN** a re-discovered file that was flagged unavailable has changed size or modification time
- **THEN** the normal update path applies (re-probe, refresh metadata) and the source becomes available

### Requirement: Root health is tracked and observable
The system SHALL track per-root health derived from scan enumeration outcomes (ok versus degraded, with the time of the last successful scan), log health transitions, and expose the per-root health in the server status surface.

#### Scenario: Outage flips the root to degraded
- **WHEN** a scan fails to enumerate a library root
- **THEN** that root's health becomes degraded, the transition is logged, and the status surface shows the degraded state

#### Scenario: Recovery flips the root back to ok
- **WHEN** a subsequent scan enumerates the root without errors
- **THEN** the root's health returns to ok, the transition is logged, and the last successful scan time is updated

#### Scenario: Operator inspects status during an outage
- **WHEN** an operator queries the server status while a library root is unreachable
- **THEN** the status shows that root as degraded with the time of its last successful scan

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
