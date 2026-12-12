-- Optional embedding storage. The schema is present in every build so that
-- feature changes cannot skip a migration through PRAGMA user_version.
CREATE TABLE chunks_vec (
  chunk_id INTEGER PRIMARY KEY REFERENCES chunks(chunk_id) ON DELETE CASCADE,
  vec BLOB NOT NULL,
  dims INTEGER NOT NULL CHECK (dims > 0)
);
