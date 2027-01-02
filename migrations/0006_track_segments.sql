-- Track segments (change: cue-segment-tracks, design Decision 3):
-- cue-referenced non-split albums (one audio file + multi-track .cue
-- sidecar) index as per-track segment tracks. A segment track is an
-- ordinary logical_tracks row; this table holds its slice of the shared
-- source file (offsets in ms, end exclusive: the final segment ends at
-- the probed file duration).
--
-- file_sources stays 1:1 with files — the segmented album file's
-- track_id goes NULL (relaxed below): the file is no longer a single
-- track, and track_segments owns the association. A superseded or
-- retired segment simply loses its track_segments row and becomes a
-- sourceless track — the existing "no playable source" 404 semantics
-- retire it from streams and planning; feedback/selection history rows
-- keep referencing the (surviving) track ids untouched.

-- SQLite cannot ALTER a column's nullability in place: rebuild
-- file_sources with track_id nullable. Nothing references
-- file_sources(id) via FK and the table has no triggers, so the
-- rebuild is safe (only idx_sources_track must be recreated).
CREATE TABLE file_sources_rebuild (
  id TEXT PRIMARY KEY,
  track_id TEXT REFERENCES logical_tracks(id) ON DELETE CASCADE,
  root_path TEXT NOT NULL,
  rel_path TEXT NOT NULL,
  format TEXT,
  encoding TEXT,
  bitrate INTEGER,
  size_bytes INTEGER NOT NULL,
  mtime INTEGER NOT NULL,
  fingerprint TEXT,
  duration_ms INTEGER NOT NULL,
  added_at INTEGER NOT NULL,
  unavailable_at INTEGER,
  UNIQUE (root_path, rel_path)
);

INSERT INTO file_sources_rebuild
  (id, track_id, root_path, rel_path, format, encoding, bitrate,
   size_bytes, mtime, fingerprint, duration_ms, added_at, unavailable_at)
SELECT id, track_id, root_path, rel_path, format, encoding, bitrate,
       size_bytes, mtime, fingerprint, duration_ms, added_at, unavailable_at
FROM file_sources;

DROP TABLE file_sources;
ALTER TABLE file_sources_rebuild RENAME TO file_sources;
CREATE INDEX idx_sources_track ON file_sources(track_id);

CREATE TABLE track_segments (
  track_id TEXT PRIMARY KEY REFERENCES logical_tracks(id) ON DELETE CASCADE,
  file_source_id TEXT NOT NULL REFERENCES file_sources(id) ON DELETE CASCADE,
  start_ms INTEGER NOT NULL,
  end_ms INTEGER NOT NULL,
  CHECK (end_ms > start_ms)
);
CREATE INDEX idx_segments_file_source ON track_segments(file_source_id);