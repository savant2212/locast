# library-indexing Delta

## ADDED Requirements

### Requirement: Cue-indexed album files are indexed as per-track segments
When a sidecar `.cue` file references exactly one audio file that it describes with two or more `TRACK` entries, the system SHALL index that file as one logical track per cue track: segment boundaries from the frame-accurate `INDEX 01` offsets (the final segment ending at the probed file duration), per-track title and performer from the cue's `TITLE`/`PERFORMER` entries with album-level and path-derived fallbacks.

#### Scenario: Non-split album becomes per-track segments
- **WHEN** a scan finds a cue file referencing one audio file with N track entries
- **THEN** the catalog records N segment tracks with per-track titles, cue-derived durations, and the shared source file referenced with offsets

#### Scenario: Multi-CD sets segment per CD
- **WHEN** an album spans CD directories, each with its own cue file referencing that CD's audio file
- **THEN** each CD's segments are derived independently from its own cue

### Requirement: Non-segmenting cue patterns fall back safely
Cue patterns that do not describe a single non-split file SHALL NOT segment: a cue whose `FILE` entries are per-track (each track referencing its own audio file) marks an already-split album and is ignored; an unparseable cue falls back to single-track indexing with a report line and never blocks the scan; long files without a cue (live sets, mixes) are indexed as a single track as before.

#### Scenario: Already-split albums ignore their cue
- **WHEN** a cue file references each track as its own audio file
- **THEN** the album indexes as discrete per-file tracks as before and the cue is ignored

#### Scenario: Long uncued content is untouched
- **WHEN** a long audio file (live set, mix) without a cue file is scanned
- **THEN** it indexes as a single track exactly as before

#### Scenario: Unparseable cue never blocks indexing
- **WHEN** a cue file cannot be parsed (malformed syntax, offsets the file cannot supply)
- **THEN** the referenced file indexes as a single track and the failure is reported without aborting the scan

### Requirement: Rescans supersede segmented albums cleanly
When a previously segmented source file changes or is re-scanned, the system SHALL re-derive its segments and tombstone the superseded segment tracks. Retirement SHALL NOT rewrite history: feedback and selection events referencing retired segment ids remain as historical records, and the retired tracks' cached artifacts SHALL be reclaimed through the existing orphan path.

#### Scenario: Changed album file re-derives its segments
- **WHEN** a re-scan finds a changed source file behind a cue
- **THEN** its segment tracks are replaced by the freshly derived set and the superseded tracks' cache artifacts are reclaimed as orphans

#### Scenario: History survives supersession
- **WHEN** segment tracks are retired by a rescan
- **THEN** historical feedback/selection events referencing the retired ids remain intact and no id remapping is attempted