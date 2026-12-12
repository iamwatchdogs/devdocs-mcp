//! Publish behavior: atomic replacement, forced-failure rollback, and the
//! license gate (docs/implementation/07 §Atomic publish).

// Tests use unwrap/expect for setup and asserts; a panic fails the test (tracked in #87).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration as StdDuration;

use devdocs_model::{LicenseStatus, SourceId, SourceKind, SourceRecord};
use devdocs_store::{NewChunk, Store, build_match_query, content_hash};
use rusqlite::Connection;
use tempfile::tempdir;
use time::OffsetDateTime;
use url::Url;

/// A store with schema applied on a temp file, plus a raw connection for
/// assertions.
struct Rig {
    store: Store,
    conn: Connection,
    _dir: tempfile::TempDir,
}

fn rig() -> Rig {
    let dir = tempdir().unwrap();
    let store = devdocs_testkit::open_migrated(&dir.path().join("docs.db")).unwrap();
    let conn = Connection::open(dir.path().join("docs.db")).unwrap();
    Rig {
        store,
        conn,
        _dir: dir,
    }
}

/// A publishable source record at the index approval stage.
fn source(status: LicenseStatus) -> SourceRecord {
    SourceRecord {
        id: SourceId(0),
        library: "next.js".to_owned(),
        version: "16.2.9".to_owned(),
        kind: SourceKind::LlmsTxt,
        origin_url: Url::parse("https://example.test/next/llms.txt").unwrap(),
        commit_sha: Some("abc123".to_owned()),
        license: Some("MIT".to_owned()),
        license_status: status,
        license_expires_at: None,
        fetched_at: OffsetDateTime::from_unix_timestamp(1_760_000_000).unwrap(),
    }
}

/// A one-line chunk body with the given ordinal and body term.
fn chunk(ordinal: u32, symbol: Option<(&str, &str)>, body: &str) -> NewChunk {
    let symbol = symbol.map(|(name, kind)| devdocs_store::Symbol {
        name: name.to_owned(),
        kind: kind.to_owned(),
    });
    NewChunk {
        section_path: vec!["Routing".to_owned()],
        symbols: symbol.iter().cloned().collect(),
        symbol,
        text: format!("## Routing\n\n{body}"),
        token_count: 16,
        content_hash: content_hash(body),
        ordinal,
        page_url: None,
        quarantined: false,
        review_flagged: false,
        rule_names: Vec::new(),
        code_caution: false,
        extractor: String::from("segment"),
    }
}

/// The trust metadata round-trips: the published chunk reads back with
/// the extractor it was published under, and the read joins the source's
/// adapter kind and fetch time (docs/implementation/06 §Migrations,
/// migration 0006).
#[test]
fn published_chunk_reads_back_its_extractor_and_source_metadata() {
    let rig = rig();
    rig.store
        .publish_generation(
            &source(LicenseStatus::ApprovedIndex),
            &[chunk(0, None, "A body to publish.")],
        )
        .unwrap();

    let source_id = rig
        .store
        .find_source("next.js", "16.2.9")
        .unwrap()
        .expect("the published source resolves");
    let hits = rig.store.source_chunks(source_id).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].extractor, "segment");
    assert_eq!(hits[0].adapter, "llms_txt");
    assert_eq!(hits[0].fetched_at, "2025-10-09T08:53:20Z");
}

/// The audit-trail row count.
fn audit_count(conn: &Connection) -> i64 {
    conn.query_row(
        "SELECT count(*) FROM meta WHERE key LIKE 'audit:%'",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

/// The four license-gate surfaces in one snapshot: the stored status,
/// the active flag, the chunk count, and the audit line count.
fn gate_snapshot(conn: &Connection) -> (String, i64, i64, i64) {
    let (status, active): (String, i64) = conn
        .query_row(
            "SELECT license_status, active FROM sources WHERE library = 'next.js'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let chunks: i64 = conn
        .query_row("SELECT count(*) FROM chunks", [], |row| row.get(0))
        .unwrap();
    (status, active, chunks, audit_count(conn))
}

/// A publish against a refused license state must return the typed
/// `LicenseNotApproved` error carrying the refused status.
fn assert_license_refused(error: devdocs_store::StoreError, expected: LicenseStatus) {
    match error {
        devdocs_store::StoreError::LicenseNotApproved { status: refused } => {
            assert_eq!(refused, expected);
        }
        other => panic!("expected LicenseNotApproved, got {other:?}"),
    }
}

/// Flip one stored row to the given license status.
fn set_row_status(conn: &Connection, version: &str, status: &str) {
    conn.execute(
        "UPDATE sources SET license_status = ?1 WHERE version = ?2",
        rusqlite::params![status, version],
    )
    .unwrap();
}

/// A publish upserts the source and flips it active with its metadata.
#[test]
fn publish_upserts_and_activates_the_source() {
    let rig = rig();
    rig.store
        .publish_generation(
            &source(LicenseStatus::ApprovedIndex),
            &[chunk(0, None, "A body to publish.")],
        )
        .unwrap();

    let (active, _fetched_at, commit_sha): (i64, String, String) = rig
        .conn
        .query_row(
            "SELECT active, fetched_at, commit_sha FROM sources WHERE library = 'next.js'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(active, 1, "a successful publish flips the source active");
    assert_eq!(commit_sha, "abc123");
}

/// The `license_expires_at` column of the named library's row.
fn row_expiry(conn: &Connection, library: &str) -> Option<String> {
    conn.query_row(
        "SELECT license_expires_at FROM sources WHERE library = ?1",
        rusqlite::params![library],
        |row| row.get(0),
    )
    .unwrap()
}

/// The `license_expires_at` column of the named library and version row.
fn row_version_expiry(conn: &Connection, library: &str, version: &str) -> Option<String> {
    conn.query_row(
        "SELECT license_expires_at FROM sources \
         WHERE library = ?1 COLLATE NOCASE AND version = ?2",
        rusqlite::params![library, version],
        |row| row.get(0),
    )
    .unwrap()
}

/// A Rig whose store holds one seeded `acme` row at `status` with an
/// optional expiry date (docs/implementation/07 §License gate fixture
/// shape: the row lands behind the raw insert).
fn seeded_rig(status: &str, expires: Option<&str>) -> Rig {
    let dir = tempdir().unwrap();
    let db = dir.path().join("docs.db");
    let store =
        devdocs_testkit::seed_source_status(&db, "acme", "16.2.9", status, expires).unwrap();
    let conn = Connection::open(&db).unwrap();
    Rig {
        store,
        conn,
        _dir: dir,
    }
}

/// The publishable record retargeted onto the seeded `acme` row, carrying
/// the given configured expiry.
fn acme_record(expires: Option<&str>) -> SourceRecord {
    let mut record = source(LicenseStatus::ApprovedIndex);
    record.library = String::from("acme");
    record.origin_url = Url::parse("https://docs.test/acme/llms.txt").unwrap();
    record.license_expires_at = expires.map(str::to_owned);
    record
}

/// A publish stamps the configured expiry into the fresh row
/// (docs/implementation/07 §Atomic publish).
#[test]
fn publish_stamps_the_configured_expiry() {
    let rig = rig();
    let mut record = source(LicenseStatus::ApprovedIndex);
    record.license_expires_at = Some("2999-01-01".to_owned());
    rig.store
        .publish_generation(&record, &[chunk(0, None, "A body to publish.")])
        .unwrap();
    assert_eq!(
        row_expiry(&rig.conn, "next.js"),
        Some(String::from("2999-01-01"))
    );
}

/// An operator-stamped expiry wins: the publish seed never clobbers a
/// stored date (docs/implementation/07 §Registry commands).
#[test]
fn publish_never_clobbers_an_operator_stamped_expiry() {
    let rig = seeded_rig("approved_index", Some("2027-06-30"));
    rig.store
        .publish_generation(
            &acme_record(Some("2026-01-01")),
            &[chunk(0, None, "A body to publish.")],
        )
        .unwrap();
    assert_eq!(
        row_expiry(&rig.conn, "acme"),
        Some(String::from("2027-06-30"))
    );
}

/// A publish of a new version inherits the library's operator-stamped
/// expiry; the configured date seeds only a fresh library, so a later
/// version never reverts to a lapsed configured date
/// (docs/implementation/07 §License gate).
#[test]
fn publish_inherits_the_library_expiry_for_a_new_version() {
    let rig = seeded_rig("approved_index", Some("2027-06-30"));
    let mut record = acme_record(Some("2026-01-01"));
    record.version = String::from("17.0.0");
    rig.store
        .publish_generation(&record, &[chunk(0, None, "A body to publish.")])
        .unwrap();
    assert_eq!(
        row_version_expiry(&rig.conn, "acme", "17.0.0"),
        Some(String::from("2027-06-30"))
    );
    assert_eq!(
        row_version_expiry(&rig.conn, "acme", "16.2.9"),
        Some(String::from("2027-06-30"))
    );
}

/// A republished row with a NULL stored expiry takes the dated sibling's
/// date: the MAX subquery feeds `excluded.license_expires_at`, and the
/// DO UPDATE COALESCE takes it because the stored value is NULL
/// (docs/implementation/07 §License gate).
#[test]
fn a_legacy_row_inherits_the_library_expiry_on_republish() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("docs.db");
    let store = devdocs_testkit::seed_source_status(
        &db,
        "acme",
        "16.2.9",
        "approved_index",
        Some("2027-06-30"),
    )
    .unwrap();
    drop(
        devdocs_testkit::seed_source_status(&db, "acme", "16.1.0", "approved_index", None).unwrap(),
    );
    let conn = Connection::open(&db).unwrap();

    let mut record = acme_record(Some("2026-01-01"));
    record.version = String::from("16.1.0");
    store
        .publish_generation(&record, &[chunk(0, None, "A body to publish.")])
        .unwrap();

    assert_eq!(
        row_version_expiry(&conn, "acme", "16.1.0"),
        Some(String::from("2027-06-30")),
        "the NULL row takes the sibling's date over the configured one"
    );
    assert_eq!(
        row_version_expiry(&conn, "acme", "16.2.9"),
        Some(String::from("2027-06-30")),
        "the operator-stamped sibling date never clobbers"
    );
}

/// A legacy row without an expiry picks up the configured date on the
/// next publish: the seed fills only a NULL column
/// (docs/implementation/07 §License gate).
#[test]
fn publish_seeds_a_legacy_row_without_an_expiry() {
    let rig = seeded_rig("approved_index", None);
    rig.store
        .publish_generation(
            &acme_record(Some("2999-01-01")),
            &[chunk(0, None, "A body to publish.")],
        )
        .unwrap();
    assert_eq!(
        row_expiry(&rig.conn, "acme"),
        Some(String::from("2999-01-01"))
    );
}

/// Without a configured date the publish leaves the expiry unset: NULL
/// stays NULL and nothing lapses.
#[test]
fn publish_leaves_the_expiry_unset_without_a_configured_date() {
    let rig = rig();
    rig.store
        .publish_generation(
            &source(LicenseStatus::ApprovedIndex),
            &[chunk(0, None, "A body to publish.")],
        )
        .unwrap();
    assert_eq!(row_expiry(&rig.conn, "next.js"), None);
}

/// A recorded expiry that lapses flips the row at the sweep: the publish
/// landed the future configured date, a raw backdate stands in for the
/// passing of time, and the sweep flips it to `expired` with one
/// `auto:expiry` audit line (docs/implementation/07 §Expiry sweep).
#[test]
fn a_configured_expiry_lapses_at_the_sweep() {
    let rig = rig();
    let mut record = source(LicenseStatus::ApprovedIndex);
    record.license_expires_at = Some("2999-01-01".to_owned());
    rig.store
        .publish_generation(&record, &[chunk(0, None, "A body to publish.")])
        .unwrap();
    rig.conn
        .execute("UPDATE sources SET license_expires_at = '2026-01-01'", [])
        .unwrap();

    let flipped = rig.store.sweep_expired("2026-11-06T12:00:00Z").unwrap();
    assert_eq!(flipped, 1, "the past configured expiry flips");
    let status: String = rig
        .conn
        .query_row(
            "SELECT license_status FROM sources WHERE library = 'next.js'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "expired");
    let auto_expiry: i64 = rig
        .conn
        .query_row(
            "SELECT count(*) FROM meta WHERE key LIKE 'audit:%' \
             AND value LIKE '%auto:expiry%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(auto_expiry, 1, "one auto:expiry audit line");
}

/// A publish whose configured seed has already passed refuses when the
/// library records no date: the seed would stamp the lapsed date and the
/// next read would sweep the row to `expired` while the sync reported
/// success. The refusal writes nothing
/// (docs/implementation/07 §Atomic publish, point 2).
#[test]
fn a_passed_configured_seed_refuses_when_the_library_records_no_date() {
    let rig = seeded_rig("approved_index", None);
    let error = rig
        .store
        .publish_generation(
            &acme_record(Some("2026-01-01")),
            &[chunk(0, None, "a generation that never lands.")],
        )
        .unwrap_err();
    match error {
        devdocs_store::StoreError::ConfiguredExpiryPassed { date } => {
            assert_eq!(date, "2026-01-01");
        }
        other => panic!("expected ConfiguredExpiryPassed, got {other:?}"),
    }
    let rows: i64 = rig
        .conn
        .query_row("SELECT count(*) FROM sources", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 1, "the seeded row stays, nothing new is written");
    let (status, active): (String, i64) = rig
        .conn
        .query_row(
            "SELECT license_status, active FROM sources WHERE library = 'acme'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "approved_index");
    assert_eq!(active, 0, "the refusal must not activate the row");
    let chunks: i64 = rig
        .conn
        .query_row("SELECT count(*) FROM chunks", [], |row| row.get(0))
        .unwrap();
    assert_eq!(chunks, 0, "the stale chunk set must not land");
    assert_eq!(audit_count(&rig.conn), 0, "the refusal writes no audit");
}

/// A dated sibling keeps a passed configured seed inert: the library's
/// `MAX(license_expires_at)` is non-NULL, so the seed can never land, the
/// publish proceeds, and the new version row inherits the sibling's date
/// (docs/implementation/07 §Atomic publish, point 2).
#[test]
fn a_dated_sibling_keeps_a_passed_configured_seed_inert() {
    let rig = seeded_rig("approved_index", Some("2999-01-01"));
    let mut record = acme_record(Some("2026-01-01"));
    record.version = String::from("17.0.0");
    rig.store
        .publish_generation(&record, &[chunk(0, None, "the v17 generation.")])
        .unwrap();
    assert_eq!(
        row_version_expiry(&rig.conn, "acme", "17.0.0"),
        Some(String::from("2999-01-01")),
        "the new row inherits the sibling's date, not the passed seed"
    );
    assert_eq!(
        row_version_expiry(&rig.conn, "acme", "16.2.9"),
        Some(String::from("2999-01-01")),
        "the sibling date never clobbers"
    );
}

/// A publish inserts the chunk rows and their symbol rows.
#[test]
fn publish_inserts_chunks_and_symbols() {
    let rig = rig();
    rig.store
        .publish_generation(
            &source(LicenseStatus::ApprovedIndex),
            &[
                chunk(
                    0,
                    Some(("use_router", "function")),
                    "The use_router hook configures routing.",
                ),
                chunk(1, None, "Middleware runs before routing decisions."),
            ],
        )
        .unwrap();

    let chunks: i64 = rig
        .conn
        .query_row("SELECT count(*) FROM chunks", [], |row| row.get(0))
        .unwrap();
    assert_eq!(chunks, 2);

    let symbols: (i64, String) = rig
        .conn
        .query_row(
            "SELECT count(*), kind FROM symbols WHERE symbol = 'use_router'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(symbols, (1, "function".to_owned()));
}

/// The published generation is searchable right away.
#[test]
fn publish_is_searchable_right_away() {
    let rig = rig();
    rig.store
        .publish_generation(
            &source(LicenseStatus::ApprovedIndex),
            &[chunk(
                0,
                Some(("use_router", "function")),
                "The use_router hook configures routing.",
            )],
        )
        .unwrap();

    let expr = build_match_query("use_router").into_owned();
    let hits = rig.store.search_fts(&expr, 10).unwrap();
    assert_eq!(hits.len(), 1, "publish-then-search round trip");
    assert_eq!(hits[0].symbol.as_deref(), Some("use_router"));
}

/// A flagged chunk publishes with its quarantine state and reads back
/// through the serving reads with the flags intact.
#[test]
fn a_flagged_chunk_publishes_and_reads_back() {
    let rig = rig();
    let mut flagged = chunk(0, None, "A chunk the injection filter flagged.");
    flagged.quarantined = false;
    flagged.review_flagged = true;
    flagged.rule_names = vec!["link_ratio".to_owned(), "hidden_text".to_owned()];
    flagged.code_caution = true;
    rig.store
        .publish_generation(&source(LicenseStatus::ApprovedIndex), &[flagged])
        .unwrap();

    let stored: (i64, i64, Option<String>, i64) = rig
        .conn
        .query_row(
            "SELECT quarantined, review_flagged, rule_names, code_caution FROM chunks",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(stored, (0, 1, Some("link_ratio,hidden_text".to_owned()), 1));

    // The review flag alone does not block the serve; the flags ride Hit.
    let source_id = rig.store.find_source("next.js", "16.2.9").unwrap().unwrap();
    let hits = rig.store.source_chunks(source_id).unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].review_flagged);
    assert!(hits[0].code_caution);
}

/// A second publish replaces the chunk set: the old body drops out of the
/// FTS index and the new one drops in.
#[test]
fn republish_replaces_the_chunk_set() {
    let rig = rig();
    let src = source(LicenseStatus::ApprovedIndex);
    rig.store
        .publish_generation(
            &src,
            &[chunk(0, None, "generation one mentions alpha tokens.")],
        )
        .unwrap();

    rig.store
        .publish_generation(
            &src,
            &[
                chunk(
                    0,
                    Some(("rewrite", "function")),
                    "generation two covers beta rewrites.",
                ),
                chunk(1, None, "generation two adds gamma middleware."),
            ],
        )
        .unwrap();

    let chunks: i64 = rig
        .conn
        .query_row("SELECT count(*) FROM chunks", [], |row| row.get(0))
        .unwrap();
    assert_eq!(chunks, 2, "the old set is gone, the new set is in");

    let alpha = build_match_query("alpha").into_owned();
    assert!(
        rig.store.search_fts(&alpha, 10).unwrap().is_empty(),
        "old-generation terms must leave the index"
    );
    let beta = build_match_query("beta").into_owned();
    assert_eq!(rig.store.search_fts(&beta, 10).unwrap().len(), 1);
}

/// A forced failure mid-publish rolls everything back: the old generation
/// stays active and searchable.
#[test]
fn forced_failure_keeps_the_old_generation_searchable() {
    let rig = rig();
    let src = source(LicenseStatus::ApprovedIndex);
    rig.store
        .publish_generation(
            &src,
            &[chunk(0, None, "the stable generation holds ground.")],
        )
        .unwrap();

    // Two chunks share ordinal 0, so the second insert violates
    // UNIQUE(source_id, ordinal) after the old rows are already deleted.
    let broken = vec![
        chunk(0, None, "a new generation that never lands."),
        chunk(0, None, "a duplicate ordinal forces the failure."),
    ];
    let error = rig.store.publish_generation(&src, &broken).unwrap_err();
    assert!(
        matches!(error, devdocs_store::StoreError::Sql(_)),
        "expected the unique-violation error, got {error:?}"
    );

    let chunks: i64 = rig
        .conn
        .query_row("SELECT count(*) FROM chunks", [], |row| row.get(0))
        .unwrap();
    assert_eq!(chunks, 1, "the old generation must survive");

    let (active,): (i64,) = rig
        .conn
        .query_row("SELECT active FROM sources", [], |row| Ok((row.get(0)?,)))
        .unwrap();
    assert_eq!(active, 1, "the source stays active");

    let stable = build_match_query("stable").into_owned();
    let hits = rig.store.search_fts(&stable, 10).unwrap();
    assert_eq!(hits.len(), 1, "the old generation stays searchable");
}

/// The license gate refuses sources below the index stage before anything
/// is written.
#[test]
fn license_gate_refuses_publish_below_the_index_stage() {
    let rig = rig();
    for status in [
        LicenseStatus::PendingReview,
        LicenseStatus::ApprovedFetch,
        LicenseStatus::Denied,
        LicenseStatus::Expired,
        LicenseStatus::Revoked,
    ] {
        let error = rig
            .store
            .publish_generation(&source(status), &[chunk(0, None, "never lands")])
            .unwrap_err();
        match error {
            devdocs_store::StoreError::LicenseNotApproved { status: refused } => {
                assert_eq!(refused, status);
            }
            other => panic!("expected LicenseNotApproved for {status}, got {other:?}"),
        }
    }

    let rows: i64 = rig
        .conn
        .query_row("SELECT count(*) FROM sources", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 0, "a refused publish must write nothing");
}

/// A terminal license state withdraws a previously indexed source: the
/// stored status lands, the source deactivates, and its chunks leave the
/// search results — while the refused-publish error still returns.
#[test]
fn a_terminal_license_state_withdraws_the_source() {
    let rig = rig();
    rig.store
        .publish_generation(
            &source(LicenseStatus::ApprovedIndex),
            &[chunk(0, None, "a generation that later gets withdrawn.")],
        )
        .unwrap();

    let error = rig
        .store
        .publish_generation(&source(LicenseStatus::Revoked), &[])
        .unwrap_err();
    assert_license_refused(error, LicenseStatus::Revoked);

    let (status, active): (String, i64) = rig
        .conn
        .query_row(
            "SELECT license_status, active FROM sources WHERE library = 'next.js'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "revoked");
    assert_eq!(active, 0, "a revoked source must deactivate");

    let term = build_match_query("withdrawn").into_owned();
    assert!(
        rig.store.search_fts(&term, 10).unwrap().is_empty(),
        "a withdrawn source must leave the search results"
    );
}

/// A withdrawal records every status change it makes: two rows share one
/// `origin_url`, the expiry sweep already flipped one to `expired` (its
/// `auto:expiry` line), and the withdrawal with `expired` appends exactly
/// one new audit line — for the row that actually changed — while both
/// rows deactivate (docs/implementation/07 §License gate).
#[test]
fn withdrawal_audits_only_the_rows_whose_status_changes() {
    let rig = rig();
    let mut older = source(LicenseStatus::ApprovedIndex);
    older.version = "16.1.0".to_owned();
    // Same origin_url as the younger row: the sweep gives the two rows
    // mixed stored states on one origin_url.
    for src in [&source(LicenseStatus::ApprovedIndex), &older] {
        rig.store
            .publish_generation(src, &[chunk(0, None, "a published generation.")])
            .unwrap();
    }
    rig.conn
        .execute(
            "UPDATE sources SET license_expires_at = '2026-01-01' WHERE version = '16.1.0'",
            [],
        )
        .unwrap();
    assert_eq!(rig.store.sweep_expired("2027-01-01T00:00:00Z").unwrap(), 1);
    assert_eq!(audit_count(&rig.conn), 1, "the sweep wrote its one line");

    let withdrawn = rig
        .store
        .withdraw_source_by_origin_url("https://example.test/next/llms.txt", LicenseStatus::Expired)
        .unwrap();
    assert_eq!(withdrawn, 2, "every row of the origin_url withdraws");
    assert_eq!(audit_count(&rig.conn), 2, "exactly one new line");

    let values: Vec<String> = rig
        .conn
        .prepare("SELECT value FROM meta WHERE key LIKE 'audit:%' ORDER BY key")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let withdraw_lines: Vec<&String> = values
        .iter()
        .filter(|value| value.contains("auto:withdraw"))
        .collect();
    assert_eq!(withdraw_lines.len(), 1, "one auto:withdraw line expected");
    let line = withdraw_lines[0].as_str();
    assert!(
        line.ends_with(", next.js, approved_index, expired, auto:withdraw)"),
        "the changed row carries one auto:withdraw line: {line}"
    );

    let rows: Vec<(String, String, i64)> = rig
        .conn
        .prepare("SELECT version, license_status, active FROM sources ORDER BY version")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        rows,
        vec![
            ("16.1.0".to_owned(), "expired".to_owned(), 0),
            ("16.2.9".to_owned(), "expired".to_owned(), 0),
        ],
        "both rows deactivate and carry the terminal state"
    );
}

/// A withdrawal of a row whose status already equals the target writes no
/// audit line but still deactivates the row.
#[test]
fn withdrawal_without_a_status_change_deactivates_silently() {
    let rig = rig();
    rig.store
        .publish_generation(
            &source(LicenseStatus::ApprovedIndex),
            &[chunk(0, None, "a generation the operator already denied.")],
        )
        .unwrap();
    set_row_status(&rig.conn, "16.2.9", "denied");
    let audit_before = audit_count(&rig.conn);

    let withdrawn = rig
        .store
        .withdraw_source_by_origin_url("https://example.test/next/llms.txt", LicenseStatus::Denied)
        .unwrap();
    assert_eq!(withdrawn, 1, "the matched row withdraws even unchanged");
    assert_eq!(
        audit_count(&rig.conn),
        audit_before,
        "a no-change withdrawal writes no audit line"
    );

    let (status, active): (String, i64) = rig
        .conn
        .query_row(
            "SELECT license_status, active FROM sources WHERE library = 'next.js'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "denied");
    assert_eq!(active, 0, "the unchanged row still deactivates");
}

/// Deny while a re-sync is in flight: a publish carrying the stale
/// pre-deny approved record must not overwrite the terminal stored state
/// or reactivate the rows, and the refusal writes no audit line
/// (docs/implementation/09 §License gate enforcement points).
#[test]
fn publish_refuses_when_the_stored_state_turned_terminal() {
    let rig = rig();
    rig.store
        .publish_generation(
            &source(LicenseStatus::ApprovedIndex),
            &[chunk(0, None, "the generation the operator later denies.")],
        )
        .unwrap();

    // The operator deny lands while the stale re-sync is in flight.
    rig.store
        .transition_license(
            "next.js",
            LicenseStatus::Denied,
            "op",
            Some("robots disallow"),
            None,
        )
        .unwrap();
    let audit_before = audit_count(&rig.conn);

    // The stale re-sync still carries the approved record.
    let error = rig
        .store
        .publish_generation(
            &source(LicenseStatus::ApprovedIndex),
            &[chunk(0, None, "a stale republication that never lands.")],
        )
        .unwrap_err();
    assert_license_refused(error, LicenseStatus::Denied);

    let (status, active): (String, i64) = rig
        .conn
        .query_row(
            "SELECT license_status, active FROM sources WHERE library = 'next.js'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "denied", "the terminal state must stay");
    assert_eq!(active, 0, "the rows must stay inactive");

    let chunks: i64 = rig
        .conn
        .query_row("SELECT count(*) FROM chunks", [], |row| row.get(0))
        .unwrap();
    assert_eq!(chunks, 1, "the stale chunk set must not land");

    let audit_after = audit_count(&rig.conn);
    assert_eq!(
        audit_after, audit_before,
        "the clobbered move must write no audit line"
    );
}

/// Deny while a re-sync is in flight, then reopen to `pending_review`: the
/// stale pre-deny approved record must not overwrite the operator's reopen
/// decision. The refusal writes nothing at all — the stored status, the
/// active flag, the chunk set, and the audit trail stay as they were
/// (docs/implementation/09 §License gate enforcement points).
#[test]
fn publish_refuses_when_the_stored_state_turned_pending_review() {
    let rig = rig();
    rig.store
        .publish_generation(
            &source(LicenseStatus::ApprovedIndex),
            &[chunk(0, None, "the generation the operator reopens.")],
        )
        .unwrap();

    // The operator denies, then reopens to pending_review while the stale
    // re-sync is still in flight.
    rig.store
        .transition_license(
            "next.js",
            LicenseStatus::Denied,
            "op",
            Some("robots disallow"),
            None,
        )
        .unwrap();
    rig.store
        .transition_license(
            "next.js",
            LicenseStatus::PendingReview,
            "op",
            Some("licensing question"),
            None,
        )
        .unwrap();

    let (status_before, active_before, chunks_before, audit_before) = gate_snapshot(&rig.conn);

    // The stale re-sync still carries the approved record.
    let error = rig
        .store
        .publish_generation(
            &source(LicenseStatus::ApprovedIndex),
            &[chunk(0, None, "a stale republication that never lands.")],
        )
        .unwrap_err();
    assert_license_refused(error, LicenseStatus::PendingReview);

    let (status, active, chunks, audit_after) = gate_snapshot(&rig.conn);
    assert_eq!(
        status, status_before,
        "the operator's reopen decision must stay"
    );
    assert_eq!(active, active_before, "the refusal must write nothing");
    assert_eq!(chunks, chunks_before, "the stale chunk set must not land");
    assert_eq!(
        audit_after, audit_before,
        "the refusal must write no audit line"
    );
}

/// An operator walk below the index stage while a re-sync is in flight:
/// deny, reopen, then grant only the fetch stage. The stale index-stage
/// record must not lift that lower-tier grant on the published row
/// itself. The refusal writes nothing at all — the stored status, the
/// active flag, the chunk set, and the audit trail stay as they were
/// (docs/implementation/09 §License gate enforcement points).
#[test]
fn publish_refuses_when_the_stored_state_turned_below_index() {
    let rig = rig();
    rig.store
        .publish_generation(
            &source(LicenseStatus::ApprovedIndex),
            &[chunk(0, None, "the generation the operator walks down.")],
        )
        .unwrap();

    rig.store
        .transition_license(
            "next.js",
            LicenseStatus::Denied,
            "op",
            Some("robots disallow"),
            None,
        )
        .unwrap();
    rig.store
        .transition_license(
            "next.js",
            LicenseStatus::PendingReview,
            "op",
            Some("licensing question"),
            None,
        )
        .unwrap();
    rig.store
        .transition_license("next.js", LicenseStatus::ApprovedFetch, "op", None, None)
        .unwrap();

    let (status_before, active_before, chunks_before, audit_before) = gate_snapshot(&rig.conn);

    // The stale re-sync still carries the index-stage record.
    let error = rig
        .store
        .publish_generation(
            &source(LicenseStatus::ApprovedIndex),
            &[chunk(0, None, "a stale republication that never lands.")],
        )
        .unwrap_err();
    assert_license_refused(error, LicenseStatus::ApprovedFetch);

    let (status, active, chunks, audit_after) = gate_snapshot(&rig.conn);
    assert_eq!(
        status, status_before,
        "the operator's lower-tier grant must stay"
    );
    assert_eq!(active, active_before, "the refusal must write nothing");
    assert_eq!(chunks, chunks_before, "the stale chunk set must not land");
    assert_eq!(
        audit_after, audit_before,
        "the refusal must write no audit line"
    );
}

/// The inverse order: with the stored state non-terminal, the republish
/// keeps the stored status — the store is authoritative once the row
/// exists, so a stale record can neither promote nor demote it — and a
/// deny that lands afterward still transitions on top of it.
#[test]
fn publish_keeps_the_stored_status_while_it_is_non_terminal() {
    let rig = rig();
    rig.store
        .publish_generation(
            &source(LicenseStatus::ApprovedIndex),
            &[chunk(0, None, "the first generation.")],
        )
        .unwrap();

    // A stale record at the snippet stage republishes over the
    // non-terminal index-stage stored state; the stored status survives.
    let published = rig
        .store
        .publish_generation_reporting_license(
            &source(LicenseStatus::ApprovedSnippet),
            &[chunk(0, None, "the republished generation.")],
        )
        .unwrap();
    assert_eq!(published, LicenseStatus::ApprovedIndex);
    let (status, active): (String, i64) = rig
        .conn
        .query_row(
            "SELECT license_status, active FROM sources WHERE library = 'next.js'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "approved_index", "the stored status survives");
    assert_eq!(active, 1);

    // A deny landing after the publish still transitions the library.
    rig.store
        .transition_license("next.js", LicenseStatus::Denied, "op", Some("robots"), None)
        .unwrap();
    let status: String = rig
        .conn
        .query_row(
            "SELECT license_status FROM sources WHERE library = 'next.js'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "denied");
}

/// Mixed stored rows (one `pending_review`, one `denied`): the recheck
/// refuses when ANY stored state is terminal. A rank-based minimum could
/// pick `pending_review` (rank 0, same as `denied`), drop it in the
/// terminal filter, and let the publish resurrect the `denied` row.
#[test]
fn publish_refuses_when_any_stored_row_is_terminal() {
    let rig = rig();
    let mut older = source(LicenseStatus::ApprovedIndex);
    older.version = "16.1.0".to_owned();
    older.origin_url = Url::parse("https://example.test/next/llms-16.1.txt").unwrap();
    for src in [&source(LicenseStatus::ApprovedIndex), &older] {
        rig.store
            .publish_generation(src, &[chunk(0, None, "a published generation.")])
            .unwrap();
    }
    // Per-row divergence: one row re-enters review, the other stays denied.
    set_row_status(&rig.conn, "16.2.9", "denied");
    set_row_status(&rig.conn, "16.1.0", "pending_review");

    let audit_before = audit_count(&rig.conn);

    // The stale re-sync still carries the approved record.
    let error = rig
        .store
        .publish_generation(
            &source(LicenseStatus::ApprovedIndex),
            &[chunk(0, None, "a stale republication that never lands.")],
        )
        .unwrap_err();
    assert_license_refused(error, LicenseStatus::Denied);

    let rows: Vec<(String, String, i64)> = rig
        .conn
        .prepare("SELECT version, license_status, active FROM sources ORDER BY version")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        rows,
        vec![
            ("16.1.0".to_owned(), "pending_review".to_owned(), 0),
            ("16.2.9".to_owned(), "denied".to_owned(), 0),
        ],
        "every row of the library deactivates, stored states stay"
    );

    let chunks: i64 = rig
        .conn
        .query_row("SELECT count(*) FROM chunks", [], |row| row.get(0))
        .unwrap();
    assert_eq!(chunks, 2, "the stale chunk set must not land");

    let audit_after = audit_count(&rig.conn);
    assert_eq!(
        audit_after, audit_before,
        "the refusal must write no audit line"
    );
}

/// Mixed non-terminal stored rows: the publish proceeds — the republished
/// row activates — and both stored statuses persist; the record's state
/// never overwrites them.
#[test]
fn publish_proceeds_and_the_stored_statuses_persist() {
    let rig = rig();
    let mut older = source(LicenseStatus::ApprovedIndex);
    older.version = "16.1.0".to_owned();
    older.origin_url = Url::parse("https://example.test/next/llms-16.1.txt").unwrap();
    for src in [&source(LicenseStatus::ApprovedIndex), &older] {
        rig.store
            .publish_generation(src, &[chunk(0, None, "a published generation.")])
            .unwrap();
    }
    rig.conn
        .execute(
            "UPDATE sources SET license_status = 'approved_fetch' WHERE version = '16.1.0'",
            [],
        )
        .unwrap();

    rig.store
        .publish_generation(
            &source(LicenseStatus::ApprovedSnippet),
            &[chunk(0, None, "the republished generation.")],
        )
        .unwrap();

    let rows: Vec<(String, String, i64)> = rig
        .conn
        .prepare("SELECT version, license_status, active FROM sources ORDER BY version")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        rows,
        vec![
            // The sibling row keeps its state and stays active from its own
            // earlier publish.
            ("16.1.0".to_owned(), "approved_fetch".to_owned(), 1),
            // The republished row keeps its own stored status while the
            // stale snippet-stage record lands on top of it.
            ("16.2.9".to_owned(), "approved_index".to_owned(), 1),
        ],
        "the republished row activates, both stored statuses persist"
    );
}

#[test]
fn case_distinct_target_uses_library_floor_and_reports_inserted_status() {
    let rig = rig();
    let mut higher = source(LicenseStatus::ApprovedEmbed);
    higher.library = "NEXT.JS".to_owned();
    rig.store.publish_generation(&higher, &[]).unwrap();
    let mut lower = source(LicenseStatus::ApprovedIndex);
    lower.version = "older".to_owned();
    rig.store.publish_generation(&lower, &[]).unwrap();
    // Set the floor after inserting both versions, as approval is library-wide.
    rig.conn
        .execute(
            "UPDATE sources SET license_status = 'approved_index' WHERE version = 'older'",
            [],
        )
        .unwrap();

    let incoming = source(LicenseStatus::ApprovedEmbed);
    let status = rig
        .store
        .publish_generation_reporting_license(&incoming, &[])
        .unwrap();
    assert_eq!(status, LicenseStatus::ApprovedIndex);
    let actual: String = rig
        .conn
        .query_row(
            "SELECT license_status FROM sources WHERE library = ?1 AND version = ?2",
            [&incoming.library, &incoming.version],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(actual, "approved_index");
}

/// The operator advances the library while a new version's fetch is in
/// flight: the in-flight record still carries the gate-time index
/// snapshot, but the new row lands at the library's advanced floor —
/// never the stale snapshot, which would strand the row below the library
/// and make the next library-wide advance refuse a same-state move
/// (docs/implementation/07 §Atomic publish, point 2).
#[test]
fn a_new_version_lands_at_the_library_floor_after_a_mid_fetch_advance() {
    let rig = rig();
    let mut older = source(LicenseStatus::ApprovedIndex);
    older.version = "16.1.0".to_owned();
    older.origin_url = Url::parse("https://example.test/next/llms-16.1.txt").unwrap();
    rig.store
        .publish_generation(&older, &[chunk(0, None, "the v16 generation.")])
        .unwrap();

    // The operator advances the library while the v17 fetch runs.
    rig.store
        .transition_license("next.js", LicenseStatus::ApprovedEmbed, "op", None, None)
        .unwrap();
    let audit_before = audit_count(&rig.conn);

    // The in-flight record still carries the index-stage snapshot.
    let mut fresh = source(LicenseStatus::ApprovedIndex);
    fresh.version = "17.0.0".to_owned();
    fresh.origin_url = Url::parse("https://example.test/next/llms-17.txt").unwrap();
    let published = rig
        .store
        .publish_generation_reporting_license(&fresh, &[chunk(0, None, "the v17 generation.")])
        .unwrap();
    assert_eq!(published, LicenseStatus::ApprovedEmbed);

    let status: String = rig
        .conn
        .query_row(
            "SELECT license_status FROM sources WHERE version = '17.0.0'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        status, "approved_embed",
        "the new row lands at the library floor, not the stale snapshot"
    );
    assert_eq!(
        rig.store.license_states("next.js").unwrap(),
        vec![LicenseStatus::ApprovedEmbed]
    );
    assert_eq!(
        audit_count(&rig.conn),
        audit_before,
        "the publish writes no audit line"
    );

    // The library-wide advance continues: no stuck same-state pair.
    rig.store
        .transition_license("next.js", LicenseStatus::ApprovedCache, "op", None, None)
        .unwrap();
    assert_eq!(
        rig.store.license_states("next.js").unwrap(),
        vec![LicenseStatus::ApprovedCache]
    );
}

/// Bootstrap: a fresh library holds no stored state to floor the row at,
/// so the first publish lands exactly at the record's status.
#[test]
fn a_fresh_library_lands_the_record_at_its_own_status() {
    let rig = rig();
    rig.store
        .publish_generation(
            &source(LicenseStatus::ApprovedIndex),
            &[chunk(0, None, "the first generation.")],
        )
        .unwrap();
    let status: String = rig
        .conn
        .query_row(
            "SELECT license_status FROM sources WHERE library = 'next.js'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "approved_index");
}

/// Mixed non-terminal stored rows floor a new version row at the least
/// privileged state: siblings at `approved_index` and `approved_embed`,
/// and a new version record at the snippet stage, land the new row at
/// `approved_index` — the floor, not the record and not the max.
#[test]
fn a_new_version_lands_at_the_least_privileged_floor_of_mixed_siblings() {
    let rig = rig();
    let mut index_row = source(LicenseStatus::ApprovedIndex);
    index_row.version = "16.0.0".to_owned();
    index_row.origin_url = Url::parse("https://example.test/next/llms-16.0.txt").unwrap();
    let mut embed_row = source(LicenseStatus::ApprovedIndex);
    embed_row.version = "16.1.0".to_owned();
    embed_row.origin_url = Url::parse("https://example.test/next/llms-16.1.txt").unwrap();
    for src in [&index_row, &embed_row] {
        rig.store
            .publish_generation(src, &[chunk(0, None, "a published generation.")])
            .unwrap();
    }
    // Per-row divergence behind raw updates: one sibling at the index
    // stage, the other at the embed stage.
    set_row_status(&rig.conn, "16.0.0", "approved_index");
    set_row_status(&rig.conn, "16.1.0", "approved_embed");

    let mut fresh = source(LicenseStatus::ApprovedSnippet);
    fresh.version = "17.0.0".to_owned();
    fresh.origin_url = Url::parse("https://example.test/next/llms-17.txt").unwrap();
    rig.store
        .publish_generation(&fresh, &[chunk(0, None, "the v17 generation.")])
        .unwrap();

    let status: String = rig
        .conn
        .query_row(
            "SELECT license_status FROM sources WHERE version = '17.0.0'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        status, "approved_index",
        "the new row lands at the floor, not the record's status"
    );
}

/// A new version into a uniform `approved_fetch` library: the floor is
/// below the index stage, so the publish refuses — the store must not flip
/// a source to `active` below `approved_index`. The refusal writes
/// nothing (docs/implementation/09 §License gate enforcement points,
/// point 2).
#[test]
fn a_floor_below_the_index_stage_refuses_a_new_version() {
    let rig = seeded_rig("approved_fetch", None);
    let mut fresh = acme_record(None);
    fresh.version = String::from("17.0.0");
    let audit_before = audit_count(&rig.conn);

    let error = rig
        .store
        .publish_generation(&fresh, &[chunk(0, None, "a generation that never lands.")])
        .unwrap_err();
    assert_license_refused(error, LicenseStatus::ApprovedFetch);

    let rows: i64 = rig
        .conn
        .query_row("SELECT count(*) FROM sources", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 1, "no new row lands");
    assert_eq!(
        audit_count(&rig.conn),
        audit_before,
        "the refusal writes no audit line"
    );
}

/// The mixed fetch/embed sibling pair that once pinned the floor lands
/// here as a refusal: the floor `approved_fetch` sits below the index
/// stage, so the new version row never activates at a fetch-only stage
/// (docs/implementation/09 §License gate enforcement points, point 2).
#[test]
fn a_mixed_floor_below_the_index_stage_refuses_a_new_version() {
    let rig = rig();
    let mut older = source(LicenseStatus::ApprovedIndex);
    older.version = "16.0.0".to_owned();
    older.origin_url = Url::parse("https://example.test/next/llms-16.0.txt").unwrap();
    let mut younger = source(LicenseStatus::ApprovedIndex);
    younger.version = "16.1.0".to_owned();
    younger.origin_url = Url::parse("https://example.test/next/llms-16.1.txt").unwrap();
    for src in [&older, &younger] {
        rig.store
            .publish_generation(src, &[chunk(0, None, "a published generation.")])
            .unwrap();
    }
    set_row_status(&rig.conn, "16.0.0", "approved_fetch");
    set_row_status(&rig.conn, "16.1.0", "approved_embed");

    let mut fresh = source(LicenseStatus::ApprovedSnippet);
    fresh.version = "17.0.0".to_owned();
    fresh.origin_url = Url::parse("https://example.test/next/llms-17.txt").unwrap();
    let audit_before = audit_count(&rig.conn);

    let error = rig
        .store
        .publish_generation(&fresh, &[chunk(0, None, "a generation that never lands.")])
        .unwrap_err();
    assert_license_refused(error, LicenseStatus::ApprovedFetch);

    let rows: i64 = rig
        .conn
        .query_row("SELECT count(*) FROM sources", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 2, "no new row lands");
    assert_eq!(
        audit_count(&rig.conn),
        audit_before,
        "the refusal writes no audit line"
    );
}

/// A source whose stored status turns terminal while it stays active —
/// exactly the state a revoked registry entry leaves behind when the gate
/// refuses before any publish runs — drops out of retrieval at query time
/// (docs/09 §License gate enforcement points, point 3).
#[test]
fn search_drops_sources_whose_license_turned_terminal() {
    let rig = rig();
    rig.store
        .publish_generation(
            &source(LicenseStatus::ApprovedIndex),
            &[chunk(0, None, "published before the revocation.")],
        )
        .unwrap();
    let term = build_match_query("revocation").into_owned();
    assert_eq!(rig.store.search_fts(&term, 10).unwrap().len(), 1);

    rig.conn
        .execute(
            "UPDATE sources SET license_status = 'revoked' WHERE active = 1",
            [],
        )
        .unwrap();
    assert!(
        rig.store.search_fts(&term, 10).unwrap().is_empty(),
        "a revoked source must drop out at query time"
    );
    assert!(
        rig.store
            .search_fts_library(&term, "next.js", 10)
            .unwrap()
            .is_empty(),
        "the library-scoped query applies the same drop"
    );
}

/// The fetched-at format survives a round trip through storage.
#[test]
fn fetched_at_is_rfc3339_utc() {
    let rig = rig();
    rig.store
        .publish_generation(
            &source(LicenseStatus::ApprovedIndex),
            &[chunk(0, None, "timestamp probe")],
        )
        .unwrap();
    let stored: String = rig
        .conn
        .query_row("SELECT fetched_at FROM sources", [], |row| row.get(0))
        .unwrap();
    let parsed =
        OffsetDateTime::parse(&stored, &time::format_description::well_known::Rfc3339).unwrap();
    let delta = parsed - OffsetDateTime::from_unix_timestamp(1_760_000_000).unwrap();
    assert!(delta.abs() < StdDuration::from_secs(1));
}

#[test]
fn sync_metadata_follows_the_generation_and_unchanged_checks() {
    use devdocs_store::SyncMetadata;
    let rig = rig();
    let src = source(LicenseStatus::ApprovedIndex);
    let metadata = SyncMetadata {
        checked_at: OffsetDateTime::now_utc(),
        fingerprint: [7; 32],
        root_etag: Some("\"one\"".to_owned()),
        generation: 0,
    };
    rig.store
        .publish_generation_with_sync(&src, &[chunk(0, None, "first")], &metadata)
        .unwrap();
    let saved = rig.store.sync_metadata(&src).unwrap().unwrap();
    assert_eq!(saved.fingerprint, metadata.fingerprint);
    assert_eq!(saved.root_etag, metadata.root_etag);
    assert_eq!(
        rig.store
            .record_unchanged_sync(&src, &saved, &metadata.fingerprint)
            .unwrap(),
        Some(LicenseStatus::ApprovedIndex)
    );

    rig.store
        .publish_generation_with_sync(&src, &[chunk(0, None, "second")], &metadata)
        .unwrap();
    assert!(matches!(
        rig.store.publish_generation_with_sync_checked(
            &src,
            &[chunk(0, None, "stale")],
            &metadata,
            Some(saved.generation)
        ),
        Err(devdocs_store::StoreError::SyncGenerationChanged)
    ));
    assert_eq!(
        rig.store
            .record_unchanged_sync(&src, &saved, &metadata.fingerprint)
            .unwrap(),
        None
    );
    rig.store
        .publish_generation(&src, &[chunk(0, None, "third")])
        .unwrap();
    assert!(rig.store.sync_metadata(&src).unwrap().is_none());
}

#[test]
fn sync_metadata_respects_an_existing_search_snapshot() {
    let rig = rig();
    let src = source(LicenseStatus::ApprovedIndex);
    let mut metadata = devdocs_store::SyncMetadata {
        checked_at: OffsetDateTime::now_utc(),
        fingerprint: [1; 32],
        root_etag: Some("old".to_owned()),
        generation: 0,
    };
    rig.store
        .publish_generation_with_sync(&src, &[chunk(0, None, "original")], &metadata)
        .unwrap();
    let (snapshot, _) = rig.store.search_snapshot("session").unwrap();
    let before = snapshot.sync_metadata(&src).unwrap().unwrap();
    metadata.fingerprint = [2; 32];
    metadata.root_etag = Some("new".to_owned());
    rig.store
        .publish_generation_with_sync(&src, &[chunk(0, None, "updated")], &metadata)
        .unwrap();
    assert_eq!(snapshot.sync_metadata(&src).unwrap(), Some(before));
    let current = rig.store.sync_metadata(&src).unwrap().unwrap();
    assert_eq!(current.fingerprint, [2; 32]);
    assert_eq!(current.root_etag.as_deref(), Some("new"));
}

#[test]
fn terminal_license_withdrawal_takes_precedence_over_a_stale_generation() {
    let rig = rig();
    let src = source(LicenseStatus::ApprovedIndex);
    let mut sibling = src.clone();
    sibling.version = "17.0.0".to_owned();
    let metadata = devdocs_store::SyncMetadata {
        checked_at: OffsetDateTime::now_utc(),
        fingerprint: [7; 32],
        root_etag: None,
        generation: 0,
    };
    for record in [&src, &sibling] {
        rig.store
            .publish_generation_with_sync(record, &[chunk(0, None, "original")], &metadata)
            .unwrap();
    }
    let saved = rig.store.sync_metadata(&src).unwrap().unwrap();
    rig.store
        .publish_generation_with_sync(&src, &[chunk(0, None, "new")], &metadata)
        .unwrap();
    set_row_status(&rig.conn, &sibling.version, "revoked");

    let error = rig
        .store
        .publish_generation_with_sync_checked(
            &src,
            &[chunk(0, None, "stale")],
            &metadata,
            Some(saved.generation),
        )
        .unwrap_err();
    assert_license_refused(error, LicenseStatus::Revoked);
    let active: i64 = rig
        .conn
        .query_row("SELECT COUNT(*) FROM sources WHERE active = 1", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(active, 0, "all library versions must be withdrawn");
}

#[test]
fn sync_metadata_failure_rolls_back_content() {
    use devdocs_store::SyncMetadata;
    let rig = rig();
    let src = source(LicenseStatus::ApprovedIndex);
    let mut metadata = SyncMetadata {
        checked_at: OffsetDateTime::now_utc(),
        fingerprint: [1; 32],
        root_etag: None,
        generation: 0,
    };
    rig.store
        .publish_generation_with_sync(&src, &[chunk(0, None, "original")], &metadata)
        .unwrap();
    let saved = rig.store.sync_metadata(&src).unwrap().unwrap();
    rig.conn.execute_batch(
        "CREATE TRIGGER fail_etag BEFORE INSERT ON sync_etags BEGIN SELECT RAISE(FAIL, 'etag failure'); END;"
    ).unwrap();
    metadata.root_etag = Some("new".to_owned());
    assert!(
        rig.store
            .publish_generation_with_sync(&src, &[chunk(0, None, "replacement")], &metadata)
            .is_err()
    );
    assert_eq!(rig.store.sync_metadata(&src).unwrap().unwrap(), saved);
    let id = rig
        .store
        .find_source(&src.library, &src.version)
        .unwrap()
        .unwrap();
    assert!(
        rig.store.source_chunks(id).unwrap()[0]
            .text
            .contains("original")
    );
}

#[test]
fn refused_license_cannot_advance_unchanged_sync() {
    let rig = rig();
    let src = source(LicenseStatus::ApprovedIndex);
    let metadata = devdocs_store::SyncMetadata {
        checked_at: OffsetDateTime::now_utc(),
        fingerprint: [1; 32],
        root_etag: None,
        generation: 0,
    };
    rig.store
        .publish_generation_with_sync(&src, &[chunk(0, None, "original")], &metadata)
        .unwrap();
    let saved = rig.store.sync_metadata(&src).unwrap().unwrap();
    rig.conn
        .execute("UPDATE sources SET license_status = 'revoked'", [])
        .unwrap();
    assert!(matches!(
        rig.store
            .record_unchanged_sync(&src, &saved, &saved.fingerprint),
        Err(devdocs_store::StoreError::LicenseNotApproved {
            status: LicenseStatus::Revoked
        })
    ));
    assert!(rig.store.sync_metadata(&src).unwrap().is_none());
    let fingerprint: Vec<u8> = rig
        .conn
        .query_row("SELECT fingerprint FROM sync_state", [], |row| row.get(0))
        .unwrap();
    assert_eq!(fingerprint, saved.fingerprint);
}

#[test]
fn unchanged_sync_withdraws_all_versions_when_any_license_is_terminal() {
    for terminal in ["revoked", "expired", "denied"] {
        let rig = rig();
        let src = source(LicenseStatus::ApprovedIndex);
        let mut sibling = src.clone();
        sibling.version = "17.0.0".to_owned();
        let metadata = devdocs_store::SyncMetadata {
            checked_at: OffsetDateTime::now_utc(),
            fingerprint: [7; 32],
            root_etag: None,
            generation: 0,
        };
        for record in [&src, &sibling] {
            rig.store
                .publish_generation_with_sync(record, &[chunk(0, None, "original")], &metadata)
                .unwrap();
        }
        let saved = rig.store.sync_metadata(&src).unwrap().unwrap();
        set_row_status(&rig.conn, &src.version, "pending_review");
        set_row_status(&rig.conn, &sibling.version, terminal);

        assert!(matches!(
            rig.store.record_unchanged_sync(&src, &saved, &saved.fingerprint),
            Err(devdocs_store::StoreError::LicenseNotApproved { status }) if status.is_terminal()
        ));
        let active: i64 = rig
            .conn
            .query_row("SELECT COUNT(*) FROM sources WHERE active = 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(active, 0, "all versions withdraw for {terminal}");
    }
}

#[test]
fn unchanged_sync_preserves_active_rows_for_pending_review() {
    let rig = rig();
    let src = source(LicenseStatus::ApprovedIndex);
    let metadata = devdocs_store::SyncMetadata {
        checked_at: OffsetDateTime::now_utc(),
        fingerprint: [7; 32],
        root_etag: None,
        generation: 0,
    };
    rig.store
        .publish_generation_with_sync(&src, &[chunk(0, None, "original")], &metadata)
        .unwrap();
    let saved = rig.store.sync_metadata(&src).unwrap().unwrap();
    set_row_status(&rig.conn, &src.version, "pending_review");

    assert_license_refused(
        rig.store
            .record_unchanged_sync(&src, &saved, &saved.fingerprint)
            .unwrap_err(),
        LicenseStatus::PendingReview,
    );
    assert_eq!(rig.store.sync_metadata(&src).unwrap().unwrap(), saved);
}

fn assert_one_expiry_audit(conn: &Connection) {
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM meta WHERE key LIKE 'audit:%' AND value LIKE '%auto:expiry%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn unchanged_sync_withdraws_when_expiry_passes_during_fetch() {
    let rig = rig();
    let src = source(LicenseStatus::ApprovedIndex);
    let metadata = devdocs_store::SyncMetadata {
        checked_at: OffsetDateTime::now_utc(),
        fingerprint: [7; 32],
        root_etag: None,
        generation: 0,
    };
    rig.store
        .publish_generation_with_sync(&src, &[chunk(0, None, "original")], &metadata)
        .unwrap();
    let saved = rig.store.sync_metadata(&src).unwrap().unwrap();
    rig.conn
        .execute("UPDATE sources SET license_expires_at = '2000-01-01'", [])
        .unwrap();

    assert_license_refused(
        rig.store
            .record_unchanged_sync(&src, &saved, &saved.fingerprint)
            .unwrap_err(),
        LicenseStatus::Expired,
    );
    let (status, active, _, _) = gate_snapshot(&rig.conn);
    assert_eq!(status, "expired");
    assert_eq!(active, 0);
    assert_one_expiry_audit(&rig.conn);
}

#[test]
fn publish_withdraws_when_expiry_passes_during_fetch() {
    for stale in [false, true] {
        let rig = rig();
        let src = source(LicenseStatus::ApprovedIndex);
        let metadata = devdocs_store::SyncMetadata {
            checked_at: OffsetDateTime::now_utc(),
            fingerprint: [7; 32],
            root_etag: None,
            generation: 0,
        };
        rig.store
            .publish_generation_with_sync(&src, &[chunk(0, None, "original")], &metadata)
            .unwrap();
        let saved = rig.store.sync_metadata(&src).unwrap().unwrap();
        if stale {
            rig.store
                .publish_generation_with_sync(&src, &[chunk(0, None, "current")], &metadata)
                .unwrap();
        }
        rig.conn
            .execute("UPDATE sources SET license_expires_at = '2000-01-01'", [])
            .unwrap();

        assert_license_refused(
            rig.store
                .publish_generation_with_sync_checked(
                    &src,
                    &[chunk(0, None, "must not publish")],
                    &metadata,
                    Some(saved.generation),
                )
                .unwrap_err(),
            LicenseStatus::Expired,
        );
        let (status, active, chunks, _) = gate_snapshot(&rig.conn);
        assert_eq!(status, "expired");
        assert_eq!(active, 0);
        assert_eq!(chunks, 1);
        let text: String = rig
            .conn
            .query_row("SELECT text FROM chunks", [], |r| r.get(0))
            .unwrap();
        assert!(!text.contains("must not publish"));
        assert_one_expiry_audit(&rig.conn);
    }
}

#[test]
fn expiry_takes_precedence_over_pending_review_in_publish_and_unchanged_sync() {
    let run_case = |unchanged: bool, expires_at: &str| {
        let rig = rig();
        let src = source(LicenseStatus::ApprovedIndex);
        let metadata = devdocs_store::SyncMetadata {
            checked_at: OffsetDateTime::now_utc(),
            fingerprint: [7; 32],
            root_etag: None,
            generation: 0,
        };
        rig.store
            .publish_generation_with_sync(&src, &[chunk(0, None, "original")], &metadata)
            .unwrap();
        let saved = rig.store.sync_metadata(&src).unwrap().unwrap();
        set_row_status(&rig.conn, &src.version, "pending_review");
        rig.conn
            .execute("UPDATE sources SET license_expires_at = ?1", [expires_at])
            .unwrap();
        let err = if unchanged {
            rig.store
                .record_unchanged_sync(&src, &saved, &saved.fingerprint)
                .unwrap_err()
        } else {
            rig.store
                .publish_generation_with_sync_checked(
                    &src,
                    &[chunk(0, None, "must not publish")],
                    &metadata,
                    Some(saved.generation),
                )
                .unwrap_err()
        };
        (rig, err)
    };

    for unchanged in [false, true] {
        // Passed expiry on a `pending_review` row flips to `expired` and withdraws.
        let (expired_rig, err) = run_case(unchanged, "2000-01-01");
        assert_license_refused(err, LicenseStatus::Expired);
        let (status, active, _, _) = gate_snapshot(&expired_rig.conn);
        assert_eq!(status, "expired");
        assert_eq!(active, 0);
        assert_one_expiry_audit(&expired_rig.conn);

        // Future expiry on a `pending_review` row refuses with `pending_review` and writes nothing.
        let (future_rig, err) = run_case(unchanged, "2999-01-01");
        assert_license_refused(err, LicenseStatus::PendingReview);
        let (status, active, _, _) = gate_snapshot(&future_rig.conn);
        assert_eq!(status, "pending_review");
        assert_eq!(active, 1);
    }
}

#[test]
fn query_activity_tracks_only_the_most_recent_library_timestamp() {
    let rig = rig();
    let now = OffsetDateTime::now_utc();
    rig.store.record_library_query_at("Next.js", now).unwrap();
    rig.store
        .record_library_query_at("next.js", now - time::Duration::days(60))
        .unwrap();
    assert!(
        rig.store
            .is_library_recently_queried("NEXT.JS", 30)
            .unwrap()
    );
    assert!(!rig.store.is_library_recently_queried("other", 30).unwrap());
}

#[test]
fn refresh_due_uses_last_successful_check_before_content_fetch_time() {
    use devdocs_store::SyncMetadata;
    let rig = rig();
    let src = source(LicenseStatus::ApprovedIndex);
    rig.store
        .publish_generation(&src, &[chunk(0, None, "body")])
        .unwrap();
    let entry = rig.store.list_corpus().unwrap().remove(0);
    assert!(rig.store.is_sync_due(&entry, 30).unwrap());
    let metadata = SyncMetadata {
        checked_at: OffsetDateTime::now_utc(),
        fingerprint: [3; 32],
        root_etag: None,
        generation: 0,
    };
    rig.store
        .publish_generation_with_sync(&src, &[chunk(0, None, "body")], &metadata)
        .unwrap();
    assert!(!rig.store.is_sync_due(&entry, 30).unwrap());
    assert!(rig.store.is_sync_due(&entry, 0).unwrap());
}

#[test]
fn zero_day_refresh_is_due_even_when_check_time_is_ahead_of_the_clock() {
    use devdocs_store::SyncMetadata;
    let rig = rig();
    let src = source(LicenseStatus::ApprovedIndex);
    let metadata = SyncMetadata {
        checked_at: OffsetDateTime::now_utc() + time::Duration::days(1),
        fingerprint: [5; 32],
        root_etag: None,
        generation: 0,
    };
    rig.store
        .publish_generation_with_sync(&src, &[chunk(0, None, "body")], &metadata)
        .unwrap();
    let entry = rig.store.list_corpus().unwrap().remove(0);
    assert!(rig.store.is_sync_due(&entry, 0).unwrap());
    assert!(!rig.store.is_sync_due(&entry, 1).unwrap());
}

#[test]
fn inactive_source_is_due_even_after_a_recent_successful_check() {
    use devdocs_store::SyncMetadata;
    let rig = rig();
    let src = source(LicenseStatus::ApprovedIndex);
    let metadata = SyncMetadata {
        checked_at: OffsetDateTime::now_utc(),
        fingerprint: [4; 32],
        root_etag: None,
        generation: 0,
    };
    rig.store
        .publish_generation_with_sync(&src, &[chunk(0, None, "body")], &metadata)
        .unwrap();
    let entry = rig.store.list_corpus().unwrap().remove(0);
    assert!(!rig.store.is_sync_due(&entry, 30).unwrap());
    rig.conn
        .execute("UPDATE sources SET active = 0", [])
        .unwrap();
    assert!(rig.store.is_sync_due(&entry, 30).unwrap());
}

#[test]
fn unchanged_sync_seeds_expiry_and_preserves_stored_authority() {
    use devdocs_store::SyncMetadata;
    let rig = rig();
    let mut src = source(LicenseStatus::ApprovedIndex);
    let metadata = SyncMetadata {
        checked_at: OffsetDateTime::now_utc(),
        fingerprint: [9; 32],
        root_etag: None,
        generation: 0,
    };
    rig.store
        .publish_generation_with_sync(&src, &[chunk(0, None, "body")], &metadata)
        .unwrap();
    let saved = rig.store.sync_metadata(&src).unwrap().unwrap();
    src.license_expires_at = Some("2000-01-01".to_owned());
    assert!(matches!(
        rig.store
            .record_unchanged_sync(&src, &saved, &saved.fingerprint),
        Err(devdocs_store::StoreError::ConfiguredExpiryPassed { .. })
    ));
    assert_eq!(rig.store.sync_metadata(&src).unwrap().unwrap(), saved);
    src.license_expires_at = Some("2099-01-01".to_owned());
    assert_eq!(
        rig.store
            .record_unchanged_sync(&src, &saved, &saved.fingerprint)
            .unwrap(),
        Some(LicenseStatus::ApprovedIndex)
    );
    let expiry = || {
        rig.conn
            .query_row("SELECT license_expires_at FROM sources", [], |row| {
                row.get::<_, Option<String>>(0)
            })
            .unwrap()
    };
    assert_eq!(expiry().as_deref(), Some("2099-01-01"));
    src.license_expires_at = Some("2098-01-01".to_owned());
    let saved = rig.store.sync_metadata(&src).unwrap().unwrap();
    assert_eq!(
        rig.store
            .record_unchanged_sync(&src, &saved, &saved.fingerprint)
            .unwrap(),
        Some(LicenseStatus::ApprovedIndex)
    );
    assert_eq!(expiry().as_deref(), Some("2099-01-01"));
}

#[test]
fn unchanged_sync_returns_observed_license_status_after_upgrade() {
    let rig = rig();
    let src = source(LicenseStatus::ApprovedIndex);
    let metadata = devdocs_store::SyncMetadata {
        checked_at: OffsetDateTime::now_utc(),
        fingerprint: [7; 32],
        root_etag: None,
        generation: 0,
    };
    rig.store
        .publish_generation_with_sync(&src, &[chunk(0, None, "original")], &metadata)
        .unwrap();
    let saved = rig.store.sync_metadata(&src).unwrap().unwrap();
    rig.store
        .transition_license(&src.library, LicenseStatus::ApprovedEmbed, "op", None, None)
        .unwrap();

    let observed = rig
        .store
        .record_unchanged_sync(&src, &saved, &saved.fingerprint)
        .unwrap();
    assert_eq!(observed, Some(LicenseStatus::ApprovedEmbed));
}

#[test]
fn root_validators_are_isolated_for_sources_with_distinct_queries() {
    let rig = rig();
    let mut first = source(LicenseStatus::ApprovedIndex);
    first.origin_url = url::Url::parse("https://example.test/docs?key=private-value-one").unwrap();
    let mut second = first.clone();
    second.origin_url = url::Url::parse("https://example.test/docs?key=private-value-two").unwrap();
    for (record, tag) in [(&first, "first"), (&second, "second")] {
        let metadata = devdocs_store::SyncMetadata {
            checked_at: OffsetDateTime::now_utc(),
            fingerprint: [8; 32],
            root_etag: Some(tag.to_owned()),
            generation: 0,
        };
        rig.store
            .publish_generation_with_sync(record, &[chunk(0, None, "body")], &metadata)
            .unwrap();
    }
    assert_eq!(
        rig.store
            .sync_metadata(&first)
            .unwrap()
            .unwrap()
            .root_etag
            .as_deref(),
        Some("first")
    );
    assert_eq!(
        rig.store
            .sync_metadata(&second)
            .unwrap()
            .unwrap()
            .root_etag
            .as_deref(),
        Some("second")
    );
    let keys: Vec<String> = rig
        .conn
        .prepare("SELECT url FROM sync_etags ORDER BY source_id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(keys, ["root", "root"]);
}

#[cfg(feature = "embeddings")]
#[test]
fn embeddings_round_trip_and_replace_atomically() {
    use devdocs_store::QuantizedVector;
    let rig = rig();
    let src = source(LicenseStatus::ApprovedEmbed);
    let vectors = [QuantizedVector::from_f32(&[3.0, -4.0, 0.0]).unwrap()];
    rig.store
        .publish_generation_with_embeddings(&src, &[chunk(0, None, "old")], &vectors, "model-v1")
        .unwrap();
    let (blob, dims): (Vec<u8>, i64) = rig
        .conn
        .query_row("SELECT vec, dims FROM chunks_vec", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(dims, 3);
    assert_eq!(blob, [vec![0b101], 5.0_f32.to_le_bytes().to_vec()].concat());
    let mut other = src.clone();
    other.version = "2".to_owned();
    rig.store
        .publish_generation_with_embeddings(
            &other,
            &[chunk(0, None, "other")],
            &vectors,
            "model-v1",
        )
        .unwrap();
    assert!(
        rig.store
            .publish_generation_with_embeddings(
                &src,
                &[chunk(0, None, "new")],
                &vectors,
                "model-v2"
            )
            .is_err()
    );
    let text: String = rig
        .conn
        .query_row(
            "SELECT text FROM chunks JOIN sources USING(source_id) WHERE version = '16.2.9'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(text.contains("old"));
    let count: i64 = rig
        .conn
        .query_row("SELECT count(*) FROM chunks_vec", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 2);
}

#[cfg(feature = "embeddings")]
#[test]
fn embeddings_require_valid_vectors_and_license() {
    use devdocs_store::{QuantizedVector, StoreError};
    assert!(QuantizedVector::from_f32(&[f32::NAN]).is_err());
    assert!(QuantizedVector::from_f32(&[f32::INFINITY]).is_err());
    assert!(QuantizedVector::from_f32(&[f32::MAX, f32::MAX]).is_err());
    assert!(QuantizedVector::from_f32(&[]).is_err());
    let rig = rig();
    let vector = QuantizedVector::from_f32(&[1.0]).unwrap();
    let src = source(LicenseStatus::ApprovedIndex);
    let chunks = [chunk(0, None, "old")];
    assert!(matches!(
        rig.store
            .publish_generation_with_embeddings(&src, &chunks, &[vector], "model-v1"),
        Err(StoreError::EmbeddingsNotApproved { .. })
    ));
    let count: i64 = rig
        .conn
        .query_row("SELECT count(*) FROM chunks", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0);
}

#[cfg(feature = "embeddings")]
#[test]
fn vectors_follow_the_exact_source_key_when_library_names_differ_in_case() {
    use devdocs_store::QuantizedVector;
    let rig = rig();
    let lower = source(LicenseStatus::ApprovedEmbed);
    let mut upper = lower.clone();
    upper.library = "NEXT.JS".to_owned();
    let first = QuantizedVector::from_f32(&[1.0]).unwrap();
    let second = QuantizedVector::from_f32(&[-2.0]).unwrap();
    rig.store
        .publish_generation_with_embeddings(
            &lower,
            &[chunk(0, None, "lower")],
            &[first],
            "model-v1",
        )
        .unwrap();
    rig.store
        .publish_generation_with_embeddings(
            &upper,
            &[chunk(0, None, "upper")],
            &[second],
            "model-v1",
        )
        .unwrap();
    let blobs: Vec<(String, Vec<u8>)> = rig.conn.prepare("SELECT s.library, v.vec FROM sources s JOIN chunks c USING(source_id) JOIN chunks_vec v USING(chunk_id) ORDER BY s.library").unwrap().query_map([], |row| Ok((row.get(0)?, row.get(1)?))).unwrap().collect::<Result<_, _>>().unwrap();
    assert_eq!(
        blobs[0],
        (
            "NEXT.JS".to_owned(),
            [vec![0], 2.0_f32.to_le_bytes().to_vec()].concat()
        )
    );
    assert_eq!(
        blobs[1],
        (
            "next.js".to_owned(),
            [vec![1], 1.0_f32.to_le_bytes().to_vec()].concat()
        )
    );
}

#[cfg(feature = "embeddings")]
#[test]
fn a_zero_vector_has_a_zero_norm() {
    use devdocs_store::QuantizedVector;
    let rig = rig();
    let vector = QuantizedVector::from_f32(&[0.0, -0.0]).unwrap();
    rig.store
        .publish_generation_with_embeddings(
            &source(LicenseStatus::ApprovedEmbed),
            &[chunk(0, None, "zero")],
            &[vector],
            "model-v1",
        )
        .unwrap();
    let blob: Vec<u8> = rig
        .conn
        .query_row("SELECT vec FROM chunks_vec", [], |row| row.get(0))
        .unwrap();
    assert_eq!(blob, [vec![0b11], 0.0_f32.to_le_bytes().to_vec()].concat());
}

#[cfg(feature = "embeddings")]
#[test]
fn stale_embed_approval_cannot_override_stored_index_only_grant() {
    use devdocs_store::{QuantizedVector, StoreError};
    let rig = rig();
    let stored = source(LicenseStatus::ApprovedIndex);
    rig.store
        .publish_generation(&stored, &[chunk(0, None, "old")])
        .unwrap();
    let stale = source(LicenseStatus::ApprovedEmbed);
    let vector = QuantizedVector::from_f32(&[1.0]).unwrap();
    let error = rig
        .store
        .publish_generation_with_embeddings(&stale, &[chunk(0, None, "new")], &[vector], "model-v1")
        .unwrap_err();
    assert!(matches!(
        error,
        StoreError::EmbeddingsNotApproved {
            status: LicenseStatus::ApprovedIndex
        }
    ));
    let text: String = rig
        .conn
        .query_row("SELECT text FROM chunks", [], |row| row.get(0))
        .unwrap();
    assert!(text.contains("old"));
    let vectors: i64 = rig
        .conn
        .query_row("SELECT count(*) FROM chunks_vec", [], |row| row.get(0))
        .unwrap();
    assert_eq!(vectors, 0);
}

#[cfg(feature = "embeddings")]
fn expiry_after_sweep() -> Rig {
    let rig = rig();
    let target = source(LicenseStatus::ApprovedEmbed);
    rig.store
        .publish_generation(&target, &[chunk(0, None, "old")])
        .unwrap();
    let sibling = SourceRecord {
        library: "NEXT.JS".to_owned(),
        version: "15.0.0".to_owned(),
        ..target.clone()
    };
    rig.store.publish_generation(&sibling, &[]).unwrap();
    let other = SourceRecord {
        library: "other".to_owned(),
        ..target
    };
    rig.store.publish_generation(&other, &[]).unwrap();
    // Make the target due after the initial sweep has collected its rows.
    rig.conn
        .execute_batch(
            "UPDATE sources SET license_expires_at = '2000-01-01' WHERE library = 'other';
             CREATE TRIGGER lapse_target AFTER UPDATE OF license_status ON sources
             WHEN NEW.library = 'other' AND NEW.license_status = 'expired'
             BEGIN
                 UPDATE sources SET license_expires_at = '2000-01-01' WHERE library = 'next.js';
             END;",
        )
        .unwrap();
    rig
}

#[cfg(feature = "embeddings")]
#[test]
fn expiry_after_the_sweep_withdraws_the_library_before_refusing_embeddings() {
    let rig = expiry_after_sweep();
    let target = source(LicenseStatus::ApprovedEmbed);
    let error = rig
        .store
        .publish_generation_with_embeddings(&target, &[], &[], "model-v1")
        .unwrap_err();
    assert!(matches!(
        error,
        devdocs_store::StoreError::EmbeddingsNotApproved {
            status: LicenseStatus::Expired
        }
    ));
    assert_eq!(gate_snapshot(&rig.conn), ("expired".to_owned(), 0, 1, 2));
    let sibling: (String, bool) = rig
        .conn
        .query_row(
            "SELECT license_status, active FROM sources WHERE library = 'NEXT.JS'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(sibling, ("approved_embed".to_owned(), false));
    let audits: i64 = rig
        .conn
        .query_row(
            "SELECT count(*) FROM meta WHERE key LIKE 'audit:%'
             AND value LIKE '%, next.js, approved_embed, expired, auto:expiry)'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(audits, 1);
}

#[cfg(feature = "embeddings")]
#[test]
fn empty_embedding_refresh_removes_previous_chunks_and_vectors() {
    use devdocs_store::QuantizedVector;
    let rig = rig();
    let record = source(LicenseStatus::ApprovedEmbed);
    let vector = QuantizedVector::from_f32(&[1.0]).unwrap();
    rig.store
        .publish_generation_with_embeddings(
            &record,
            &[chunk(0, None, "old")],
            &[vector],
            "model-v1",
        )
        .unwrap();
    rig.store
        .publish_generation_with_embeddings(&record, &[], &[], "model-v1")
        .unwrap();
    let chunks: i64 = rig
        .conn
        .query_row("SELECT count(*) FROM chunks", [], |row| row.get(0))
        .unwrap();
    let vectors: i64 = rig
        .conn
        .query_row("SELECT count(*) FROM chunks_vec", [], |row| row.get(0))
        .unwrap();
    assert_eq!((chunks, vectors), (0, 0));
}

#[cfg(feature = "embeddings")]
#[test]
fn publish_without_embeddings_replaces_existing_vectors() {
    use devdocs_store::QuantizedVector;
    let rig = rig();
    let record = source(LicenseStatus::ApprovedEmbed);
    let vector = QuantizedVector::from_f32(&[1.0]).unwrap();
    rig.store
        .publish_generation_with_embeddings(
            &record,
            &[chunk(0, None, "old")],
            &[vector],
            "model-v1",
        )
        .unwrap();
    rig.store
        .publish_generation(&record, &[chunk(0, None, "new")])
        .unwrap();
    let vectors: i64 = rig
        .conn
        .query_row("SELECT count(*) FROM chunks_vec", [], |row| row.get(0))
        .unwrap();
    assert_eq!(vectors, 0);
}

#[cfg(feature = "embeddings")]
#[test]
fn embedding_license_check_withdraws_all_versions_only_for_terminal_states() {
    let rig = rig();
    let first = source(LicenseStatus::ApprovedIndex);
    let mut second = first.clone();
    second.version = "15.0.0".to_owned();
    for record in [&first, &second] {
        rig.store.publish_generation(record, &[]).unwrap();
    }

    let before = gate_snapshot(&rig.conn);
    assert_eq!(
        rig.store.embedding_license_states("NEXT.JS").unwrap(),
        vec![LicenseStatus::ApprovedIndex]
    );
    assert_eq!(gate_snapshot(&rig.conn), before);
    assert_eq!(rig.store.library_versions("next.js").unwrap().len(), 2);

    rig.store
        .transition_license("next.js", LicenseStatus::Denied, "op", Some("robots"), None)
        .unwrap();
    assert_eq!(rig.store.library_versions("next.js").unwrap().len(), 2);
    let audit_before = audit_count(&rig.conn);
    assert_eq!(
        rig.store.embedding_license_states("NEXT.JS").unwrap(),
        vec![LicenseStatus::Denied]
    );
    assert_eq!(
        rig.store.library_versions("next.js").unwrap(),
        Vec::<String>::new()
    );
    assert_eq!(audit_count(&rig.conn), audit_before);
    assert_eq!(
        rig.store.license_states("next.js").unwrap(),
        vec![LicenseStatus::Denied]
    );
}

#[test]
fn sync_operations_preserve_exact_case_variant_source_identities() {
    use devdocs_model::CorpusEntry;
    use devdocs_store::{GenerationGuard, SyncMetadata};

    let rig = rig();
    let mut upper = source(LicenseStatus::ApprovedIndex);
    upper.library = "Acme".to_owned();
    let mut lower = upper.clone();
    lower.library = "acme".to_owned();

    let old_time = OffsetDateTime::now_utc() - time::Duration::days(60);
    let recent_time = OffsetDateTime::now_utc();
    let upper_meta = SyncMetadata {
        checked_at: old_time,
        fingerprint: [1; 32],
        root_etag: Some("upper".to_owned()),
        generation: 0,
    };
    let lower_meta = SyncMetadata {
        checked_at: recent_time,
        fingerprint: [2; 32],
        root_etag: Some("lower".to_owned()),
        generation: 0,
    };

    rig.store
        .publish_generation_with_sync(&upper, &[chunk(0, None, "upper body")], &upper_meta)
        .unwrap();
    rig.store
        .publish_generation_with_sync(&lower, &[chunk(0, None, "lower body")], &lower_meta)
        .unwrap();

    assert_eq!(rig.store.source_generation(&upper).unwrap(), Some(0));
    assert_eq!(rig.store.source_generation(&lower).unwrap(), Some(0));

    let saved_upper = rig.store.sync_metadata(&upper).unwrap().unwrap();
    let saved_lower = rig.store.sync_metadata(&lower).unwrap().unwrap();
    assert_eq!(saved_upper.fingerprint, [1; 32]);
    assert_eq!(saved_upper.root_etag.as_deref(), Some("upper"));
    assert_eq!(saved_lower.fingerprint, [2; 32]);
    assert_eq!(saved_lower.root_etag.as_deref(), Some("lower"));

    let entry_for = |library: &str| CorpusEntry {
        library: library.to_owned(),
        version: upper.version.clone(),
        kind: upper.kind.as_str().to_owned(),
        origin_url: upper.origin_url.to_string(),
        commit_sha: None,
    };
    assert!(rig.store.is_sync_due(&entry_for("Acme"), 30).unwrap());
    assert!(!rig.store.is_sync_due(&entry_for("acme"), 30).unwrap());

    let next_upper = SyncMetadata {
        checked_at: recent_time,
        fingerprint: [1; 32],
        root_etag: Some("upper-next".to_owned()),
        generation: saved_upper.generation,
    };
    assert!(
        rig.store
            .record_unchanged_sync(&upper, &next_upper, &[1; 32])
            .unwrap()
            .is_some()
    );
    assert_eq!(rig.store.source_generation(&upper).unwrap(), Some(1));
    assert_eq!(rig.store.source_generation(&lower).unwrap(), Some(0));

    let next_lower = SyncMetadata {
        checked_at: recent_time,
        fingerprint: [3; 32],
        root_etag: Some("lower-next".to_owned()),
        generation: saved_lower.generation,
    };
    rig.store
        .publish_synced_generation(
            &lower,
            &[chunk(0, None, "lower updated")],
            &next_lower,
            GenerationGuard::Exact(Some(0)),
        )
        .unwrap();
    assert_eq!(rig.store.source_generation(&upper).unwrap(), Some(1));
    assert_eq!(rig.store.source_generation(&lower).unwrap(), Some(1));
    assert_eq!(
        rig.store
            .sync_metadata(&upper)
            .unwrap()
            .unwrap()
            .root_etag
            .as_deref(),
        Some("upper-next")
    );
    assert_eq!(
        rig.store
            .sync_metadata(&lower)
            .unwrap()
            .unwrap()
            .root_etag
            .as_deref(),
        Some("lower-next")
    );
}
