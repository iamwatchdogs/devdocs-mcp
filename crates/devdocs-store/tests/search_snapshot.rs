//! Snapshot validation before a session claim.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use devdocs_store::StoreError;
use rusqlite::Connection;

#[test]
fn snapshot_claim_retries_after_an_intervening_change() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("docs.db");
    let store = devdocs_testkit::open_migrated(&path).unwrap();
    let (snapshot, version) = store.search_snapshot("s").unwrap();
    let writer = Connection::open(&path).unwrap();
    devdocs_testkit::seed_source(&writer, "changed", true).unwrap();
    let result = snapshot
        .claim_snapshot(version, "s", "now", |_, _| -> Result<(), StoreError> {
            Ok(())
        })
        .unwrap();
    assert!(result.is_none());
}

#[test]
fn unrelated_session_claim_does_not_invalidate_a_search() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("docs.db");
    let store = devdocs_testkit::open_migrated(&path).unwrap();
    let (snapshot, version) = store.search_snapshot("s").unwrap();
    let writer = Connection::open(&path).unwrap();
    writer.execute("INSERT INTO session_hashes(session_id, content_hash, served_at) VALUES ('other', ?1, 'now')", [&[3_u8; 32][..]]).unwrap();
    let result = snapshot
        .claim_snapshot(version, "s", "now", |_, _| -> Result<(), StoreError> {
            Ok(())
        })
        .unwrap();
    assert!(result.is_some());
}

#[test]
fn same_session_claim_invalidates_a_search() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("docs.db");
    let store = devdocs_testkit::open_migrated(&path).unwrap();
    let (snapshot, version) = store.search_snapshot("s").unwrap();
    let writer = Connection::open(&path).unwrap();
    writer.execute("INSERT INTO session_hashes(session_id, content_hash, served_at) VALUES ('s', ?1, 'now')", [&[3_u8; 32][..]]).unwrap();
    let result = snapshot
        .claim_snapshot(version, "s", "now", |_, _| -> Result<(), StoreError> {
            Ok(())
        })
        .unwrap();
    assert!(result.is_none());
}
