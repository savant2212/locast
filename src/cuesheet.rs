//! Cue-sheet parsing for non-split album files (change: cue-segment-tracks,
//! design Decision 2).
//!
//! A sidecar `.cue` describing ONE audio file with two or more `TRACK`
//! entries marks a non-split album: the indexer segments that file into
//! per-track logical tracks. Cues whose `FILE` entries are per-track
//! (each track its own file — the already-split pattern) are ignored:
//! those albums index normally as discrete files.
//!
//! Parsing rules (lenient, standard cue syntax):
//! - `FILE "name" TYPE` — the referenced audio file (TYPE ignored).
//! - `TRACK NN AUDIO|CDG` — track boundary; `INDEX 01 MM:SS:FF` is the
//!   track start (`INDEX 00` pregap ignored). FF = 1/75 s:
//!   `ms = (mm*60 + ss)*1000 + ff*40/3`.
//! - `TITLE`/`PERFORMER` scope to the current track inside a track, or
//!   to the album before the first `TRACK`.
//! - Unknown commands (`REM`, `CATALOG`, `ISRC`, `DATE`, …) ignored.
//!
//! Encoding: UTF-8 first, latin-1 fallback ([`decode`]); an unparseable
//! cue never blocks indexing — the caller falls back to single-track
//! indexing and reports the [`CueParse::Malformed`] reason.

/// One parsed cue track: start offset + cue-carried identity. The end
/// offset is derived by the caller (next segment's start; the final
/// segment ends at the probed file duration).
#[derive(Debug, Clone, PartialEq)]
pub struct CueSegment {
    pub title: Option<String>,
    pub performer: Option<String>,
    pub start_ms: u64,
}

/// Parse outcome:
/// - [`CueParse::Segment`] — one referenced file, ≥ 2 tracks: segment it.
/// - [`CueParse::Ignore`] — per-track `FILE` entries (already split), a
///   single track, or any shape with nothing to segment.
/// - [`CueParse::Malformed`] — reason for the scan report; the caller
///   indexes the referenced file as a single track.
#[derive(Debug, Clone, PartialEq)]
pub enum CueParse {
    Segment {
        /// The `FILE` name as written in the cue (resolved by the caller
        /// against the cue's directory).
        file_name: String,
        /// Album-level `TITLE`/`PERFORMER` (before the first `TRACK`):
        /// fallback identity when a track carries none.
        album_title: Option<String>,
        album_performer: Option<String>,
        segments: Vec<CueSegment>,
    },
    Ignore,
    Malformed(String),
}

/// Decode cue bytes: UTF-8 first, latin-1 fallback (ISO-8859-1: every
/// byte maps to the same code point). Exotic encodings (cp1251/866)
/// mojibake gracefully by design — a bad encoding never fails the scan.
pub fn decode(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => bytes.iter().map(|&b| char::from(b)).collect(),
    }
}

/// Strip surrounding whitespace and a leading quoted string from a cue
/// argument: a quoted argument yields its content up to the matching
/// closing quote (trailing content — the FILE `TYPE` — is ignored); an
/// unquoted argument is returned trimmed.
fn unquote(s: &str) -> String {
    let t = s.trim();
    if let Some(rest) = t.strip_prefix('"') {
        match rest.find('"') {
            Some(end) => rest[..end].to_string(),
            None => rest.to_string(), // unterminated quote: best effort
        }
    } else {
        t.to_string()
    }
}

/// `MM:SS:FF` → milliseconds (FF = 1/75 s). `None` when the field is
/// not three integer components with valid ranges (ss < 60, ff < 75).
fn index_ms(field: &str) -> Option<u64> {
    let mut parts = field.split(':');
    let mm: u64 = parts.next()?.trim().parse().ok()?;
    let ss: u64 = parts.next()?.trim().parse().ok()?;
    let ff: u64 = parts.next()?.trim().parse().ok()?;
    if parts.next().is_some() || ss >= 60 || ff >= 75 {
        return None;
    }
    Some((mm * 60 + ss) * 1000 + ff * 40 / 3)
}

/// Parse cue text (see module docs for the rules). Pure: no filesystem,
/// no duration knowledge — boundary validation against the probed file
/// duration is [`parse_cue_for_file`]'s job.
pub fn parse_cue(text: &str) -> CueParse {
    let mut files: Vec<String> = Vec::new();
    let mut album_title: Option<String> = None;
    let mut album_performer: Option<String> = None;
    // Per-track accumulation; pushed on each TRACK boundary / at EOF.
    let mut tracks: Vec<CueSegment> = Vec::new();
    let mut cur_title: Option<String> = None;
    let mut cur_performer: Option<String> = None;
    let mut cur_start: Option<u64> = None;
    let mut in_track = false;

    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // Command = first whitespace-separated token (cue commands are
        // unquoted); the argument is the rest of the line.
        let mut halves = line.splitn(2, char::is_whitespace);
        let cmd = halves.next().unwrap_or("");
        let arg = halves.next().unwrap_or("").trim();
        match cmd.to_ascii_uppercase().as_str() {
            "FILE" => files.push(unquote(arg)),
            "TRACK" => {
                if in_track {
                    match (cur_start, cur_title.take(), cur_performer.take()) {
                        (Some(start), title, performer) => tracks.push(CueSegment {
                            title,
                            performer,
                            start_ms: start,
                        }),
                        // TRACK with no INDEX 01 yet: that track has no
                        // derivable start — malformed wherever it occurs.
                        (None, _, _) => {
                            return CueParse::Malformed(
                                "track without INDEX 01".to_string(),
                            )
                        }
                    }
                }
                in_track = true;
                cur_start = None;
                cur_title = None;
                cur_performer = None;
            }
            "INDEX" => {
                // INDEX N MM:SS:FF — only 01 (track start) matters;
                // 00 (pregap) and anything else is ignored.
                let mut parts = arg.splitn(3, char::is_whitespace);
                let num = parts.next().unwrap_or("");
                let field = parts.next().unwrap_or("").trim();
                if num.trim() == "01" {
                    match index_ms(field) {
                        Some(ms) => cur_start = Some(ms),
                        None => {
                            return CueParse::Malformed(format!("bad INDEX 01: {field:?}"))
                        }
                    }
                }
            }
            "TITLE" => {
                let t = unquote(arg);
                if in_track {
                    cur_title = Some(t);
                } else {
                    album_title = Some(t);
                }
            }
            "PERFORMER" => {
                let p = unquote(arg);
                if in_track {
                    cur_performer = Some(p);
                } else {
                    album_performer = Some(p);
                }
            }
            _ => {} // REM, CATALOG, ISRC, DATE, GENRE, ... — ignored
        }
    }
    if in_track {
        match (cur_start, cur_title.take(), cur_performer.take()) {
            (Some(start), title, performer) => tracks.push(CueSegment {
                title,
                performer,
                start_ms: start,
            }),
            (None, _, _) => {
                return CueParse::Malformed("last track without INDEX 01".to_string())
            }
        }
    }

    // Shape checks.
    if files.is_empty() {
        return CueParse::Malformed("no FILE entry".to_string());
    }
    if files.len() > 1 {
        // Per-track FILE entries: already split — nothing to segment.
        return CueParse::Ignore;
    }
    if tracks.len() < 2 {
        // Single track (or none): nothing to segment.
        return CueParse::Ignore;
    }
    // Strictly increasing starts: equal or decreasing offsets would give
    // a zero/negative-length segment (gaps belong to the preceding
    // segment's tail, so equality is degenerate, not a gap).
    for w in tracks.windows(2) {
        if w[1].start_ms <= w[0].start_ms {
            return CueParse::Malformed(format!(
                "non-monotonic INDEX 01: {} then {}",
                w[0].start_ms, w[1].start_ms
            ));
        }
    }
    CueParse::Segment {
        file_name: files.remove(0),
        album_title,
        album_performer,
        segments: tracks,
    }
}

/// [`parse_cue`] plus boundary derivation against the probed file
/// duration: segment ends are the next segment's starts (inter-track
/// gaps belong to the preceding segment's tail); the final segment ends
/// at `file_duration_ms`. Offsets the file cannot supply (duration at or
/// before the last start) are [`CueParse::Malformed`].
pub fn parse_cue_for_file(text: &str, file_duration_ms: u64) -> CueParse {
    match parse_cue(text) {
        CueParse::Segment {
            file_name,
            album_title,
            album_performer,
            segments,
        } => {
            if file_duration_ms <= segments.last().unwrap().start_ms {
                return CueParse::Malformed(format!(
                    "file duration {file_duration_ms}ms does not cover the last track start {}ms",
                    segments.last().unwrap().start_ms
                ));
            }
            CueParse::Segment {
                file_name,
                album_title,
                album_performer,
                segments,
            }
        }
        other => other,
    }
}

/// Segment end offsets (ms): each segment ends at the next segment's
/// start; the final segment ends at the probed file duration. Callers
/// validate via [`parse_cue_for_file`] before using this.
pub fn segment_ends(segments: &[CueSegment], file_duration_ms: u64) -> Vec<u64> {
    segments
        .iter()
        .enumerate()
        .map(|(i, s)| {
            if i + 1 < segments.len() {
                segments[i + 1].start_ms
            } else {
                file_duration_ms.max(s.start_ms + 1)
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SINGLE_FILE_CUE: &str = "\
REM COMMENT \"ripped with eyeD3\"
PERFORMER \"Nightwish\"
TITLE \"Dark Passion Play\"
FILE \"Nightwish - Dark Passion Play.flac\" WAVE
  TRACK 01 AUDIO
    TITLE \"Bye Bye Beautiful\"
    PERFORMER \"Nightwish\"
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    TITLE \"Amaranth\"
    INDEX 01 04:12:37
  TRACK 03 AUDIO
    INDEX 00 08:00:00
    INDEX 01 08:00:12
";

    #[test]
    fn single_file_multi_track_cue_segments() {
        match parse_cue(SINGLE_FILE_CUE) {
            CueParse::Segment {
                file_name,
                album_title,
                album_performer,
                segments,
            } => {
                assert_eq!(file_name, "Nightwish - Dark Passion Play.flac");
                assert_eq!(album_title.as_deref(), Some("Dark Passion Play"));
                assert_eq!(album_performer.as_deref(), Some("Nightwish"));
                assert_eq!(segments.len(), 3);
                assert_eq!(segments[0].title.as_deref(), Some("Bye Bye Beautiful"));
                assert_eq!(segments[0].performer.as_deref(), Some("Nightwish"));
                assert_eq!(segments[0].start_ms, 0);
                // 04:12:37 → (4*60+12)*1000 + 37*40/3 = 252000 + 493 = 252493
                assert_eq!(segments[1].title.as_deref(), Some("Amaranth"));
                assert_eq!(segments[1].start_ms, 252493);
                // INDEX 00 ignored; INDEX 01 08:00:12 → 480000 + 160 = 480160
                assert_eq!(segments[2].start_ms, 480160);
                assert_eq!(segments[2].title, None);
            }
            other => panic!("expected Segment, got {other:?}"),
        }
    }

    #[test]
    fn album_headers_scope_before_first_track() {
        // PERFORMER/TITLE before any TRACK are album-level: they must not
        // leak onto track 1.
        match parse_cue(SINGLE_FILE_CUE) {
            CueParse::Segment { segments, .. } => {
                assert_eq!(segments[0].performer.as_deref(), Some("Nightwish")); // track-level overrides album
                assert_eq!(segments[2].performer, None); // no track PERFORMER → none
            }
            other => panic!("expected Segment, got {other:?}"),
        }
        let no_track_headers = "\
PERFORMER \"Album Artist\"
TITLE \"Album Title\"
FILE \"x.flac\" WAVE
  TRACK 01 AUDIO
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    INDEX 01 03:00:00
";
        match parse_cue(no_track_headers) {
            CueParse::Segment {
                segments,
                album_title,
                album_performer,
                ..
            } => {
                assert_eq!(segments[0].title, None, "album TITLE must not leak");
                assert_eq!(segments[0].performer, None);
                assert_eq!(album_title.as_deref(), Some("Album Title"));
                assert_eq!(album_performer.as_deref(), Some("Album Artist"));
            }
            other => panic!("expected Segment, got {other:?}"),
        }
    }

    #[test]
    fn per_track_file_cue_is_ignored() {
        // The already-split pattern (Alice in Chains [restored]): one
        // FILE per track — ignore, the files index normally.
        let cue = "\
PERFORMER \"Alice in Chains\"
TITLE \"Facelift\"
FILE \"01. We Die Young.flac\" WAVE
  TRACK 01 AUDIO
    INDEX 01 00:00:00
FILE \"02. Man in the Box.flac\" WAVE
  TRACK 02 AUDIO
    INDEX 01 03:45:00
";
        assert_eq!(parse_cue(cue), CueParse::Ignore);
    }

    #[test]
    fn single_track_and_no_file_cues_are_not_segmented() {
        let one_track = "\
FILE \"x.flac\" WAVE
  TRACK 01 AUDIO
    INDEX 01 00:00:00
";
        assert_eq!(parse_cue(one_track), CueParse::Ignore);
        let no_file = "\
TITLE \"orphan\"
  TRACK 01 AUDIO
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    INDEX 01 03:00:00
";
        assert_eq!(parse_cue(no_file), CueParse::Malformed("no FILE entry".to_string()));
    }

    #[test]
    fn malformed_cues_report_without_panicking() {
        // Bad INDEX field.
        let bad_index = "\
FILE \"x.flac\" WAVE
  TRACK 01 AUDIO
    INDEX 01 00:00
  TRACK 02 AUDIO
    INDEX 01 03:00:00
";
        assert!(matches!(parse_cue(bad_index), CueParse::Malformed(_)));
        // Frame out of range (ff >= 75).
        let bad_frame = "\
FILE \"x.flac\" WAVE
  TRACK 01 AUDIO
    INDEX 01 00:00:99
  TRACK 02 AUDIO
    INDEX 01 03:00:00
";
        assert!(matches!(parse_cue(bad_frame), CueParse::Malformed(_)));
        // Track without INDEX 01.
        let no_index = "\
FILE \"x.flac\" WAVE
  TRACK 01 AUDIO
    TITLE \"t\"
  TRACK 02 AUDIO
    INDEX 01 03:00:00
";
        assert!(matches!(parse_cue(no_index), CueParse::Malformed(_)));
        // Non-monotonic starts (equal offsets → zero-length segment).
        let equal = "\
FILE \"x.flac\" WAVE
  TRACK 01 AUDIO
    INDEX 01 03:00:00
  TRACK 02 AUDIO
    INDEX 01 03:00:00
";
        assert!(matches!(parse_cue(equal), CueParse::Malformed(_)));
    }

    #[test]
    fn decode_prefers_utf8_falls_back_to_latin1() {
        let utf8 = "TITLE \"Café\"".to_string();
        assert_eq!(decode(utf8.as_bytes()), "TITLE \"Café\"");
        // Latin-1 bytes (0xE9 = é in ISO-8859-1) decode without failing.
        let latin1 = b"TITLE \"Caf\xe9\"";
        assert_eq!(decode(latin1), "TITLE \"Café\"");
    }

    #[test]
    fn parse_for_file_derives_ends_and_rejects_short_files() {
        // 3 tracks; file 10:00:00 → ends at next starts; last = duration.
        let long_enough = 10 * 60 * 1000;
        match parse_cue_for_file(SINGLE_FILE_CUE, long_enough) {
            CueParse::Segment { segments, .. } => {
                let ends = segment_ends(&segments, long_enough);
                assert_eq!(ends[0], 252493, "gap belongs to the preceding tail");
                assert_eq!(ends[1], 480160);
                assert_eq!(ends[2], long_enough, "final segment ends at file duration");
            }
            other => panic!("expected Segment, got {other:?}"),
        }
        // Duration at/before the last start: offsets the file cannot supply.
        let short = parse_cue_for_file(SINGLE_FILE_CUE, 480160);
        assert!(matches!(short, CueParse::Malformed(_)));
    }

    #[test]
    fn multi_cd_pair_parses_independently() {
        // Each CD directory carries its own cue + file: independent
        // parses, each Segment (CD 2's cue below).
        let cd2 = "\
PERFORMER \"Nightwish\"
TITLE \"Dark Passion Play (Disc 2)\"
FILE \"Nightwish - Dark Passion Play Instrumental.flac\" WAVE
  TRACK 01 AUDIO
    TITLE \"Casanova\"
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    INDEX 01 04:00:00
";
        match parse_cue(cd2) {
            CueParse::Segment {
                file_name,
                segments,
                ..
            } => {
                assert_eq!(file_name, "Nightwish - Dark Passion Play Instrumental.flac");
                assert_eq!(segments.len(), 2);
                assert_eq!(segments[0].start_ms, 0);
                assert_eq!(segments[1].start_ms, 240000);
            }
            other => panic!("expected Segment, got {other:?}"),
        }
    }
}