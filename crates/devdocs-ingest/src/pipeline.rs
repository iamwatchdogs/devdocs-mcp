//! The M3a ingest pipeline: license gate → fetch → parse → segment →
//! publish.
//!
//! The slice ingests an llms.txt index plus its linked markdown pages
//! (`.md` paths); non-markdown links are skipped with a warning and a
//! count. Any guard error fails the whole run closed before publish. The
//! total ingest wall time caps at 600 s (docs/implementation/09 invariant
//! 7) and bounds the fetch-and-segment work only: the publish runs after
//! the cap, so a timed-out run reports the publish's own result and the
//! store state never diverges from the reported outcome. A run that never
//! reaches publish leaves the store untouched.
//!
//! The git entry point ([`IngestJob::run_git`]) runs the same gate and the
//! same dedup → chrome → segment → publish second half over the git
//! adapter's docs walk (docs/implementation/07 §Git adapter).

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use devdocs_model::config::Config;
use devdocs_model::source::{LicenseStatus, SourceKind, SourceRecord};
use devdocs_store::{NewChunk, Store};
use time::OffsetDateTime;
use url::Url;

use crate::chrome::PageDocument;
use crate::error::IngestError;
use crate::events::IngestEvents;
use crate::fixture::{FixtureSet, RecordedResponse};
use crate::guard::FetchGuard;
use crate::llms_txt::parse_llms_txt;
use crate::record::Recorder;
use crate::relations::PageRelations;
use crate::segment::Segmenter;
use crate::symbols::ExtractedSymbol;

impl From<&ExtractedSymbol> for devdocs_store::Symbol {
    fn from(sym: &ExtractedSymbol) -> Self {
        Self {
            name: sym.name.clone(),
            kind: sym.kind.clone(),
        }
    }
}

/// Converts extracted symbols into the store's symbol rows, name and kind
/// carried over (docs/implementation/07 §Normalization pipeline, the
/// symbol pass).
fn store_symbols(symbols: &[ExtractedSymbol]) -> Vec<devdocs_store::Symbol> {
    symbols.iter().map(devdocs_store::Symbol::from).collect()
}

/// The head of the redaction marker the page-level redaction pass writes
/// (docs/implementation/07 §Normalization pipeline, the redaction pass).
/// The event counter reads the marker-count difference a page's redaction
/// added; no detection pattern matches inside a marker, so pre-existing
/// literal `[REDACTED:` text cancels out of the difference.
const REDACTED_MARKER: &str = "[REDACTED:";

/// Builds a chunk's symbol rows plus its primary symbol: the declared
/// symbol whose name the contextual header names, else the first declared
/// one (docs/implementation/07 §Normalization pipeline, the symbol pass).
fn chunk_symbols(
    header: &str,
    symbols: &[ExtractedSymbol],
) -> (Vec<devdocs_store::Symbol>, Option<devdocs_store::Symbol>) {
    (
        store_symbols(symbols),
        symbols
            .iter()
            .find(|sym| header_names_symbol(header, &sym.name))
            .or_else(|| symbols.first())
            .map(devdocs_store::Symbol::from),
    )
}

/// The total ingest wall-time cap (docs/implementation/09 invariant 7: "by
/// config"; the config key lands with the M6 network work, the cap holds
/// from M3a).
pub const TOTAL_INGEST_CAP: Duration = Duration::from_secs(600);

/// What one ingest run produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestOutcome {
    /// The library name from the registry entry.
    pub library: String,
    /// The version the run pinned.
    pub version: String,
    /// The index URL.
    pub origin_url: String,
    /// The commit the git adapter published (`rev-parse HEAD`); `None`
    /// for the llms.txt path.
    pub commit_sha: Option<String>,
    /// The license stage the run published under.
    pub license_status: LicenseStatus,
    /// Markdown pages ingested.
    pub pages: usize,
    /// Links skipped because they were not markdown pages.
    pub skipped_pages: usize,
    /// Chunks published for the source.
    pub chunks: usize,
    /// The ingest event report: what the run skipped, dropped, and detoured
    /// (docs/implementation/07 §Normalization pipeline).
    pub events: IngestEvents,
}

/// The pin a git source clones: a tag name or a 40-hex commit SHA. Its
/// own type so the pin cannot transpose with the adjacent `version`
/// label in [`IngestJob::run_git`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitPin(pub String);

impl From<&str> for GitPin {
    fn from(pin: &str) -> Self {
        Self(pin.to_owned())
    }
}

/// One ingest run: the resolved config, the guard, the optional fixture
/// replay set, the optional live-response recorder, the git entry point's
/// extra per-command config, and the git fixture replay directory.
#[derive(Clone)]
pub struct IngestJob<'a> {
    config: &'a Config,
    guard: &'a FetchGuard,
    fixture: Option<&'a FixtureSet>,
    recorder: Option<&'a Recorder>,
    extra_git_config: Vec<String>,
    git_fixture: Option<&'a std::path::Path>,
    sync: bool,
    sync_context: Option<std::sync::Arc<std::sync::Mutex<SyncContext>>>,
}

impl std::fmt::Debug for IngestJob<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IngestJob")
            .field("fixture", &self.fixture.is_some())
            .field("recorder", &self.recorder.is_some())
            .finish_non_exhaustive()
    }
}

impl<'a> IngestJob<'a> {
    /// Assembles one run.
    #[must_use]
    pub fn new(config: &'a Config, guard: &'a FetchGuard, fixture: Option<&'a FixtureSet>) -> Self {
        Self {
            config,
            guard,
            fixture,
            recorder: None,
            extra_git_config: Vec::new(),
            git_fixture: None,
            sync: false,
            sync_context: None,
        }
    }

    /// Enables refresh checks and skips an unchanged corpus.
    #[must_use]
    pub fn with_sync(mut self) -> Self {
        self.sync = true;
        self
    }

    /// Replays the git entry point from a committed fixture directory
    /// instead of cloning (docs/implementation/07 §Git adapter, fixture
    /// replay). The replay skips the plan/clone/network stages entirely
    /// and publishes the fixture's recorded commit SHA.
    #[must_use]
    pub fn with_git_fixture(mut self, dir: &'a std::path::Path) -> Self {
        self.git_fixture = Some(dir);
        self
    }

    /// Records every successful guard response the llms.txt entry fetches
    /// into `recorder` ([`crate::record::Recorder`]), for a run the
    /// caller later writes out as a replay fixture. The replay set and
    /// the recorder are exclusive by construction at the CLI edge; both
    /// set, the run replays and records nothing.
    #[must_use]
    pub fn with_recorder(mut self, recorder: &'a Recorder) -> Self {
        self.recorder = Some(recorder);
        self
    }

    /// Adds per-command `-c key=value` git config for the git entry point
    /// ([`IngestJob::run_git`]). The seam exists for tests that must pin a
    /// git protocol version (for example `protocol.version=0` to exercise
    /// the commit-pin fallback); production callers leave it empty.
    #[must_use]
    pub fn with_extra_git_config(mut self, extra: &[String]) -> Self {
        self.extra_git_config = extra.to_vec();
        self
    }

    /// Runs the pipeline: gate, fetch index, parse, fetch pages, segment,
    /// publish. The license gate ([`crate::license::gate_fetch`]) consults
    /// the store — the authoritative license state — before any fetch.
    ///
    /// The total cap bounds the fetch-and-segment work only. The publish
    /// runs after the cap: once the transaction starts, the run reports the
    /// publish's own result, so the store state and the reported outcome
    /// never diverge (docs/implementation/09 invariant 7).
    ///
    /// # Errors
    /// [`IngestError`] when any stage fails; the store stays untouched on
    /// any failure.
    pub async fn run(
        &self,
        store: std::sync::Arc<Store>,
        index_url: &Url,
        library: &str,
        version: &str,
    ) -> Result<IngestOutcome, IngestError> {
        let grant = self.gate(&store, index_url, library)?;
        let identity = source_record(
            index_url,
            library,
            version,
            SourceKind::LlmsTxt,
            None,
            &grant,
        );
        let (previous, generation) = if self.sync {
            load_sync_state(&store, &identity).await?
        } else {
            (None, None)
        };
        let context = std::sync::Arc::new(std::sync::Mutex::new(SyncContext {
            root: index_url.to_string(),
            previous_etag: previous.as_ref().and_then(|m| m.root_etag.clone()),
            ..SyncContext::default()
        }));
        let mut job = self.clone();
        job.sync_context = Some(context.clone());
        let deadline = tokio::time::Instant::now() + TOTAL_INGEST_CAP;
        let prepared =
            tokio::time::timeout_at(deadline, job.prepare(index_url, library, version, &grant))
                .await
                .map_err(|_| IngestError::TotalTimeout {
                    seconds: TOTAL_INGEST_CAP.as_secs(),
                })??;
        let context = context
            .lock()
            .map_err(|e| IngestError::Join(e.to_string()))?
            .clone();
        self.finish(
            store,
            prepared,
            FinishArgs {
                origin_url: index_url,
                library,
                version,
                grant: &grant,
                previous,
                context,
                generation,
                deadline,
            },
        )
        .await
    }

    /// Runs the git pipeline: gate, plan, clone and check the pin out,
    /// walk the docs, segment, publish
    /// (docs/implementation/07 §Git adapter). With
    /// [`IngestJob::with_git_fixture`], the plan and clone are skipped and
    /// the fixture's materialized tree replays instead, publishing the
    /// fixture's recorded commit SHA. The license gate is the same
    /// deny-by-default gate the llms.txt entry runs — the registry entry
    /// must match `repo_url` exactly — and the published library identity
    /// is the registry name, as in [`IngestJob::run`].
    ///
    /// The whole adapter — plan, clone, checkout, docs walk — is blocking
    /// subprocess and filesystem work, so it runs inside one
    /// `spawn_blocking`, the same executor-free contract rusqlite and CPU
    /// work follow. The total cap bounds the plan-fetch-segment work only;
    /// the publish runs after the cap, exactly as in [`IngestJob::run`].
    ///
    /// # Errors
    /// [`IngestError`] when any stage fails; the store stays untouched on
    /// any failure.
    pub async fn run_git(
        &self,
        store: std::sync::Arc<Store>,
        repo_url: &Url,
        library: &str,
        version: &str,
        pin: GitPin,
        data_root: &std::path::Path,
    ) -> Result<IngestOutcome, IngestError> {
        let grant = self.gate(&store, repo_url, library)?;
        // A commit pin publishes the pin lowercased as its version label —
        // the same case-insensitive, normalized-lowercase rule the plan
        // applies to the fetch — so the same commit added with different
        // casing publishes one version (docs/implementation/07 §Git
        // adapter). Tag pins keep their exact casing.
        let label = if crate::git::is_commit_sha(&pin.0) {
            pin.0.to_ascii_lowercase()
        } else {
            version.to_owned()
        };
        let identity = source_record(repo_url, library, &label, SourceKind::Git, None, &grant);
        let (previous, generation) = if self.sync {
            load_sync_state(&store, &identity).await?
        } else {
            (None, None)
        };
        let deadline = tokio::time::Instant::now() + TOTAL_INGEST_CAP;
        let prepared = tokio::time::timeout_at(
            deadline,
            self.prepare_git(repo_url, library, &label, &pin.0, data_root, &grant),
        )
        .await
        .map_err(|_| IngestError::TotalTimeout {
            seconds: TOTAL_INGEST_CAP.as_secs(),
        })??;
        self.finish(
            store,
            prepared,
            FinishArgs {
                origin_url: repo_url,
                library,
                version: &label,
                grant: &grant,
                previous,
                context: SyncContext::default(),
                generation,
                deadline,
            },
        )
        .await
    }

    /// The license gate both entry points run: the deny-by-default fetch
    /// gate over the store's authoritative license state, then the
    /// registry-name check — the published library identity is the registry
    /// entry, so a caller that passes another name would publish approved
    /// content under an arbitrary name, and the run refuses instead
    /// (docs/implementation/07 §License gate).
    fn gate(
        &self,
        store: &Store,
        origin_url: &Url,
        library: &str,
    ) -> Result<crate::license::LicenseGrant, IngestError> {
        let grant = crate::license::gate_fetch(store, self.config, origin_url)?;
        if library != grant.name {
            return Err(IngestError::LicenseNameMismatch {
                expected: grant.name.clone(),
                actual: library.to_owned(),
            });
        }
        Ok(grant)
    }

    /// Plans, clones, and walks one git source inside the total-cap
    /// timeout: the plan pins the URL as the single source of truth, the
    /// fetch echoes the same URL back (a mismatch fails as
    /// `GIT_URL_MISMATCH`), and the walk output joins the same
    /// dedup/chrome/segment corpus path the llms.txt corpus takes. With a
    /// fixture replay set ([`IngestJob::with_git_fixture`]), the plan and
    /// clone are skipped entirely and the run walks the fixture's
    /// materialized tree instead
    /// (docs/implementation/07 §Git adapter, fixture replay). Publishes
    /// nothing.
    async fn prepare_git(
        &self,
        repo_url: &Url,
        library: &str,
        version: &str,
        pin: &str,
        data_root: &std::path::Path,
        grant: &crate::license::LicenseGrant,
    ) -> Result<Prepared, IngestError> {
        let url = repo_url.as_str().to_owned();
        let pin = pin.to_owned();
        let data_root = data_root.to_path_buf();
        let extensions = self.config.ingest.git_extensions.clone();
        let extra_config = self.extra_git_config.clone();
        // The blocking closure is `'static`: the borrowed fixture dir
        // clones to an owned path, the way the other captures clone.
        let git_fixture = self.git_fixture.map(std::path::Path::to_path_buf);
        let fetched = tokio::task::spawn_blocking(move || {
            if let Some(fixture_dir) = git_fixture.as_deref() {
                let fetched = crate::git::replay(fixture_dir, &extensions)?;
                // A commit pin names the exact commit to publish: a fixture
                // recorded from another commit must not publish under this
                // pin's version label. Tag pins keep the recorded SHA as
                // the intended provenance (docs/implementation/07 §Git
                // adapter, fixture replay).
                if crate::git::is_commit_sha(&pin) && fetched.commit_sha != pin.to_ascii_lowercase()
                {
                    return Err(IngestError::Fixture {
                        path: fixture_dir.join("commit-sha").display().to_string(),
                        message: format!(
                            "recorded commit SHA {} does not match the requested pin {}",
                            fetched.commit_sha,
                            pin.to_ascii_lowercase()
                        ),
                    });
                }
                return Ok(fetched);
            }
            let git_plan = crate::git::plan(&url, &pin, &data_root)?;
            let extra: Vec<&str> = extra_config.iter().map(String::as_str).collect();
            git_plan.fetch_with(&url, &extensions, &extra)
        })
        .await
        .map_err(|join| IngestError::Join(join.to_string()))??;

        let mut run = RunState::default();
        run.events.sha_fetch_fallbacks = usize::from(fetched.fallback_used);
        if fetched.skipped_non_utf8 > 0 {
            tracing::warn!(
                count = fetched.skipped_non_utf8,
                "git docs walk skipped files that are not valid UTF-8"
            );
        }
        let docs = fetched.docs;

        let record = SourceRecord {
            id: devdocs_model::SourceId(0),
            library: library.to_owned(),
            version: version.to_owned(),
            kind: SourceKind::Git,
            origin_url: repo_url.clone(),
            commit_sha: Some(fetched.commit_sha),
            license: grant.license.clone(),
            license_status: grant.status,
            license_expires_at: grant.expires.map(|date| date.to_string()),
            fetched_at: OffsetDateTime::now_utc(),
        };
        Ok(Prepared { record, docs, run })
    }

    /// Fetches and parses one llms.txt index into a scope for its
    /// directory: the join base is the URL the response actually came from,
    /// and the covered subtree is its directory.
    async fn load_scope(&self, index_url: &Url) -> Result<Scope, IngestError> {
        let (body, base, _) = self.fetch(index_url).await?;
        let index = parse_llms_txt(&body, index_url.as_str())?;
        Ok(Scope {
            index_url: index_url.clone(),
            join_base: base.clone(),
            dir: directory_url(&base),
            index,
        })
    }

    /// Probes one URL: absence is an expected outcome, not a failure — a
    /// 404 or 410 on the wire, a missing replay response, or a non-UTF-8
    /// body all read as "not there" (docs/implementation/07 §llms.txt
    /// adapter rule 3: detection is a probe, not an assumption). The guard
    /// policy still applies, every other fetch error fails the run, and a
    /// recorded response holds to the same replay contracts as the fetch
    /// path.
    async fn probe(&self, url: &Url) -> Result<Option<String>, IngestError> {
        self.guard.check(url)?;
        if let Some(fixture) = self.fixture {
            return match fixture.serve(url) {
                Some(recorded) => self
                    .replay_body(url, recorded)
                    .map(|body| (!is_html_body(&body)).then_some(body)),
                None => Ok(None),
            };
        }
        match self.guard.get_with_link_headers(url).await {
            Ok((bytes, final_url, link_headers, status)) => {
                let body = String::from_utf8(bytes.to_vec())
                    .ok()
                    .filter(|body| !is_html_body(body));
                if let (Some(recorder), Some(body)) = (self.recorder, body.as_deref()) {
                    recorder.record(url, &final_url, status.as_u16(), &link_headers, body);
                }
                Ok(body)
            }
            Err(crate::guard::GuardError::Http { status, .. })
                if matches!(status.as_u16(), 404 | 410) =>
            {
                tracing::debug!(status = status.as_u16(), %url, "probe found nothing");
                Ok(None)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Walks the scope queue breadth-first and buffers every governed page
    /// and every found export into `docs`
    /// (docs/implementation/07 §llms.txt adapter rule 4). A FIFO queue is
    /// breadth-first — the root scope drains before the subpath scopes it
    /// discovered, so the most specific llms.txt governs every page it
    /// covers. A page a queued deeper scope covers and lists itself defers
    /// to that scope's turn, so the deeper listing — with its own relation
    /// hints — is what ingests; a page already buffered through a shallower
    /// listing is re-fetched there and its deeper listing replaces the
    /// buffered document in place.
    async fn walk_scopes(
        &self,
        root: Scope,
        docs: &mut Vec<PageDocument>,
        seen: &mut HashMap<String, usize>,
        run: &mut RunState,
    ) -> Result<(), IngestError> {
        let mut scopes: Vec<Scope> = Vec::new();
        let mut pending: std::collections::VecDeque<Scope> = std::collections::VecDeque::new();
        let mut scope_urls: HashSet<String> = HashSet::new();
        scope_urls.insert(root.index_url.to_string());
        pending.push_back(root);
        while let Some(scope) = pending.pop_front() {
            let scope_index = scopes.len();
            scopes.push(scope);
            let scope = &scopes[scope_index];

            // (a) Subpath discovery: a link naming an llms.txt opens a
            // deeper scope for its subtree.
            for link in scope.index.links() {
                let link_url = resolve_link(scope, link.url())?;
                if is_index_url(&link_url) {
                    self.queue_sub_scope(&link_url, &mut pending, &mut scope_urls, run)
                        .await?;
                }
            }

            // (b) The scope's pages. A page a queued deeper scope covers
            // and lists itself defers to that scope's turn — the deeper
            // listing wins, with its own relation hints
            // (docs/implementation/07 §llms.txt adapter rule 4).
            for link in scope.index.links() {
                let link_url = resolve_link(scope, link.url())?;
                if is_index_url(&link_url) {
                    continue;
                }
                if !is_page_url(&link_url) {
                    tracing::warn!("skipping non-markdown link {}", link_url);
                    run.events.skipped_pages += 1;
                    continue;
                }
                if most_specific_scope(&scopes, &link_url) != Some(scope_index)
                    || deferred_to_queued(&pending, &link_url)
                {
                    continue;
                }
                let described = self.ingest_link(link_url, link, docs, seen, run).await?;
                // A `rel="describedby"` response names the index that
                // covers the page; an unseen one joins the queue
                // (docs/implementation/07 §llms.txt adapter rule 2).
                if let Some(described) = described {
                    self.queue_sub_scope(&described, &mut pending, &mut scope_urls, run)
                        .await?;
                }
            }

            // (c) The llms-full probe (docs/implementation/07 §llms.txt
            // adapter rule 3).
            self.probe_llms_full(scope, docs, run).await?;
        }
        Ok(())
    }

    /// Queues an unseen index scope for the walk, counting it as a subpath
    /// index. A scope already queued or walked does not re-enter: one
    /// scope URL enters the queue at most once.
    async fn queue_sub_scope(
        &self,
        index_url: &Url,
        pending: &mut std::collections::VecDeque<Scope>,
        scope_urls: &mut HashSet<String>,
        run: &mut RunState,
    ) -> Result<(), IngestError> {
        if !scope_urls.insert(index_url.to_string()) {
            return Ok(());
        }
        run.events.subpath_indexes += 1;
        let sub = self.load_scope(index_url).await?;
        pending.push_back(sub);
        Ok(())
    }

    /// Probes the scope's `llms-full.txt` export
    /// (docs/implementation/07 §llms.txt adapter rule 3). When present,
    /// the export is one pre-built document and is buffered like any other
    /// markdown body.
    async fn probe_llms_full(
        &self,
        scope: &Scope,
        docs: &mut Vec<PageDocument>,
        run: &mut RunState,
    ) -> Result<(), IngestError> {
        let export_url = resolve_link(scope, "llms-full.txt")?;
        if let Some(body) = self.probe(&export_url).await? {
            tracing::info!(export = %export_url, "ingesting the llms-full export");
            docs.push(PageDocument {
                path: export_url.to_string(),
                body,
                page_url: Some(export_url.to_string()),
            });
            run.events.full_exports += 1;
        }
        Ok(())
    }

    /// The fetch-and-segment phase, inside the total-cap timeout: load the
    /// root scope, walk the scopes breadth-first, fetch every governed
    /// page, and buffer the corpus. Publishes nothing.
    async fn prepare(
        &self,
        index_url: &Url,
        library: &str,
        version: &str,
        grant: &crate::license::LicenseGrant,
    ) -> Result<Prepared, IngestError> {
        // Relative links resolve against the URL the index actually came
        // from: a redirect can move it to another directory, and the
        // pre-redirect URL would join every link to the wrong base.
        let root = self.load_scope(index_url).await?;
        let mut run = RunState::default();
        let mut docs: Vec<PageDocument> = Vec::new();
        let mut seen: HashMap<String, usize> = HashMap::new();
        self.walk_scopes(root, &mut docs, &mut seen, &mut run)
            .await?;

        let record = SourceRecord {
            id: devdocs_model::SourceId(0),
            library: library.to_owned(),
            version: version.to_owned(),
            kind: SourceKind::LlmsTxt,
            origin_url: index_url.clone(),
            commit_sha: None,
            license: grant.license.clone(),
            license_status: grant.status,
            license_expires_at: grant.expires.map(|date| date.to_string()),
            fetched_at: OffsetDateTime::now_utc(),
        };
        Ok(Prepared { record, docs, run })
    }

    /// The shared second half of both entry points
    /// (docs/implementation/07 §Normalization pipeline): dedup, the chrome
    /// strip, and segmentation over the buffered corpus, all off the async
    /// path — comrak parsing and hashing are CPU work, so the strip runs
    /// in one `spawn_blocking` and each page's segmentation in another.
    /// A corpus that segments to zero chunks — no ingestable pages at all,
    /// or only heading-only ones — must not publish an empty generation
    /// over the active one (docs/implementation/07 §Atomic publish), so
    /// the phase fails with `NoIngestablePages` against `origin_url`.
    async fn segment_corpus(
        &self,
        docs: Vec<PageDocument>,
        library: &str,
        version: &str,
        mut run: RunState,
        origin_url: &str,
    ) -> Result<RunState, IngestError> {
        // Dedup first, so a duplicate page cannot skew the chrome
        // frequency counts; then the chrome strip. The ANSI pre-stage and
        // the redaction pass run before both, in that order: the dedup
        // hash, the chrome counts, and every token count, heading title,
        // fence body, and symbol extraction downstream compute on clean,
        // redacted text (docs/implementation/07 §Normalization pipeline,
        // the ANSI pre-stage and the redaction pass).
        let (dedup_dropped, chrome_report, docs, redactions) =
            tokio::task::spawn_blocking(move || {
                let mut docs = docs;
                for doc in &mut docs {
                    doc.body = crate::text::strip_ansi(&doc.body);
                }
                let mut redactions = 0usize;
                for doc in &mut docs {
                    let redacted = devdocs_model::redaction::redact(&doc.body);
                    redactions += redacted
                        .matches(REDACTED_MARKER)
                        .count()
                        .saturating_sub(doc.body.matches(REDACTED_MARKER).count());
                    doc.body = redacted;
                }
                let dropped = dedup_pages(&mut docs);
                let report = crate::chrome::strip_chrome(&mut docs);
                (dropped, report, docs, redactions)
            })
            .await
            .map_err(|join| IngestError::Join(join.to_string()))?;
        run.events.dedup_dropped_pages = dedup_dropped;
        run.events.chrome_pattern_drops = chrome_report.pattern_drops;
        run.events.chrome_drops = chrome_report.frequency_drops;
        run.events.redactions = redactions;

        // Segment every stripped document (docs/implementation/07
        // §Segmentation algorithm), one spawn_blocking per page.
        let segmenter = Segmenter::new()?;
        Self::segment_docs(&segmenter, library, version, &docs, &mut run).await?;

        if run.new_chunks.is_empty() {
            return Err(IngestError::NoIngestablePages {
                index: origin_url.to_owned(),
            });
        }
        Ok(run)
    }

    /// Segments every stripped document into `run`, one `spawn_blocking` per
    /// page (docs/implementation/07 §Segmentation algorithm).
    async fn segment_docs(
        segmenter: &Segmenter,
        library: &str,
        version: &str,
        docs: &[PageDocument],
        run: &mut RunState,
    ) -> Result<(), IngestError> {
        for doc in docs {
            let (chunks, stats, seeds) =
                segment_page(segmenter, library, version, doc.body.clone()).await?;
            run.events.skipped_blocks += stats.skipped_blocks;
            run.events.unknown_fence_languages += stats.unknown_fence_languages;
            run.events.unsupported_fence_languages += stats.unsupported_fence_languages;
            // The page-level oversized-comment scan
            // (docs/implementation/07 §Injection filter): segmentation
            // splits a standalone block over the token target, so a comment
            // whose interior exceeds 2000 characters almost never fits one
            // chunk and the per-chunk comment rule rarely fires. The page
            // text is scanned once and every chunk whose byte range
            // intersects an oversized comment span carries the
            // `hidden_text` quarantine rule; fenced comments are exempt.
            let (_, _, fenced_ranges) = crate::filter::scan(&doc.body);
            let hidden_spans = crate::filter::oversized_comment_spans(&doc.body, &fenced_ranges);
            for (chunk, seed) in chunks.into_iter().zip(seeds) {
                let (symbols, symbol) = chunk_symbols(&chunk.header, &chunk.symbols);
                // The injection filter scores the chunk's text and fills
                // the flags. The header and body scan separately: the
                // header's breadcrumb carries raw heading text, and a
                // `-->` or unclosed `<!--` in it would flip the body's
                // seeded comment state and shelter body directives behind
                // a synthetic fence. The seed carries the page's comment
                // state across the chunk boundary; the recall-first
                // rationale lives in docs/implementation/07 §Injection
                // filter.
                let header_report = crate::filter::run_with_state(&chunk.header, false);
                let mut report = crate::filter::run_with_state(&chunk.body, seed);
                for rule in header_report.quarantine_rules {
                    if !report.quarantine_rules.contains(&rule) {
                        report.quarantine_rules.push(rule);
                    }
                }
                for rule in header_report.review_rules {
                    if !report.review_rules.contains(&rule) {
                        report.review_rules.push(rule);
                    }
                }
                report.code_caution |= header_report.code_caution;
                if hidden_spans.iter().any(|span| {
                    chunk.page_range.start < span.end && span.start < chunk.page_range.end
                }) && !report.quarantine_rules.contains(&"hidden_text")
                {
                    report.quarantine_rules.push("hidden_text");
                }
                let quarantined = !report.quarantine_rules.is_empty();
                let review_flagged = !report.review_rules.is_empty();
                run.events.quarantined_chunks += usize::from(quarantined);
                run.events.review_flagged_chunks += usize::from(review_flagged);
                run.events.code_caution_chunks += usize::from(report.code_caution);
                log_filter_report(&report, &chunk.content_hash);
                let rule_names = report
                    .quarantine_rules
                    .iter()
                    .chain(report.review_rules.iter())
                    .map(|rule| (*rule).to_owned())
                    .collect();
                run.new_chunks.push(NewChunk {
                    section_path: chunk.section_path,
                    symbols,
                    symbol,
                    text: chunk.text,
                    token_count: chunk.token_count,
                    content_hash: chunk.content_hash,
                    ordinal: u32::try_from(run.new_chunks.len()).unwrap_or(u32::MAX),
                    page_url: doc.page_url.clone(),
                    quarantined,
                    review_flagged,
                    rule_names,
                    code_caution: report.code_caution,
                    // Both adapters (llms_txt and git) segment through the
                    // one shared segmenter, so 'segment' is the recorded
                    // extractor (docs/implementation/07 §Segmentation
                    // algorithm).
                    extractor: String::from("segment"),
                });
            }
            run.events.pages += 1;
        }
        Ok(())
    }

    /// Ingests one already-resolved page link: fetch, prefer the v2
    /// markdown twin over an HTML body, and buffer the markdown body into
    /// the corpus (docs/implementation/07 §llms.txt adapter rule 2).
    /// Segmentation happens after the chrome strip, over the whole buffered
    /// corpus. `seen` maps every URL to the buffered document it produced;
    /// a duplicate hit re-fetches the page and, when this listing produces
    /// a document, replaces the buffered one in place — the most specific
    /// listing wins (docs/implementation/07 §llms.txt adapter rule 4). A
    /// listing that produces nothing leaves the buffered document standing.
    /// Returns the page's `rel="describedby"` index URL, when the page
    /// response or the index hint named one.
    async fn ingest_link(
        &self,
        page_url: Url,
        link: &crate::llms_txt::LlmsLink,
        docs: &mut Vec<PageDocument>,
        seen: &mut HashMap<String, usize>,
        run: &mut RunState,
    ) -> Result<Option<Url>, IngestError> {
        let slot = seen.get(&page_url.to_string()).copied();
        let (body, final_url, link_headers) = self.fetch(&page_url).await?;
        let response_relations = if is_html_body(&body) {
            PageRelations::from_html(&body)
        } else {
            PageRelations::default()
        };
        let relations = PageRelations::from_link_headers(&link_headers)
            .merge(response_relations)
            .merge(PageRelations {
                markdown_twin: link.markdown_twin().map(str::to_owned),
                described_by: link.described_by().map(str::to_owned),
            });
        // Relative relation targets join against the final URL: a redirect
        // can move the page to another directory, and the pre-redirect
        // `page_url` would join them to the wrong base.
        let described = relations
            .described_by
            .as_deref()
            .and_then(|named| final_url.join(named).ok())
            .filter(is_index_url);

        if is_html_body(&body) {
            // The markdown twin wins over the HTML page (docs/07 rule 2).
            // Without one, the page falls back to its HTML path, which the
            // media split skips: no HTML extractor exists in this slice
            // (docs/implementation/07 §Media split). A page whose first
            // listing produces nothing stays out of `seen`, so a later,
            // more specific scope listing can ingest it with its twin hint.
            let Some(twin) = relations.markdown_twin.clone() else {
                if slot.is_none() {
                    tracing::warn!("html page {} carries no markdown twin; skipping", page_url);
                    run.events.skipped_pages += 1;
                }
                return Ok(described);
            };
            let twin_url = final_url
                .join(&twin)
                .map_err(|e| IngestError::LlmsTxtInvalid {
                    url: page_url.to_string(),
                    reason: format!("markdown twin {twin:?} does not resolve: {e}"),
                })?;
            if twin_url == page_url {
                // A twin that names the page itself: the page serves no
                // markdown body, so nothing buffers here.
                if slot.is_none() {
                    run.events.skipped_pages += 1;
                }
                return Ok(described);
            }
            if seen.contains_key(&twin_url.to_string()) {
                // The twin is already in the corpus through another route:
                // a first listing is covered by it, a duplicate listing
                // keeps the buffered document.
                return Ok(described);
            }
            let (twin_body, _, _) = self.fetch(&twin_url).await?;
            if is_html_body(&twin_body) {
                if slot.is_none() {
                    tracing::warn!(
                        "markdown twin {} served HTML; {} falls back to its HTML path",
                        twin_url,
                        page_url
                    );
                    run.events.skipped_pages += 1;
                }
                return Ok(described);
            }
            let idx = if let Some(idx) = slot {
                replace_buffered(
                    docs,
                    seen,
                    idx,
                    PageDocument {
                        path: twin_url.to_string(),
                        body: twin_body,
                        page_url: Some(twin_url.to_string()),
                    },
                );
                idx
            } else {
                let idx = docs.len();
                docs.push(PageDocument {
                    path: twin_url.to_string(),
                    body: twin_body,
                    page_url: Some(twin_url.to_string()),
                });
                seen.insert(twin_url.to_string(), idx);
                // The twin-use count tracks documents the buffer gains; an
                // in-place replacement adds none.
                run.events.markdown_twins_used += 1;
                idx
            };
            seen.insert(page_url.to_string(), idx);
            return Ok(described);
        }

        let doc = PageDocument {
            path: page_url.to_string(),
            body,
            page_url: Some(page_url.to_string()),
        };
        if let Some(idx) = slot {
            replace_buffered(docs, seen, idx, doc);
        } else {
            seen.insert(page_url.to_string(), docs.len());
            docs.push(doc);
        }
        Ok(described)
    }

    /// Compares the complete fetched corpus before segmenting and publishes
    /// metadata with the generation in the same transaction.
    async fn finish(
        &self,
        store: std::sync::Arc<Store>,
        prepared: Prepared,
        args: FinishArgs<'_>,
    ) -> Result<IngestOutcome, IngestError> {
        let FinishArgs {
            origin_url,
            library,
            version,
            grant,
            previous,
            context,
            generation,
            deadline,
        } = args;
        let Prepared {
            record,
            docs,
            mut run,
        } = prepared;
        let embeddings_enabled = cfg!(feature = "embeddings") && self.config.index.embeddings;
        let settings = format!("{:?}\n{embeddings_enabled}", self.config.ingest);
        let (fingerprint, docs, sensitive_location) =
            fingerprint_corpus(docs, settings, deadline).await?;
        let metadata = devdocs_store::SyncMetadata {
            checked_at: OffsetDateTime::now_utc(),
            fingerprint,
            root_etag: context.etag,
            generation: previous.as_ref().map_or(0, |m| m.generation),
        };
        run.events.not_modified_responses = context.not_modified;
        let commit_sha = record.commit_sha.clone();
        if self.sync
            && !sensitive_location
            && previous
                .as_ref()
                .is_some_and(|old| old.fingerprint == fingerprint)
        {
            let store_copy = store.clone();
            let record_copy = record.clone();
            let metadata_copy = metadata.clone();
            let expected = previous.as_ref().map_or(fingerprint, |old| old.fingerprint);
            let unchanged = tokio::task::spawn_blocking(move || {
                store_copy.record_unchanged_sync(&record_copy, &metadata_copy, &expected)
            })
            .await
            .map_err(|join| IngestError::Join(join.to_string()))??;
            if unchanged {
                run.events.unchanged_sources = 1;
                return Ok(IngestOutcome {
                    library: library.to_owned(),
                    version: version.to_owned(),
                    origin_url: origin_url.to_string(),
                    commit_sha,
                    license_status: grant.status,
                    pages: 0,
                    skipped_pages: run.events.skipped_pages,
                    chunks: 0,
                    events: run.events,
                });
            }
            return Err(devdocs_store::StoreError::SyncGenerationChanged.into());
        }
        let run = tokio::time::timeout_at(
            deadline,
            self.segment_corpus(docs, library, version, run, origin_url.as_str()),
        )
        .await
        .map_err(|_| IngestError::TotalTimeout {
            seconds: TOTAL_INGEST_CAP.as_secs(),
        })??;
        let chunks_len = run.new_chunks.len();
        let events = run.events;
        let license_status = self
            .publish(store, record, run.new_chunks, metadata, generation)
            .await?;
        Ok(IngestOutcome {
            library: library.to_owned(),
            version: version.to_owned(),
            origin_url: origin_url.to_string(),
            commit_sha,
            license_status,
            pages: events.pages,
            skipped_pages: events.skipped_pages,
            chunks: chunks_len,
            events,
        })
    }

    async fn publish(
        &self,
        store: std::sync::Arc<Store>,
        record: SourceRecord,
        new_chunks: Vec<NewChunk>,
        metadata: devdocs_store::SyncMetadata,
        generation: Option<i64>,
    ) -> Result<LicenseStatus, IngestError> {
        let guard = if self.sync {
            devdocs_store::GenerationGuard::Exact(generation)
        } else {
            devdocs_store::GenerationGuard::Any
        };
        #[cfg(feature = "embeddings")]
        let embeddings_enabled = self.config.index.embeddings;
        tokio::task::spawn_blocking(move || {
            #[cfg(feature = "embeddings")]
            if embeddings_enabled {
                return publish_embeddings(
                    &store,
                    &record,
                    &new_chunks,
                    Some((&metadata, guard)),
                    crate::embeddings::embed_chunks,
                );
            }
            store
                .publish_synced_generation(&record, &new_chunks, &metadata, guard)
                .map_err(IngestError::from)
        })
        .await
        .map_err(|join| IngestError::Join(join.to_string()))?
    }

    /// Fetches one URL: the guard policy always runs; the bytes come from
    /// the fixture replay when one is loaded, else from the network.
    /// Returns the body, the URL the response actually came from — the
    /// requested URL in replay (no redirects), the final URL on the wire —
    /// and every `Link` header of the final response, which carry the v2
    /// relations.
    async fn fetch(&self, url: &Url) -> Result<(String, Url, Vec<String>), IngestError> {
        self.guard.check(url)?;
        let etag = self.sync_context.as_ref().and_then(|context| {
            context.lock().ok().and_then(|state| {
                (state.root == url.as_str())
                    .then(|| state.previous_etag.clone())
                    .flatten()
            })
        });
        if let Some(fixture) = self.fixture {
            let recorded = fixture.serve(url).ok_or_else(|| {
                IngestError::Guard(crate::guard::GuardError::FixtureMiss(url.to_string()))
            })?;
            let body = self.replay_body(url, recorded)?;
            if let Some(context) = &self.sync_context {
                let mut state = context
                    .lock()
                    .map_err(|e| IngestError::Join(e.to_string()))?;
                if state.root == url.as_str() {
                    state.etag = recorded
                        .headers
                        .get("etag")
                        .filter(|tag| reqwest::header::HeaderValue::from_str(tag).is_ok())
                        .cloned();
                    if etag.is_some() && etag == state.etag {
                        state.not_modified += 1;
                    }
                }
            }
            let link_headers = recorded.headers.get("link").cloned().into_iter().collect();
            return Ok((body, url.clone(), link_headers));
        }
        let response = self.guard.get_conditional(url, etag.as_deref()).await?;
        let response = if response.status == reqwest::StatusCode::NOT_MODIFIED {
            if let Some(context) = &self.sync_context {
                let mut state = context
                    .lock()
                    .map_err(|e| IngestError::Join(e.to_string()))?;
                state.not_modified += 1;
            }
            // An index validator says nothing about its linked documents.
            // Fetch the index body again to discover those documents.
            self.guard.get_conditional(url, None).await?
        } else {
            response
        };
        if let Some(context) = &self.sync_context {
            let mut state = context
                .lock()
                .map_err(|e| IngestError::Join(e.to_string()))?;
            if state.root == url.as_str() {
                state.etag = (response.url == *url)
                    .then(|| response.etag.clone())
                    .flatten();
            }
        }
        let devdocs_ingest_response = response;
        let etag = devdocs_ingest_response.etag;
        let bytes = devdocs_ingest_response.body;
        let final_url = devdocs_ingest_response.url;
        let link_headers = devdocs_ingest_response.link_headers;
        let status = devdocs_ingest_response.status;
        let body = String::from_utf8(bytes.to_vec()).map_err(|_| IngestError::LlmsTxtInvalid {
            url: url.to_string(),
            reason: String::from("the response is not valid UTF-8"),
        })?;
        if let Some(recorder) = self.recorder {
            recorder.record_with_etag(
                url,
                &final_url,
                status.as_u16(),
                &link_headers,
                &body,
                etag.as_deref(),
            );
        }
        Ok((body, final_url, link_headers))
    }

    /// Validates a recorded response against the replay contracts and
    /// returns its body: a recorded non-success status and an oversized
    /// body fail the same way the live fetch would
    /// (docs/implementation/04 §Fixtures, docs/implementation/09 invariant
    /// 5). Both the fetch and the probe paths run through this check.
    fn replay_body(&self, url: &Url, recorded: &RecordedResponse) -> Result<String, IngestError> {
        let status = reqwest::StatusCode::from_u16(recorded.status).map_err(|_| {
            IngestError::LlmsTxtInvalid {
                url: url.to_string(),
                reason: format!("fixture records status {}", recorded.status),
            }
        })?;
        if !status.is_success() {
            return Err(IngestError::Guard(crate::guard::GuardError::Http {
                url: url.to_string(),
                status,
            }));
        }
        let limit = self.config.fetch.max_bytes;
        if recorded.body.len() as u64 > limit {
            return Err(IngestError::Guard(crate::guard::GuardError::BodyTooLarge {
                url: url.to_string(),
                limit,
            }));
        }
        Ok(recorded.body.clone())
    }
}

struct FinishArgs<'a> {
    origin_url: &'a Url,
    library: &'a str,
    version: &'a str,
    grant: &'a crate::license::LicenseGrant,
    previous: Option<devdocs_store::SyncMetadata>,
    context: SyncContext,
    generation: Option<i64>,
    deadline: tokio::time::Instant,
}

fn has_sensitive_location(doc: &PageDocument) -> bool {
    devdocs_model::redaction::redact(&crate::text::strip_ansi(&doc.path)) != doc.path
        || doc.page_url.as_ref().is_some_and(|url| {
            devdocs_model::redaction::redact(&crate::text::strip_ansi(url)) != *url
        })
}

fn hash_corpus(docs: &[PageDocument], settings: &str) -> ([u8; 32], bool) {
    let sensitive_location = docs.iter().any(has_sensitive_location);
    let domain = if sensitive_location {
        "corpus-fingerprint-v3-sensitive"
    } else {
        "corpus-fingerprint-v3"
    };
    let mut input = format!("{domain}\n{}\n{}\n", env!("CARGO_PKG_VERSION"), settings);
    for doc in docs {
        // Escape locations so hash normalization cannot change their identity.
        for (field, location) in [(&doc.path, true), (&doc.body, false)] {
            use std::fmt::Write as _;
            let clean = devdocs_model::redaction::redact(&crate::text::strip_ansi(field));
            let clean = if location {
                clean.escape_debug().to_string()
            } else {
                clean
            };
            let _ = write!(input, "{}:{}", clean.len(), clean);
        }
        if let Some(url) = &doc.page_url {
            use std::fmt::Write as _;
            let clean = devdocs_model::redaction::redact(&crate::text::strip_ansi(url));
            let clean = clean.escape_debug().to_string();
            let _ = write!(input, "{}:{}", clean.len(), clean);
        } else {
            input.push_str("none");
        }
    }
    (
        devdocs_store::raw_content_hash(input.as_bytes()),
        sensitive_location,
    )
}

async fn fingerprint_corpus(
    docs: Vec<PageDocument>,
    settings: String,
    deadline: tokio::time::Instant,
) -> Result<([u8; 32], Vec<PageDocument>, bool), IngestError> {
    tokio::time::timeout_at(
        deadline,
        tokio::task::spawn_blocking(move || {
            let (hash, sensitive_location) = hash_corpus(&docs, &settings);
            (hash, docs, sensitive_location)
        }),
    )
    .await
    .map_err(|_| IngestError::TotalTimeout {
        seconds: TOTAL_INGEST_CAP.as_secs(),
    })?
    .map_err(|join| IngestError::Join(join.to_string()))
}

/// Everything the fetch-and-segment phase produced, ready to publish.
struct Prepared {
    record: SourceRecord,
    docs: Vec<PageDocument>,
    run: RunState,
}

#[derive(Clone, Default)]
struct SyncContext {
    root: String,
    previous_etag: Option<String>,
    etag: Option<String>,
    not_modified: usize,
}

async fn load_sync_state(
    store: &std::sync::Arc<Store>,
    identity: &SourceRecord,
) -> Result<(Option<devdocs_store::SyncMetadata>, Option<i64>), IngestError> {
    let store = store.clone();
    let identity = identity.clone();
    tokio::task::spawn_blocking(move || {
        let metadata = store.sync_metadata(&identity)?;
        let generation = store.source_generation(&identity)?;
        if metadata
            .as_ref()
            .is_some_and(|m| Some(m.generation) != generation)
        {
            return Err(devdocs_store::StoreError::SyncGenerationChanged.into());
        }
        Ok((metadata, generation))
    })
    .await
    .map_err(|join| IngestError::Join(join.to_string()))?
}

fn source_record(
    url: &Url,
    library: &str,
    version: &str,
    kind: SourceKind,
    commit_sha: Option<String>,
    grant: &crate::license::LicenseGrant,
) -> SourceRecord {
    SourceRecord {
        id: devdocs_model::SourceId(0),
        library: library.to_owned(),
        version: version.to_owned(),
        kind,
        origin_url: url.clone(),
        commit_sha,
        license: grant.license.clone(),
        license_status: grant.status,
        license_expires_at: grant.expires.map(|date| date.to_string()),
        fetched_at: OffsetDateTime::now_utc(),
    }
}

#[cfg(feature = "embeddings")]
fn publish_embeddings(
    store: &Store,
    record: &SourceRecord,
    chunks: &[NewChunk],
    sync: Option<(&devdocs_store::SyncMetadata, devdocs_store::GenerationGuard)>,
    embed: impl FnOnce(
        &[NewChunk],
    ) -> Result<(Vec<devdocs_store::QuantizedVector>, String), IngestError>,
) -> Result<LicenseStatus, IngestError> {
    let now = devdocs_model::now_rfc3339();
    store.sweep_expired(&now)?;
    let stored = store.embedding_license_states(&record.library)?;
    if let Some(status) = stored.iter().copied().find(|status| status.is_terminal()) {
        return Err(devdocs_store::StoreError::LicenseNotApproved { status }.into());
    }
    if record
        .license_expires_at
        .as_deref()
        .is_some_and(|expiry| expiry <= now.as_str())
        && !store.list_sources()?.iter().any(|source| {
            source.library.eq_ignore_ascii_case(&record.library)
                && source.license_expires_at.is_some()
        })
    {
        return Err(devdocs_store::StoreError::LicenseNotApproved {
            status: LicenseStatus::Expired,
        }
        .into());
    }
    let mut effective_record = record.clone();
    if let Some(status) = LicenseStatus::least_privileged(stored.iter().copied()) {
        effective_record.license_status = status;
    }
    if effective_record.license_status.rank() < LicenseStatus::ApprovedEmbed.rank() {
        return Err(devdocs_store::StoreError::LicenseNotApproved {
            status: effective_record.license_status,
        }
        .into());
    }
    let (vectors, model) = embed(chunks)?;
    store
        .publish_embeddings_with_sync(&effective_record, chunks, &vectors, &model, sync)
        .map_err(IngestError::from)
}

/// The running totals one fetch-and-segment phase accumulates.
#[derive(Default)]
struct RunState {
    new_chunks: Vec<NewChunk>,
    events: IngestEvents,
}

/// One parsed llms.txt index and the subtree it covers
/// (docs/implementation/07 §llms.txt adapter rule 4).
struct Scope {
    /// The index URL, for errors and events.
    index_url: Url,
    /// The URL the index response actually came from — redirect-aware —
    /// which the index's relative links join against.
    join_base: Url,
    /// The directory the index covers: the most specific index for a page
    /// is the one whose directory is the longest path prefix of the page.
    dir: Url,
    /// The parsed index.
    index: crate::llms_txt::LlmsTxtIndex,
}

/// Resolves one index link against its scope's redirect-aware join base.
fn resolve_link(scope: &Scope, link: &str) -> Result<Url, IngestError> {
    scope
        .join_base
        .join(link)
        .map_err(|e| IngestError::LlmsTxtInvalid {
            url: scope.index_url.to_string(),
            reason: format!("link {link:?} does not resolve: {e}"),
        })
}

/// The directory URL of `url`: the path up to and including the last slash.
fn directory_url(url: &Url) -> Url {
    let mut dir = url.clone();
    let path = url.path();
    let upto = path.rfind('/').map_or(0, |at| at + 1);
    dir.set_path(&path[..upto]);
    dir
}

/// Whether a URL names a subpath index: its file name is `llms.txt`
/// (`llms-full.txt` is the export, not an index).
fn is_index_url(url: &Url) -> bool {
    url.path()
        .split('/')
        .next_back()
        .is_some_and(|file| file.eq_ignore_ascii_case("llms.txt"))
}

/// The scope covering `page_url` with the longest directory path — the
/// most specific llms.txt applies (docs/implementation/07 §llms.txt
/// adapter rule 4).
fn most_specific_scope(scopes: &[Scope], page_url: &Url) -> Option<usize> {
    scopes
        .iter()
        .enumerate()
        .filter(|(_index, scope)| page_url.path().starts_with(scope.dir.path()))
        .max_by_key(|(_index, scope)| scope.dir.path().len())
        .map(|(index, _scope)| index)
}

/// Whether a queued scope covers `page_url` and lists it itself: the page
/// then defers to the deeper scope's turn, whose own listing — with its
/// own relation hints — ingests it. A deeper scope that covers the page
/// without listing it leaves the shallower listing in charge: the more
/// specific index that actually describes the page is the one whose hints
/// apply.
fn deferred_to_queued(pending: &std::collections::VecDeque<Scope>, page_url: &Url) -> bool {
    pending.iter().any(|scope| {
        page_url.path().starts_with(scope.dir.path())
            && scope.index.links().any(|link| {
                scope
                    .join_base
                    .join(link.url())
                    .is_ok_and(|listed| listed == *page_url)
            })
    })
}

/// Replaces the buffered document at `idx` with `doc` in place: the buffer
/// grows only by push, never reorder. The replaced document's URL mapping
/// drops when it named another route, so a stale listing cannot restore a
/// body the corpus no longer holds; `doc`'s own URL maps to `idx`.
fn replace_buffered(
    docs: &mut [PageDocument],
    seen: &mut HashMap<String, usize>,
    idx: usize,
    doc: PageDocument,
) {
    let old_path = docs[idx].path.clone();
    docs[idx] = doc;
    if old_path != docs[idx].path && seen.get(&old_path).is_some_and(|&at| at == idx) {
        seen.remove(&old_path);
    }
    seen.insert(docs[idx].path.clone(), idx);
}

/// Collapses duplicate pages by canonical body hash: the first occurrence
/// of a SHA-256 content hash stays, every later duplicate drops. The hash
/// is the store's canonical hash (CRLF folds to LF), so twins that differ
/// only in line endings collapse too — a deliberate refinement of the
/// ticket's raw "compares SHA-256" wording: line-ending twins are the same
/// page (docs/implementation/07 §Normalization pipeline stage 6). Returns
/// the dropped count.
fn dedup_pages(docs: &mut Vec<PageDocument>) -> usize {
    let before = docs.len();
    let mut seen: HashSet<[u8; 32]> = HashSet::new();
    docs.retain(|doc| seen.insert(devdocs_store::content_hash(&doc.body)));
    let dropped = before - docs.len();
    if dropped > 0 {
        tracing::debug!(dropped, "duplicate pages collapsed by content hash");
    }
    dropped
}

/// Logs one stderr line per filter hit: the rule name plus the first 16
/// hex characters of the chunk's content hash. Provenance only — never
/// the matched text or the chunk content
/// (.agents/instructions/observability).
fn log_filter_report(report: &crate::filter::FilterReport, content_hash: &[u8; 32]) {
    use std::fmt::Write as _;
    let mut hash_hex = String::with_capacity(16);
    for byte in &content_hash[..8] {
        let _ = write!(hash_hex, "{byte:02x}");
    }
    for rule in &report.quarantine_rules {
        tracing::warn!(rule = *rule, hash = %hash_hex, "chunk quarantined by the injection filter");
    }
    for rule in &report.review_rules {
        tracing::warn!(
            rule = *rule,
            hash = %hash_hex,
            "chunk review-flagged by the injection filter"
        );
    }
    if report.code_caution {
        tracing::warn!(
            hash = %hash_hex,
            "chunk carries a code fence that writes outside the workspace"
        );
    }
}

/// Segments one page body off the async path. The blocking thread owns the
/// page segmenter clone, so the async loop never waits on parsing. Returns
/// the chunks, the page's event counters, and the per-chunk comment-state
/// seeds, collected in the same blocking task as the segmentation: one
/// page walk instead of a per-chunk prefix rescan on the executor
/// (docs/implementation/07 §Injection filter).
async fn segment_page(
    segmenter: &Segmenter,
    library: &str,
    version: &str,
    body: String,
) -> Result<
    (
        Vec<crate::segment::PreparedChunk>,
        crate::segment::SegmentStats,
        Vec<bool>,
    ),
    IngestError,
> {
    let page_segmenter = segmenter.clone();
    let library = library.to_owned();
    let version = version.to_owned();
    tokio::task::spawn_blocking(move || {
        let (chunks, stats) = page_segmenter.segment_with_stats(&library, &version, &body);
        let cut_points = chunks
            .iter()
            .map(|chunk| chunk.page_range.start)
            .collect::<Vec<_>>();
        let seeds = crate::filter::comment_open_states(&body, &cut_points);
        (chunks, stats, seeds)
    })
    .await
    .map_err(|join| IngestError::Join(join.to_string()))
}

/// Whether a response body is an HTML document: the trimmed start opens a
/// doctype or an `html` tag. The slice ingests markdown only, so a markdown
/// link that serves HTML is skipped rather than stored as markup
/// (docs/implementation/07 §Media split). A leading HTML comment or a code
/// fence never matches. A leading UTF-8 BOM is stripped first, the way the
/// index parser strips it (docs/implementation/07 §llms.txt adapter (v2)).
fn is_html_body(body: &str) -> bool {
    let trimmed = body.trim_start();
    let trimmed = trimmed
        .strip_prefix('\u{feff}')
        .unwrap_or(trimmed)
        .trim_start();
    let head: String = trimmed.chars().take(64).collect();
    let head = head.to_ascii_lowercase();
    head.starts_with("<!doctype html") || head.starts_with("<html")
}

/// Whether the URL path names a page the slice can ingest: markdown, HTML,
/// or an extensionless directory-style path. The index and export files
/// (`llms.txt`, `llms-full.txt`) are not pages.
fn is_page_url(url: &Url) -> bool {
    // defensive: `split` always yields at least one element, so the else
    // branch never runs; the let-else keeps `file` a plain `&str` instead
    // of an `Option`.
    let Some(file) = url.path().split('/').next_back() else {
        return false;
    };
    if file.is_empty() {
        return true;
    }
    let Some((stem, ext)) = file.rsplit_once('.') else {
        return true;
    };
    let stem = stem.to_ascii_lowercase();
    let ext = ext.to_ascii_lowercase();
    if (stem == "llms" || stem == "llms-full") && ext == "txt" {
        return false;
    }
    matches!(ext.as_str(), "md" | "mdx" | "html" | "htm" | "xhtml")
}

/// Whether the contextual header names `symbol`: a whole `›`-separated
/// breadcrumb segment equals the symbol name, case-insensitively. The
/// leading `[library version` segment is not a breadcrumb and never
/// matches, and a substring inside a longer segment does not either, so
/// `push` does not match the breadcrumb `pushState`
/// (docs/implementation/07 §Normalization pipeline, the symbol pass).
fn header_names_symbol(header: &str, symbol: &str) -> bool {
    header.split('›').skip(1).any(|segment| {
        segment
            .trim_matches(|c: char| c.is_whitespace() || c == ']')
            .eq_ignore_ascii_case(symbol)
    })
}

#[cfg(test)]
mod tests {
    // Tests use unwrap/expect for setup and asserts; a panic fails the test (tracked in #87).
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[tokio::test]
    async fn corpus_fingerprint_preserves_document_boundaries_after_line_ending_normalization() {
        let document = |path: &str, body: String| PageDocument {
            path: path.to_owned(),
            body,
            page_url: None,
        };
        let deadline = tokio::time::Instant::now() + TOTAL_INGEST_CAP;
        let (original, _, _) = fingerprint_corpus(
            vec![
                document("a.md", "\r\n".repeat(15)),
                document("b.md", "new".to_owned()),
            ],
            String::new(),
            deadline,
        )
        .await
        .unwrap();
        let (changed, _, _) = fingerprint_corpus(
            vec![document(
                "a.md",
                format!("{}none4:b.md3:new", "\n".repeat(15)),
            )],
            String::new(),
            deadline,
        )
        .await
        .unwrap();
        let (normalized, _, _) = fingerprint_corpus(
            vec![
                document("a.md", "\n".repeat(15)),
                document("b.md", "new".to_owned()),
            ],
            String::new(),
            deadline,
        )
        .await
        .unwrap();
        assert_ne!(original, changed);
        assert_ne!(normalized, changed);
        assert_ne!(original, normalized);
    }

    #[tokio::test]
    async fn corpus_fingerprint_distinguishes_line_endings_in_locations() {
        let document = |path: &str, url: &str| PageDocument {
            path: path.to_owned(),
            body: "content".to_owned(),
            page_url: Some(url.to_owned()),
        };
        let deadline = tokio::time::Instant::now() + TOTAL_INGEST_CAP;
        let (original, _, _) = fingerprint_corpus(
            vec![document("a\r\nb.md", "https://example.test/a\r\nb")],
            String::new(),
            deadline,
        )
        .await
        .unwrap();
        let (different_path, _, _) = fingerprint_corpus(
            vec![document("a\nb.md", "https://example.test/a\r\nb")],
            String::new(),
            deadline,
        )
        .await
        .unwrap();
        let (different_url, _, _) = fingerprint_corpus(
            vec![document("a\r\nb.md", "https://example.test/a\nb")],
            String::new(),
            deadline,
        )
        .await
        .unwrap();
        assert_ne!(original, different_path);
        assert_ne!(original, different_url);
    }

    #[tokio::test]
    async fn corpus_fingerprint_excludes_secrets_and_terminal_sequences() {
        let document = |body: &str| PageDocument {
            path: "guide.md".to_owned(),
            body: body.to_owned(),
            page_url: None,
        };
        let deadline = tokio::time::Instant::now() + TOTAL_INGEST_CAP;
        let first_token = format!(
            "\u{1b}[31m{}{}\u{1b}[0m",
            "ghp_", "0123456789abcdefghijklmnopqrstuvwxyz"
        );
        let (first, _, _) =
            fingerprint_corpus(vec![document(&first_token)], String::new(), deadline)
                .await
                .unwrap();
        let second_token = format!("{}{}", "ghp_", "abcdefghijklmnopqrstuvwxyz0123456789");
        let (second, _, _) =
            fingerprint_corpus(vec![document(&second_token)], String::new(), deadline)
                .await
                .unwrap();
        assert_eq!(first, second);
    }

    #[tokio::test]
    async fn sensitive_locations_disable_fingerprint_skips() {
        let document = PageDocument {
            path: "guide.md".to_owned(),
            body: "content".to_owned(),
            page_url: Some(format!(
                "https://example.test/{}{}",
                "ghp_", "0123456789abcdefghijklmnopqrstuvwxyz"
            )),
        };
        let deadline = tokio::time::Instant::now() + TOTAL_INGEST_CAP;
        let (_, _, sensitive) = fingerprint_corpus(vec![document], String::new(), deadline)
            .await
            .unwrap();
        assert!(sensitive);
        let document = PageDocument {
            path: "guide\u{1b}[31m.md".to_owned(),
            body: "content".to_owned(),
            page_url: None,
        };
        let (_, _, sensitive) = fingerprint_corpus(vec![document], String::new(), deadline)
            .await
            .unwrap();
        assert!(sensitive);
    }

    fn index_approved_git_source() -> SourceRecord {
        SourceRecord {
            id: devdocs_model::source::SourceId(0),
            library: "acme".to_owned(),
            version: "1".to_owned(),
            kind: SourceKind::Git,
            origin_url: Url::parse("https://example.com").unwrap(),
            commit_sha: None,
            license: Some("MIT".to_owned()),
            license_status: LicenseStatus::ApprovedIndex,
            license_expires_at: None,
            fetched_at: OffsetDateTime::now_utc(),
        }
    }

    #[tokio::test]
    async fn outcome_reports_committed_license_after_approval_changes() {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(
            devdocs_testkit::open_migrated(&dir.path().join("docs.db")).unwrap(),
        );
        let config = devdocs_testkit::base_config();
        let guard = FetchGuard::from_fetch_config(&config.fetch);
        let job = IngestJob::new(&config, &guard, None);
        let record = index_approved_git_source();
        let grant = crate::license::LicenseGrant {
            name: record.library.clone(),
            license: record.license.clone(),
            expires: None,
            status: record.license_status,
        };
        let publish = |version: &'static str| {
            let mut source = record.clone();
            source.version = version.to_owned();
            let prepared = Prepared {
                record: source,
                docs: vec![PageDocument {
                    path: "guide.md".to_owned(),
                    body: "# Guide\n\nThis is a searchable passage.".to_owned(),
                    page_url: None,
                }],
                run: RunState::default(),
            };
            job.finish(
                store.clone(),
                prepared,
                FinishArgs {
                    origin_url: &record.origin_url,
                    library: "acme",
                    version,
                    grant: &grant,
                    previous: None,
                    context: SyncContext::default(),
                    generation: None,
                    deadline: tokio::time::Instant::now() + TOTAL_INGEST_CAP,
                },
            )
        };
        let outcome = publish("1").await.unwrap();
        assert_eq!(outcome.license_status, LicenseStatus::ApprovedIndex);
        store
            .transition_license("acme", LicenseStatus::ApprovedEmbed, "op", None, None)
            .unwrap();
        for version in ["1", "2"] {
            let outcome = publish(version).await.unwrap();
            assert_eq!(outcome.license_status, LicenseStatus::ApprovedEmbed);
        }
    }

    #[cfg(feature = "embeddings")]
    #[test]
    fn fake_embeddings_publish_and_a_failed_refresh_preserves_the_old_generation() {
        let dir = tempfile::tempdir().unwrap();
        let store = devdocs_testkit::open_migrated(&dir.path().join("docs.db")).unwrap();
        let record = SourceRecord {
            id: devdocs_model::source::SourceId(0),
            library: "acme".to_owned(),
            version: "1".to_owned(),
            kind: SourceKind::LlmsTxt,
            origin_url: Url::parse("https://example.com").unwrap(),
            commit_sha: None,
            license: Some("MIT".to_owned()),
            license_status: LicenseStatus::ApprovedEmbed,
            license_expires_at: None,
            fetched_at: OffsetDateTime::now_utc(),
        };
        let chunk = NewChunk {
            section_path: vec![],
            symbols: vec![],
            symbol: None,
            text: "old searchable passage".to_owned(),
            token_count: 3,
            content_hash: [1; 32],
            ordinal: 0,
            page_url: None,
            quarantined: false,
            review_flagged: false,
            rule_names: vec![],
            code_caution: false,
            extractor: "test".to_owned(),
        };
        let metadata = devdocs_store::SyncMetadata {
            checked_at: OffsetDateTime::now_utc(),
            fingerprint: [7; 32],
            root_etag: None,
            generation: 0,
        };
        publish_embeddings(
            &store,
            &record,
            std::slice::from_ref(&chunk),
            Some((&metadata, devdocs_store::GenerationGuard::Exact(None))),
            |chunks| {
                assert_eq!(chunks[0].text, "old searchable passage");
                Ok((
                    vec![devdocs_store::QuantizedVector::from_f32(&[1.0; 384]).unwrap()],
                    "fake-model-v1".to_owned(),
                ))
            },
        )
        .unwrap();
        assert_eq!(store.sync_metadata(&record).unwrap(), Some(metadata));
        let mut replacement = chunk;
        replacement.text = "new content".to_owned();
        let error = publish_embeddings(&store, &record, &[replacement], None, |_| {
            Err(crate::error::EmbeddingError::InvalidOutputShape.into())
        })
        .unwrap_err();
        assert!(matches!(error, IngestError::Embedding(_)));
        assert_ne!(
            store
                .search_fts(&devdocs_store::build_match_query("searchable"), 10)
                .unwrap()
                .len(),
            0
        );
    }

    #[cfg(feature = "embeddings")]
    #[test]
    fn fake_embedder_is_not_called_without_approval() {
        let dir = tempfile::tempdir().unwrap();
        let store = devdocs_testkit::open_migrated(&dir.path().join("docs.db")).unwrap();
        let record = index_approved_git_source();
        let error = publish_embeddings(&store, &record, &[], None, |_| {
            panic!("embedder must not run")
        })
        .unwrap_err();
        assert!(matches!(
            error,
            IngestError::Store(devdocs_store::StoreError::LicenseNotApproved { .. })
        ));

        store.publish_generation(&record, &[]).unwrap();
        let mut stale = record;
        stale.license_status = LicenseStatus::ApprovedEmbed;
        let error = publish_embeddings(&store, &stale, &[], None, |_| {
            panic!("embedder must not run")
        })
        .unwrap_err();
        assert!(matches!(
            error,
            IngestError::Store(devdocs_store::StoreError::LicenseNotApproved {
                status: LicenseStatus::ApprovedIndex
            })
        ));
        assert_eq!(store.library_versions("acme").unwrap(), vec!["1"]);
        assert_eq!(
            store.license_states("acme").unwrap(),
            vec![LicenseStatus::ApprovedIndex]
        );
    }

    #[cfg(feature = "embeddings")]
    #[test]
    fn stored_approval_advanced_during_preparation_allows_embedding() {
        let dir = tempfile::tempdir().unwrap();
        let store = devdocs_testkit::open_migrated(&dir.path().join("docs.db")).unwrap();
        let record = index_approved_git_source();
        store.publish_generation(&record, &[]).unwrap();
        store
            .transition_license("acme", LicenseStatus::ApprovedEmbed, "op", None, None)
            .unwrap();

        let status = publish_embeddings(&store, &record, &[], None, |_| {
            store
                .transition_license("acme", LicenseStatus::ApprovedCache, "op", None, None)
                .unwrap();
            Ok((vec![], "fake-model-v1".to_owned()))
        })
        .unwrap();
        assert_eq!(status, LicenseStatus::ApprovedCache);
        let mut new_version = record;
        new_version.version = "2".to_owned();
        publish_embeddings(&store, &new_version, &[], None, |_| {
            Ok((vec![], "fake-model-v1".to_owned()))
        })
        .unwrap();
        assert_eq!(store.library_versions("acme").unwrap(), vec!["2", "1"]);
        assert_eq!(
            store.license_states("acme").unwrap(),
            vec![LicenseStatus::ApprovedCache]
        );
    }

    #[cfg(feature = "embeddings")]
    #[test]
    fn withdrawal_during_embedding_prevents_publish() {
        let dir = tempfile::tempdir().unwrap();
        let store = devdocs_testkit::open_migrated(&dir.path().join("docs.db")).unwrap();
        let record = SourceRecord {
            id: devdocs_model::source::SourceId(0),
            library: "acme".to_owned(),
            version: "1".to_owned(),
            kind: SourceKind::Git,
            origin_url: Url::parse("https://example.com").unwrap(),
            commit_sha: None,
            license: Some("MIT".to_owned()),
            license_status: LicenseStatus::ApprovedEmbed,
            license_expires_at: None,
            fetched_at: OffsetDateTime::now_utc(),
        };
        store.publish_generation(&record, &[]).unwrap();
        let error = publish_embeddings(&store, &record, &[], None, |_| {
            store
                .transition_license("acme", LicenseStatus::Denied, "op", Some("withdrawn"), None)
                .unwrap();
            Ok((vec![], "fake-model-v1".to_owned()))
        })
        .unwrap_err();
        assert!(matches!(
            error,
            IngestError::Store(devdocs_store::StoreError::LicenseNotApproved {
                status: LicenseStatus::Denied
            })
        ));
        assert_eq!(
            store.license_states("acme").unwrap(),
            vec![LicenseStatus::Denied]
        );
    }

    #[cfg(feature = "embeddings")]
    #[test]
    fn expired_stored_approval_blocks_embedding() {
        let dir = tempfile::tempdir().unwrap();
        let store = devdocs_testkit::open_migrated(&dir.path().join("docs.db")).unwrap();
        let record = SourceRecord {
            id: devdocs_model::source::SourceId(0),
            library: "expired".to_owned(),
            version: "1".to_owned(),
            kind: SourceKind::Git,
            origin_url: Url::parse("https://example.com").unwrap(),
            commit_sha: None,
            license: Some("MIT".to_owned()),
            license_status: LicenseStatus::ApprovedEmbed,
            license_expires_at: None,
            fetched_at: OffsetDateTime::now_utc(),
        };
        let mut initial = record.clone();
        initial.license_status = LicenseStatus::ApprovedIndex;
        store.publish_generation(&initial, &[]).unwrap();
        store
            .transition_license(
                "expired",
                LicenseStatus::ApprovedEmbed,
                "test",
                None,
                Some("2000-01-01T00:00:00Z"),
            )
            .unwrap();
        let error = publish_embeddings(&store, &record, &[], None, |_| {
            panic!("embedder must not run")
        })
        .unwrap_err();
        assert!(matches!(
            error,
            IngestError::Store(devdocs_store::StoreError::LicenseNotApproved {
                status: LicenseStatus::Expired
            })
        ));
    }

    #[cfg(feature = "embeddings")]
    #[test]
    fn terminal_license_during_preparation_withdraws_without_embedding() {
        let dir = tempfile::tempdir().unwrap();
        let store = devdocs_testkit::open_migrated(&dir.path().join("docs.db")).unwrap();
        let record = SourceRecord {
            id: devdocs_model::source::SourceId(0),
            library: "acme".to_owned(),
            version: "1".to_owned(),
            kind: SourceKind::Git,
            origin_url: Url::parse("https://example.com").unwrap(),
            commit_sha: None,
            license: Some("MIT".to_owned()),
            license_status: LicenseStatus::ApprovedEmbed,
            license_expires_at: None,
            fetched_at: OffsetDateTime::now_utc(),
        };
        store.publish_generation(&record, &[]).unwrap();
        store
            .transition_license("acme", LicenseStatus::Denied, "op", Some("robots"), None)
            .unwrap();
        assert_eq!(store.library_versions("acme").unwrap(), vec!["1"]);
        let error = publish_embeddings(&store, &record, &[], None, |_| {
            panic!("embedder must not run")
        })
        .unwrap_err();
        assert!(matches!(
            error,
            IngestError::Store(devdocs_store::StoreError::LicenseNotApproved {
                status: LicenseStatus::Denied
            })
        ));
        assert_eq!(
            store.library_versions("acme").unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            store.license_states("acme").unwrap(),
            vec![LicenseStatus::Denied]
        );
    }

    #[cfg(feature = "embeddings")]
    #[test]
    fn stored_expiry_takes_precedence_over_stale_config_for_embedding() {
        let dir = tempfile::tempdir().unwrap();
        let store = devdocs_testkit::open_migrated(&dir.path().join("docs.db")).unwrap();
        let mut record = SourceRecord {
            id: devdocs_model::source::SourceId(0),
            library: "acme".to_owned(),
            version: "1".to_owned(),
            kind: SourceKind::Git,
            origin_url: Url::parse("https://example.com").unwrap(),
            commit_sha: None,
            license: Some("MIT".to_owned()),
            license_status: LicenseStatus::ApprovedEmbed,
            license_expires_at: Some("2000-01-01".to_owned()),
            fetched_at: OffsetDateTime::now_utc(),
        };
        let error = publish_embeddings(&store, &record, &[], None, |_| {
            panic!("expired seed must not embed")
        })
        .unwrap_err();
        assert!(matches!(
            error,
            IngestError::Store(devdocs_store::StoreError::LicenseNotApproved {
                status: LicenseStatus::Expired
            })
        ));

        record.license_expires_at = Some("2999-01-01".to_owned());
        store.publish_generation(&record, &[]).unwrap();
        record.license_expires_at = Some("2000-01-01".to_owned());
        publish_embeddings(&store, &record, &[], None, |_| {
            Ok((vec![], "fake-model-v1".to_owned()))
        })
        .unwrap();
    }

    /// An HTML body is detected case-insensitively after leading
    /// whitespace.
    #[test]
    fn html_body_matches_a_case_insensitive_prefix() {
        assert!(is_html_body("\n  <!DOCTYPE html><html><body>x"));
        assert!(is_html_body("<HTML><body>x"));
    }

    /// A leading UTF-8 BOM does not hide an HTML body from the check, in
    /// either position around leading whitespace
    /// (docs/implementation/07 §Media split).
    #[test]
    fn html_body_strips_a_leading_bom() {
        assert!(is_html_body("\u{feff}<!doctype html><html><body>x"));
        assert!(is_html_body(" \u{feff}<html>"));
        assert!(is_html_body("\u{feff} <html>"));
    }

    /// A markdown body never matches, BOM or not.
    #[test]
    fn markdown_body_does_not_match() {
        assert!(!is_html_body("# Title\n\nbody text"));
        assert!(!is_html_body("\u{feff}# Titled"));
    }

    /// Page URLs span markdown, HTML, and extensionless paths; assets,
    /// index files, and exports are not pages.
    #[test]
    fn page_urls_span_the_page_shapes() {
        let url = |path: &str| Url::parse(&format!("https://x{path}")).unwrap();
        for path in ["/intro.md", "/intro.mdx", "/intro.html", "/docs/intro", "/"] {
            assert!(is_page_url(&url(path)), "{path}");
        }
        for path in [
            "/llms.txt",
            "/docs/llms.txt",
            "/llms-full.txt",
            "/logo.png",
            "/spec.pdf",
        ] {
            assert!(!is_page_url(&url(path)), "{path}");
        }
    }

    /// Duplicate pages collapse to the first occurrence; distinct pages
    /// stay; CRLF/LF twins collapse through the canonical hash
    /// (docs/implementation/07 §Normalization pipeline stage 6).
    #[test]
    fn dedup_collapses_identical_bodies() {
        use crate::chrome::PageDocument;

        let doc = |path: &str, body: &str| PageDocument {
            path: path.to_owned(),
            body: body.to_owned(),
            page_url: None,
        };
        let mut docs = vec![
            doc("https://x/a.md", "# A\n\nalpha\n"),
            doc("https://x/b.md", "# B\n\nbeta\n"),
            doc("https://x/a-copy.md", "# A\n\nalpha\n"),
            doc("https://x/crlf.md", "# A\r\n\r\nalpha\r\n"),
            doc("https://x/c.md", "# C\n\ngamma\n"),
        ];
        let dropped = dedup_pages(&mut docs);
        assert_eq!(dropped, 2, "the copy and the CRLF twin collapse");
        let paths: Vec<&str> = docs.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(
            paths,
            ["https://x/a.md", "https://x/b.md", "https://x/c.md"]
        );
    }

    /// Index URLs are the llms.txt files; the export file is not an index.
    #[test]
    fn index_urls_name_llms_txt() {
        let url = |path: &str| Url::parse(&format!("https://x{path}")).unwrap();
        assert!(is_index_url(&url("/llms.txt")));
        assert!(is_index_url(&url("/docs/api/llms.txt")));
        assert!(!is_index_url(&url("/llms-full.txt")));
        assert!(!is_index_url(&url("/docs/page.md")));
    }

    /// The primary-symbol header match takes whole breadcrumb segments,
    /// case-insensitively; a near-name inside a longer segment does not
    /// match, and the `[library version` part is not a breadcrumb
    /// (docs/implementation/07 §Normalization pipeline, the symbol pass).
    #[test]
    fn header_names_symbol_matches_whole_segments() {
        let header = "[acme 2.1.0 › Routing › Push State]";
        assert!(header_names_symbol(header, "push state"));
        assert!(header_names_symbol(header, "PUSH STATE"));
        assert!(header_names_symbol("[acme 2.1.0 › push]", "push"));
        // `push` does not match the breadcrumb `pushState`.
        assert!(!header_names_symbol("[acme 2.1.0 › pushState]", "push"));
        // The library/version part is not a breadcrumb segment.
        assert!(!header_names_symbol("[acme 2.1.0]", "acme 2.1.0"));
        // A dotted identifier matches only as the whole segment.
        assert!(header_names_symbol(
            "[acme 2.1.0 › obj.method]",
            "obj.method"
        ));
        assert!(!header_names_symbol(
            "[acme 2.1.0 › use obj.method]",
            "obj.method"
        ));
    }

    /// The most specific index governs: the deepest directory whose path
    /// prefixes the page wins
    /// (docs/implementation/07 §llms.txt adapter rule 4).
    #[test]
    fn the_most_specific_scope_governs() {
        let url = |path: &str| Url::parse(&format!("https://x{path}")).unwrap();
        let scope = |dir: &str| Scope {
            index_url: url("/dev/null"),
            join_base: url("/dev/null"),
            dir: url(dir),
            index: parse_llms_txt("# T\n\n- [a](/a.md)\n", "u").unwrap(),
        };
        let scopes = vec![scope("/"), scope("/docs/"), scope("/docs/api/")];
        assert_eq!(most_specific_scope(&scopes, &url("/overview.md")), Some(0));
        assert_eq!(
            most_specific_scope(&scopes, &url("/docs/intro.md")),
            Some(1)
        );
        assert_eq!(
            most_specific_scope(&scopes, &url("/docs/api/auth.md")),
            Some(2)
        );
        // The root covers everything, so nothing is ungoverned.
        assert_eq!(
            most_specific_scope(&scopes, &url("/elsewhere/page.md")),
            Some(0)
        );
    }

    #[test]
    fn hash_corpus_separates_sensitive_locations_from_literal_redaction_markers() {
        let token_doc = PageDocument {
            path: "https://example.com/docs?token=ghp_123456789012345678901234567890123456"
                .to_owned(),
            body: "# Doc\n\nBody\n".to_owned(),
            page_url: Some(
                "https://example.com/docs?token=ghp_123456789012345678901234567890123456"
                    .to_owned(),
            ),
        };
        let literal_doc = PageDocument {
            path: "https://example.com/docs?token=[REDACTED:github_token]".to_owned(),
            body: "# Doc\n\nBody\n".to_owned(),
            page_url: Some("https://example.com/docs?token=[REDACTED:github_token]".to_owned()),
        };

        let (token_hash, token_sensitive) = hash_corpus(&[token_doc], "settings");
        let (literal_hash, literal_sensitive) = hash_corpus(&[literal_doc], "settings");

        assert!(token_sensitive);
        assert!(!literal_sensitive);
        assert_ne!(token_hash, literal_hash);
    }

    #[test]
    fn hash_corpus_preserves_line_endings_while_dedup_collapses_them() {
        let lf = PageDocument {
            path: "https://example.com/a.md".to_owned(),
            body: "# A\n\nalpha\n".to_owned(),
            page_url: None,
        };
        let crlf = PageDocument {
            path: "https://example.com/a.md".to_owned(),
            body: "# A\r\n\r\nalpha\r\n".to_owned(),
            page_url: None,
        };

        let (lf_hash, lf_sensitive) = hash_corpus(std::slice::from_ref(&lf), "settings");
        let (crlf_hash, crlf_sensitive) = hash_corpus(std::slice::from_ref(&crlf), "settings");

        assert!(!lf_sensitive);
        assert!(!crlf_sensitive);
        assert_ne!(lf_hash, crlf_hash);

        let mut docs = vec![lf, crlf];
        assert_eq!(dedup_pages(&mut docs), 1);
        assert_eq!(docs.len(), 1);
    }
}
