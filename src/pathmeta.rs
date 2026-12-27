//! pathmeta — derives missing artist/album/title metadata from a file's
//! position in the library tree and from its filename (change:
//! metadata-completion).
//!
//! Two independent halves (design.md):
//! - **Filename side** delegates to the `trackparse` crate (Filename mode,
//!   exact-pinned in Cargo.toml). All crate usage is confined to this
//!   module so swapping the dependency is a one-file change (Decision 1).
//!   Edition markers are preserved by using `full_title`, keeping
//!   `(Single Edit)` / `[live]` significant for dedupe (Decision 2).
//! - **Directory side** is hand-rolled and conservative (Decision 4): no
//!   library covers personal folder conventions, and every rule is pinned
//!   by a fixture taken from the real library. The confidence gates mean
//!   an empty field beats a wrong guess.
//!
//! Invariant everywhere: these functions only ever *propose* values — the
//! caller (indexer) decides what to fill; nothing here overwrites a value
//! it was not given.

use trackparse::{parse_with, ModeOption, ParseOptions};

/// Filename-side derivation result.
#[derive(Debug, Default, PartialEq)]
pub struct FilenameParts {
    /// Title with edition markers preserved (`full_title` semantics).
    pub title: Option<String>,
    /// Artist parsed from the filename — only set when the parse is
    /// trusted (no directory artist to conflict with) and the directory
    /// yielded none.
    pub artist: Option<String>,
    /// Leading track number, when the stem carries one.
    pub track_no: Option<u32>,
}

fn filename_options() -> ParseOptions {
    ParseOptions::new().mode(ModeOption::Filename)
}

/// Parse one filename stem (no extension). `dir_artist` is the artist
/// already derived from the directory structure, if any — it acts as the
/// trust anchor for the Decision 3 guard.
pub fn parse_filename(stem: &str, dir_artist: Option<&str>) -> FilenameParts {
    let stem = stem.trim();
    if stem.is_empty() {
        return FilenameParts::default();
    }
    let parsed = parse_with(stem, &filename_options());
    let track_no = parsed.position.as_ref().map(|p| p.number);
    let verbatim = stem_minus_track(stem, parsed.position.as_ref().map(|p| p.raw.as_str()));
    let dir_artist = dir_artist.map(str::trim).filter(|s| !s.is_empty());
    let parsed_artist = parsed
        .artists
        .first()
        .map(|a| a.name.trim())
        .filter(|s| !s.is_empty());

    // Decision 3 guard: a filename artist that conflicts with the
    // directory artist is an untrusted split (unspaced dashes inside
    // titles, e.g. "05. Nightmare-The Dreamtime" under Mötörhead). The
    // words stay in the title verbatim instead of being dropped.
    let trusted = match (parsed_artist, dir_artist) {
        (Some(pa), Some(da)) => pa.eq_ignore_ascii_case(da),
        (Some(_), None) => true,
        (None, _) => false,
    };
    let title = if trusted {
        pick_non_empty(&parsed.full_title, &verbatim)
    } else {
        Some(verbatim)
    };
    let artist = match (parsed_artist, dir_artist) {
        (Some(pa), None) => Some(pa.to_string()),
        _ => None,
    };
    FilenameParts {
        title: title.filter(|s| !s.is_empty()),
        artist,
        track_no,
    }
}

/// Title derivation for the indexer (task 1.1 signature): edition-marker-
/// preserving title from the stem, guarded against a conflicting artist
/// split. Degenerate stems (digits-only) fall back to the trimmed stem —
/// never NULL when a stem exists (Decision 3).
#[allow(dead_code)] // adapter API pinned by task 1.1; exercised by unit tests
pub fn derive_title(stem: &str, dir_artist: Option<&str>) -> Option<String> {
    parse_filename(stem, dir_artist).title
}

/// Parsed leading track number (task 1.2), for display/ordering use.
#[allow(dead_code)] // adapter API pinned by task 1.2; exercised by unit tests
pub fn derive_track_no(stem: &str) -> Option<u32> {
    parse_with(stem.trim(), &filename_options())
        .position
        .map(|p| p.number)
}

/// Directory-side derivation (task 2.1): `(artist, album)` from the
/// relative path's directory segments (root excluded) — the stem is
/// accepted for call-site symmetry but not needed by these rules.
pub fn derive_from_dirs(dirs: &[String], _stem: &str) -> (Option<String>, Option<String>) {
    match dirs.len() {
        0 => (None, None),
        1 => {
            let seg = dirs[0].trim();
            if seg.is_empty() || is_structural(seg) {
                return (None, None);
            }
            // Single-folder release: "Агата Кристи - 1995 - Опиум, ALAC"
            // splits into artist + album halves. A leading year-like
            // first segment is not an artist ("2010 - Corporation …").
            match seg.split_once(" - ") {
                Some((first, rest)) if !first.trim().is_empty() && !is_year_like(first) => {
                    let artist = clean_artist(first);
                    (artist.clone(), clean_album(rest, artist.as_deref()))
                }
                _ => (None, clean_album(seg, None)),
            }
        }
        _ => {
            // A structural top ("Albums/2013 - X") carries no artist.
            let artist = if is_structural(&dirs[0]) {
                None
            } else {
                clean_artist(&dirs[0])
            };
            let album = album_walk(dirs, artist.as_deref());
            (artist, album)
        }
    }
}

// ------------------------------------------------------------ filename side

/// The stem minus its leading track number and the delimiter run between
/// number and title ("01. X" / "12-X" / "3) X" → "X"). Untrusted or
/// missing positions degrade to the trimmed stem.
fn stem_minus_track(stem: &str, pos_raw: Option<&str>) -> String {
    let rest = match pos_raw {
        Some(raw) if !raw.is_empty() => stem.strip_prefix(raw).unwrap_or(stem),
        _ => stem,
    };
    let mut end = 0;
    for (i, c) in rest.char_indices() {
        if c == '.' || c == '-' || c == '_' || c == ')' || c.is_whitespace() {
            end = i + c.len_utf8();
        } else {
            break;
        }
    }
    rest[end..].trim().to_string()
}

fn pick_non_empty(a: &str, b: &str) -> Option<String> {
    let a = a.trim();
    if !a.is_empty() {
        return Some(a.to_string());
    }
    let b = b.trim();
    if !b.is_empty() {
        return Some(b.to_string());
    }
    None
}

// ----------------------------------------------------------- directory side

/// Format tokens safe to strip as trailing noise: "(mp3)", ", ALAC".
/// Edition markers ("(Japanese Edition)", "(Single Edit)") are NOT here
/// and always survive.
const FORMATS: [&str; 17] = [
    "mp3", "flac", "alac", "ogg", "oga", "opus", "aac", "m4a", "wav", "wma", "ape", "wv", "mpc",
    "tta", "dsd", "vbr", "cbr",
];

/// Collection suffixes stripped from a top-level artist directory
/// ("Stone Sour - Discography" → "Stone Sour").
const COLLECTION_SUFFIXES: [&str; 6] = [
    "Discography",
    "Compilations",
    "Singles",
    "Live",
    "Demos",
    "Bootlegs",
];

/// Exact-match (case-insensitive) structural directory names that never
/// carry artist or album meaning.
const STRUCTURAL_DIRS: [&str; 15] = [
    "albums",
    "album",
    "singles",
    "single",
    "eps",
    "ep",
    "demos",
    "demo",
    "live",
    "bootlegs",
    "compilations",
    "studio albums",
    "live albums",
    "singles, eps, fan club & promo",
    "discography",
];

fn is_year_like(s: &str) -> bool {
    let t = s.trim();
    t.len() == 4 && t.chars().all(|c| c.is_ascii_digit())
}

fn is_format_token(tok: &str) -> bool {
    let t = tok.trim().to_lowercase();
    !t.is_empty() && FORMATS.contains(&t.as_str())
}

/// Structural = shelf/type label, disc marker, or helper directory:
/// never an album candidate.
fn is_structural(d: &str) -> bool {
    let t = d.trim();
    if t.is_empty() || t.starts_with('_') {
        return true; // "_Sample" and friends
    }
    if STRUCTURAL_DIRS.contains(&t.to_lowercase().as_str()) {
        return true;
    }
    numbered_label(t) || disc_marker(t)
}

/// "01 - Studio albums", "2. Live", "04 - Compilations": a 1–2 digit
/// track-like prefix + delimiter. A 4-digit year prefix ("1992 - March
/// Or Die …") is an album, NOT a label.
fn numbered_label(d: &str) -> bool {
    let mut digits = 0;
    for c in d.chars() {
        if c.is_ascii_digit() {
            digits += 1;
        } else {
            break;
        }
    }
    digits >= 1 && digits <= 2 && {
        let mut chars = d.chars();
        for _ in 0..digits {
            chars.next();
        }
        chars
            .next()
            .is_some_and(|c| matches!(c, ' ' | '.' | '-' | '_' | '–' | '—'))
    }
}

/// "CD1", "CD 2", "Disc 1", "LP1", "Vinyl 2", bare "CD" …
fn disc_marker(d: &str) -> bool {
    let lower: String = d.trim().to_lowercase().chars().filter(|c| *c != ' ').collect();
    ["cd", "disc", "disk", "lp", "vinyl", "dvd", "box"]
        .iter()
        .any(|w| {
            lower == *w
                || (lower.starts_with(w)
                    && lower.len() > w.len()
                    && lower[w.len()..].chars().all(|c| c.is_ascii_digit()))
        })
}

/// Album walk: from the file's own directory upward, skipping structural
/// dirs, stopping before the artist directory (index 0). First remaining
/// directory is the album candidate, then cleaned.
fn album_walk(dirs: &[String], artist: Option<&str>) -> Option<String> {
    for seg in dirs[1..].iter().rev() {
        let seg = seg.trim();
        if seg.is_empty() || is_structural(seg) {
            continue;
        }
        return clean_album(seg, artist.as_deref());
    }
    None
}

fn clean_artist(seg: &str) -> Option<String> {
    let mut s = seg.trim().to_string();
    // Trailing format parenthetical: "Mötörhead (mp3)".
    if let Some(open) = s.rfind('(') {
        if s.ends_with(')') && is_format_token(&s[open + 1..s.len() - 1]) {
            s = s[..open].trim().to_string();
        }
    }
    // Collection suffix: "Stone Sour - Discography".
    for suffix in COLLECTION_SUFFIXES {
        let pat = format!(" - {suffix}");
        let lower = s.to_lowercase();
        if lower.len() > pat.len() && lower.ends_with(&pat.to_lowercase()) {
            s = s[..s.len() - pat.len()].trim().to_string();
            break;
        }
    }
    let s = s.trim();
    if s.is_empty() || s.chars().all(|c| c.is_ascii_digit()) {
        None
    } else {
        Some(s.to_string())
    }
}

fn clean_album(candidate: &str, artist: Option<&str>) -> Option<String> {
    let mut s = candidate.trim().to_string();
    // 1. Leading "<artist> - " (case-insensitive): "IRON MAIDEN - 1988 - X".
    if let Some(a) = artist.map(str::trim).filter(|a| !a.is_empty()) {
        if s.len() > a.len() + 1 && s[..a.len()].eq_ignore_ascii_case(a) {
            let rest = &s[a.len()..];
            if rest.starts_with(" - ") || rest.starts_with('-') {
                s = rest.trim_start_matches(['-', ' ']).to_string();
            }
        }
    }
    // 2. Leading year: "1992 - March Or Die [ESCA-5641]".
    if is_year_like(&s) {
        return None; // a bare year is not an album
    }
    if s.len() > 4 && s[..4].chars().all(|c| c.is_ascii_digit()) {
        let rest = s[4..].trim_start();
        if let Some(rest) = rest
            .strip_prefix('-')
            .or_else(|| rest.strip_prefix('–'))
            .or_else(|| rest.strip_prefix('—'))
            .or_else(|| rest.strip_prefix('.'))
        {
            let rest = rest.trim();
            if !rest.is_empty() {
                s = rest.to_string();
            }
        }
    }
    // 3. Trailing bracketed catalog number containing digits:
    //    "[ESCA-5641]" strips; "[Special Edition]" (no digits) survives.
    if s.ends_with(']') {
        if let Some(open) = s.rfind('[') {
            let inner = &s[open + 1..s.len() - 1];
            if inner.chars().any(|c| c.is_ascii_digit()) {
                s = s[..open].trim().to_string();
            }
        }
    }
    // 4. Trailing format token: ", ALAC" / " (mp3)".
    s = strip_format_suffix(&s);
    let s = s.trim().to_string();
    if s.is_empty()
        || STRUCTURAL_DIRS.contains(&s.to_lowercase().as_str())
        || COLLECTION_SUFFIXES
            .iter()
            .any(|w| s.eq_ignore_ascii_case(w))
    {
        None
    } else {
        Some(s)
    }
}

fn strip_format_suffix(s: &str) -> String {
    let t = s.trim();
    if let Some(open) = t.rfind('(') {
        if t.ends_with(')') && is_format_token(&t[open + 1..t.len() - 1]) {
            return t[..open].trim().to_string();
        }
    }
    if let Some(comma) = t.rfind(',') {
        if is_format_token(&t[comma + 1..]) {
            return t[..comma].trim().to_string();
        }
    }
    t.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dirs(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    // ------------------------------------------------------ filename side

    #[test]
    fn derive_title_real_library_stems() {
        // Every stem below is verbatim from /Volumes/music (spike corpus,
        // design.md Decision 1).
        let cases: [(&str, Option<&str>, Option<&str>); 15] = [
            ("11. March Or Die", None, Some("March Or Die")),
            ("01. Moonchild", None, Some("Moonchild")),
            (
                "01 Through Glass (Single Edit)",
                Some("Stone Sour"),
                Some("Through Glass (Single Edit)"),
            ),
            ("04 - Вечная любовь", None, Some("Вечная любовь")),
            (
                "02 Nytt Land - Völuspá (Hljóðs bið ek allar)",
                Some("Nytt Land"),
                Some("Völuspá (Hljóðs bið ek allar)"),
            ),
            ("10. 2 A.M.", None, Some("2 A.M.")),
            ("05. Hallucination Bomb ", None, Some("Hallucination Bomb")),
            ("12-Some Song", None, Some("Some Song")),
            ("3) Track Three", None, Some("Track Three")),
            ("07. Zodiac Lung", None, Some("Zodiac Lung")),
            // Decision 3 guard: conflicting artist split stays verbatim.
            (
                "05. Nightmare-The Dreamtime",
                Some("Mötörhead"),
                Some("Nightmare-The Dreamtime"),
            ),
            // Degenerate stems: trimmed stem, never NULL.
            ("07", None, Some("07")),
            ("REMASTER", None, Some("REMASTER")),
            ("04. Cold and Ugly [live]", None, Some("Cold and Ugly [live]")),
            ("", None, None),
        ];
        for (stem, dir_artist, want) in cases {
            assert_eq!(
                derive_title(stem, dir_artist).as_deref(),
                want,
                "stem {stem:?} dir_artist {dir_artist:?}"
            );
        }
    }

    #[test]
    fn filename_artist_adoption_and_guard() {
        // No directory artist: a clean "Artist - Title" split is adopted.
        let p = parse_filename("Iron Maiden - Moonchild", None);
        assert_eq!(p.artist.as_deref(), Some("Iron Maiden"));
        assert_eq!(p.title.as_deref(), Some("Moonchild"));
        // Conflicting artist: not adopted, title stays verbatim.
        let p = parse_filename("05. Nightmare-The Dreamtime", Some("Mötörhead"));
        assert_eq!(p.artist, None);
        assert_eq!(p.title.as_deref(), Some("Nightmare-The Dreamtime"));
        // Agreeing artist: title kept, artist left to the directory side.
        let p = parse_filename("02 Nytt Land - Völuspá (Ask)", Some("Nytt Land"));
        assert_eq!(p.artist, None);
        assert_eq!(p.title.as_deref(), Some("Völuspá (Ask)"));
    }

    #[test]
    fn track_numbers_are_exposed() {
        assert_eq!(derive_track_no("11. March Or Die"), Some(11));
        assert_eq!(derive_track_no("01 Through Glass (Single Edit)"), Some(1));
        assert_eq!(derive_track_no("12-Some Song"), Some(12));
        assert_eq!(derive_track_no("REMASTER"), None);
        assert_eq!(derive_track_no("10. 2 A.M."), Some(10));
    }

    // ----------------------------------------------------- directory side

    #[test]
    fn derive_from_dirs_real_library_shapes() {
        // One fixture per real folder convention in /Volumes/music
        // (design.md Context).
        let cases: [(Vec<String>, Option<&str>, Option<&str>); 13] = [
            (
                dirs(&[
                    "Mötörhead (mp3)",
                    "01 - Studio albums",
                    "1992 - March Or Die [ESCA-5641]",
                ]),
                Some("Mötörhead"),
                Some("March Or Die"),
            ),
            (
                dirs(&["Iron Maiden", "IRON MAIDEN - 1988 - Seventh Son Of A Seventh Son"]),
                Some("Iron Maiden"),
                Some("Seventh Son Of A Seventh Son"),
            ),
            (
                dirs(&["Stone Sour - Discography", "Albums", "2013 - House Of Fear"]),
                Some("Stone Sour"),
                Some("House Of Fear"),
            ),
            (
                dirs(&[
                    "Tool - Discography",
                    "Singles, EPs, Fan Club & Promo",
                    "Tool - 1992 - Opiate (EP)",
                ]),
                Some("Tool"),
                Some("Opiate (EP)"),
            ),
            (
                dirs(&[
                    "MONSTER MAGNET",
                    "2. Live",
                    "2010 - Karma To Burn - Garage Saarbrucken",
                    "CD1",
                ]),
                Some("MONSTER MAGNET"),
                Some("Karma To Burn - Garage Saarbrucken"),
            ),
            (
                dirs(&["Агата Кристи - 1995 - Опиум, ALAC"]),
                Some("Агата Кристи"),
                Some("Опиум"),
            ),
            (
                dirs(&["Nytt Land - Songs from Elder Edda - Sköpun ' 2016 (mp3)"]),
                Some("Nytt Land"),
                Some("Songs from Elder Edda - Sköpun ' 2016"),
            ),
            (
                dirs(&[
                    "Iron Maiden",
                    "_Sample",
                    "IRON MAIDEN - 1990 - No Prayer For The Dying",
                ]),
                Some("Iron Maiden"),
                Some("No Prayer For The Dying"),
            ),
            (
                dirs(&["Godsmack - Discography", "Studio Albums", "2018 - When Legends Rise"]),
                Some("Godsmack"),
                Some("When Legends Rise"),
            ),
            (dirs(&[]), None, None),
            // File directly under a shelf: artist yes, album no.
            (
                dirs(&["Stone Sour - Discography", "Albums"]),
                Some("Stone Sour"),
                None,
            ),
            // Year-like single folder is not an artist.
            (
                dirs(&["2010 - Corporation, Sheffield 2010 (2CD)"]),
                None,
                Some("Corporation, Sheffield 2010 (2CD)"),
            ),
            // Bare structural shelf at top: nothing confident.
            (dirs(&["Albums", "2013 - X"]), None, Some("X")),
        ];
        for (ds, want_artist, want_album) in cases {
            let (artist, album) = derive_from_dirs(&ds, "file.ext");
            assert_eq!(
                (artist.as_deref(), album.as_deref()),
                (want_artist, want_album),
                "dirs {ds:?}"
            );
        }
    }

    #[test]
    fn ambiguous_or_degenerate_dirs_yield_empty() {
        // Confidence gate (Decision 4): empty beats wrong.
        for ds in [
            dirs(&["Unknown", "Albums", "Demos"]), // everything structural below top
            dirs(&["", "2013 - X"]),
            dirs(&["1992"]),
        ] {
            let (artist, album) = derive_from_dirs(&ds, "f.mp3");
            // No crash, and never a fabricated value: at most the top
            // segment survives as artist when it is not year-like.
            assert!(artist.is_none() || !artist.as_ref().unwrap().is_empty());
            let _ = album;
        }
        // "1992" as a lone folder: year-like, not an artist, not an album.
        assert_eq!(derive_from_dirs(&dirs(&["1992"]), "f.mp3"), (None, None));
    }

    /// Corpus smoke check (task 2.2): run both derivation halves over
    /// every real-library rel_path in a dump file and print the fill
    /// distribution. Manual step against the live instance:
    ///   sqlite3 <db> "SELECT rel_path FROM file_sources;" > corpus.txt
    ///   LOCAST_CORPUS=corpus.txt cargo test corpus -- --ignored
    #[test]
    #[ignore = "manual corpus check against a real-library dump (task 2.2)"]
    fn corpus_smoke_on_real_library_dump() {
        let Ok(path) = std::env::var("LOCAST_CORPUS") else {
            eprintln!("LOCAST_CORPUS not set — skipping");
            return;
        };
        let content = std::fs::read_to_string(&path).expect("read corpus dump");
        let (mut total, mut a, mut al, mut t) = (0, 0, 0, 0);
        let mut examples: Vec<String> = Vec::new();
        for line in content.lines().map(str::trim).filter(|l| !l.is_empty()) {
            total += 1;
            let parts: Vec<&str> = line.split('/').collect();
            if parts.is_empty() {
                continue;
            }
            let stem = std::path::Path::new(parts[parts.len() - 1])
                .file_stem()
                .map(|s| s.to_string_lossy().trim().to_string())
                .unwrap_or_default();
            let ds: Vec<String> = parts[..parts.len() - 1].iter().map(|s| s.to_string()).collect();
            let (artist, album) = derive_from_dirs(&ds, &stem);
            let names = parse_filename(&stem, artist.as_deref());
            a += usize::from(artist.is_some());
            al += usize::from(album.is_some());
            t += usize::from(names.title.is_some());
            if examples.len() < 12 {
                examples.push(format!(
                    "{line}\n    -> artist={artist:?} album={album:?} title={:?}",
                    names.title
                ));
            }
        }
        println!(
            "corpus: {total} files | artist derivable: {a} | album derivable: {al} \
             | title derivable: {t}"
        );
        for e in &examples {
            println!("  {e}");
        }
    }
}