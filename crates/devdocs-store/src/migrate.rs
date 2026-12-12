//! Migration runner.
//!
//! Contract: docs/implementation/06 §Migrations. Applied migrations never
//! change; a schema change is a new `NNNN_description.sql` file.

use rusqlite::Connection;
use rusqlite::TransactionBehavior;

use crate::error::StoreError;

/// One embedded migration file.
#[derive(Clone)]
struct EmbeddedMigration {
    version: u32,
    name: &'static str,
    sql: &'static str,
    destructive: bool,
}

/// The shipped migrations, in application order. A migration whose SQL
/// header comment carries `devdocs: destructive` sets the flag; applying
/// one without `--force` refuses
/// (docs/implementation/06 §Migrations).
const MIGRATIONS: &[EmbeddedMigration] = &[
    EmbeddedMigration {
        version: 1,
        name: "0001_init",
        sql: include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/migrations/0001_init.sql"
        )),
        destructive: false,
    },
    EmbeddedMigration {
        version: 2,
        name: "0002_symbols_symbol_nocase",
        sql: include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/migrations/0002_symbols_symbol_nocase.sql"
        )),
        destructive: false,
    },
    EmbeddedMigration {
        version: 3,
        name: "0003_page_url",
        sql: include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/migrations/0003_page_url.sql"
        )),
        destructive: false,
    },
    EmbeddedMigration {
        version: 4,
        name: "0004_license_gate",
        sql: include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/migrations/0004_license_gate.sql"
        )),
        destructive: false,
    },
    EmbeddedMigration {
        version: 5,
        name: "0005_quarantine_flags",
        sql: include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/migrations/0005_quarantine_flags.sql"
        )),
        destructive: false,
    },
    EmbeddedMigration {
        version: 6,
        name: "0006_chunk_extractor",
        sql: include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/migrations/0006_chunk_extractor.sql"
        )),
        destructive: false,
    },
    EmbeddedMigration {
        version: 7,
        name: "0007_session_hashes",
        sql: include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/migrations/0007_session_hashes.sql"
        )),
        destructive: false,
    },
    EmbeddedMigration {
        version: 8,
        name: "0008_search_revision",
        sql: include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/migrations/0008_search_revision.sql"
        )),
        destructive: false,
    },
    EmbeddedMigration {
        version: 9,
        name: "0009_chunks_vec",
        sql: include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/migrations/0009_chunks_vec.sql"
        )),
        destructive: false,
    },
    EmbeddedMigration {
        version: 10,
        name: "0010_sync",
        sql: include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/migrations/0010_sync.sql"
        )),
        destructive: false,
    },
    EmbeddedMigration {
        version: 11,
        name: "0011_root_etag",
        sql: include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/migrations/0011_root_etag.sql"
        )),
        destructive: false,
    },
];

/// How many migrations ship with the store, in application order.
pub const MIGRATION_COUNT: usize = MIGRATIONS.len();

/// Options for the migration runner.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MigrateOptions {
    /// Admit destructive (drop) migrations for this run.
    pub force: bool,
}

/// A migration the runner applied during this call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedMigration {
    /// The `NNNN` version the migration was filed under.
    pub version: u32,
    /// The migration name without the `.sql` suffix, e.g. `"0001_init"`.
    pub name: String,
}

/// Applies every pending migration to `conn` and returns them in order.
///
/// Re-running on an up-to-date database applies nothing and returns an empty
/// vector.
pub fn migrate(conn: &mut Connection) -> Result<Vec<AppliedMigration>, StoreError> {
    migrate_with_options(conn, &MigrateOptions::default())
}

/// Applies every pending migration with explicit options.
///
/// # Errors
/// [`StoreError::MigrationRequiresForce`] when a pending migration is
/// marked destructive and [`MigrateOptions::force`] is off.
pub fn migrate_with_options(
    conn: &mut Connection,
    options: &MigrateOptions,
) -> Result<Vec<AppliedMigration>, StoreError> {
    apply_all(conn, MIGRATIONS, *options)
}

/// Applies `migrations` in order, skipping versions at or below the current
/// `user_version`. The unlocked read is a fast path for up-to-date
/// databases; [`apply_one`] re-checks the version under the write lock, so
/// a concurrent runner that applied the migration at the same time skips it
/// instead of failing on the existing DDL.
fn apply_all(
    conn: &mut Connection,
    migrations: &[EmbeddedMigration],
    options: MigrateOptions,
) -> Result<Vec<AppliedMigration>, StoreError> {
    let current: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(StoreError::Sql)?;
    let mut applied = Vec::new();
    for migration in migrations {
        if i64::from(migration.version) <= current {
            continue;
        }
        if let Some(done) = apply_one(conn, migration, options)? {
            applied.push(done);
        }
    }
    Ok(applied)
}

/// Applies one migration inside a single transaction: SQL first, then the
/// `user_version` bump, so both land or both roll back.
///
/// Returns `None` when another connection applied this migration between
/// the unlocked read and the transaction: the `Immediate` transaction now
/// holds the write lock, so the re-read `user_version` is authoritative.
/// The destructive gate sits behind that re-read: a no-force run that
/// loses a race against another runner skips the already-applied
/// migration instead of refusing one that is done. Dropping `tx` on the
/// refusal rolls back, and no write has run in the transaction yet.
fn apply_one(
    conn: &mut Connection,
    migration: &EmbeddedMigration,
    options: MigrateOptions,
) -> Result<Option<AppliedMigration>, StoreError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let stored: i64 = tx
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(StoreError::Sql)?;
    if i64::from(migration.version) <= stored {
        return Ok(None);
    }
    if migration.destructive && !options.force {
        return Err(StoreError::MigrationRequiresForce {
            version: migration.version,
        });
    }
    // Early sync builds shipped the sync schema before chunks_vec occupied
    // version 9. Under the writer lock, fill only the missing vector table.
    let sql = if matches!(migration.name, "0010_sync" | "0011_root_etag")
        && tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('sources') WHERE name = 'generation')
             AND (SELECT count(*) FROM sqlite_schema WHERE type = 'table'
                  AND name IN ('sync_state', 'sync_etags', 'library_activity')) = 3
             AND NOT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'chunks_vec')
             AND (SELECT count(*) FROM sqlite_schema WHERE type = 'trigger'
                  AND name IN ('sync_etags_root_insert', 'sync_etags_root_update')) = ?1",
            [if migration.name == "0010_sync" { 0 } else { 2 }],
            |row| row.get::<_, bool>(0),
        )? {
        include_str!("../migrations/0009_chunks_vec.sql")
    } else {
        migration.sql
    };
    let result = tx
        .execute_batch(sql)
        .and_then(|()| tx.pragma_update(None, "user_version", i64::from(migration.version)));
    if let Err(source) = result {
        // Dropping `tx` rolls back; the DDL and the version bump vanish
        // together.
        return Err(StoreError::Migration {
            version: migration.version,
            source,
        });
    }
    tx.commit().map_err(StoreError::Sql)?;
    Ok(Some(AppliedMigration {
        version: migration.version,
        name: migration.name.to_owned(),
    }))
}

#[cfg(test)]
mod tests {
    // Tests use unwrap/expect for setup and asserts; a panic fails the test (tracked in #87).
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::{EmbeddedMigration, MigrateOptions, apply_all, apply_one};
    use crate::error::StoreError;

    /// The shipped migrations form a contiguous run starting at 1.
    #[test]
    fn shipped_migrations_are_contiguous_from_one() {
        for (index, migration) in super::MIGRATIONS.iter().enumerate() {
            assert_eq!(Ok(migration.version), u32::try_from(index + 1));
        }
    }

    /// A failure inside a migration rolls back its DDL and leaves
    /// `user_version` unchanged.
    #[test]
    fn failed_migration_rolls_back_ddl_and_version() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        let good = EmbeddedMigration {
            version: 1,
            name: "0001_good",
            sql: "CREATE TABLE keep_me (id INTEGER);",
            destructive: false,
        };
        let bad = EmbeddedMigration {
            version: 2,
            name: "0002_bad",
            sql: "CREATE TABLE broken (id INTEGER); INSERT INTO missing_table VALUES (1);",
            destructive: false,
        };

        let applied = apply_all(&mut conn, &[good], MigrateOptions::default()).unwrap();
        assert_eq!(applied.len(), 1);

        let error = apply_all(&mut conn, &[bad], MigrateOptions::default()).unwrap_err();
        match error {
            StoreError::Migration { version, .. } => assert_eq!(version, 2),
            other => panic!("expected StoreError::Migration, got {other:?}"),
        }

        let version: i64 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 1, "user_version must stay at the last good one");
        let broken_left: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name = 'broken'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(broken_left, 0, "failed DDL must roll back");
    }

    /// A runner that read `user_version` before another connection applied
    /// the migration re-checks the version inside its transaction and skips
    /// instead of failing on the existing DDL.
    #[test]
    fn a_stale_version_read_skips_an_already_applied_migration() {
        let dir = tempfile::tempdir().unwrap();
        let mut first = rusqlite::Connection::open(dir.path().join("docs.db")).unwrap();
        let mut second = rusqlite::Connection::open(dir.path().join("docs.db")).unwrap();

        // Another connection wins the race and applies every migration.
        let applied = apply_all(&mut first, super::MIGRATIONS, MigrateOptions::default()).unwrap();
        assert_eq!(applied.len(), super::MIGRATIONS.len());

        // The loser's `apply_all` fast path would still see the migration
        // as pending if its read happened before the winner committed;
        // apply it directly to stand in for that stale state.
        let stale = EmbeddedMigration {
            version: 1,
            name: "0001_init",
            sql: super::MIGRATIONS[0].sql,
            destructive: false,
        };
        let loser = apply_one(&mut second, &stale, MigrateOptions::default()).unwrap();
        assert!(loser.is_none(), "the re-check must skip, not re-apply");
    }

    /// A destructive migration refuses without force and applies with it.
    #[test]
    fn destructive_migration_gates_on_force() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        let destructive = EmbeddedMigration {
            version: 1,
            name: "0001_destructive",
            sql: "CREATE TABLE keep_me (id INTEGER);",
            destructive: true,
        };

        let error = apply_all(
            &mut conn,
            std::slice::from_ref(&destructive),
            MigrateOptions::default(),
        )
        .unwrap_err();
        match error {
            StoreError::MigrationRequiresForce { version } => assert_eq!(version, 1),
            other => panic!("expected MigrationRequiresForce, got {other:?}"),
        }
        let created: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name = 'keep_me'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(created, 0, "the refusal must write nothing");

        let applied = apply_all(
            &mut conn,
            std::slice::from_ref(&destructive),
            MigrateOptions { force: true },
        )
        .unwrap();
        assert_eq!(applied.len(), 1);
    }

    /// The shipped run ends at `user_version` 11, adds the `chunks.page_url`
    /// column, the quarantine flags, and the chunk extractor, and
    /// re-running on the migrated database applies nothing.
    #[test]
    fn shipped_migrations_land_the_page_url_column() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = rusqlite::Connection::open(dir.path().join("docs.db")).unwrap();

        let applied = apply_all(&mut conn, super::MIGRATIONS, MigrateOptions::default()).unwrap();
        assert_eq!(applied.len(), super::MIGRATIONS.len());

        let version: i64 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 11);

        let page_url: i64 = conn
            .query_row(
                "SELECT count(*) FROM pragma_table_info('chunks') WHERE name = 'page_url'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(page_url, 1, "chunks.page_url must exist after 0003");

        let quarantined: i64 = conn
            .query_row(
                "SELECT count(*) FROM pragma_table_info('chunks') WHERE name = 'quarantined'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(quarantined, 1, "chunks.quarantined must exist after 0005");

        let extractor: i64 = conn
            .query_row(
                "SELECT count(*) FROM pragma_table_info('chunks') WHERE name = 'extractor'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(extractor, 1, "chunks.extractor must exist after 0006");

        let rerun = apply_all(&mut conn, super::MIGRATIONS, MigrateOptions::default()).unwrap();
        assert!(
            rerun.is_empty(),
            "an up-to-date database must apply nothing: {rerun:?}"
        );
    }
}
