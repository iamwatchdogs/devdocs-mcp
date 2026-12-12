//! The session trajectory store surface (docs/implementation/06
//! §Schema, docs/implementation/08 §Session dedup): the
//! record-then-read round-trip, the primary-key dedup, the chunk-delete
//! cascade, and the empty-slice no-op.

// Tests use unwrap/expect for setup and asserts; a panic fails the test (tracked in #87).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

use devdocs_store::Store;
use rusqlite::Connection;
use tempfile::TempDir;

/// A migrated store with one active source carrying `count` chunks;
/// returns the temp root, the store, the database path, and the seeded
/// chunk ids in insertion order.
fn store_with_chunks(count: usize) -> (TempDir, Store, PathBuf, Vec<i64>) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("docs.db");
    let mut ids = Vec::new();
    let store = devdocs_testkit::open_migrated_and(&db, |conn| {
        let source = devdocs_testkit::seed_source(conn, "acme", true)?;
        for ordinal in 0..count {
            ids.push(devdocs_testkit::seed_chunk(
                conn,
                source,
                i64::try_from(ordinal).unwrap_or(0),
                &format!("[\"Section {ordinal}\"]"),
                None,
                &format!("# Section {ordinal}\n\nbody {ordinal}"),
            )?);
        }
        Ok(())
    })
    .unwrap();
    (dir, store, db, ids)
}

/// The full trajectory rows of one session, read through a raw
/// connection to the same file.
fn rows(db: &Path, session: &str) -> Vec<(i64, String)> {
    let conn = Connection::open(db).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT chunk_id, served_at FROM session_trajectory \
             WHERE session_id = ?1 ORDER BY chunk_id",
        )
        .unwrap();
    stmt.query_map([session], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// Record-then-read round-trip: the recorded ids read back in chunk-id
/// order regardless of record order, each with its recorded served-at
/// stamp, and a second session reads empty — the trajectory is
/// per-session.
#[test]
fn record_then_read_round_trips() {
    let (_dir, store, db, ids) = store_with_chunks(4);
    let a = &ids[..2];
    let b = &ids[2..];
    store
        .record_served("s1", a, "2026-01-01T00:00:00Z")
        .unwrap();
    store
        .record_served("s1", b, "2026-01-02T00:00:00Z")
        .unwrap();
    let mut expected = ids.clone();
    expected.sort_unstable();
    assert_eq!(store.served_chunk_ids("s1").unwrap(), expected);
    assert_eq!(store.served_chunk_ids("s2").unwrap(), Vec::<i64>::new());

    let mut stamps = rows(&db, "s1");
    stamps.sort_unstable();
    for (id, at) in stamps {
        if a.contains(&id) {
            assert_eq!(at, "2026-01-01T00:00:00Z", "chunk {id}");
        } else {
            assert_eq!(at, "2026-01-02T00:00:00Z", "chunk {id}");
        }
    }
}

/// A duplicate `(session_id, chunk_id)` pair is ignored: the row keeps
/// its first served-at instant, and a repeated record adds no rows.
#[test]
fn duplicate_pairs_are_ignored() {
    let (_dir, store, db, ids) = store_with_chunks(2);
    let first = &ids[..1];
    store
        .record_served("s1", first, "2026-01-01T00:00:00Z")
        .unwrap();
    store
        .record_served("s1", first, "2026-01-09T00:00:00Z")
        .unwrap();
    assert_eq!(store.served_chunk_ids("s1").unwrap(), first.to_vec());
    let stamps = rows(&db, "s1");
    assert_eq!(stamps.len(), 1, "the duplicate added no row: {stamps:?}");
    assert_eq!(stamps[0].1, "2026-01-01T00:00:00Z");
}

/// The cascade fires: deleting a chunk removes its trajectory row, so a
/// re-sync that replaces chunks cannot leave stale dedup state.
#[test]
fn chunk_delete_cascades_into_the_trajectory() {
    let (_dir, store, db, ids) = store_with_chunks(2);
    let first = &ids[..1];
    store
        .record_served("s1", first, "2026-01-01T00:00:00Z")
        .unwrap();
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute("DELETE FROM chunks WHERE chunk_id = ?1", [ids[0]])
            .unwrap();
    }
    assert_eq!(store.served_chunk_ids("s1").unwrap(), Vec::<i64>::new());
}

/// An empty slice records nothing — the no-op the miss paths rely on.
#[test]
fn an_empty_slice_records_nothing() {
    let (_dir, store, db, ids) = store_with_chunks(1);
    store
        .record_served("s1", &[], "2026-01-01T00:00:00Z")
        .unwrap();
    assert_eq!(store.served_chunk_ids("s1").unwrap(), Vec::<i64>::new());
    assert_eq!(rows(&db, "s1").len(), 0, "ids: {ids:?}");
}

/// Migrating an existing trajectory retains the content hash.
#[test]
fn migration_preserves_existing_session_history() {
    let (_dir, store, db, ids) = store_with_chunks(1);
    store
        .record_served("old", &ids, "2026-01-01T00:00:00Z")
        .unwrap();
    drop(store);
    let mut conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "DROP TABLE chunks_vec; DROP TABLE sync_etags; DROP TABLE sync_state; DROP TABLE library_activity; ALTER TABLE sources DROP COLUMN generation; \
         DROP TABLE session_hashes; DROP TABLE session_legacy; DROP TABLE search_revision; \
         DROP TRIGGER search_revision_sources_insert; DROP TRIGGER search_revision_sources_update; DROP TRIGGER search_revision_sources_delete; \
         DROP TRIGGER search_revision_chunks_insert; DROP TRIGGER search_revision_chunks_update; DROP TRIGGER search_revision_chunks_delete; \
         DROP TRIGGER search_revision_symbols_insert; DROP TRIGGER search_revision_symbols_update; DROP TRIGGER search_revision_symbols_delete; PRAGMA user_version = 6;",
    )
    .unwrap();
    devdocs_store::migrate(&mut conn).unwrap();
    let count: i64 = conn
        .query_row(
            "SELECT count(*) FROM session_hashes WHERE session_id = 'old'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
    let legacy: i64 = conn
        .query_row(
            "SELECT count(*) FROM session_legacy WHERE session_id = 'old'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(legacy, 1);
}

#[test]
fn session_selection_records_hashes_and_isolates_sessions() {
    let (_dir, store, _db, ids) = store_with_chunks(1);
    let hash = [7_u8; 32];
    let other = [8_u8; 32];
    let result = store
        .with_session("first", "now", &[hash, other], |seen, legacy| {
            assert!(seen.is_empty());
            assert!(!legacy);
            (42, vec![(ids[0], vec![hash])])
        })
        .unwrap();
    assert_eq!(result, 42);
    assert!(store.has_session_hash("first", &hash).unwrap());
    assert!(!store.has_session_hash("second", &hash).unwrap());
    assert!(!store.is_legacy_session("first").unwrap());
    store
        .with_session("first", "later", &[hash, other], |seen, legacy| {
            assert_eq!(seen.len(), 1);
            assert!(seen.contains(&hash));
            assert!(!legacy);
            ((), vec![(ids[0], vec![hash])])
        })
        .unwrap();
    assert_eq!(store.served_chunk_ids("first").unwrap(), vec![ids[0]]);
}

#[test]
fn session_selection_reports_legacy_history() {
    let (_dir, store, db, _ids) = store_with_chunks(0);
    let conn = Connection::open(&db).unwrap();
    conn.execute("INSERT INTO session_legacy(session_id) VALUES ('old')", [])
        .unwrap();
    assert!(store.is_legacy_session("old").unwrap());
    store
        .with_session("old", "now", &[], |seen, legacy| {
            assert!(seen.is_empty());
            assert!(legacy);
            ((), vec![])
        })
        .unwrap();
}
