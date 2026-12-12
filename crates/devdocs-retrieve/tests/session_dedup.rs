//! The session dedup in the serve core (docs/implementation/08 §Session
//! dedup): content exclusion, cursor composition, and the recording rules — exactly the
//! packed ids, nothing on the miss paths, nothing sessionless. Chunks
//! seed directly through the testkit, bypassing ingest, the same shape
//! `flagged_serve.rs` uses.

// Tests use unwrap/expect for setup and asserts; a panic fails the test (tracked in #87).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::path::Path;

use devdocs_retrieve::Plan;
use devdocs_retrieve::Query;
use devdocs_retrieve::serve::search;
use rusqlite::Connection;
use tempfile::TempDir;

/// The per-chunk body: every chunk shares the `routing` term the query
/// matches, and differs in one word so the chunks stay distinct.
fn body(index: usize) -> String {
    format!("The routing layer maps request {index} to handlers.")
}

/// Seeds an active `approved_snippet` source of `acme` with `count`
/// chunks sharing the `routing` body term. Returns the store, the
/// directory the search runs from, and the seeded chunk ids in insertion
/// order.
fn routing_store(count: usize) -> (TempDir, devdocs_store::Store, Vec<i64>) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("docs.db");
    let mut ids = Vec::new();
    let store = devdocs_testkit::open_migrated_and(&db, |conn| {
        let source = devdocs_testkit::seed_source(conn, "acme", true)?;
        for index in 0..count {
            ids.push(devdocs_testkit::seed_chunk(
                conn,
                source,
                i64::try_from(index).unwrap_or(0),
                &format!("[\"Section {index}\"]"),
                None,
                &format!("# Section {index}\n\n{}", body(index)),
            )?);
            let hash =
                devdocs_store::content_hash(&format!("# Section {index}\n\n{}", body(index)));
            conn.execute(
                "UPDATE chunks SET content_hash = ?1 WHERE chunk_id = ?2",
                rusqlite::params![&hash[..], ids[index]],
            )?;
        }
        Ok(())
    })
    .unwrap();
    devdocs_testkit::approve_source_to(
        &db,
        "acme",
        devdocs_model::LicenseStatus::ApprovedSnippet,
        "test:bootstrap",
    )
    .unwrap();
    (dir, store, ids)
}

/// The chunk id of every seeded chunk keyed by the section label the
/// envelope reports (`chunks.section_path` joined the way the envelope
/// joins it), read through a raw connection to the same file.
fn section_map(db: &Path) -> HashMap<i64, String> {
    let conn = Connection::open(db).unwrap();
    let mut stmt = conn
        .prepare("SELECT chunk_id, section_path FROM chunks")
        .unwrap();
    let rows: Vec<(i64, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    rows.into_iter()
        .map(|(id, json)| {
            let path: Vec<String> = serde_json::from_str(&json).unwrap();
            (id, path.join(" > "))
        })
        .collect()
}

/// The chunk ids the envelope's items name, mapped through the
/// section-to-id table.
fn served_chunk_ids(
    envelope: &devdocs_model::ResultEnvelope,
    map: &HashMap<i64, String>,
) -> Vec<i64> {
    envelope
        .results
        .iter()
        .map(|item| {
            map.iter()
                .find(|(_, section)| section.as_str() == item.section)
                .map(|(id, _)| *id)
                .expect("item section maps to a chunk")
        })
        .collect()
}

/// The section labels the envelope serves, in served order.
fn served_sections(envelope: &devdocs_model::ResultEnvelope) -> Vec<String> {
    envelope
        .results
        .iter()
        .map(|item| item.section.clone())
        .collect()
}

/// A session search plan: the given limit under session `s`.
fn session_plan(limit: u32, session: Option<&str>, cursor: Option<u64>) -> Plan {
    Plan {
        limit,
        cursor,
        session: session.map(str::to_owned),
        ..Plan::defaults()
    }
}

/// Runs one search through the serve core.
fn run(
    store: &devdocs_store::Store,
    dir: &Path,
    query: &str,
    plan: &Plan,
) -> devdocs_model::ResultEnvelope {
    let query = Query::new(query, None, None);
    search(store, &query, dir, plan).unwrap()
}

#[test]
fn sessionless_search_returns_promptly_while_another_writer_holds_the_wal_lock() {
    use std::time::{Duration, Instant};

    const SEARCH_LIMIT: Duration = Duration::from_secs(1);
    let (dir, store, _) = routing_store(1);
    let writer = Connection::open(dir.path().join("docs.db")).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let plan = session_plan(8, None, None);

    let start = Instant::now();
    let page = run(&store, dir.path(), "routing", &plan);
    let elapsed = start.elapsed();
    assert_eq!(page.results.len(), 1);
    assert!(elapsed < SEARCH_LIMIT, "search took {elapsed:?}");
    assert!(!store.is_library_recently_queried("acme", 30).unwrap());

    writer.execute_batch("ROLLBACK").unwrap();
    assert_eq!(run(&store, dir.path(), "routing", &plan).results.len(), 1);
    assert!(store.is_library_recently_queried("acme", 30).unwrap());
}

#[test]
fn activity_write_failure_does_not_discard_a_claimed_session_page() {
    let (dir, store, _) = routing_store(1);
    let conn = Connection::open(dir.path().join("docs.db")).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_library_activity BEFORE INSERT ON library_activity \
         BEGIN SELECT RAISE(FAIL, 'activity denied'); END;",
    )
    .unwrap();

    let plan = session_plan(8, Some("activity-failure"), None);
    let first = run(&store, dir.path(), "routing", &plan);
    assert_eq!(first.results.len(), 1);
    let second = run(&store, dir.path(), "routing", &plan);
    assert_eq!(second.results.len(), 0);
    assert!(!store.is_library_recently_queried("acme", 30).unwrap());

    conn.execute_batch("DROP TRIGGER reject_library_activity;")
        .unwrap();
    let fresh = session_plan(8, Some("activity-recovered"), None);
    assert_eq!(run(&store, dir.path(), "routing", &fresh).results.len(), 1);
    assert!(store.is_library_recently_queried("acme", 30).unwrap());
}

/// The session down-rank: the second same-session query of a truncated
/// corpus serves the unserved chunks — the same fused candidates, the
/// already-served ones partitioned behind them — so the two pages
/// together cover the whole fused set without overlap.
#[test]
fn the_second_session_query_down_ranks_the_served_chunks() {
    let (dir, store, _ids) = routing_store(4);
    let db = dir.path().join("docs.db");
    let map = section_map(&db);

    // Page 1: the limit cuts the page after two chunks, which record.
    let page1 = run(
        &store,
        dir.path(),
        "routing",
        &session_plan(2, Some("s1"), None),
    );
    assert_eq!(page1.results.len(), 2);
    assert!(page1.truncated);
    let served1 = served_chunk_ids(&page1, &map);
    assert_eq!(
        store.served_chunk_ids("s1").unwrap(),
        served1,
        "the packed ids record"
    );

    // Page 2: the same query, same session — the page-1 chunks partition
    // behind the unserved ones, so the page serves only new chunks.
    let page2 = run(
        &store,
        dir.path(),
        "routing",
        &session_plan(2, Some("s1"), None),
    );
    assert_eq!(page2.results.len(), 2);
    let sections1 = served_sections(&page1);
    for section in served_sections(&page2) {
        assert!(
            !sections1.contains(&section),
            "page 2 must not re-serve {section} from page 1"
        );
    }
    // The recording is exact: page 2's chunks joined to page 1's cover
    // every seeded chunk, and the trajectory carries exactly those ids.
    let mut all = served_chunk_ids(&page2, &map);
    all.extend(served1);
    all.sort_unstable();
    assert_eq!(all.len(), 4, "the two pages cover four distinct chunks");
    let mut recorded = store.served_chunk_ids("s1").unwrap();
    recorded.sort_unstable();
    assert_eq!(recorded, all);
}

/// A drained session returns an empty page with no continuation.
#[test]
fn an_exhausted_session_does_not_serve_text_again() {
    let (dir, store, _) = routing_store(4);
    let first = run(
        &store,
        dir.path(),
        "routing",
        &session_plan(8, Some("s1"), None),
    );
    assert_eq!(first.results.len(), 4);
    let empty = run(
        &store,
        dir.path(),
        "routing",
        &session_plan(8, Some("s1"), None),
    );
    assert_eq!(empty.results.len(), 0);
    assert!(!empty.truncated);
    assert_eq!(empty.next_cursor, None);
}

/// Identical content under different ids is returned at most once.
#[test]
fn identical_content_is_not_repeated_across_chunk_ids() {
    let (dir, store, ids) = routing_store(2);
    let conn = Connection::open(dir.path().join("docs.db")).unwrap();
    conn.execute("UPDATE chunks SET content_hash = (SELECT content_hash FROM chunks WHERE chunk_id = ?1), text = (SELECT text FROM chunks WHERE chunk_id = ?1) WHERE chunk_id = ?2", rusqlite::params![ids[0], ids[1]]).unwrap();
    let first = run(
        &store,
        dir.path(),
        "routing",
        &session_plan(8, Some("same"), None),
    );
    assert_eq!(first.results.len(), 1);
    assert!(!first.truncated);
    let second = run(
        &store,
        dir.path(),
        "routing",
        &session_plan(8, Some("same"), None),
    );
    assert_eq!(second.results.len(), 0);
}

/// Identical rendered snippets are not repeated when chunk bodies differ.
#[test]
fn identical_snippets_are_not_repeated_across_distinct_bodies() {
    let (dir, store, _) = routing_store(0);
    let conn = Connection::open(dir.path().join("docs.db")).unwrap();
    let source: i64 = conn
        .query_row("SELECT source_id FROM sources LIMIT 1", [], |row| {
            row.get(0)
        })
        .unwrap();
    for index in 0..2 {
        let text = format!(
            "routing alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi rho sigma tau {index}"
        );
        let id = devdocs_testkit::seed_chunk(
            &conn,
            source,
            index,
            &format!("[\"Part {index}\"]"),
            None,
            &text,
        )
        .unwrap();
        let hash = devdocs_store::content_hash(&text);
        conn.execute(
            "UPDATE chunks SET content_hash = ?1 WHERE chunk_id = ?2",
            rusqlite::params![&hash[..], id],
        )
        .unwrap();
    }
    let unrestricted = run(&store, dir.path(), "routing", &session_plan(8, None, None));
    assert_eq!(unrestricted.results.len(), 2);
    assert_eq!(
        unrestricted.results[0].snippet,
        unrestricted.results[1].snippet
    );
    let page = run(
        &store,
        dir.path(),
        "routing",
        &session_plan(8, Some("same-snippet"), None),
    );
    assert_eq!(page.results.len(), 1);
    assert!(!page.truncated);
    assert_eq!(
        run(
            &store,
            dir.path(),
            "routing",
            &session_plan(8, Some("same-snippet"), None)
        )
        .results
        .len(),
        0
    );
}

/// A repeated query after earlier pages does not advertise served content.
#[test]
fn partially_served_session_does_not_offer_false_pagination() {
    let (dir, store, _) = routing_store(3);
    let first = run(
        &store,
        dir.path(),
        "routing",
        &session_plan(2, Some("s1"), None),
    );
    assert!(first.truncated);
    let last = run(
        &store,
        dir.path(),
        "routing",
        &session_plan(1, Some("s1"), None),
    );
    assert_eq!(last.results.len(), 1);
    assert!(!last.truncated);
    assert_eq!(last.next_cursor, None);
}

/// Deleting a previously served chunk does not erase its content history.
#[test]
fn content_history_survives_chunk_replacement() {
    let (dir, store, ids) = routing_store(1);
    let first = run(
        &store,
        dir.path(),
        "routing",
        &session_plan(8, Some("s1"), None),
    );
    assert_eq!(first.results.len(), 1);
    let conn = Connection::open(dir.path().join("docs.db")).unwrap();
    conn.execute("PRAGMA foreign_keys = ON", []).unwrap();
    let (source, text, hash): (i64, String, Vec<u8>) = conn
        .query_row(
            "SELECT source_id, text, content_hash FROM chunks WHERE chunk_id = ?1",
            [ids[0]],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    conn.execute("DELETE FROM chunks WHERE chunk_id = ?1", [ids[0]])
        .unwrap();
    let replacement =
        devdocs_testkit::seed_chunk(&conn, source, 1, "[\"Replacement\"]", None, &text).unwrap();
    conn.execute(
        "UPDATE chunks SET content_hash = ?1 WHERE chunk_id = ?2",
        rusqlite::params![hash, replacement],
    )
    .unwrap();
    let next = run(
        &store,
        dir.path(),
        "routing",
        &session_plan(8, Some("s1"), None),
    );
    assert_eq!(next.results.len(), 0);
}

/// Concurrent requests through separate connections claim content once.
#[test]
fn concurrent_searches_do_not_serve_the_same_content() {
    use std::sync::{Arc, Barrier};
    let (dir, store, _) = routing_store(1);
    let second = devdocs_store::Store::open(&dir.path().join("docs.db")).unwrap();
    let barrier = Arc::new(Barrier::new(2));
    std::thread::scope(|scope| {
        let first_barrier = Arc::clone(&barrier);
        let first_store = &store;
        let path = dir.path();
        let first = scope.spawn(move || {
            first_barrier.wait();
            run(
                first_store,
                path,
                "routing",
                &session_plan(8, Some("race"), None),
            )
        });
        let second_barrier = Arc::clone(&barrier);
        let other = scope.spawn(move || {
            second_barrier.wait();
            run(
                &second,
                path,
                "routing",
                &session_plan(8, Some("race"), None),
            )
        });
        let lengths = [
            first.join().unwrap().results.len(),
            other.join().unwrap().results.len(),
        ];
        assert_eq!(lengths.iter().sum::<usize>(), 1);
    });
}

/// A session can reach results past the normal four-result retrieval head.
#[test]
fn a_session_reaches_unseen_results_past_the_initial_headroom() {
    let (dir, store, _) = routing_store(7);
    for index in 0..7 {
        let page = run(
            &store,
            dir.path(),
            "routing",
            &session_plan(1, Some("long"), None),
        );
        assert_eq!(page.results.len(), 1, "result {index}");
        assert_eq!(page.truncated, index < 6);
    }
    assert_eq!(
        run(
            &store,
            dir.path(),
            "routing",
            &session_plan(1, Some("long"), None)
        )
        .results
        .len(),
        0
    );
}

/// Migrated sessions cannot safely infer snippets served by earlier versions.
#[test]
fn a_legacy_session_requires_a_new_session_id() {
    let (dir, store, _) = routing_store(2);
    let conn = Connection::open(dir.path().join("docs.db")).unwrap();
    conn.execute("INSERT INTO session_legacy(session_id) VALUES ('old')", [])
        .unwrap();
    let error = search(
        &store,
        &Query::new("routing", None, None),
        dir.path(),
        &session_plan(8, Some("old"), None),
    )
    .unwrap_err();
    assert!(error.to_string().contains("use a new session ID"));
    assert_eq!(
        run(
            &store,
            dir.path(),
            "routing",
            &session_plan(8, Some("new"), None)
        )
        .results
        .len(),
        2
    );
}

/// Broad queries stream beyond the former candidate limit.
#[test]
fn a_broad_session_query_returns_new_content() {
    let (dir, store, _) = routing_store(1025);
    let plan = session_plan(1, Some("broad"), None);
    let first = run(&store, dir.path(), "routing", &plan);
    let second = run(&store, dir.path(), "routing", &plan);
    assert_eq!(first.results.len(), 1);
    assert_eq!(second.results.len(), 1);
    assert_ne!(first.results[0].section, second.results[0].section);
    assert!(first.truncated);
}

/// A query at the candidate budget remains valid.
#[test]
fn a_session_query_at_the_candidate_budget_succeeds() {
    let (dir, store, _) = routing_store(1024);
    let page = run(
        &store,
        dir.path(),
        "routing",
        &session_plan(1, Some("boundary"), None),
    );
    assert_eq!(page.results.len(), 1);
    assert!(page.truncated);
}

/// Sources without matching symbols do not consume the candidate budget.
#[test]
fn many_sources_do_not_reduce_the_budget_for_matching_results() {
    let (dir, store, _) = routing_store(0);
    let conn = Connection::open(dir.path().join("docs.db")).unwrap();
    for index in 0..128 {
        conn.execute("INSERT INTO sources(library, version, kind, origin_url, license_status, fetched_at, active) VALUES ('acme', '1.0.0', 'llms_txt', ?1, 'approved_snippet', '2026-01-01T00:00:00Z', 1)", [format!("https://example.test/source-{index}")]).unwrap();
    }
    let source: i64 = conn
        .query_row("SELECT min(source_id) FROM sources", [], |row| row.get(0))
        .unwrap();
    for index in 0..8 {
        let text = format!("routing {index} unique documentation");
        let id = devdocs_testkit::seed_chunk(
            &conn,
            source,
            index,
            &format!("[\"Part {index}\"]"),
            None,
            &text,
        )
        .unwrap();
        let hash = devdocs_store::content_hash(&text);
        conn.execute(
            "UPDATE chunks SET content_hash = ?1 WHERE chunk_id = ?2",
            rusqlite::params![&hash[..], id],
        )
        .unwrap();
    }
    let result = search(
        &store,
        &Query::new("routing", Some("acme"), None),
        dir.path(),
        &session_plan(1, Some("many-sources"), None),
    )
    .unwrap();
    assert_eq!(result.results.len(), 1);
    assert!(result.truncated);
}

/// Cursor and session compose: `--cursor` cuts the fused list first, so
/// page 2 continues inside the unserved partition — no content skips, the
/// cursor advances, and paging to exhaustion covers every chunk exactly
/// once (docs/implementation/08 §Session dedup).
#[test]
fn cursor_and_session_compose_without_losing_content() {
    let (dir, store, _ids) = routing_store(4);
    let db = dir.path().join("docs.db");
    let map = section_map(&db);

    // Page 1 serves one chunk and names the resume cursor.
    let page1 = run(
        &store,
        dir.path(),
        "routing",
        &session_plan(1, Some("s1"), None),
    );
    assert_eq!(page1.results.len(), 1);
    assert!(page1.truncated);
    let mut cursor: Option<u64> = page1
        .next_cursor
        .as_deref()
        .map(|value| value.parse().unwrap());
    let mut seen = served_chunk_ids(&page1, &map);
    let mut page_count = 1;

    // Pages 2..: each resumes after the last served chunk id and serves
    // the next unserved one; the cursor strictly advances.
    while let Some(after) = cursor {
        let page = run(
            &store,
            dir.path(),
            "routing",
            &session_plan(1, Some("s1"), Some(after)),
        );
        assert_eq!(
            page.results.len(),
            1,
            "page {} serves one chunk",
            page_count + 1
        );
        let ids = served_chunk_ids(&page, &map);
        for id in &ids {
            assert!(
                !seen.contains(id),
                "page {} re-served chunk {id}",
                page_count + 1
            );
        }
        seen.extend(ids);
        page_count += 1;
        cursor = page
            .next_cursor
            .as_deref()
            .map(|value| value.parse().unwrap());
        assert_ne!(cursor, Some(after), "the cursor advances");
        assert!(
            page_count <= 10,
            "pagination did not exhaust the four chunks"
        );
    }
    assert_eq!(page_count, 4, "one page per chunk, no page skips");
    let mut recorded = store.served_chunk_ids("s1").unwrap();
    recorded.sort_unstable();
    let mut seen_sorted = seen;
    seen_sorted.sort_unstable();
    assert_eq!(
        recorded, seen_sorted,
        "the trajectory is exactly the served set"
    );
}

/// The recording rules: a miss path records nothing, and a serving query
/// records exactly the packed ids — no more, no fewer.
#[test]
fn recording_is_exact_and_miss_paths_record_nothing() {
    let (dir, store, _ids) = routing_store(4);
    let db = dir.path().join("docs.db");
    let map = section_map(&db);

    // The miss path: a gibberish query under a session errors out and
    // writes nothing to the trajectory.
    let miss = Query::new("zzz-no-such-thing", None, None);
    assert!(
        search(
            &store,
            &miss,
            dir.path(),
            &session_plan(8, Some("s-miss"), None)
        )
        .is_err(),
        "the gibberish query misses"
    );
    assert_eq!(
        store.served_chunk_ids("s-miss").unwrap(),
        Vec::<i64>::new(),
        "the miss path records nothing"
    );

    // The serving path with a limit cut: exactly the packed ids land.
    let page = run(
        &store,
        dir.path(),
        "routing",
        &session_plan(3, Some("s-rec"), None),
    );
    assert_eq!(page.results.len(), 3);
    assert!(page.truncated, "the fourth chunk stays cut");
    let served = served_chunk_ids(&page, &map);
    assert_eq!(store.served_chunk_ids("s-rec").unwrap(), served);
}

/// The sessionless path touches no trajectory state: identical queries
/// without a session leave `session_trajectory` empty, and the defaults
/// carry no session.
#[test]
fn the_sessionless_path_touches_no_trajectory_state() {
    assert_eq!(Plan::defaults().session, None);
    let (dir, store, _ids) = routing_store(4);
    let db = dir.path().join("docs.db");

    let first = run(&store, dir.path(), "routing", &session_plan(2, None, None));
    let second = run(&store, dir.path(), "routing", &session_plan(2, None, None));
    assert_eq!(served_sections(&first), served_sections(&second));

    let conn = Connection::open(&db).unwrap();
    let count: i64 = conn
        .query_row("SELECT count(*) FROM session_trajectory", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, 0, "no session, no trajectory rows");
}

#[test]
fn a_license_upgrade_makes_previously_hidden_text_available() {
    let (dir, store, _) = routing_store(1);
    let conn = Connection::open(dir.path().join("docs.db")).unwrap();
    conn.execute("UPDATE sources SET license_status = 'approved_index'", [])
        .unwrap();
    let plan = session_plan(8, Some("license"), None);
    let hidden = run(&store, dir.path(), "routing", &plan);
    assert_eq!(hidden.results.len(), 1);
    assert_eq!(hidden.results[0].snippet, "");
    let repeated = run(&store, dir.path(), "routing", &plan);
    assert_eq!(repeated.results.len(), 1);
    assert_eq!(repeated.results[0].snippet, "");
    assert_eq!(served_sections(&hidden), served_sections(&repeated));
    conn.execute("UPDATE sources SET license_status = 'approved_snippet'", [])
        .unwrap();
    let visible = run(&store, dir.path(), "routing", &plan);
    assert_eq!(visible.results.len(), 1);
    assert_ne!(visible.results[0].snippet, "");
    assert_eq!(run(&store, dir.path(), "routing", &plan).results.len(), 0);
}

#[test]
fn a_session_can_read_without_recording_returned_content() {
    let (dir, store, _) = routing_store(2);
    let mut plan = session_plan(8, Some("read-only"), None);
    plan.record_session = false;
    let first = run(&store, dir.path(), "routing", &plan);
    let second = run(&store, dir.path(), "routing", &plan);
    assert_eq!(first.results.len(), 2);
    assert_eq!(served_sections(&first), served_sections(&second));
    assert_eq!(store.served_chunk_ids("read-only").unwrap(), [] as [i64; 0]);
}

#[test]
fn an_unknown_session_cursor_rejects_the_request_without_recording() {
    let (dir, store, _) = routing_store(2);
    let error = search(
        &store,
        &Query::new("routing", None, None),
        dir.path(),
        &session_plan(8, Some("bad-cursor"), Some(u64::MAX)),
    )
    .unwrap_err();
    assert!(error.to_string().contains(&u64::MAX.to_string()));
    assert_eq!(
        store.served_chunk_ids("bad-cursor").unwrap(),
        [] as [i64; 0]
    );
}

#[test]
fn a_session_version_filter_falls_back_when_no_version_matches() {
    let (dir, store, _) = routing_store(2);
    let plan = session_plan(8, Some("version-fallback"), None);
    let result = search(
        &store,
        &Query::new("routing", None, Some("99.0.0")),
        dir.path(),
        &plan,
    )
    .unwrap();
    assert_eq!(result.results.len(), 2);
}

#[test]
fn a_session_budget_keeps_the_first_result_and_marks_the_rest_truncated() {
    let (dir, store, _) = routing_store(2);
    let mut plan = session_plan(8, Some("budget"), None);
    plan.max_tokens = 0;
    let page = run(&store, dir.path(), "routing", &plan);
    assert_eq!(page.results.len(), 1);
    assert!(page.truncated);
    assert!(page.next_cursor.is_some());
    assert_eq!(store.served_chunk_ids("budget").unwrap().len(), 1);
}
