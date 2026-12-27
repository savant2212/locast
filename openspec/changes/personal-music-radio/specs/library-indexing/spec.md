# Spec Delta

## Purpose

Provide a shared catalog of the local audio collection by scanning files and extracting metadata so tracks can be discovered, sequenced, and streamed.

## ADDED Requirements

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
