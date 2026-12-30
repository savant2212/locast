-- Artifact registry (change: degraded-mode-caching, design Decision 2):
-- the queryable mirror of the on-disk transcode cache. Powers playable-now
-- queries for degraded-mode queue planning, warm-coverage statistics, and
-- orphan cleanup when library files change. Maintained inline with the
-- cache lifecycle (insert on atomic rename, delete on eviction) and
-- reconciled against the directory at startup. Durable facts, not state:
-- a restart re-derives everything from disk + catalog.

CREATE TABLE cache_artifacts (
  cache_key TEXT PRIMARY KEY,
  track_id TEXT NOT NULL REFERENCES logical_tracks(id) ON DELETE CASCADE,
  quality INTEGER NOT NULL,
  source_version TEXT NOT NULL,
  size_bytes INTEGER NOT NULL,
  path TEXT NOT NULL,
  warmed_at INTEGER NOT NULL,
  last_served_at INTEGER
);

CREATE INDEX idx_cache_artifacts_track ON cache_artifacts(track_id);