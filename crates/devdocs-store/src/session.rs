//! The session trajectory (docs/implementation/06 §Schema,
//! docs/implementation/08 §Session dedup): the per-session record of the
//! chunk ids a search already served, so a later query in the same session
//! down-ranks them. The serving core reads and writes it through these
//! two calls; no other module touches the table.

use std::collections::HashSet;

use rusqlite::TransactionBehavior;
use rusqlite::params;

use crate::error::StoreError;
use crate::store::Store;

/// A session claim serialized by the database write lock.
pub struct SessionClaim<'a> {
    tx: &'a rusqlite::Transaction<'a>,
    session_id: &'a str,
    served_at: &'a str,
}

impl SessionClaim<'_> {
    /// Checks whether a content hash was already served.
    ///
    /// # Errors
    /// Returns a store error if the lookup fails.
    pub fn contains(&self, hash: &[u8; 32]) -> Result<bool, StoreError> {
        self.tx.query_row("SELECT EXISTS(SELECT 1 FROM session_hashes WHERE session_id = ?1 AND content_hash = ?2)", params![self.session_id, &hash[..]], |row| row.get(0)).map_err(StoreError::Sql)
    }

    /// Records the content that was served.
    ///
    /// # Errors
    /// Returns a store error if the insert fails.
    pub fn record(&self, chunk_id: i64, hashes: &[[u8; 32]]) -> Result<(), StoreError> {
        self.tx.execute("INSERT OR IGNORE INTO session_trajectory(session_id, chunk_id, served_at) VALUES (?1, ?2, ?3)", params![self.session_id, chunk_id, self.served_at])?;
        for hash in hashes {
            self.tx.execute("INSERT OR IGNORE INTO session_hashes(session_id, content_hash, served_at) VALUES (?1, ?2, ?3)", params![self.session_id, &hash[..], self.served_at])?;
        }
        Ok(())
    }
}

impl Store {
    /// Checks a session hash within the current read snapshot.
    ///
    /// # Errors
    /// Returns a store error if the lookup fails.
    pub fn has_session_hash(&self, session_id: &str, hash: &[u8; 32]) -> Result<bool, StoreError> {
        let conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        conn.query_row("SELECT EXISTS(SELECT 1 FROM session_hashes WHERE session_id = ?1 AND content_hash = ?2)", params![session_id, &hash[..]], |row| row.get(0)).map_err(StoreError::Sql)
    }

    /// Ends a search snapshot and claims results if its index stayed unchanged.
    ///
    /// `None` asks the caller to repeat the search on a fresh snapshot.
    ///
    /// # Errors
    /// Returns a store error if a transaction or query fails.
    pub fn claim_snapshot<T, E: From<StoreError>>(
        &self,
        marker: (i64, i64),
        session_id: &str,
        served_at: &str,
        select: impl FnOnce(&SessionClaim<'_>, bool) -> Result<T, E>,
    ) -> Result<Option<T>, E> {
        let mut conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        conn.execute_batch("COMMIT").map_err(StoreError::from)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(StoreError::from)?;
        let revision: i64 = tx
            .query_row("SELECT revision FROM search_revision", [], |row| row.get(0))
            .map_err(StoreError::from)?;
        let count: i64 = tx
            .query_row(
                "SELECT count(*) FROM session_hashes WHERE session_id = ?1",
                [session_id],
                |row| row.get(0),
            )
            .map_err(StoreError::from)?;
        let current = (revision, count);
        if current != marker {
            return Ok(None);
        }
        let legacy: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM session_legacy WHERE session_id = ?1)",
                [session_id],
                |row| row.get(0),
            )
            .map_err(StoreError::from)?;
        let result = select(
            &SessionClaim {
                tx: &tx,
                session_id,
                served_at,
            },
            legacy,
        )?;
        tx.commit().map_err(StoreError::from)?;
        Ok(Some(result))
    }

    /// Runs selection and records its results under one write transaction.
    ///
    /// # Errors
    /// Returns a store error if the transaction or a query fails.
    pub fn with_session<T>(
        &self,
        session_id: &str,
        served_at: &str,
        candidates: &[[u8; 32]],
        select: impl FnOnce(HashSet<[u8; 32]>, bool) -> (T, Vec<(i64, Vec<[u8; 32]>)>),
    ) -> Result<T, StoreError> {
        let mut conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let hashes = {
            let mut stmt = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM session_hashes WHERE session_id = ?1 AND content_hash = ?2)")?;
            let mut hashes = HashSet::new();
            for hash in candidates {
                let found: bool =
                    stmt.query_row(params![session_id, &hash[..]], |row| row.get(0))?;
                if found {
                    hashes.insert(*hash);
                }
            }
            hashes
        };
        let legacy: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM session_legacy WHERE session_id = ?1)",
            [session_id],
            |row| row.get(0),
        )?;
        let (result, selected) = select(hashes, legacy);
        for (id, hashes) in selected {
            tx.execute("INSERT OR IGNORE INTO session_trajectory(session_id, chunk_id, served_at) VALUES (?1, ?2, ?3)", params![session_id, id, served_at])?;
            for hash in hashes {
                tx.execute("INSERT OR IGNORE INTO session_hashes(session_id, content_hash, served_at) VALUES (?1, ?2, ?3)", params![session_id, &hash[..], served_at])?;
            }
        }
        tx.commit()?;
        Ok(result)
    }

    /// Returns whether a migrated session requires a new identifier.
    ///
    /// # Errors
    /// Returns a store error when the query fails.
    pub fn is_legacy_session(&self, session_id: &str) -> Result<bool, StoreError> {
        let conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM session_legacy WHERE session_id = ?1)",
            [session_id],
            |row| row.get(0),
        )
        .map_err(StoreError::Sql)
    }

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
        tx.execute(
            "INSERT OR IGNORE INTO session_hashes(session_id, content_hash, served_at) \
             SELECT t.session_id, c.content_hash, t.served_at FROM session_trajectory t \
             JOIN chunks c ON c.chunk_id = t.chunk_id WHERE t.session_id = ?1",
            [session_id],
        )?;
        tx.commit().map_err(StoreError::Sql)?;
        Ok(())
    }
}
