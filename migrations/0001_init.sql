-- Initial schema (design.md Decisions 2/3/12/13/14): users + admin factors,
-- WebAuthn credentials + enrollment tokens, sessions, logical tracks with file
-- sources, MusicBrainz metadata cache + misses + enrichment queue, feedback
-- events, append-only selection_events, play_history, import jobs, per-user
-- queue state. Epoch millis as INTEGER timestamps unless noted.

CREATE TABLE users (
  id TEXT PRIMARY KEY,
  login TEXT NOT NULL UNIQUE,
  role TEXT NOT NULL CHECK (role IN ('admin', 'user')),
  display_name TEXT,
  created_at INTEGER NOT NULL,
  disabled_at INTEGER
);

CREATE TABLE user_passwords (
  user_id TEXT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
  password_hash TEXT NOT NULL,
  updated_at INTEGER NOT NULL
);

CREATE TABLE user_totp (
  user_id TEXT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
  secret TEXT NOT NULL,
  updated_at INTEGER NOT NULL
);

CREATE TABLE webauthn_credentials (
  id TEXT PRIMARY KEY,
  user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  credential_id BLOB NOT NULL UNIQUE,
  public_key BLOB NOT NULL,
  sign_count INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL,
  last_used_at INTEGER
);
CREATE INDEX idx_webauthn_user ON webauthn_credentials(user_id);

CREATE TABLE enrollment_tokens (
  id TEXT PRIMARY KEY,
  user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  token_hash TEXT NOT NULL UNIQUE,
  expires_at INTEGER NOT NULL,
  used_at INTEGER,
  created_at INTEGER NOT NULL
);

CREATE TABLE sessions (
  id TEXT PRIMARY KEY,
  user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  created_at INTEGER NOT NULL,
  expires_at INTEGER NOT NULL,
  last_seen_at INTEGER NOT NULL
);
CREATE INDEX idx_sessions_user ON sessions(user_id);

CREATE TABLE logical_tracks (
  id TEXT PRIMARY KEY,
  group_key TEXT,
  dedupe_state TEXT NOT NULL DEFAULT 'auto'
    CHECK (dedupe_state IN ('auto', 'manual', 'never_auto_group')),
  artist TEXT,
  album TEXT,
  title TEXT,
  genre TEXT,
  year INTEGER,
  recording_mbid TEXT,
  artist_mbid TEXT,
  release_mbid TEXT,
  release_group_mbid TEXT,
  merged_into_id TEXT REFERENCES logical_tracks(id),
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);
CREATE INDEX idx_tracks_group_key ON logical_tracks(group_key);

CREATE TABLE file_sources (
  id TEXT PRIMARY KEY,
  track_id TEXT NOT NULL REFERENCES logical_tracks(id) ON DELETE CASCADE,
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
CREATE INDEX idx_sources_track ON file_sources(track_id);

CREATE TABLE mb_recording_metadata (
  recording_mbid TEXT PRIMARY KEY,
  artist_credits TEXT NOT NULL,
  genres TEXT NOT NULL,
  tags TEXT NOT NULL,
  release_year INTEGER,
  isrcs TEXT NOT NULL DEFAULT '[]',
  caa_id INTEGER,
  provenance TEXT NOT NULL,
  refreshed_at INTEGER NOT NULL
);

CREATE TABLE mb_artist_metadata (
  artist_mbid TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  genres TEXT NOT NULL,
  provenance TEXT NOT NULL,
  refreshed_at INTEGER NOT NULL
);

CREATE TABLE mb_similar_artists (
  artist_mbid TEXT PRIMARY KEY,
  similar TEXT NOT NULL,
  refreshed_at INTEGER NOT NULL
);

CREATE TABLE mb_misses (
  mbid TEXT PRIMARY KEY,
  kind TEXT NOT NULL CHECK (kind IN ('recording', 'artist')),
  missed_at INTEGER NOT NULL,
  ttl_secs INTEGER NOT NULL
);

CREATE TABLE enrichment_queue (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  mbid TEXT NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('recording', 'artist', 'lookup')),
  state TEXT NOT NULL DEFAULT 'pending'
    CHECK (state IN ('pending', 'done', 'failed', 'miss')),
  attempts INTEGER NOT NULL DEFAULT 0,
  next_try_at INTEGER,
  created_at INTEGER NOT NULL,
  UNIQUE (mbid, kind)
);

CREATE TABLE feedback_events (
  id TEXT PRIMARY KEY,
  user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  track_id TEXT NOT NULL REFERENCES logical_tracks(id),
  type TEXT NOT NULL CHECK (
    type IN ('like', 'dislike', 'like_removed', 'dislike_removed', 'skip', 'partial')
  ),
  listened_position_ms INTEGER,
  duration_ms INTEGER,
  pick_reason TEXT NOT NULL DEFAULT '[]',
  source TEXT NOT NULL DEFAULT 'client' CHECK (source IN ('client', 'import')),
  import_job_id TEXT,
  client_ts INTEGER NOT NULL,
  received_ts INTEGER NOT NULL
);
CREATE INDEX idx_feedback_user ON feedback_events(user_id, client_ts);

CREATE TABLE selection_events (
  seq INTEGER PRIMARY KEY AUTOINCREMENT,
  user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  track_id TEXT NOT NULL REFERENCES logical_tracks(id),
  pick_reason TEXT NOT NULL DEFAULT '[]',
  picked_at INTEGER NOT NULL
);
CREATE INDEX idx_selection_user ON selection_events(user_id, seq);

CREATE TABLE play_history (
  id TEXT PRIMARY KEY,
  user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  track_id TEXT NOT NULL REFERENCES logical_tracks(id),
  kind TEXT NOT NULL CHECK (kind IN ('completed', 'partial', 'skip')),
  position_ms INTEGER,
  duration_ms INTEGER,
  event_ts INTEGER NOT NULL,
  source TEXT NOT NULL DEFAULT 'client' CHECK (source IN ('client', 'import')),
  import_job_id TEXT
);
CREATE INDEX idx_history_user ON play_history(user_id, event_ts);

CREATE TABLE import_jobs (
  id TEXT PRIMARY KEY,
  user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  state TEXT NOT NULL CHECK (state IN ('queued', 'processing', 'done', 'failed')),
  total_listens INTEGER NOT NULL DEFAULT 0,
  imported INTEGER NOT NULL DEFAULT 0,
  matched INTEGER NOT NULL DEFAULT 0,
  taste_only INTEGER NOT NULL DEFAULT 0,
  error TEXT,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);

CREATE TABLE queue_items (
  id TEXT PRIMARY KEY,
  user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  track_id TEXT NOT NULL REFERENCES logical_tracks(id),
  position INTEGER NOT NULL,
  state TEXT NOT NULL DEFAULT 'upcoming'
    CHECK (state IN ('upcoming', 'playing', 'done')),
  pick_reason TEXT NOT NULL DEFAULT '[]',
  created_at INTEGER NOT NULL
);
CREATE UNIQUE INDEX idx_queue_user_position ON queue_items(user_id, position);
CREATE UNIQUE INDEX idx_queue_user_playing ON queue_items(user_id)
  WHERE state = 'playing';
