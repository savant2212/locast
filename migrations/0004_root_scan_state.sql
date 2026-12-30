-- Root scan health facts (change: library-availability-resilience, Decision 3
-- as revised during implementation): per-root timestamps persisted so the
-- separate-process `locast status` CLI can report the last successful scan.
-- The in-memory state machine in the indexer remains authoritative for
-- transitions and logging; these are durable facts, not state.

CREATE TABLE root_scan_state (
  root_path TEXT PRIMARY KEY,
  last_ok_at INTEGER,
  last_scan_at INTEGER
);