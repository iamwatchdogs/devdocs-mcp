-- Sync state belongs to a published generation; raw response bodies are not stored.
ALTER TABLE sources ADD COLUMN generation INTEGER NOT NULL DEFAULT 0;
CREATE TABLE sync_state (
  source_id INTEGER PRIMARY KEY REFERENCES sources(source_id) ON DELETE CASCADE,
  checked_at TEXT NOT NULL,
  fingerprint BLOB NOT NULL CHECK(length(fingerprint) = 32)
);
CREATE TABLE sync_etags (
  source_id INTEGER NOT NULL REFERENCES sync_state(source_id) ON DELETE CASCADE,
  url TEXT NOT NULL,
  etag TEXT NOT NULL,
  PRIMARY KEY (source_id, url)
);
CREATE TABLE library_activity (
  library TEXT PRIMARY KEY COLLATE NOCASE,
  queried_at TEXT NOT NULL
);
