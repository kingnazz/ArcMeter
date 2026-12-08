-- Durable incremental-ingestion checkpoints. These rows describe local provider
-- logs only (hashed path keys, sizes, file identity, byte offsets) and never sync.
ALTER TABLE collector_state ADD COLUMN file_inode INTEGER;

ALTER TABLE collector_state ADD COLUMN file_device INTEGER;

-- 0 = legacy whole-file checkpoint (resume is unsafe, reparse from the start on change).
-- 1 = resumable byte-offset checkpoint with parser state in state_json.
ALTER TABLE collector_state ADD COLUMN checkpoint_version INTEGER NOT NULL DEFAULT 0;

CREATE INDEX IF NOT EXISTS idx_collector_state_provider
  ON collector_state(provider);

-- Local collector bookkeeping, e.g. the fingerprint of the pricing table that the
-- ledger was last valued with. Never synchronized.
CREATE TABLE IF NOT EXISTS collector_meta (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
