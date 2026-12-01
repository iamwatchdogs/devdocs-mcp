-- Preserve session history when a chunk is replaced by a later ingest.
CREATE TABLE session_hashes (
  session_id TEXT NOT NULL,
  content_hash BLOB NOT NULL,
  served_at TEXT NOT NULL,
  PRIMARY KEY (session_id, content_hash)
);
INSERT OR IGNORE INTO session_hashes (session_id, content_hash, served_at)
SELECT t.session_id, c.content_hash, t.served_at
FROM session_trajectory t JOIN chunks c ON c.chunk_id = t.chunk_id;

-- Earlier trajectory rows do not record the snippets shown by search.
CREATE TABLE session_legacy (session_id TEXT PRIMARY KEY);
INSERT INTO session_legacy(session_id) SELECT DISTINCT session_id FROM session_trajectory;
