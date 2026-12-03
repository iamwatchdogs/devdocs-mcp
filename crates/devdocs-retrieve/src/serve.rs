//! The serving pipeline (docs/implementation/08 §Query pipeline).
//!
//! `Query → resolve (library, version) → plan rungs → execute rungs → RRF
//! fusion (k=60) → budget pack → result envelope`. The serve layer owns
//! the version policy application, the migration-question rung, and the
//! `open`/`verify` read paths; the CLI edge maps
//! [`RetrieveError`] onto the model error and exit codes.

use std::path::Path;

use devdocs_model::LicenseStatus;
use devdocs_model::envelope::{ResultEnvelope, ResultItem, SourceSummary};
use devdocs_model::error::MissReason;
use devdocs_model::{VersionStatus, now_rfc3339};
use devdocs_store::{Hit, Store};

use crate::budget::pack;
use crate::error::{RetrieveError, UsageError};
use crate::fusion::fuse;
use crate::item::{match_ref, to_result_item};
use crate::matchexpr::rung_match_expr;
use crate::resolver::{ProjectContext, Query, resolve};
use crate::rung::{
    Scope, fts_rung, symbol_quarantined_count, symbol_rung, symbol_rungs, symbol_rungs_attempt,
};
use crate::version::{Version, is_migration_query, pick};

/// The search/open knobs the CLI carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// The result count cap (docs/08: `--limit`, default 8).
    pub limit: u32,
    /// The output budget in tokens (docs/08: `--max-tokens`, default 2000).
    pub max_tokens: u64,
    /// The RRF constant (docs/08: k = 60).
    pub rrf_k: u32,
    /// The resume point: the last served chunk id (`search`) or the char
    /// offset (`open`) the next page continues after.
    pub cursor: Option<u64>,
    /// The session id the search serves under (`--session`,
    /// docs/implementation/08 §Session dedup). `None` — the eval,
    /// open/verify, and symbol paths — reads and writes no trajectory
    /// state at all.
    pub session: Option<String>,
    /// Whether returned content is recorded in the session.
    pub record_session: bool,
}

impl Plan {
    /// The documented defaults: limit 8, max-tokens 2000, k 60, no cursor,
    /// no session.
    #[must_use]
    pub fn defaults() -> Self {
        Self {
            limit: 8,
            max_tokens: 2000,
            rrf_k: crate::fusion::RRF_K_DEFAULT,
            cursor: None,
            session: None,
            record_session: true,
        }
    }
}

/// The packed pipeline outcome: the hits in served order with their fusion
/// scores, the pack state, and the per-item status inputs.
#[derive(Debug, Clone)]
pub struct PackedSearch {
    /// The packed hits with their fusion scores, in served order.
    pub items: Vec<(Hit, f64)>,
    /// Whether the token budget cut the page.
    pub truncated: bool,
    /// The resume cursor, when the budget cut the page.
    pub next_cursor: Option<String>,
    /// The pick status the version policy applied.
    pub pick_status: VersionStatus,
    /// The version the pipeline served, when one was picked.
    pub served_version: Option<String>,
    /// The requested version text, when the query carried one.
    pub requested_text: Option<String>,
    /// The symbol-rung (rung 1) hits as captured before fusion and packing
    /// — the eval harness's symbol-recall input, independent of what the
    /// budget pack served (docs/implementation/14 §Metrics). Empty for
    /// session searches, which stream their candidate rungs to disk.
    pub symbol_rung_hits: Vec<Hit>,
}

/// Runs the search pipeline end to end.
///
/// `project` is the directory the resolver starts its lockfile walk from —
/// the CLI passes the current directory.
///
/// # Errors
/// [`RetrieveError::Miss`] on the cold-miss paths (exit 2),
/// [`RetrieveError::Usage`] for a broken cursor (exit 1), and
/// [`RetrieveError::Store`] for store failures (exit 3).
pub fn search(
    store: &Store,
    query: &Query,
    project: &Path,
    plan: &Plan,
) -> Result<ResultEnvelope, RetrieveError> {
    // The expiry sweep runs at the top of every public read path
    // (docs/implementation/07 §License gate): a source whose recorded
    // expiry has passed drops out at the next query, not the next sync.
    store.sweep_expired(&now_rfc3339())?;
    let ctx = ProjectContext::detect(project);
    search_with_context(store, query, &ctx, plan)
}

/// The search pipeline with a caller-supplied project context: the eval
/// harness passes an empty context so host lockfiles never leak into a
/// run, while the CLI keeps the lockfile walk.
///
/// # Errors
/// The same paths as [`search`].
pub fn search_with_context(
    store: &Store,
    query: &Query,
    ctx: &ProjectContext,
    plan: &Plan,
) -> Result<ResultEnvelope, RetrieveError> {
    let packed = search_packed(store, query, ctx, plan)?;
    let libraries: std::collections::HashSet<_> = packed
        .items
        .iter()
        .map(|(hit, _)| hit.library.as_str())
        .collect();
    for library in libraries {
        if let Err(error) = store.record_library_query(library) {
            tracing::warn!(library, %error, "could not record library activity");
        }
    }
    let results: Vec<ResultItem> = packed
        .items
        .iter()
        .map(|(hit, score)| {
            let status = item_status(
                &hit.version,
                packed.served_version.as_deref(),
                packed.requested_text.as_deref(),
                packed.pick_status,
            );
            to_result_item(hit, packed.requested_text.as_deref(), status, *score)
        })
        .collect();
    Ok(ResultEnvelope {
        results,
        truncated: packed.truncated,
        next_cursor: packed.next_cursor,
        served_at: now_rfc3339(),
    })
}

/// The search pipeline through fusion, cursor resume, and the budget pack,
/// returning the packed hits instead of the envelope — callers that grade
/// raw hits (the eval harness) skip the envelope mapping.
///
/// # Errors
/// The same paths as [`search`].
pub fn search_packed(
    store: &Store,
    query: &Query,
    ctx: &ProjectContext,
    plan: &Plan,
) -> Result<PackedSearch, RetrieveError> {
    if plan.session.is_some() {
        return search_session_packed(store, query, ctx, plan);
    }
    let resolved = resolve(query, ctx);

    let served = version_pick(store, &resolved)?;
    let headroom = plan.limit.saturating_mul(4).max(1);
    let mut rung_hits: Vec<Vec<Hit>> = match &served {
        Some(pinned) => symbol_rungs(store, &query.text, &pinned.source_ids, headroom, 0)?.0,
        None => vec![symbol_rung(
            store,
            &query.text,
            scope_for(&resolved),
            headroom,
        )?],
    };
    // The rung-1 output, captured before the FTS rungs land in
    // `rung_hits`: the union of the symbol rung's lists.
    let symbol_rung_hits = rung_hits.iter().flatten().cloned().collect();
    let (pick_status, served_version, requested_text) = version_rung_hits(
        store,
        query,
        &resolved,
        headroom,
        &mut rung_hits,
        served.as_ref(),
    )?;

    // Fuse the rungs and pack under the count cap and the token budget.
    let fused = fuse(plan.rrf_k, &rung_hits);
    if fused.is_empty() {
        return Err(empty_fusion_miss(
            store,
            query,
            &resolved,
            served.as_ref(),
            headroom,
        )?);
    }
    // The review-flag confidence penalty (docs/implementation/07
    // §Injection filter) — see [`apply_review_penalty`]. The fused order
    // stays as fused — the penalty moves the reported confidence, not the
    // packed rank.
    let penalized = apply_review_penalty(fused);
    let penalized = resume_after_cursor(penalized, plan.cursor)?;

    let packed = pack(
        penalized,
        usize::try_from(plan.limit).unwrap_or(usize::MAX),
        plan.max_tokens,
    );
    Ok(PackedSearch {
        items: packed.items,
        truncated: packed.truncated,
        next_cursor: packed.next_cursor,
        pick_status,
        served_version,
        requested_text,
        symbol_rung_hits,
    })
}

// The miss check reads only a small number of matching rows.
const SESSION_PAGE_SIZE: u32 = 128;
const SESSION_SNAPSHOT_RETRIES: usize = 3;

fn spill_symbols(
    store: &Store,
    query: &Query,
    resolved: &crate::resolver::Resolved,
    served: Option<&ServedVersion>,
    spill: &devdocs_store::FusionSpill,
) -> Result<bool, RetrieveError> {
    use devdocs_store::SymbolScope;
    let normalized = crate::rung::normalize_symbol(&query.text);
    if normalized.is_empty() {
        return Ok(false);
    }
    let scopes = match served {
        Some(pinned) => pinned
            .source_ids
            .iter()
            .copied()
            .map(SymbolScope::Source)
            .collect(),
        None => vec![match scope_for(resolved) {
            Scope::All => SymbolScope::All,
            Scope::Library(name) => SymbolScope::Library(name.to_owned()),
            Scope::Source(id) => SymbolScope::Source(id),
        }],
    };
    for (mode, candidate) in crate::rung::ladder_attempts(&normalized) {
        let mut found = false;
        for scope in &scopes {
            if !store
                .search_symbols(&candidate, mode, scope.clone(), 1, 0)?
                .is_empty()
            {
                found = true;
                break;
            }
        }
        if found {
            for scope in &scopes {
                store.visit_symbols(
                    &candidate,
                    mode,
                    scope.clone(),
                    u32::MAX,
                    0,
                    |hit, rank| spill.push(&hit, rank),
                )?;
            }
            return Ok(true);
        }
    }
    Ok(false)
}

fn spill_text_rung(
    store: &Store,
    query: &Query,
    scope: devdocs_store::FtsScope<'_>,
    spill: &devdocs_store::FusionSpill,
) -> Result<bool, RetrieveError> {
    let expr = rung_match_expr(&query.text);
    Ok(store.visit_fts(&expr, scope, |hit, rank| spill.push(&hit, rank))?)
}

fn session_candidates(
    store: &Store,
    query: &Query,
    resolved: &crate::resolver::Resolved,
    served: Option<&ServedVersion>,
    spill: &devdocs_store::FusionSpill,
) -> Result<bool, RetrieveError> {
    use devdocs_store::FtsScope;
    let mut any = spill_symbols(store, query, resolved, served, spill)?;
    if let Some(pinned) = served {
        any |= spill_text_rung(
            store,
            query,
            FtsScope::LibraryVersion(&pinned.library, pinned.served.as_str()),
            spill,
        )?;
        if is_migration_query(&query.text)
            && let Some(older) = nearest_older(&pinned.available, &pinned.served)
            && let Some(id) = store.find_source(&pinned.library, older.as_str())?
        {
            any |= spill_text_rung(store, query, FtsScope::Source(id), spill)?;
        }
    } else {
        if query.library.is_some() {
            return Err(MissReason::NotIndexed.into());
        }
        let mut version_hits = false;
        if let Some(version) = query.version.as_deref() {
            version_hits = spill_text_rung(store, query, FtsScope::Version(version), spill)?;
        }
        if !version_hits {
            any |= spill_text_rung(store, query, FtsScope::All, spill)?;
        }
        any |= version_hits;
    }
    Ok(any)
}

type SelectedHashes = Vec<(i64, Vec<[u8; 32]>)>;

fn select_session_page(
    snapshot: &Store,
    session: &str,
    spill: &devdocs_store::FusionSpill,
    plan: &Plan,
) -> Result<(crate::budget::Packed, SelectedHashes), RetrieveError> {
    let mut items: Vec<(Hit, f64)> = Vec::new();
    let mut selected_hashes: Vec<(i64, Vec<[u8; 32]>)> = Vec::new();
    let mut in_page = std::collections::HashSet::new();
    let mut used = 0_u64;
    let mut waiting = plan.cursor;
    let mut truncated = false;
    spill.visit(|hit, fused_score| -> Result<bool, RetrieveError> {
        if let Some(cursor) = waiting {
            if hit.chunk_id == i64::try_from(cursor).unwrap_or(-1) {
                waiting = None;
            }
            return Ok(true);
        }
        let snippet = crate::item::served_snippet(&hit);
        let hashes = (!snippet.is_empty())
            .then(|| [hit.content_hash, devdocs_store::content_hash(&snippet)]);
        if let Some(hashes) = hashes
            && (in_page.contains(&hashes[0])
                || in_page.contains(&hashes[1])
                || snapshot.has_session_hash(session, &hashes[0])?
                || snapshot.has_session_hash(session, &hashes[1])?)
        {
            return Ok(true);
        }
        let cost = u64::from(hit.token_count);
        if items.len() >= usize::try_from(plan.limit.max(1)).unwrap_or(usize::MAX)
            || (!items.is_empty() && used.saturating_add(cost) > plan.max_tokens)
        {
            truncated = true;
            return Ok(false);
        }
        let hashes = hashes.map_or_else(Vec::new, |hashes| hashes.to_vec());
        in_page.extend(hashes.iter().copied());
        selected_hashes.push((hit.chunk_id, hashes));
        used += cost;
        let confidence = if hit.review_flagged {
            fused_score * REVIEW_FLAG_PENALTY
        } else {
            fused_score
        };
        items.push((hit, confidence));
        Ok(true)
    })?;
    if let Some(cursor) = waiting {
        return Err(UsageError::UnknownCursor(cursor.to_string()).into());
    }
    let next_cursor = if truncated {
        items.last().map(|(hit, _)| hit.chunk_id.to_string())
    } else {
        None
    };
    let page = crate::budget::Packed {
        items,
        truncated,
        next_cursor,
    };
    Ok((page, selected_hashes))
}

fn search_session_packed(
    store: &Store,
    query: &Query,
    ctx: &ProjectContext,
    plan: &Plan,
) -> Result<PackedSearch, RetrieveError> {
    let session = plan.session.as_deref().unwrap_or_default();
    for _ in 0..SESSION_SNAPSHOT_RETRIES {
        let (snapshot, marker) = store.search_snapshot(session)?;
        if snapshot.is_legacy_session(session)? {
            return Err(UsageError::LegacySession.into());
        }
        let resolved = resolve(query, ctx);
        let served = version_pick(&snapshot, &resolved)?;
        let spill = devdocs_store::FusionSpill::new()?;
        if !session_candidates(&snapshot, query, &resolved, served.as_ref(), &spill)? {
            return Err(empty_fusion_miss(
                &snapshot,
                query,
                &resolved,
                served.as_ref(),
                SESSION_PAGE_SIZE,
            )?);
        }
        spill.finish(plan.rrf_k)?;
        let picked = served.as_ref().map_or(VersionStatus::Alias, |s| s.status);
        let served_version = served.as_ref().map(|s| s.served.as_str().to_owned());
        let requested_text = if served.is_some() {
            resolved.version.clone()
        } else {
            query.version.clone()
        };
        let (page, selected_hashes) = select_session_page(&snapshot, session, &spill, plan)?;
        let result = snapshot.claim_snapshot(
            marker,
            session,
            &now_rfc3339(),
            |claim, legacy| -> Result<crate::budget::Packed, RetrieveError> {
                if legacy {
                    return Err(UsageError::LegacySession.into());
                }
                if plan.record_session {
                    for (id, hashes) in &selected_hashes {
                        claim.record(*id, hashes)?;
                    }
                }
                Ok(page)
            },
        )?;
        if let Some(packed) = result {
            return Ok(PackedSearch {
                items: packed.items,
                truncated: packed.truncated,
                next_cursor: packed.next_cursor,
                pick_status: picked,
                served_version,
                requested_text,
                symbol_rung_hits: Vec::new(),
            });
        }
    }
    Err(devdocs_store::StoreError::SnapshotChanged.into())
}

/// The exact symbol lookup (docs/08 §CLI contract: `devdocs symbol
/// <library@version> <symbol>`). The target resolves first — a library the
/// index lacks is [`MissReason::NotIndexed`], a version it lacks is
/// [`MissReason::VersionAbsent`] — then the symbol rung runs alone through
/// the same fusion-and-pack path (docs/implementation/08 §Retrieval ladder:
/// cheap, decisive). A pinned version scopes the rung to that version's
/// sources; without one the rung pins to the highest active version's
/// sources under the alias rule, the items keeping the alias status. A
/// resolved target whose lookup serves nothing is the
/// [`MissReason::SymbolAbsent`] miss (docs/implementation/13 §M5).
///
/// # Errors
/// [`RetrieveError::Miss`] on the miss paths (exit 2) and
/// [`RetrieveError::Store`] for store failures.
pub fn symbol(
    store: &Store,
    library: &str,
    version: Option<&str>,
    symbol: &str,
    plan: &Plan,
) -> Result<ResultEnvelope, RetrieveError> {
    let headroom = plan.limit.saturating_mul(4).max(1);
    let (source_ids, served_version) = symbol_target_sources(store, library, version)?;
    // The ladder attempts ran across the pinned sources — the first
    // attempt with a non-empty union fixed the match mode — so one
    // source's exact hit beats another source's prefix-only match; fusion
    // ranks that attempt's per-source rungs, ties by chunk id. Pagination
    // walks headroom-sized windows past the retrieval head.
    let fused = symbol_stream(store, symbol, &source_ids, plan, headroom)?;
    let Some(fused) = fused else {
        // The quarantined-only check (docs/implementation/07 §Injection
        // filter): the rungs matched only quarantined chunks — the pinned
        // sources carry a symbol the query named, the serving queries
        // dropped them — names `quarantined_only` instead of
        // `symbol_absent`.
        let mut quarantined = 0usize;
        for id in &source_ids {
            quarantined += symbol_quarantined_count(store, symbol, Scope::Source(*id))?;
        }
        if quarantined > 0 {
            return Err(MissReason::QuarantinedOnly.into());
        }
        return Err(MissReason::SymbolAbsent.into());
    };
    let pick_status = if served_version.is_some() {
        VersionStatus::Verified
    } else {
        VersionStatus::Alias
    };
    let packed = pack(
        apply_review_penalty(fused),
        usize::try_from(plan.limit).unwrap_or(usize::MAX),
        plan.max_tokens,
    );
    let results: Vec<ResultItem> = packed
        .items
        .iter()
        .map(|(hit, score)| {
            let status = item_status(
                &hit.version,
                served_version.as_deref(),
                version,
                pick_status,
            );
            to_result_item(hit, version, status, *score)
        })
        .collect();
    Ok(ResultEnvelope {
        results,
        truncated: packed.truncated,
        next_cursor: packed.next_cursor,
        served_at: now_rfc3339(),
    })
}

/// The pinned sources of one symbol lookup target: both branches pin — a
/// pinned version resolves to its sources, a bare library to the highest
/// active version's sources (the alias rule, docs/08 §Version policy), so
/// a stale version's lower chunk ids never surface first. Returns the
/// source ids and the served version, `Some` only for a pinned one — the
/// normalized request label, so the item status compares against the
/// stored version form.
///
/// # Errors
/// [`RetrieveError::Miss`] with [`MissReason::NotIndexed`] when the
/// library has no active version, with [`MissReason::VersionAbsent`] when
/// the served version resolves to no source, [`RetrieveError::Store`] for
/// store failures.
fn symbol_target_sources(
    store: &Store,
    library: &str,
    version: Option<&str>,
) -> Result<(Vec<i64>, Option<String>), RetrieveError> {
    let available: Vec<Version> = store
        .library_versions(library)?
        .into_iter()
        .map(Version::from)
        .collect();
    if available.is_empty() {
        return Err(MissReason::NotIndexed.into());
    }
    // A pinned request serves the normalized label (a SHA lowercases), so
    // `item_status` compares items against the stored form, not the raw
    // request casing; the unpinned request serves the highest active
    // version, and its served-version element stays `None` so the items
    // keep the alias status.
    let (served, served_version) = match version {
        Some(version) => {
            let normalized = normalize_sha(version);
            let served_version = Some(normalized.clone());
            (normalized, served_version)
        }
        None => (
            pick(&available, None)
                .version
                .ok_or(MissReason::NotIndexed)?
                .as_str()
                .to_owned(),
            None,
        ),
    };
    let source_ids = store.find_sources(library, &served)?;
    if source_ids.is_empty() {
        return Err(MissReason::VersionAbsent.into());
    }
    Ok((source_ids, served_version))
}

/// The stored label for a pinned lookup: a git commit SHA is stored
/// lowercase, so an exactly-40-hex request matches case-insensitively
/// (the same rule `version::pick` applies); a tag keeps its casing.
#[must_use]
fn normalize_sha(version: &str) -> String {
    let is_sha = version.len() == 40 && version.bytes().all(|b| b.is_ascii_hexdigit());
    if is_sha {
        version.to_ascii_lowercase()
    } else {
        version.to_owned()
    }
}

/// Walks the pinned symbol stream window by window. Window 0 runs the
/// ladder and fixes the match attempt; with a cursor, further
/// headroom-sized windows fetch past the retrieval head — every store
/// query stays bounded — until the cursor is found and the tail covers
/// the page with one lookahead row, which keeps the packed `truncated`
/// flag honest. Returns `None` when the lookup matched nothing at all —
/// the [`MissReason::SymbolAbsent`] miss input.
///
/// # Errors
/// [`RetrieveError::Usage`] for a cursor the stream never served,
/// [`RetrieveError::Store`] for store failures.
fn symbol_stream(
    store: &Store,
    symbol: &str,
    source_ids: &[i64],
    plan: &Plan,
    headroom: u32,
) -> Result<Option<Vec<(Hit, f64)>>, RetrieveError> {
    let head = usize::try_from(headroom).unwrap_or(usize::MAX);
    let limit = usize::try_from(plan.limit).unwrap_or(usize::MAX);
    let mut stream: Vec<(Hit, f64)> = Vec::new();
    let mut attempt: Option<usize> = None;
    let mut window: u32 = 0;
    loop {
        let offset = window.saturating_mul(headroom);
        let rungs = if let Some(index) = attempt {
            symbol_rungs_attempt(store, symbol, source_ids, headroom, offset, index)?
        } else {
            let (rungs, won) = symbol_rungs(store, symbol, source_ids, headroom, offset)?;
            attempt = won;
            rungs
        };
        // A rung at the full window marks the store's LIMIT: more windows
        // may follow.
        let more = rungs.iter().any(|rung| rung.len() >= head);
        stream.extend(fuse(plan.rrf_k, &rungs));
        if window == 0 && stream.is_empty() {
            return Ok(None);
        }
        let Some(cursor) = plan.cursor else {
            // No cursor: the first page serves the retrieval head.
            return Ok(Some(stream));
        };
        let id = i64::try_from(cursor).unwrap_or(-1);
        match stream.iter().position(|(hit, _)| hit.chunk_id == id) {
            Some(position) => {
                // One row past the limit keeps `truncated` honest; the
                // store running out does the same.
                if stream.len() - (position + 1) > limit || !more {
                    return Ok(Some(stream[position + 1..].to_vec()));
                }
            }
            // The cursor names no served chunk and the store ran out.
            None if !more => {
                return Err(UsageError::UnknownCursor(cursor.to_string()).into());
            }
            // Not found yet, more windows may follow.
            None => {}
        }
        window += 1;
    }
}

/// The fallback rungs (docs/08 §Version resolution, step 4): search every
/// approved source. A version that the index carries narrows the fallback
/// to it — the flags carry top precedence (docs/08 §Version resolution,
/// step 1). An absent version follows the fallback ladder instead: serve
/// the nearest available and label it (docs/08 §Version policy). Per-item
/// status stays the alias default; an exact-request hit verifies through
/// `item_status`.
///
/// # Errors
/// [`RetrieveError::Store`] for store failures.
fn fallback_rung_hits(
    store: &Store,
    query: &Query,
    version: Option<&str>,
    headroom: u32,
    rung_hits: &mut Vec<Vec<Hit>>,
) -> Result<(VersionStatus, Option<String>, Option<String>), RetrieveError> {
    match version {
        Some(version) => {
            let expr = rung_match_expr(&query.text);
            let scoped = store.search_fts_version(&expr, version, headroom)?;
            if scoped.is_empty() {
                rung_hits.push(fts_rung(store, &query.text, Scope::All, headroom)?);
            } else {
                rung_hits.push(scoped);
            }
        }
        None => rung_hits.push(fts_rung(store, &query.text, Scope::All, headroom)?),
    }
    Ok((VersionStatus::Alias, None, version.map(str::to_owned)))
}

/// The version a resolved library serves, computed once for the whole
/// search: the pick outcome, the pinned source ids of the served version,
/// and the available versions (the migration rung's input).
struct ServedVersion {
    /// The library the pick served, for the migration rung's lookup.
    library: String,
    /// The served version.
    served: Version,
    /// The status the served results carry.
    status: VersionStatus,
    /// Every active source of the `(library, version)` pair.
    source_ids: Vec<i64>,
    /// Every active version the library carries.
    available: Vec<Version>,
}

/// The version pick over a resolved library's available versions
/// (docs/08 §Version resolution), with the served version's pinned source
/// ids. `None` when no library resolved or the index carries no active
/// version for it — the caller turns that into the weak-hint fallback or
/// the `not_indexed` miss.
///
/// # Errors
/// [`RetrieveError::Store`] for store failures.
fn version_pick(
    store: &Store,
    resolved: &crate::resolver::Resolved,
) -> Result<Option<ServedVersion>, RetrieveError> {
    let Some(library) = &resolved.library else {
        return Ok(None);
    };
    let available: Vec<Version> = store
        .library_versions(library)?
        .into_iter()
        .map(Version::from)
        .collect();
    if available.is_empty() {
        return Ok(None);
    }
    let picked = pick(&available, resolved.version.as_deref());
    let Some(served) = picked.version else {
        return Ok(None);
    };
    let source_ids = store.find_sources(library, served.as_str())?;
    if source_ids.is_empty() {
        return Ok(None);
    }
    Ok(Some(ServedVersion {
        library: library.clone(),
        served,
        status: picked.status,
        source_ids,
        available,
    }))
}

/// The version-resolution rungs (docs/08 §Version resolution): with a
/// served version (precomputed by [`version_pick`]), the pinned sources'
/// FTS rung plus the migration-question rung via [`nearest_older`];
/// without one, the fallback rungs via [`fallback_rung_hits`]. Appends
/// the rungs to `rung_hits` and returns the per-item status inputs — the
/// pick status, the served version, and the requested version.
///
/// # Errors
/// [`RetrieveError::Miss`] with `not_indexed` when a flag-named library
/// serves no version, [`RetrieveError::Store`] for store failures.
fn version_rung_hits(
    store: &Store,
    query: &Query,
    resolved: &crate::resolver::Resolved,
    headroom: u32,
    rung_hits: &mut Vec<Vec<Hit>>,
    served: Option<&ServedVersion>,
) -> Result<(VersionStatus, Option<String>, Option<String>), RetrieveError> {
    let Some(served) = served else {
        // No version serves. A flag-named library is the hard miss; the
        // weak hints — lockfile, query mention, no library at all —
        // degrade to the fallback (docs/08 §Version resolution, steps 2
        // through 4). A version rides along only from the flags (step 1),
        // never from the weak hint that named the absent library.
        if query.library.is_some() {
            return Err(MissReason::NotIndexed.into());
        }
        return fallback_rung_hits(store, query, query.version.as_deref(), headroom, rung_hits);
    };
    // The pinned scope serves every active origin of the
    // `(library, version)` pair; the schema allows several per pair.
    let expr = rung_match_expr(&query.text);
    rung_hits.push(store.search_fts_sources(&expr, &served.source_ids, headroom)?);
    if let Some(migration) = migration_rung(
        store,
        query,
        &served.library,
        &served.served,
        &served.available,
        headroom,
    )? {
        rung_hits.push(migration);
    }
    Ok((
        served.status,
        Some(served.served.as_str().to_owned()),
        resolved.version.clone(),
    ))
}

/// The migration-question rung: retrieve the served version and the
/// nearest older version, both labeled through their own `served_version`
/// (docs/08 §Version resolution). `None` when the query is not a
/// migration question or no older version is indexed.
///
/// # Errors
/// [`RetrieveError::Store`] for store failures.
fn migration_rung(
    store: &Store,
    query: &Query,
    library: &str,
    served: &Version,
    available: &[Version],
    headroom: u32,
) -> Result<Option<Vec<Hit>>, RetrieveError> {
    if !is_migration_query(&query.text) {
        return Ok(None);
    }
    let Some(older) = nearest_older(available, served) else {
        return Ok(None);
    };
    let Some(older_id) = store.find_source(library, older.as_str())? else {
        return Ok(None);
    };
    Ok(Some(fts_rung(
        store,
        &query.text,
        Scope::Source(older_id),
        headroom,
    )?))
}

/// The fixed confidence factor a review-flagged hit carries
/// (docs/implementation/07 §Injection filter).
const REVIEW_FLAG_PENALTY: f64 = 0.5;

/// Applies the review-flag confidence penalty to a fused list: a
/// review-flagged chunk serves, but its fused confidence carries the
/// fixed × 0.5 factor. The factor is a power of two, so the halving is
/// exact and identical-DB output stays byte-identical. Shared by the
/// search and symbol paths — both run "the same fusion-and-pack path"
/// (docs/implementation/08 §Retrieval ladder).
fn apply_review_penalty(fused: Vec<(Hit, f64)>) -> Vec<(Hit, f64)> {
    fused
        .into_iter()
        .map(|(hit, score)| {
            if hit.review_flagged {
                (hit, score * REVIEW_FLAG_PENALTY)
            } else {
                (hit, score)
            }
        })
        .collect()
}

/// The miss reason for a valid query that serves nothing (exit 2): the
/// reason distinguishes an empty index, a quarantined-only match set, and
/// a query that simply matched nothing (docs/08 §Error codes). A
/// direct-name query on a license-refused source (`expired`, `revoked`,
/// `denied`) names the refusal instead (docs/implementation/09 §License
/// gate enforcement points, point 5); plain `search` stays silent for
/// terminal sources — the store's unserved-license clause already keeps
/// them out of the rungs. When the rungs matched only quarantined chunks
/// — the store's serving queries dropped them — the miss names
/// `quarantined_only` so the operator knows the corpus carries the match
/// (docs/implementation/07 §Injection filter). The store failure
/// surfaces — the miss classification must not swallow it
/// (`.agents/instructions/` error-handling: no swallowed errors).
///
/// # Errors
/// [`RetrieveError::Store`] when the source listing or the quarantined
/// count fails.
fn empty_fusion_miss(
    store: &Store,
    query: &Query,
    resolved: &crate::resolver::Resolved,
    served: Option<&ServedVersion>,
    headroom: u32,
) -> Result<RetrieveError, RetrieveError> {
    if let Some(library) = query.library.as_deref()
        && license_blocked(store, library)?
    {
        return Ok(MissReason::LicenseBlocked.into());
    }
    // The quarantined count runs over the same match expression and scope
    // the serving rungs ran: the pinned source set when a version served,
    // else the library scope, else every active source. The FTS rungs
    // count through the FTS expression; the symbol rung counts through
    // the same ladder it walked — either rung matching only quarantined
    // chunks names the quarantined-only miss.
    let expr = rung_match_expr(&query.text);
    let (library, source_ids) = match served {
        Some(served) => (None, served.source_ids.as_slice()),
        None => (resolved.library.as_deref(), [].as_slice()),
    };
    let quarantined = store.count_quarantined_matches(&expr, library, source_ids, headroom)?;
    let symbol_quarantined = match served {
        Some(served) => {
            let mut total = 0usize;
            for id in &served.source_ids {
                total += symbol_quarantined_count(store, &query.text, Scope::Source(*id))?;
            }
            total
        }
        None => symbol_quarantined_count(store, &query.text, scope_for(resolved))?,
    };
    if quarantined > 0 || symbol_quarantined > 0 {
        return Ok(MissReason::QuarantinedOnly.into());
    }
    let has_active = store.list_sources()?.iter().any(|s| s.active);
    Ok(if has_active {
        MissReason::LowConfidence.into()
    } else {
        MissReason::NotIndexed.into()
    })
}

/// Whether the library's stored license state refuses retrieval: any row
/// sitting in the terminal refusal set (`expired`, `revoked`, `denied`)
/// blocks the library — a terminal state on any row deactivates every row
/// (docs/implementation/09 §License gate enforcement points, point 2).
/// The sweep has already run at the entry point, so a passed expiry reads
/// back as `expired`.
///
/// # Errors
/// [`RetrieveError::Store`] when the state read fails.
fn license_blocked(store: &Store, library: &str) -> Result<bool, RetrieveError> {
    let states = store.license_states(library)?;
    Ok(states.iter().copied().any(LicenseStatus::is_terminal))
}

/// Cursor resume: continue after the last served chunk id in the same
/// fusion order. No cursor serves the fusion from the top.
///
/// # Errors
/// [`RetrieveError::Usage`] for a cursor that names no served chunk.
fn resume_after_cursor(
    fused: Vec<(Hit, f64)>,
    cursor: Option<u64>,
) -> Result<Vec<(Hit, f64)>, RetrieveError> {
    let Some(cursor) = cursor else {
        return Ok(fused);
    };
    let position = fused
        .iter()
        .position(|(hit, _)| hit.chunk_id == i64::try_from(cursor).unwrap_or(-1))
        .ok_or_else(|| UsageError::UnknownCursor(cursor.to_string()))?;
    Ok(fused[position + 1..].to_vec())
}

/// Per-item status: the picked version carries the request's status.
/// Without a picked version (the unfiltered fallback), an exact-request
/// hit verifies and everything else is the alias default — or a near
/// version served.
fn item_status(
    hit_version: &str,
    served_version: Option<&str>,
    requested_text: Option<&str>,
    pick_status: VersionStatus,
) -> VersionStatus {
    match (served_version, requested_text) {
        (Some(served), _) if hit_version == served => pick_status,
        (None, Some(requested)) if hit_version == requested => VersionStatus::Verified,
        (None, None) => VersionStatus::Alias,
        // A near version served, or an exact request on the
        // unfiltered path that another version answered.
        _ => VersionStatus::Fallback,
    }
}

/// The rung scope for a resolution before the version policy narrows it.
fn scope_for(resolved: &crate::resolver::Resolved) -> Scope<'_> {
    match resolved.library.as_deref() {
        Some(library) => Scope::Library(library),
        None => Scope::All,
    }
}

/// The highest version strictly below the served one — the migration
/// rung's second target.
fn nearest_older(available: &[Version], served: &Version) -> Option<Version> {
    available
        .iter()
        .filter(|v| v.cmp_version(served) == std::cmp::Ordering::Less)
        .max_by(|a, b| a.cmp_version(b))
        .cloned()
}

/// Opens one chunk by `docs://` ref, bounded by the token budget
/// (docs/08 §CLI contract). The envelope carries the served page; when
/// the chunk exceeds the budget, the rest continues through `next_cursor`
/// — the chunk-at-open-time rule.
///
/// # Errors
/// [`RetrieveError::Usage`] for a malformed ref or cursor, [`RetrieveError::Miss`]
/// on the cold-miss paths, [`RetrieveError::Store`] for store failures.
pub fn open(store: &Store, doc_ref: &str, plan: &Plan) -> Result<ResultEnvelope, RetrieveError> {
    // The expiry sweep runs at the top of every public read path
    // (docs/implementation/07 §License gate): a source whose recorded
    // expiry has passed drops out at the next query, not the next sync.
    store.sweep_expired(&now_rfc3339())?;
    let parsed = devdocs_model::docref::ParsedRef::parse(doc_ref)
        .ok_or_else(|| UsageError::BadRef(doc_ref.to_owned()))?;
    let chunk = resolve_chunk(store, &parsed)?;

    // Page the chunk text through the budget. The per-char token cost
    // scales from the stored token_count, so the estimate is stable for
    // identical DB state. The first line always serves — an empty page
    // would serve nothing and lie about the budget. Below the snippet
    // stage the render gate keeps the page empty and the pagination never
    // starts (docs/09 enforcement point 4); the metadata still serves.
    let (page, used, truncated, next_cursor) =
        if crate::item::allows_verbatim(&chunk.license_status) {
            let total_tokens = u64::from(chunk.token_count).max(1);
            let total_chars = chunk.text.chars().count();
            let start = usize::try_from(plan.cursor.unwrap_or(0))
                .unwrap_or(0)
                .min(total_chars);
            // The cursor is a char offset (docs/08 §CLI contract:
            // pagination), so it maps to a byte offset before slicing —
            // `nth` walks to the char at `start`, and past the end it maps
            // to the full length.
            let start_byte = chunk
                .text
                .char_indices()
                .nth(start)
                .map_or(chunk.text.len(), |(byte, _)| byte);
            let rest = &chunk.text[start_byte..];
            let rest_chars = rest.chars().count();
            let mut page = String::new();
            let mut used: u64 = 0;
            for line in rest.split_inclusive('\n') {
                let cost = (u64::try_from(line.chars().count()).unwrap_or(u64::MAX))
                    .saturating_mul(total_tokens)
                    .saturating_div(u64::try_from(total_chars).unwrap_or(u64::MAX).max(1))
                    .max(1);
                if !page.is_empty() && used + cost > plan.max_tokens {
                    break;
                }
                page.push_str(line);
                used += cost;
            }
            let served_all = page.chars().count() >= rest_chars;
            let truncated = !served_all;
            let next_cursor = if truncated {
                Some(
                    u64::try_from(start + page.chars().count())
                        .unwrap_or(u64::MAX)
                        .to_string(),
                )
            } else {
                None
            };
            (page, used, truncated, next_cursor)
        } else {
            (String::new(), 0, false, None)
        };

    let item = served_item(&chunk, doc_ref, Some(&parsed.version), &page, used, 1.0);

    Ok(ResultEnvelope {
        results: vec![item],
        truncated,
        next_cursor,
        served_at: now_rfc3339(),
    })
}

/// Resolves the active source for a parsed ref's `(library, version)`
/// pair, distinguishing the two cold-miss reasons. A direct ref on a
/// license-refused library (`expired`, `revoked`, `denied`) answers the
/// license miss before the indexed/absent checks
/// (docs/implementation/09 §License gate enforcement points, point 5).
fn resolve_source(store: &Store, library: &str, version: &str) -> Result<i64, RetrieveError> {
    if license_blocked(store, library)? {
        return Err(MissReason::LicenseBlocked.into());
    }
    if store.library_versions(library)?.is_empty() {
        return Err(MissReason::NotIndexed.into());
    }
    store
        .find_source(library, version)?
        .ok_or_else(|| MissReason::VersionAbsent.into())
}

/// Resolves a parsed ref to the chunk that serves it: the ref's active
/// source ([`resolve_source`], keeping its cold-miss mapping), that
/// source's chunks, and the ref match
/// ([`MissReason::LowConfidence`] when nothing matches).
fn resolve_chunk(
    store: &Store,
    parsed: &devdocs_model::docref::ParsedRef,
) -> Result<Hit, RetrieveError> {
    let source_id = resolve_source(store, &parsed.library, &parsed.version)?;
    let chunks = store.source_chunks(source_id)?;
    let chunk = match_ref(&chunks, parsed).ok_or(MissReason::LowConfidence)?;
    Ok(chunk.clone())
}

/// Builds the envelope item both ref-serving paths return. `open` and
/// `verify` each serve an exact pinned ref version, so the status is
/// always [`VersionStatus::Verified`] and the confidence full; `snippet`,
/// `token_count`, and `confidence` come from the caller because `open`
/// serves a budgeted page while `verify` serves the stored chunk.
fn served_item(
    chunk: &Hit,
    doc_ref: &str,
    requested_version: Option<&str>,
    snippet: &str,
    token_count: u64,
    confidence: f64,
) -> ResultItem {
    // The render gate (docs/09 enforcement point 4): below
    // `approved_snippet` no verbatim text serves; the metadata still does.
    // The served page runs through [`redact`] — the output-side second
    // gate (docs/implementation/09 §Secrets and redaction).
    let snippet = if crate::item::allows_verbatim(&chunk.license_status) {
        devdocs_model::redaction::redact(snippet)
    } else {
        String::new()
    };
    ResultItem {
        doc_ref: doc_ref.to_owned(),
        title: chunk
            .section_path
            .last()
            .cloned()
            .unwrap_or_else(|| chunk.library.clone()),
        section: chunk.section_path.join(" > "),
        snippet,
        examples: Vec::new(),
        source_url: chunk.result_source_url().to_owned(),
        source_commit: chunk.source_commit.clone().unwrap_or_default(),
        requested_version: requested_version.map(str::to_owned),
        served_version: chunk.version.clone(),
        version_status: VersionStatus::Verified,
        content_hash: crate::item::hex(&chunk.content_hash),
        license_status: chunk.license_status.clone(),
        fetched_at: chunk.fetched_at.clone(),
        adapter: chunk.adapter.clone(),
        extractor: chunk.extractor.clone(),
        // Attribution joins at the command layer from the declarative
        // config (docs/implementation/07 §License gate).
        attribution: None,
        confidence,
        token_count,
        code_caution: chunk.code_caution,
    }
}

/// Re-derives the content hash of the chunk a ref names and compares it
/// to the stored value (docs/implementation/06 §Hashing policy). The hash
/// covers the canonical body — the stored text without the contextual
/// header (docs/implementation/07 §Normalization pipeline stage 4).
///
/// # Errors
/// [`RetrieveError::Usage`] for a malformed ref, [`RetrieveError::Miss`]
/// on the cold-miss paths, [`RetrieveError::HashMismatch`] when the index
/// drifted, [`RetrieveError::Store`] for store failures.
pub fn verify(store: &Store, doc_ref: &str) -> Result<ResultEnvelope, RetrieveError> {
    // The expiry sweep runs at the top of every public read path
    // (docs/implementation/07 §License gate).
    store.sweep_expired(&now_rfc3339())?;
    let parsed = devdocs_model::docref::ParsedRef::parse(doc_ref)
        .ok_or_else(|| UsageError::BadRef(doc_ref.to_owned()))?;
    let chunk = resolve_chunk(store, &parsed)?;

    // Reconstruct the ingest-time contextual header
    // (docs/implementation/07 §Normalization pipeline stage 4) and strip
    // it; the hash covers the body alone. A text without the expected
    // header is itself drift and reports the mismatch honestly.
    // defensive: a chunk with an empty section path is reachable — the
    // placeholder ref `docs://<library>/v<version>/index` serves it — so
    // this arm derives the headerless shape and keeps the derivation
    // total.
    let header = if chunk.section_path.is_empty() {
        format!("[{} {}]", chunk.library, chunk.version)
    } else {
        format!(
            "[{} {} › {}]",
            chunk.library,
            chunk.version,
            chunk.section_path.join(" › ")
        )
    };
    let body = chunk
        .text
        .strip_prefix(&format!("{header}\n\n"))
        .unwrap_or(chunk.text.as_str());
    let rederived = devdocs_store::content_hash(body);
    if rederived != chunk.content_hash {
        return Err(RetrieveError::HashMismatch(format!(
            "ref {doc_ref}: stored {} does not match the re-derived {}",
            crate::item::hex(&chunk.content_hash),
            crate::item::hex(&rederived)
        )));
    }

    let item = served_item(
        &chunk,
        doc_ref,
        Some(&parsed.version),
        chunk.snippet.as_deref().unwrap_or(chunk.text.as_str()),
        u64::from(chunk.token_count),
        1.0,
    );

    Ok(ResultEnvelope {
        results: vec![item],
        truncated: false,
        next_cursor: None,
        served_at: now_rfc3339(),
    })
}

/// Lists the exact versions one library serves (docs/08 §CLI contract:
/// `devdocs versions <library> --json` is the per-library discovery
/// surface). Only active sources list — a withdrawn or replaced
/// generation is not an available version.
///
/// # Errors
/// [`RetrieveError::Miss`] with `not_indexed` when the library has no
/// active sources, [`RetrieveError::Store`] for store failures.
pub fn versions(
    store: &Store,
    library: &str,
) -> Result<ResultEnvelope<SourceSummary>, RetrieveError> {
    // The expiry sweep runs at the top of every public read path
    // (docs/implementation/07 §License gate).
    store.sweep_expired(&now_rfc3339())?;
    if store.library_versions(library)?.is_empty() {
        return Err(MissReason::NotIndexed.into());
    }
    let results: Vec<SourceSummary> = store
        .list_sources()?
        .into_iter()
        .filter(|s| s.active && s.library.eq_ignore_ascii_case(library))
        .collect();
    Ok(ResultEnvelope {
        results,
        truncated: false,
        next_cursor: None,
        served_at: now_rfc3339(),
    })
}

#[cfg(test)]
mod tests {
    // Tests use unwrap/expect for setup and asserts; a panic fails the test (tracked in #87).
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::served_item;
    use devdocs_store::Hit;

    fn chunk() -> Hit {
        let mut chunk = devdocs_testkit::sample_hit(1, 42);
        chunk.text = "text".to_owned();
        chunk.content_hash = [0xab; 32];
        chunk.source_url = "https://example.test/next".to_owned();
        chunk
    }

    /// The served item cites the chunk's page URL when the chunk carries
    /// one, and falls back to the source origin URL otherwise
    /// (docs/implementation/08 §Result envelope).
    #[test]
    fn served_item_prefers_the_page_url() {
        let mut with_page = chunk();
        with_page.page_url = Some("https://example.test/next/routing.html".to_owned());
        let item = served_item(
            &with_page,
            "docs://next.js/v16.2.9/index",
            None,
            "s",
            42,
            1.0,
        );
        assert_eq!(item.source_url, "https://example.test/next/routing.html");

        let without_page = chunk();
        let item = served_item(
            &without_page,
            "docs://next.js/v16.2.9/index",
            None,
            "s",
            42,
            1.0,
        );
        assert_eq!(item.source_url, "https://example.test/next");
    }

    use super::normalize_sha;

    /// A 40-hex request lowercases; tag casing and short or non-hex
    /// inputs pass through untouched.
    #[test]
    fn normalize_sha_lowercases_only_full_hex_requests() {
        assert_eq!(
            normalize_sha("ABCDEF0123456789ABCDEF0123456789ABCDEF01"),
            "abcdef0123456789abcdef0123456789abcdef01"
        );
        assert_eq!(normalize_sha("v1.0.0"), "v1.0.0");
        assert_eq!(normalize_sha("CAFEBABE"), "CAFEBABE");
        assert_eq!(normalize_sha("ghijkl"), "ghijkl");
    }

    /// A terminal row blocks the library even when a non-terminal
    /// rank-zero state ties it: any terminal state on any row deactivates
    /// every row (docs/implementation/09 §License gate enforcement points,
    /// point 2).
    #[test]
    fn a_terminal_row_blocks_retrieval_when_a_rank_zero_state_ties_it() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("docs.db");
        let store = devdocs_testkit::seed_source_status(&db, "acme", "1.0", "pending_review", None)
            .unwrap();
        devdocs_testkit::seed_source_status(&db, "acme", "2.0", "revoked", None).unwrap();
        assert!(super::license_blocked(&store, "acme").unwrap());
    }
}
