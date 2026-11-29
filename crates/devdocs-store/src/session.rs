//! The session trajectory (docs/implementation/06 §`session_trajectory`,
//! docs/implementation/08 §Session dedup): the per-session record of the
//! chunk ids a search already served, so a later query in the same session
//! down-ranks them. The serving core reads and writes it through these
//! two calls; no other module touches the table.

use rusqlite::TransactionBehavior;
use rusqlite::params;

use crate::error::StoreError;
use crate::store::Store;

impl Store {
    /// The chunk ids one session has already been served, ordered by
    /// chunk id ascending — the primary key makes the read a pure index
    /// scan, and the caller consumes the ids as a set, so the ascending
    /// order keeps the result deterministic for identical trajectory
    /// state regardless of when each row landed.
    ///
    /// # Errors
    /// [`StoreError::LockPoisoned`] or [`StoreError::Sql`] on failures.
    pub fn served_chunk_ids(&self, session_id: &str) -> Result<Vec<i64>, StoreError> {
        let conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        let mut stmt = conn
            .prepare(
                "SELECT chunk_id FROM session_trajectory WHERE session_id = ?1 ORDER BY chunk_id",
            )
            .map_err(StoreError::Sql)?;
        let ids = stmt
            .query_map(params![session_id], |row| row.get(0))
            .map_err(StoreError::Sql)?
            .collect::<Result<Vec<i64>, _>>()
            .map_err(StoreError::Sql)?;
        Ok(ids)
    }

    /// Records the packed (served) chunk ids for one session at the
    /// `served_at` instant (RFC 3339). One `INSERT OR IGNORE` per id in
    /// one transaction: the primary key `(session_id, chunk_id)` already
    /// carried by a row means the chunk stays served with its first
    /// served-at instant, so a re-served page updates nothing. An empty
    /// slice is a no-op — the miss paths record nothing.
    ///
    /// # Errors
    /// [`StoreError::LockPoisoned`] or [`StoreError::Sql`] on failures.
    pub fn record_served(
        &self,
        session_id: &str,
        chunk_ids: &[i64],
        served_at: &str,
    ) -> Result<(), StoreError> {
        if chunk_ids.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT OR IGNORE INTO session_trajectory(session_id, chunk_id, served_at) \
                     VALUES (?1, ?2, ?3)",
                )
                .map_err(StoreError::Sql)?;
            for chunk_id in chunk_ids {
                stmt.execute(params![session_id, chunk_id, served_at])
                    .map_err(StoreError::Sql)?;
            }
        }
        tx.commit().map_err(StoreError::Sql)?;
        Ok(())
    }
}
