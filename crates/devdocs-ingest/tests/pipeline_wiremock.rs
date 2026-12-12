//! End-to-end ingest pipeline tests over the live fetch path: the same
//! vertical slice as the fixture-replay tests, but the bytes come from a
//! wiremock server instead of a recorded replay set.
//!
//! docs/implementation/04 §Fixtures: wiremock servers bind `127.0.0.1` on
//! an ephemeral port. The blocklist refuses loopback, so every server in
//! this file runs behind the documented test-double escape hatch
//! ([`FetchGuard::with_loopback_allowed_for_tests`]); production paths
//! never set it, and the guard's own unit tests pin that.

// Tests use unwrap/expect for setup and asserts; a panic fails the test (tracked in #87).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use wiremock::matchers::path;
use wiremock::{Mock, MockServer, ResponseTemplate};

use devdocs_ingest::guard::FetchGuard;
use devdocs_ingest::{IngestError, IngestJob};
use devdocs_model::config::{Config, SourceConfig};
use devdocs_testkit::base_config;

/// The index body: one markdown page. The link is relative, so it joins
/// against the wiremock base URL the index actually came from.
const INDEX: &str = concat!(
    "# Acme\n\n> Acme widgets documentation.\n\n",
    "## Guides\n\n",
    "- [Intro](/intro.md): Start here\n"
);

/// The intro markdown page.
const INTRO: &str = concat!(
    "# Intro\n\nThe Acme SDK ships a client for every runtime.\n\n",
    "## Install\n\nRun the installer.\n"
);

/// The intro page with a rust fenced block, for the symbol-pass tests.
#[cfg(feature = "grammar-rust")]
const INTRO_WITH_CODE: &str = concat!(
    "# Intro\n\nThe Acme SDK ships a client for every runtime.\n\n",
    "## parse_config\n\n",
    "```rust\n",
    "fn parse_config(path: &str) -> Config {\n",
    "    Config::load(path)\n",
    "}\n",
    "```\n"
);

/// A config with the acme source registered at the wiremock index URL.
fn config(index_url: &str) -> Config {
    let mut config = base_config();
    config.sources.insert(
        String::from("acme"),
        SourceConfig {
            kind: Some(String::from("llms_txt")),
            url: Some(index_url.to_owned()),
            license: Some(String::from("MIT")),
            attribution: None,
            expires: None,
            refresh_days: None,
        },
    );
    config
}

/// A guard for the config with the test-double exception on: the wiremock
/// server sits on loopback, which the blocklist otherwise refuses
/// (docs/implementation/04 §Fixtures).
fn test_guard(config: &Config) -> FetchGuard {
    FetchGuard::from_fetch_config(&config.fetch).with_loopback_allowed_for_tests(true)
}

/// A fresh migrated store with its database directory: the directory must
/// outlive the store, so the pair returns together.
fn store() -> (tempfile::TempDir, Arc<devdocs_store::Store>) {
    let db = tempfile::tempdir().unwrap();
    let path = db.path().join("docs.db");
    let store = Arc::new(devdocs_testkit::open_migrated(&path).unwrap());
    (db, store)
}

/// Mounts `path → 200 body` on the server.
async fn mount_ok(server: &MockServer, at: &str, body: &str) {
    Mock::given(path(at))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(server)
        .await;
}

/// Mounts `path → status` on the server.
async fn mount_status(server: &MockServer, at: &str, status: u16) {
    Mock::given(path(at))
        .respond_with(ResponseTemplate::new(status))
        .mount(server)
        .await;
}

/// The wire path runs the whole pipeline over the network: the index and
/// its pages fetch from the wiremock server, the absent llms-full probe
/// reads the 404 as "not there", and the run publishes the page
/// (docs/implementation/07 §llms.txt adapter rule 3).
#[tokio::test]
async fn wire_ingest_fetches_the_index_and_pages_over_the_network() {
    let server = MockServer::start().await;
    mount_ok(&server, "/llms.txt", INDEX).await;
    mount_ok(&server, "/intro.md", INTRO).await;

    let index_url = format!("{}/llms.txt", server.uri());
    let config = config(&index_url);
    let guard = test_guard(&config);
    let (_db, store) = store();

    let index_url = url::Url::parse(&index_url).unwrap();
    let job = IngestJob::new(&config, &guard, None);
    let outcome = job
        .run(Arc::clone(&store), &index_url, "acme", "1.0")
        .await
        .unwrap();

    assert_eq!(outcome.pages, 1, "the page fetched over the wire");
    assert_eq!(
        outcome.events.full_exports, 0,
        "the absent export probe found nothing"
    );
    let hits = store
        .search_fts(&devdocs_store::build_match_query("installer"), 10)
        .unwrap();
    assert!(!hits.is_empty(), "the wire-fetched page is searchable");
}

/// The wire-fetched page publishes chunks whose `page_url` is the linked
/// page's URL while `source_url` stays the index URL
/// (docs/implementation/07 §llms.txt adapter).
#[tokio::test]
async fn wire_ingest_publishes_the_page_url_on_chunks() {
    let server = MockServer::start().await;
    mount_ok(&server, "/llms.txt", INDEX).await;
    mount_ok(&server, "/intro.md", INTRO).await;
    let page_url = format!("{}/intro.md", server.uri());

    let index_url = format!("{}/llms.txt", server.uri());
    let config = config(&index_url);
    let guard = test_guard(&config);
    let (_db, store) = store();

    let index_url = url::Url::parse(&index_url).unwrap();
    let job = IngestJob::new(&config, &guard, None);
    job.run(Arc::clone(&store), &index_url, "acme", "1.0")
        .await
        .unwrap();

    let hits = store
        .search_fts(&devdocs_store::build_match_query("installer"), 10)
        .unwrap();
    assert!(!hits.is_empty(), "the page is searchable");
    assert!(
        hits.iter()
            .all(|hit| hit.page_url.as_deref() == Some(page_url.as_str())),
        "page URL: {:?}",
        hits.iter().map(|h| h.page_url.clone()).collect::<Vec<_>>()
    );
    assert!(
        hits.iter().all(|hit| hit.source_url == index_url.as_str()),
        "source URL: {:?}",
        hits.iter()
            .map(|h| h.source_url.clone())
            .collect::<Vec<_>>()
    );
}

/// The llms-full probe on the wire: when the export exists next to the
/// index it becomes one pre-built document, segmented like any other
/// markdown body (docs/implementation/07 §llms.txt adapter rule 3).
#[tokio::test]
async fn wire_ingest_probes_and_ingests_the_llms_full_export() {
    let server = MockServer::start().await;
    mount_ok(&server, "/llms.txt", INDEX).await;
    mount_ok(&server, "/intro.md", INTRO).await;
    let export = concat!(
        "# Intro\n\nThe Acme SDK ships a client for every runtime.\n\n",
        "# Advanced\n\nPagination follows cursors across pages of widgets.\n"
    );
    mount_ok(&server, "/llms-full.txt", export).await;

    let index_url = format!("{}/llms.txt", server.uri());
    let config = config(&index_url);
    let guard = test_guard(&config);
    let (_db, store) = store();

    let index_url = url::Url::parse(&index_url).unwrap();
    let job = IngestJob::new(&config, &guard, None);
    let outcome = job
        .run(Arc::clone(&store), &index_url, "acme", "1.0")
        .await
        .unwrap();

    assert_eq!(outcome.events.full_exports, 1, "the probe found the export");
    assert_eq!(outcome.pages, 2, "the page and the export both ingest");
}

/// The probe on the wire holds to the fetch contracts: a server error on
/// the export URL is not an expected absence — it fails the run closed
/// (docs/implementation/07 §llms.txt adapter rule 3).
#[tokio::test]
async fn wire_ingest_fails_when_the_llms_full_probe_hits_a_server_error() {
    let server = MockServer::start().await;
    mount_ok(&server, "/llms.txt", INDEX).await;
    mount_ok(&server, "/intro.md", INTRO).await;
    mount_status(&server, "/llms-full.txt", 500).await;

    let index_url = format!("{}/llms.txt", server.uri());
    let config = config(&index_url);
    let guard = test_guard(&config);
    let (_db, store) = store();

    let index_url = url::Url::parse(&index_url).unwrap();
    let job = IngestJob::new(&config, &guard, None);
    let error = job
        .run(Arc::clone(&store), &index_url, "acme", "1.0")
        .await
        .unwrap_err();
    match error {
        IngestError::Guard(devdocs_ingest::GuardError::Http { status, .. }) => {
            assert_eq!(status.as_u16(), 500);
        }
        other => panic!("expected Guard(Http(500)), got {other}"),
    }
}

/// The wire path publishes the symbol pass: a page with a rust fenced
/// block carries its primary symbol on `chunks.symbol`, the `symbols`
/// table holds the extracted rows, and republishing the same generation
/// leaves the symbol row counts unchanged — idempotent
/// (docs/implementation/07 §Normalization pipeline, the symbol pass).
///
/// Gated on the rust grammar: every assertion here is about symbol
/// publication, which only makes sense when the build carries a grammar.
#[cfg(feature = "grammar-rust")]
#[tokio::test]
async fn wire_ingest_publishes_symbols_idempotently() {
    let server = MockServer::start().await;
    mount_ok(&server, "/llms.txt", INDEX).await;
    mount_ok(&server, "/intro.md", INTRO_WITH_CODE).await;

    let index_url = format!("{}/llms.txt", server.uri());
    let config = config(&index_url);
    let guard = test_guard(&config);
    let (_db, store) = store();

    let index_url = url::Url::parse(&index_url).unwrap();
    let job = IngestJob::new(&config, &guard, None);
    job.run(Arc::clone(&store), &index_url, "acme", "1.0")
        .await
        .unwrap();

    // The fence's section names the symbol, so `chunks.symbol` carries it
    // and the FTS hit for the code body exposes it.
    let source_id = store.find_source("acme", "1.0").unwrap().unwrap();
    let hits = store
        .search_fts_source(&devdocs_store::build_match_query("Config"), source_id, 10)
        .unwrap();
    assert!(
        hits.iter()
            .any(|hit| hit.symbol.as_deref() == Some("parse_config")),
        "the fenced chunk carries the primary symbol: {hits:?}"
    );

    // The `symbols` table holds the extracted rows, joined back to the
    // active source with their kind.
    let lookups = store
        .lookup_symbol("parse_config", devdocs_model::SourceId(source_id))
        .unwrap();
    assert_eq!(lookups.len(), 1, "one symbol row for the fenced block");
    assert_eq!(lookups[0].symbol_kind.as_deref(), Some("function"));

    // Republishing the same generation replaces the chunk set; the symbol
    // row counts land unchanged.
    let before = lookups.len();
    job.run(Arc::clone(&store), &index_url, "acme", "1.0")
        .await
        .unwrap();
    let after = store
        .lookup_symbol("parse_config", devdocs_model::SourceId(source_id))
        .unwrap();
    assert_eq!(
        after.len(),
        before,
        "republish leaves symbol rows unchanged"
    );
}

#[tokio::test]
async fn sync_revalidates_index_checks_linked_pages_and_keeps_old_generation_on_failure() {
    use wiremock::matchers::header;

    let server = MockServer::start().await;
    Mock::given(path("/llms.txt"))
        .and(header("if-none-match", "\"index-v1\""))
        .respond_with(ResponseTemplate::new(304))
        .expect(3)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(path("/llms.txt"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("ETag", "\"index-v1\"")
                .set_body_string(INDEX),
        )
        .mount(&server)
        .await;
    let page = Mock::given(path("/intro.md"))
        .respond_with(ResponseTemplate::new(200).set_body_string(INTRO))
        .mount_as_scoped(&server)
        .await;
    let index_url = url::Url::parse(&format!("{}/llms.txt", server.uri())).unwrap();
    let config = config(index_url.as_str());
    let guard = test_guard(&config);
    let (_db, store) = store();
    let job = IngestJob::new(&config, &guard, None);
    job.run(Arc::clone(&store), &index_url, "acme", "1.0")
        .await
        .unwrap();
    let unchanged = job
        .clone()
        .with_sync()
        .run(Arc::clone(&store), &index_url, "acme", "1.0")
        .await
        .unwrap();
    assert_eq!(unchanged.events.not_modified_responses, 1);
    assert_eq!(unchanged.events.unchanged_sources, 1);

    drop(page);
    let changed = Mock::given(path("/intro.md"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string("# Intro\n\nPlatypuses use this SDK.\n"),
        )
        .mount_as_scoped(&server)
        .await;
    let updated = job
        .clone()
        .with_sync()
        .run(Arc::clone(&store), &index_url, "acme", "1.0")
        .await
        .unwrap();
    assert_eq!(updated.events.not_modified_responses, 1);
    assert_eq!(updated.events.unchanged_sources, 0);
    assert_ne!(
        store
            .search_fts(&devdocs_store::build_match_query("platypuses"), 10)
            .unwrap()
            .len(),
        0
    );

    drop(changed);
    mount_status(&server, "/intro.md", 500).await;
    assert!(
        job.with_sync()
            .run(Arc::clone(&store), &index_url, "acme", "1.0")
            .await
            .is_err()
    );
    assert_ne!(
        store
            .search_fts(&devdocs_store::build_match_query("platypuses"), 10)
            .unwrap()
            .len(),
        0
    );
}

/// Mounts a query-keyed `/llms.txt` endpoint that serves `200` with `etag`
/// initially and expects one conditional `304` revalidation with that `etag`.
async fn mount_etag_query_index(server: &MockServer, query: &str, etag: &str) {
    use wiremock::matchers::{header, query_param};

    Mock::given(path("/llms.txt"))
        .and(query_param("key", query))
        .and(header("if-none-match", etag))
        .respond_with(ResponseTemplate::new(304))
        .expect(1)
        .with_priority(1)
        .mount(server)
        .await;
    Mock::given(path("/llms.txt"))
        .and(query_param("key", query))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("ETag", etag)
                .set_body_string(INDEX),
        )
        .mount(server)
        .await;
}

/// Builds a two-page replay fixture for `index_url` (with optional `ETag`)
/// and `intro_url`.
fn build_replay_fixture(
    index_url: &url::Url,
    intro_url: &url::Url,
    index_etag: Option<&str>,
) -> (tempfile::TempDir, devdocs_ingest::fixture::FixtureSet) {
    let recorder = devdocs_ingest::Recorder::new();
    recorder.record_with_etag(index_url, index_url, 200, &[], INDEX, index_etag);
    recorder.record_with_etag(intro_url, intro_url, 200, &[], INTRO, None);
    let dir = tempfile::tempdir().unwrap();
    recorder.write(dir.path()).unwrap();
    let fixture = devdocs_ingest::fixture::FixtureSet::load(dir.path()).unwrap();
    (dir, fixture)
}

#[tokio::test]
async fn sync_revalidates_distinct_query_sources_with_their_own_etags() {
    let server = MockServer::start().await;
    for (query, etag) in [("private-one", "\"first\""), ("private-two", "\"second\"")] {
        mount_etag_query_index(&server, query, etag).await;
    }
    mount_ok(&server, "/intro.md", INTRO).await;
    let (_db, store) = store();
    let [first, second] = ["private-one", "private-two"]
        .map(|query| url::Url::parse(&format!("{}/llms.txt?key={query}", server.uri())).unwrap());
    let mut config = config(first.as_str());
    config.sources.insert(
        String::from("beta"),
        SourceConfig {
            url: Some(second.to_string()),
            ..config.sources["acme"].clone()
        },
    );
    let guard = test_guard(&config);
    let job = IngestJob::new(&config, &guard, None);
    let sources = [("acme", &first), ("beta", &second)];
    for (name, url) in sources {
        job.clone()
            .run(Arc::clone(&store), url, name, "1.0")
            .await
            .unwrap();
    }
    for (name, url) in sources {
        let result = job
            .clone()
            .with_sync()
            .run(Arc::clone(&store), url, name, "1.0")
            .await
            .unwrap();
        assert_eq!(result.events.not_modified_responses, 1);
    }
}

#[tokio::test]
async fn replay_ignores_invalid_etag_and_subsequent_sync_sends_unconditional_request() {
    let server = MockServer::start().await;
    mount_ok(&server, "/llms.txt", INDEX).await;
    mount_ok(&server, "/intro.md", INTRO).await;

    let index_url = url::Url::parse(&format!("{}/llms.txt", server.uri())).unwrap();
    let intro_url = url::Url::parse(&format!("{}/intro.md", server.uri())).unwrap();
    let (_fixture_dir, fixture) =
        build_replay_fixture(&index_url, &intro_url, Some("\"bad\netag\""));

    let db = tempfile::tempdir().unwrap();
    let db_path = db.path().join("docs.db");
    let store = Arc::new(devdocs_testkit::open_migrated(&db_path).unwrap());
    let config = config(index_url.as_str());
    let guard = test_guard(&config);

    IngestJob::new(&config, &guard, Some(&fixture))
        .run(Arc::clone(&store), &index_url, "acme", "1.0")
        .await
        .unwrap();
    devdocs_testkit::open_migrated_and(&db_path, |conn| {
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM sync_etags", [], |r| r.get(0))?;
        assert_eq!(count, 0);
        Ok(())
    })
    .unwrap();

    let result = IngestJob::new(&config, &guard, None)
        .with_sync()
        .run(Arc::clone(&store), &index_url, "acme", "1.0")
        .await
        .unwrap();
    assert_eq!(result.events.not_modified_responses, 0);

    let requests = server.received_requests().await.unwrap();
    let index_req = requests
        .iter()
        .find(|req| req.url.path() == "/llms.txt")
        .expect("sync should request /llms.txt");
    assert!(
        !index_req.headers.contains_key("if-none-match"),
        "invalid fixture etag must not be sent as If-None-Match"
    );
}

#[tokio::test]
async fn sync_reports_license_status_observed_after_fetch_change() {
    struct TransitionOnFetch {
        store: Arc<devdocs_store::Store>,
        to: devdocs_model::LicenseStatus,
        body: &'static str,
    }

    impl wiremock::Respond for TransitionOnFetch {
        fn respond(&self, _request: &wiremock::Request) -> ResponseTemplate {
            self.store
                .transition_license("acme", self.to, "op", None, None)
                .unwrap();
            ResponseTemplate::new(200).set_body_string(self.body)
        }
    }

    let server = MockServer::start().await;
    mount_ok(&server, "/llms.txt", INDEX).await;
    let initial = Mock::given(path("/intro.md"))
        .respond_with(ResponseTemplate::new(200).set_body_string(INTRO))
        .mount_as_scoped(&server)
        .await;

    let index_url = url::Url::parse(&format!("{}/llms.txt", server.uri())).unwrap();
    let config = config(index_url.as_str());
    let guard = test_guard(&config);
    let (_db, store) = store();
    let job = IngestJob::new(&config, &guard, None);
    let first = job
        .run(Arc::clone(&store), &index_url, "acme", "1.0")
        .await
        .unwrap();
    assert_eq!(
        first.license_status,
        devdocs_model::LicenseStatus::ApprovedIndex
    );

    // Unchanged corpus: transition happens mid-fetch, after `grant` was read.
    drop(initial);
    let unchanged_hook = Mock::given(path("/intro.md"))
        .respond_with(TransitionOnFetch {
            store: Arc::clone(&store),
            to: devdocs_model::LicenseStatus::ApprovedEmbed,
            body: INTRO,
        })
        .mount_as_scoped(&server)
        .await;
    let unchanged = job
        .clone()
        .with_sync()
        .run(Arc::clone(&store), &index_url, "acme", "1.0")
        .await
        .unwrap();
    assert_eq!(unchanged.events.unchanged_sources, 1);
    assert_eq!(
        unchanged.license_status,
        devdocs_model::LicenseStatus::ApprovedEmbed
    );

    // Changed corpus: transition happens mid-fetch before publish commits.
    drop(unchanged_hook);
    let _changed_hook = Mock::given(path("/intro.md"))
        .respond_with(TransitionOnFetch {
            store: Arc::clone(&store),
            to: devdocs_model::LicenseStatus::ApprovedCache,
            body: "# Intro\n\nUpdated body during fetch.\n",
        })
        .mount_as_scoped(&server)
        .await;
    let changed = job
        .with_sync()
        .run(Arc::clone(&store), &index_url, "acme", "1.0")
        .await
        .unwrap();
    assert_eq!(changed.events.unchanged_sources, 0);
    assert_eq!(
        changed.license_status,
        devdocs_model::LicenseStatus::ApprovedCache
    );
}
