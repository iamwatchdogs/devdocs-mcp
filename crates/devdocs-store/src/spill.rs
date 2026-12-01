//! Disk-backed intermediate results for session search fusion.
use crate::{Hit, StoreError};
use rusqlite::{Connection, params};

// Limit the scratch database; sorting indexes avoid separate spill files.
const MAX_SPILL_BYTES: i64 = 256 * 1024 * 1024;

fn spill_error(error: rusqlite::Error) -> StoreError {
    match error {
        rusqlite::Error::SqliteFailure(ref code, _)
            if code.code == rusqlite::ErrorCode::DiskFull =>
        {
            StoreError::SearchSpillFull
        }
        error => StoreError::Sql(error),
    }
}

/// A private temporary database for fusing arbitrarily large rung lists.
pub struct FusionSpill {
    conn: Connection,
}

impl FusionSpill {
    /// Opens the temporary database.
    ///
    /// # Errors
    /// Returns a store error if the temporary database cannot be created.
    pub fn new() -> Result<Self, StoreError> {
        Self::with_limit(MAX_SPILL_BYTES)
    }

    fn with_limit(limit: i64) -> Result<Self, StoreError> {
        let conn = Connection::open("")?;
        let page_size: i64 = conn.pragma_query_value(None, "page_size", |row| row.get(0))?;
        conn.pragma_update(None, "max_page_count", limit / page_size)?;
        conn.execute_batch("PRAGMA temp_store = FILE; PRAGMA journal_mode = OFF; CREATE TABLE hits(id INTEGER PRIMARY KEY, payload TEXT NOT NULL); CREATE TABLE parts(id INTEGER NOT NULL, rank INTEGER NOT NULL); CREATE INDEX parts_rank ON parts(id, rank DESC); CREATE TABLE fused(id INTEGER PRIMARY KEY, score REAL NOT NULL); CREATE INDEX fused_score ON fused(score DESC, id); BEGIN;").map_err(spill_error)?;
        Ok(Self { conn })
    }

    /// Adds one hit and its one-based rank. The first hit retains its payload.
    ///
    /// # Errors
    /// Returns a store error if the hit cannot be serialized or stored.
    pub fn push(&self, hit: &Hit, rank: u32) -> Result<(), StoreError> {
        let payload = serde_json::to_string(hit)?;
        self.conn
            .execute(
                "INSERT OR IGNORE INTO hits(id, payload) VALUES (?1, ?2)",
                params![hit.chunk_id, payload],
            )
            .map_err(spill_error)?;
        self.conn
            .execute(
                "INSERT INTO parts(id, rank) VALUES (?1, ?2)",
                params![hit.chunk_id, rank],
            )
            .map_err(spill_error)?;
        Ok(())
    }

    /// Computes RRF scores in the same canonical addition order as fusion.
    ///
    /// # Errors
    /// Returns a store error if reading or writing the temporary data fails.
    pub fn finish(&self, k: u32) -> Result<(), StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, rank FROM parts ORDER BY id, rank DESC")?;
        let mut rows = stmt.query([])?;
        let mut current = None;
        let mut score = 0.0;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let rank: u32 = row.get(1)?;
            if current.is_some_and(|last| last != id) {
                self.conn
                    .execute(
                        "INSERT INTO fused(id, score) VALUES (?1, ?2)",
                        params![current, score],
                    )
                    .map_err(spill_error)?;
                score = 0.0;
            }
            current = Some(id);
            score += 1.0 / (f64::from(k) + f64::from(rank));
        }
        if let Some(id) = current {
            self.conn
                .execute(
                    "INSERT INTO fused(id, score) VALUES (?1, ?2)",
                    params![id, score],
                )
                .map_err(spill_error)?;
        }
        drop(rows);
        drop(stmt);
        self.conn.execute_batch("COMMIT").map_err(spill_error)?;
        Ok(())
    }

    /// Visits hits in fusion order until the callback returns false.
    ///
    /// # Errors
    /// Returns a store error if a temporary read or callback fails.
    pub fn visit<E: From<StoreError>>(
        &self,
        mut visit: impl FnMut(Hit, f64) -> Result<bool, E>,
    ) -> Result<(), E> {
        let mut stmt = self.conn.prepare("SELECT h.payload, f.score FROM fused f JOIN hits h ON h.id = f.id ORDER BY f.score DESC, f.id").map_err(StoreError::from)?;
        let mut rows = stmt.query([]).map_err(StoreError::from)?;
        while let Some(row) = rows.next().map_err(StoreError::from)? {
            let payload: String = row.get(0).map_err(StoreError::from)?;
            let score: f64 = row.get(1).map_err(StoreError::from)?;
            let hit = serde_json::from_str(&payload).map_err(StoreError::from)?;
            if !visit(hit, score)? {
                break;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::FusionSpill;
    use crate::{Hit, StoreError};

    fn hit(id: i64, text: String) -> Hit {
        Hit {
            chunk_id: id,
            source_id: 1,
            library: "test".into(),
            version: "1".into(),
            section_path: vec![],
            symbol: None,
            symbol_kind: None,
            snippet: None,
            text,
            token_count: 1,
            rank: None,
            content_hash: [0; 32],
            source_url: String::new(),
            page_url: None,
            source_commit: None,
            license_status: "approved_snippet".into(),
            code_caution: false,
            review_flagged: false,
            fetched_at: String::new(),
            adapter: String::new(),
            extractor: String::new(),
        }
    }

    #[test]
    fn temporary_storage_limit_fails_with_actionable_error() {
        let spill = FusionSpill::with_limit(64 * 1024).unwrap();
        let error = spill.push(&hit(1, "x".repeat(128 * 1024)), 1).unwrap_err();
        assert!(matches!(error, StoreError::SearchSpillFull));
    }

    #[test]
    fn fusion_accumulates_ranks_and_keeps_first_payload() {
        let spill = FusionSpill::new().unwrap();
        spill.push(&hit(1, "first".into()), 1).unwrap();
        spill.push(&hit(2, "other".into()), 2).unwrap();
        spill.push(&hit(2, "later".into()), 1).unwrap();
        spill.finish(60).unwrap();
        let mut rows = Vec::new();
        spill
            .visit(|hit, score| -> Result<bool, StoreError> {
                rows.push((hit, score));
                Ok(true)
            })
            .unwrap();
        assert_eq!(rows[0].0.chunk_id, 2);
        assert_eq!(rows[0].0.text, "other");
        assert_eq!(rows[0].1, 1.0 / 62.0 + 1.0 / 61.0);
    }
}
