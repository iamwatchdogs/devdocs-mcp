//! The session dedup in the serve core (docs/implementation/08 §Session
//! dedup): the stable-partition down-rank, the exhausted-session escape
//! valve, the cursor composition, and the recording rules — exactly the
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

/// The partition order is deterministic: with the same fused candidates
/// and trajectory state the serving order repeats exactly, and inside
/// each partition the fused order (ties by chunk id) holds.
#[test]
fn the_partition_order_is_deterministic() {
    let (dir, store, _ids) = routing_store(4);

    let _ = run(
        &store,
        dir.path(),
        "routing",
        &session_plan(2, Some("s1"), None),
    );
    let page2a = run(
        &store,
        dir.path(),
        "routing",
        &session_plan(2, Some("s1"), None),
    );
    // Now every chunk is served, so the next two runs see identical
    // trajectory state — and must serve the identical order.
    let drained_a = run(
        &store,
        dir.path(),
        "routing",
        &session_plan(2, Some("s1"), None),
    );
    let drained_b = run(
        &store,
        dir.path(),
        "routing",
        &session_plan(2, Some("s1"), None),
    );
    assert_eq!(
        served_sections(&drained_a),
        served_sections(&drained_b),
        "the same candidates and trajectory state serve the same order"
    );
    // Each partition keeps the fused order: the drained runs re-serve the
    // top fused chunks a sessionless run ranks first, and the page-2 run
    // served the bottom fused chunks in a sessionless run's tail order.
    let sessionless = run(&store, dir.path(), "routing", &session_plan(2, None, None));
    let fused_head = served_sections(&sessionless);
    assert_eq!(served_sections(&drained_a), fused_head);
    let tail_sessionless = run(&store, dir.path(), "routing", &session_plan(4, None, None));
    let fused_tail: Vec<String> = served_sections(&tail_sessionless)
        .into_iter()
        .filter(|section| !fused_head.contains(section))
        .collect();
    assert_eq!(served_sections(&page2a), fused_tail);
}

/// The escape valve: once every fused candidate is served, an identical
/// re-query re-serves the same page — the pack never returns a miss
/// envelope, and the re-served order matches a sessionless run's fused
/// order (docs/implementation/08 §Session dedup).
#[test]
fn an_exhausted_session_re_serves_rather_than_missing() {
    let (dir, store, _ids) = routing_store(4);
    let db = dir.path().join("docs.db");
    let map = section_map(&db);

    // Drain the session: two pages cover all four chunks.
    let _ = run(
        &store,
        dir.path(),
        "routing",
        &session_plan(2, Some("s1"), None),
    );
    let _ = run(
        &store,
        dir.path(),
        "routing",
        &session_plan(2, Some("s1"), None),
    );
    assert_eq!(store.served_chunk_ids("s1").unwrap().len(), 4);

    // The identical re-query still serves the full page, never a miss.
    let reserved = run(
        &store,
        dir.path(),
        "routing",
        &session_plan(2, Some("s1"), None),
    );
    assert_eq!(reserved.results.len(), 2, "the pack still serves");
    // The re-served order is the fused order of the served partition —
    // the sessionless run over the same DB ranks the same chunks the
    // same way.
    let sessionless = run(&store, dir.path(), "routing", &session_plan(2, None, None));
    assert_eq!(served_sections(&reserved), served_sections(&sessionless));
    let reserved_ids = served_chunk_ids(&reserved, &map);
    for id in &reserved_ids {
        assert!(
            store.served_chunk_ids("s1").unwrap().contains(id),
            "the re-served chunk stays recorded"
        );
    }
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
