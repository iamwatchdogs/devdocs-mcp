//! Durable refresh metadata for published source generations.

use std::time::Duration;

use devdocs_model::{CorpusEntry, LicenseStatus, SourceRecord};
use rusqlite::{OptionalExtension, params};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::{Store, StoreError};

/// Validators and fingerprint belonging to one published source generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncMetadata {
    /// Last successful check, distinct from the content fetch time.
    pub checked_at: OffsetDateTime,
    /// Hash of the complete prepared corpus before segmentation.
    pub fingerprint: [u8; 32],
    /// Entity tag for this source's root URL.
    pub root_etag: Option<String>,
    /// Generation observed when metadata was read. Ignored on publish.
    pub generation: i64,
}

pub(crate) fn source_id(
    conn: &rusqlite::Connection,
    src: &SourceRecord,
) -> Result<Option<i64>, StoreError> {
    Ok(conn.query_row(
        "SELECT source_id FROM sources WHERE library = ?1 COLLATE NOCASE AND version = ?2 AND kind = ?3 AND origin_url = ?4",
        params![src.library, src.version, src.kind.as_str(), src.origin_url.as_str()],
        |row| row.get(0),
    ).optional()?)
}

pub(crate) fn write_metadata(
    tx: &rusqlite::Transaction<'_>,
    id: i64,
    metadata: &SyncMetadata,
) -> Result<(), StoreError> {
    let checked_at = metadata
        .checked_at
        .to_offset(time::UtcOffset::UTC)
        .format(&Rfc3339)?;
    tx.execute("INSERT INTO sync_state(source_id, checked_at, fingerprint) VALUES (?1, ?2, ?3) ON CONFLICT(source_id) DO UPDATE SET checked_at = excluded.checked_at, fingerprint = excluded.fingerprint", params![id, checked_at, &metadata.fingerprint[..]])?;
    tx.execute("DELETE FROM sync_etags WHERE source_id = ?1", [id])?;
    if let Some(etag) = &metadata.root_etag {
        tx.execute(
            "INSERT INTO sync_etags(source_id, url, etag) VALUES (?1, 'root', ?2)",
            params![id, etag],
        )?;
    }
    Ok(())
}

fn write_unchanged_source(
    tx: &rusqlite::Transaction<'_>,
    id: i64,
    src: &SourceRecord,
    metadata: &SyncMetadata,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE sources SET license_expires_at = COALESCE(license_expires_at, \
         (SELECT MAX(license_expires_at) FROM sources WHERE library = ?1 COLLATE NOCASE), ?2), \
         commit_sha = ?3, license = ?4, generation = generation + 1 \
         WHERE source_id = ?5",
        params![
            src.library,
            src.license_expires_at,
            src.commit_sha,
            src.license,
            id
        ],
    )?;
    write_metadata(tx, id, metadata)
}

impl Store {
    /// Reads the current generation, including sources without sync metadata.
    pub fn source_generation(&self, src: &SourceRecord) -> Result<Option<i64>, StoreError> {
        let conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        let Some(id) = source_id(&conn, src)? else {
            return Ok(None);
        };
        Ok(conn
            .query_row(
                "SELECT generation FROM sources WHERE source_id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Reads metadata for an active generation, if it has been captured.
    pub fn sync_metadata(&self, src: &SourceRecord) -> Result<Option<SyncMetadata>, StoreError> {
        let mut conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        let tx = conn.savepoint()?;
        let Some(id) = source_id(&tx, src)? else {
            return Ok(None);
        };
        let row: Option<(String, Vec<u8>, i64)> = tx.query_row(
            "SELECT s.checked_at, s.fingerprint, src.generation FROM sync_state s JOIN sources src ON src.source_id = s.source_id WHERE s.source_id = ?1 AND src.active = 1", [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).optional()?;
        let Some((checked_at, fingerprint, generation)) = row else {
            return Ok(None);
        };
        let fingerprint: [u8; 32] = fingerprint
            .try_into()
            .map_err(|_| rusqlite::Error::InvalidQuery)?;
        let root_etag = tx
            .query_row(
                "SELECT etag FROM sync_etags WHERE source_id = ?1 AND url = 'root'",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(Some(SyncMetadata {
            checked_at: OffsetDateTime::parse(&checked_at, &Rfc3339)?,
            fingerprint,
            root_etag,
            generation,
        }))
    }

    /// Records an unchanged check only if the observed generation and license remain valid.
    /// Returns false when another publish won the race.
    pub fn record_unchanged_sync(
        &self,
        src: &SourceRecord,
        metadata: &SyncMetadata,
        expected_fingerprint: &[u8; 32],
    ) -> Result<bool, StoreError> {
        if &metadata.fingerprint != expected_fingerprint {
            return Ok(false);
        }
        let mut conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let states = crate::license::read_license_states(&tx, &src.library)?;
        if let Some(status) = states.iter().copied().find(|s| s.is_terminal()) {
            tx.execute(
                "UPDATE sources SET active = 0 WHERE library = ?1 COLLATE NOCASE",
                [&src.library],
            )?;
            tx.commit()?;
            return Err(StoreError::LicenseNotApproved { status });
        }
        if crate::license::withdraw_expired_library(&tx, &src.library)? {
            tx.commit()?;
            return Err(StoreError::LicenseNotApproved {
                status: LicenseStatus::Expired,
            });
        }
        if let Some(status) = states.into_iter().find(|s| !s.allows_fetch()) {
            return Err(StoreError::LicenseNotApproved { status });
        }
        let Some(id) = source_id(&tx, src)? else {
            return Ok(false);
        };
        let matches: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM sources src JOIN sync_state s ON s.source_id = src.source_id WHERE src.source_id = ?1 AND src.active = 1 AND src.generation = ?2 AND s.fingerprint = ?3)", params![id, metadata.generation, &expected_fingerprint[..]], |r| r.get(0))?;
        if !matches {
            return Ok(false);
        }
        crate::publish::refuse_passed_configured_seed(&tx, src)?;
        write_unchanged_source(&tx, id, src, metadata)?;
        tx.commit()?;
        Ok(true)
    }

    /// Records a library query without retaining the query text or session.
    pub fn record_library_query(&self, library: &str) -> Result<(), StoreError> {
        self.record_library_query_at(library, OffsetDateTime::now_utc())
    }

    /// Records a library query at a supplied time.
    pub fn record_library_query_at(
        &self,
        library: &str,
        at: OffsetDateTime,
    ) -> Result<(), StoreError> {
        let at = at.to_offset(time::UtcOffset::UTC).format(&Rfc3339)?;
        let conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        // Activity is optional. Restore the publication timeout even if SQLite is busy.
        conn.busy_timeout(Duration::ZERO)?;
        let result = conn.execute("INSERT INTO library_activity(library, queried_at) VALUES (?1, ?2) ON CONFLICT(library) DO UPDATE SET queried_at = CASE WHEN julianday(excluded.queried_at) > julianday(queried_at) THEN excluded.queried_at ELSE queried_at END", params![library, at]);
        conn.busy_timeout(crate::store::BUSY_TIMEOUT)?;
        result?;
        Ok(())
    }

    /// Reports whether a library was queried within the given number of days.
    pub fn is_library_recently_queried(
        &self,
        library: &str,
        days: u32,
    ) -> Result<bool, StoreError> {
        let conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        Ok(conn.query_row("SELECT EXISTS(SELECT 1 FROM library_activity WHERE library = ?1 COLLATE NOCASE AND julianday(queried_at) >= julianday('now') - ?2)", params![library, days], |r| r.get(0))?)
    }

    /// Reports whether an indexed source is due for a refresh.
    pub fn is_sync_due(&self, source: &CorpusEntry, days: u32) -> Result<bool, StoreError> {
        let conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        Ok(conn.query_row("SELECT CASE WHEN ?5 = 0 OR src.active = 0 THEN 1 ELSE COALESCE(julianday('now') - julianday(COALESCE(sync.checked_at, src.fetched_at)) >= ?5, 1) END FROM sources src LEFT JOIN sync_state sync ON sync.source_id = src.source_id WHERE src.library = ?1 COLLATE NOCASE AND src.version = ?2 AND src.kind = ?3 AND src.origin_url = ?4", params![source.library, source.version, source.kind, source.origin_url, days], |r| r.get(0)).optional()?.unwrap_or(true))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };
    use std::time::Duration;

    use devdocs_model::{LicenseStatus, SourceId, SourceKind, SourceRecord};
    use rusqlite::trace::{TraceEvent, TraceEventCodes};
    use time::OffsetDateTime;
    use url::Url;

    use crate::Store;

    #[test]
    fn activity_preserves_the_write_timeout_on_failure_and_success() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("docs.db");
        let store = Store::open(&path).unwrap();
        store.migrate().unwrap();
        let timeout = || {
            store
                .conn
                .lock()
                .unwrap()
                .pragma_query_value(None, "busy_timeout", |row| row.get::<_, i64>(0))
                .unwrap()
        };
        let normal = timeout();
        assert!(normal > 0);

        let writer = rusqlite::Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(store.record_library_query("acme").is_err());
        assert_eq!(timeout(), normal);

        writer.execute_batch("ROLLBACK").unwrap();
        store.record_library_query("acme").unwrap();
        assert_eq!(timeout(), normal);
    }

    fn seed_snapshot(store: &Store) -> SourceRecord {
        let source = SourceRecord {
            id: SourceId(0),
            library: "acme".to_owned(),
            version: "1".to_owned(),
            kind: SourceKind::LlmsTxt,
            origin_url: Url::parse("https://example.test/llms.txt").unwrap(),
            commit_sha: None,
            license: None,
            license_status: LicenseStatus::ApprovedIndex,
            license_expires_at: None,
            fetched_at: OffsetDateTime::now_utc(),
        };
        {
            let conn = store.conn.lock().unwrap();
            conn.execute_batch("INSERT INTO sources(source_id,library,version,kind,origin_url,license_status,fetched_at,active) VALUES (1,'acme','1','llms_txt','https://example.test/llms.txt','approved_index','2026-01-01T00:00:00Z',1);").unwrap();
            conn.execute("INSERT INTO sync_state(source_id,checked_at,fingerprint) VALUES (1,'2026-01-01T00:00:00Z',?1)", [&[1_u8; 32][..]]).unwrap();
            conn.execute(
                "INSERT INTO sync_etags(source_id,url,etag) VALUES (1,'root','old')",
                [],
            )
            .unwrap();
        }
        source
    }

    fn spawn_snapshot_writer(
        path: std::path::PathBuf,
        start_rx: mpsc::Receiver<()>,
        done_tx: mpsc::Sender<()>,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            start_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            let mut conn = rusqlite::Connection::open(path).unwrap();
            let tx = conn.transaction().unwrap();
            tx.execute(
                "UPDATE sync_state SET fingerprint = ?1 WHERE source_id = 1",
                [&[2_u8; 32][..]],
            )
            .unwrap();
            tx.execute("UPDATE sync_etags SET etag = 'new' WHERE source_id = 1", [])
                .unwrap();
            tx.commit().unwrap();
            done_tx.send(()).unwrap();
        })
    }

    #[test]
    fn metadata_read_keeps_one_snapshot_across_an_intervening_publish() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("docs.db");
        let store = Store::open(&path).unwrap();
        store.migrate().unwrap();
        let source = seed_snapshot(&store);
        let (start_tx, start_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let writer = spawn_snapshot_writer(path, start_rx, done_tx);
        let interleaved = Arc::new(AtomicBool::new(false));
        let observed_interleave = interleaved.clone();
        store
            .conn
            .lock()
            .unwrap()
            .trace_v2(
                TraceEventCodes::SQLITE_TRACE_STMT,
                Some(move |event: TraceEvent<'_>| {
                    if let TraceEvent::Stmt(_, sql) = event
                        && sql.starts_with("SELECT etag FROM sync_etags")
                        && start_tx.send(()).is_ok()
                        && done_rx.recv_timeout(Duration::from_secs(10)).is_ok()
                    {
                        observed_interleave.store(true, Ordering::SeqCst);
                    }
                }),
            )
            .unwrap();
        let observed = store.sync_metadata(&source).unwrap().unwrap();
        writer.join().unwrap();
        assert!(
            interleaved.load(Ordering::SeqCst),
            "writer did not finish between reads"
        );
        assert_eq!(observed.fingerprint, [1; 32]);
        assert_eq!(observed.root_etag.as_deref(), Some("old"));
    }
}
