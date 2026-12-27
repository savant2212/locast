# Spec Delta

## Purpose

Extend `library-indexing` (introduced by `personal-music-radio`) so that missing artist/album/title metadata is completed from the library's directory structure and filenames, and so administrators have a dedicated review surface — with in-place preview playback and persistent edits — for whatever derivation cannot confidently fix.

## ADDED Requirements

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