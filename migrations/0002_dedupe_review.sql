-- Dedupe ambiguity review queue (design.md Decision 3): ambiguous candidates
-- stay separate and are surfaced here for manual merge/split/override.
CREATE TABLE dedupe_review (
  id TEXT PRIMARY KEY,
  created_at INTEGER NOT NULL,
  reason TEXT NOT NULL,
  track_ids TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'resolved')),
  resolved_at INTEGER,
  resolution TEXT
);
