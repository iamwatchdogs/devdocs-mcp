//! Migration runner behavior on a temp database file.

// Tests use unwrap/expect for setup and asserts; a panic fails the test (tracked in #87).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use devdocs_store::migrate;
use rusqlite::Connection;

/// Names of every schema object the shipped migrations must create.
const SCHEMA_OBJECTS: &[(&str, &str)] = &[
    ("table", "meta"),
    ("table", "sources"),
    ("table", "sync_state"),
    ("table", "sync_etags"),
    ("table", "library_activity"),
    ("table", "chunks"),
    ("table", "symbols"),
    ("table", "session_trajectory"),
    ("table", "session_hashes"),
    ("table", "session_legacy"),
    ("table", "chunks_fts"),
    ("view", "chunks_content"),
    ("trigger", "chunks_ai"),
    ("trigger", "chunks_ad"),
    ("index", "idx_sources_library"),
    ("index", "idx_sources_active"),
    ("index", "idx_chunks_symbol"),
    ("index", "idx_chunks_hash"),
    ("index", "idx_symbols_chunk"),
    ("index", "idx_symbols_symbol_nocase"),
];

/// Checks whether a column exists on a table after the migrations ran.
fn column_exists(conn: &Connection, table: &str, column: &str) -> bool {
    conn.query_row(
        "SELECT count(*) FROM pragma_table_info(?1) WHERE name = ?2",
        rusqlite::params![table, column],
        |row| row.get::<_, i64>(0),
    )
    .map(|n| n > 0)
    .unwrap()
}

/// Inserts a pending-license source and reads its expiry back, which must be
/// unset for rows written before the gate shipped.
fn pending_license_expiry_is_unset(conn: &Connection) -> Option<String> {
    conn.execute(
        "INSERT INTO sources(library, version, kind, origin_url, license_status, fetched_at, \
         active) VALUES ('acme', '1.0', 'llms_txt', 'https://docs.test/llms.txt', \
         'pending_review', '2026-01-01T00:00:00Z', 0)",
        [],
    )
    .unwrap();
    conn.query_row(
        "SELECT license_expires_at FROM sources WHERE library = 'acme'",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

/// Applies every shipped migration to a fresh temp file and checks every
/// object, including the license-gate expiry column.
#[test]
fn fresh_database_reaches_the_latest_version_with_all_objects() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = Connection::open(dir.path().join("docs.db")).unwrap();

    assert_eq!(
        migrate(&mut conn)
            .unwrap()
            .into_iter()
            .map(|m| (m.version, m.name))
            .collect::<Vec<_>>(),
        vec![
            (1, "0001_init".to_owned()),
            (2, "0002_symbols_symbol_nocase".to_owned()),
            (3, "0003_page_url".to_owned()),
            (4, "0004_license_gate".to_owned()),
            (5, "0005_quarantine_flags".to_owned()),
            (6, "0006_chunk_extractor".to_owned()),
            (7, "0007_session_hashes".to_owned()),
            (8, "0008_search_revision".to_owned()),
            (9, "0009_chunks_vec".to_owned()),
            (10, "0010_sync".to_owned()),
            (11, "0011_root_etag".to_owned()),
        ]
    );

    for (kind, name) in SCHEMA_OBJECTS {
        let found: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = ?1 AND name = ?2",
                rusqlite::params![kind, name],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(found, 1, "{kind} {name} must exist after migration");
    }

    let version: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 11);

    assert!(column_exists(&conn, "chunks_vec", "vec"));
    assert!(column_exists(&conn, "chunks_vec", "dims"));

    // The page-url column exists on chunks.
    assert!(
        column_exists(&conn, "chunks", "page_url"),
        "chunks.page_url must exist after migration"
    );

    // The quarantine and review columns exist on chunks, and the
    // extractor identity from 0006.
    for column in [
        "quarantined",
        "review_flagged",
        "rule_names",
        "code_caution",
        "extractor",
    ] {
        assert!(
            column_exists(&conn, "chunks", column),
            "chunks.{column} must exist after migration"
        );
    }

    // The expiry column exists, is nullable, and existing rows carry no
    // expiry.
    assert_eq!(pending_license_expiry_is_unset(&conn), None);
}

/// A second run applies nothing, leaves `user_version` alone, and keeps the
/// schema bookkeeping row from the first run.
#[test]
fn re_migrating_an_up_to_date_database_applies_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = Connection::open(dir.path().join("docs.db")).unwrap();
    migrate(&mut conn).unwrap();
    let created_at: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_created_at'",
            [],
            |row| row.get(0),
        )
        .unwrap();

    let second = migrate(&mut conn).unwrap();
    assert_eq!(
        second,
        Vec::<devdocs_store::AppliedMigration>::new(),
        "an up-to-date database must get no migrations"
    );

    let version: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 11);
    let created_after: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_created_at'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(created_after, created_at, "schema 0001 must not re-run");
}

fn seed_version_ten_validators(conn: &Connection) {
    conn.execute_batch(
        "DROP TABLE sync_etags;
         CREATE TABLE sync_etags (source_id INTEGER NOT NULL REFERENCES sync_state(source_id) ON DELETE CASCADE, url TEXT NOT NULL, etag TEXT NOT NULL, PRIMARY KEY(source_id, url));
         PRAGMA user_version = 10;",
    ).unwrap();
    for (number, query) in [(1, "private-value-one"), (2, "private-value-two")] {
        let url = format!("https://docs.test/llms.txt?key={query}");
        conn.execute(
            "INSERT INTO sources(source_id, library, version, kind, origin_url, license_status, fetched_at, active) VALUES (?1, 'acme', '1', 'llms_txt', ?2, 'approved_index', '2026-01-01T00:00:00Z', 1)",
            rusqlite::params![number, url],
        ).unwrap();
        conn.execute("INSERT INTO sync_state(source_id, checked_at, fingerprint) VALUES (?1, '2026-01-01T00:00:00Z', zeroblob(32))", [number]).unwrap();
        conn.execute(
            "INSERT INTO sync_etags(source_id, url, etag) VALUES (?1, ?2, ?3)",
            rusqlite::params![number, url, format!("root-{number}")],
        )
        .unwrap();
        conn.execute("INSERT INTO sync_etags(source_id, url, etag) VALUES (?1, 'https://docs.test/linked?secret=private', 'linked')", [number]).unwrap();
    }
}

#[test]
fn migration_keeps_only_each_sources_root_validator() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = Connection::open(dir.path().join("docs.db")).unwrap();
    migrate(&mut conn).unwrap();
    seed_version_ten_validators(&conn);
    let applied = migrate(&mut conn).unwrap();
    assert_eq!(applied.len(), 1);
    assert_eq!(applied[0].version, 11);
    let unsafe_keys: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sync_etags WHERE url <> 'root'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(unsafe_keys, 0);
    assert!(conn.execute(
        "INSERT INTO sync_etags(source_id, url, etag) VALUES (1, 'https://docs.test/?key=private', 'old-client')",
        [],
    ).is_err());
    assert!(
        conn.execute(
            "UPDATE sync_etags SET url = 'https://docs.test/?key=private' WHERE source_id = 1",
            [],
        )
        .is_err()
    );
    let mut stmt = conn
        .prepare("SELECT source_id, etag FROM sync_etags ORDER BY source_id")
        .unwrap();
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        rows,
        vec![(1, "root-1".to_owned()), (2, "root-2".to_owned())]
    );
}

#[test]
fn early_sync_databases_gain_vector_storage_without_losing_validators() {
    for version in [9, 10] {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn).unwrap();
        seed_version_ten_validators(&conn);
        if version == 10 {
            migrate(&mut conn).unwrap();
        }
        conn.execute_batch("DROP TABLE chunks_vec").unwrap();
        conn.pragma_update(None, "user_version", version).unwrap();

        migrate(&mut conn).unwrap();
        assert!(column_exists(&conn, "chunks_vec", "vec"));
        let validators: i64 = conn.query_row(
            "SELECT count(*) FROM sync_etags WHERE url = 'root' AND etag = 'root-' || source_id",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(validators, 2);
        assert_eq!(
            migrate(&mut conn).unwrap(),
            Vec::<devdocs_store::AppliedMigration>::new()
        );
    }
}

/// Measures SQLite pages used by 100,000 vectors in the shipped schema.
#[test]
fn one_hundred_thousand_vectors_fit_in_low_tens_of_megabytes() {
    const COUNT: i64 = 100_000;
    const DIMENSIONS: i64 = 384;
    const BLOB_BYTES: usize = 384 / 8 + 4;
    const MAX_BYTES: i64 = 20 * 1024 * 1024;
    let dir = tempfile::tempdir().unwrap();
    let mut conn = Connection::open(dir.path().join("vectors.db")).unwrap();
    migrate(&mut conn).unwrap();
    conn.pragma_update(None, "foreign_keys", "OFF").unwrap();
    let tx = conn.transaction().unwrap();
    {
        let mut insert = tx
            .prepare("INSERT INTO chunks_vec(chunk_id, vec, dims) VALUES (?1, ?2, ?3)")
            .unwrap();
        let blob = vec![0_u8; BLOB_BYTES];
        for id in 1..=COUNT {
            insert
                .execute(rusqlite::params![id, blob, DIMENSIONS])
                .unwrap();
        }
    }
    tx.commit().unwrap();
    let pages: i64 = conn
        .pragma_query_value(None, "page_count", |row| row.get(0))
        .unwrap();
    let page_bytes: i64 = conn
        .pragma_query_value(None, "page_size", |row| row.get(0))
        .unwrap();
    let bytes = pages * page_bytes;
    println!("100,000 vector rows and schema: {bytes} bytes");
    assert!(bytes <= MAX_BYTES, "100,000 vectors use {bytes} bytes");
}
