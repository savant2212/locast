-- ListenBrainz import storage (design.md Decision 13; tasks 9.1/9.2).
-- imported_listens is the dedupe registry + provenance for imported
-- listens: UNIQUE(user_id, round(listened_at), recording_msid) makes
-- re-uploads idempotent. track_id NULL = taste-only listen (no local
-- catalog match); its genre/artist metadata still seeds inclination.
CREATE TABLE imported_listens (
  id TEXT PRIMARY KEY,
  user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  import_job_id TEXT,
  listened_at INTEGER NOT NULL,
  recording_msid TEXT NOT NULL,
  artist_name TEXT,
  recording_name TEXT,
  release_name TEXT,
  recording_mbid TEXT,
  track_id TEXT REFERENCES logical_tracks(id),
  created_at INTEGER NOT NULL,
  UNIQUE(user_id, listened_at, recording_msid)
);
CREATE INDEX idx_imported_listens_user ON imported_listens(user_id, listened_at);
CREATE INDEX idx_imported_listens_msid ON imported_listens(user_id, recording_msid);

-- msid_mappings: recording_msid -> recording MBID resolved through the
-- batched /1/metadata/lookup/ path (task 8.4). Later imports consult
-- it so previously-resolved msids match without a new lookup.
CREATE TABLE msid_mappings (
  recording_msid TEXT PRIMARY KEY,
  recording_mbid TEXT NOT NULL,
  resolved_at INTEGER NOT NULL
);