-- Effective per-track sources (change: cue-segment-tracks, task 3.3):
-- a UNION view bridging the two source associations so every
-- "track -> source" query (catalog aggregates, queue planning,
-- warm-set playability) is segment-aware at once:
--   - ordinary tracks: their own file_sources rows (track_id NOT NULL);
--   - segment tracks: a slice of the shared album file via
--     track_segments, with the segment's own length as duration_ms
--     (the album file's whole-file duration is not what a segment is).
-- The segmented album file itself (track_id NULL) is deliberately
-- absent from the ordinary branch — it is represented through its
-- segments. For ordinary tracks the view is row-identical to
-- file_sources, so existing behavior is unchanged; only segment tracks
-- gain visibility. Queries that must see raw files (streaming offsets,
-- fingerprinting, unavailability marking, dedupe source bucketing) keep
-- using file_sources directly.

CREATE VIEW track_sources AS
SELECT s.id AS source_id,
       s.track_id,
       s.root_path,
       s.rel_path,
       s.format,
       s.encoding,
       s.bitrate,
       s.size_bytes,
       s.duration_ms,
       s.added_at,
       s.mtime,
       s.fingerprint,
       s.unavailable_at
FROM file_sources s
WHERE s.track_id IS NOT NULL
UNION ALL
SELECT s.id,
       seg.track_id,
       s.root_path,
       s.rel_path,
       s.format,
       s.encoding,
       s.bitrate,
       s.size_bytes,
       (seg.end_ms - seg.start_ms),
       s.added_at,
       s.mtime,
       s.fingerprint,
       s.unavailable_at
FROM track_segments seg
JOIN file_sources s ON s.id = seg.file_source_id;