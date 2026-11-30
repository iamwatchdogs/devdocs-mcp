//! FTS5 search and symbol lookup over schema 0001.
//!
//! Ranking uses the documented per-column weights
//! `bm25(chunks_fts, 5.0, 1.0)` — the title column (breadcrumb plus symbol)
//! outranks the body 5 to 1 (docs/implementation/06 §FTS5 design decisions).

use rusqlite::params;

use crate::error::StoreError;
use crate::store::Store;

/// The placeholder the serving queries carry for the unserved-license
/// filter; [`fts_sql`] and [`plain_sql`] substitute
/// [`UNSERVED_LICENSE_CLAUSE`] for it when they compose the final SQL.
const LICENSE_PLACEHOLDER: &str = "{license_clause}";

/// The WHERE clause that drops sources whose license state cannot serve
/// content out of retrieval at query time (docs/implementation/09 §License
/// gate enforcement points, point 3): the terminal refusals (`denied`,
/// `expired`, `revoked`) plus the under-review state — `pending_review`
/// records no indexed content to hit (docs/implementation/07 §License
/// gate), and a reopened row stays active, so only this clause keeps it
/// out. One string, shared by every serving query through the
/// [`LICENSE_PLACEHOLDER`] in the composed SQL.
const UNSERVED_LICENSE_CLAUSE: &str =
    "AND s.license_status NOT IN ('denied', 'expired', 'revoked', 'pending_review')";

/// The placeholder the serving queries carry for the quarantine filter;
/// [`fts_sql`] and [`plain_sql`] substitute
/// [`UNSERVED_QUARANTINE_CLAUSE`] for it when they compose the final SQL.
const QUARANTINE_PLACEHOLDER: &str = "{quarantine_clause}";

/// The WHERE clause that drops quarantined chunks out of every serving
/// read at query time (docs/implementation/07 §Injection filter): a
/// quarantined chunk stays stored for the operator list but never serves,
/// even on an exact-text match. One string, shared by every serving query
/// through the [`QUARANTINE_PLACEHOLDER`] in the composed SQL.
const UNSERVED_QUARANTINE_CLAUSE: &str = "AND c.quarantined = 0";

/// The clause the quarantined-match count substitutes for the same
/// placeholder — it reads exactly the rows [`UNSERVED_QUARANTINE_CLAUSE`]
/// drops, so the miss classification counts what serving excluded
/// (docs/implementation/07 §Injection filter).
const QUARANTINED_ONLY_CLAUSE: &str = "AND c.quarantined = 1";

/// Scope of a paged full-text search.
#[derive(Debug, Clone, Copy)]
pub enum FtsScope<'a> {
    /// Search all sources.
    All,
    /// Search one library.
    Library(&'a str),
    /// Search one source.
    Source(i64),
    /// Search one version.
    Version(&'a str),
    /// Search one library and version.
    LibraryVersion(&'a str, &'a str),
    /// Search the specified sources.
    Sources(&'a [i64]),
}

/// One search or lookup result.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Hit {
    /// The chunk row (`chunks.chunk_id`).
    pub chunk_id: i64,
    /// The source the chunk belongs to.
    pub source_id: i64,
    /// Normalized library name.
    pub library: String,
    /// Exact version served.
    pub version: String,
    /// Breadcrumb of section titles.
    pub section_path: Vec<String>,
    /// Exact symbol this chunk documents, when one applies.
    pub symbol: Option<String>,
    /// The `symbols.kind` of the matched symbol entry, when the hit came
    /// through the symbol table.
    pub symbol_kind: Option<String>,
    /// `snippet()` FTS fragment; `None` for symbol and full-chunk reads.
    pub snippet: Option<String>,
    /// Full chunk text.
    pub text: String,
    /// Token count of `text`.
    pub token_count: u32,
    /// bm25 rank (lower is better); `None` for non-FTS reads.
    pub rank: Option<f64>,
    /// The stored sha256 of the chunk body (`chunks.content_hash`).
    pub content_hash: [u8; 32],
    /// The source's upstream origin URL.
    pub source_url: String,
    /// The linked-page URL the chunk's body came from; `None` when the
    /// chunk carries none (docs/implementation/07 §llms.txt adapter).
    pub page_url: Option<String>,
    /// The upstream commit the source was captured at, when known.
    pub source_commit: Option<String>,
    /// The source's license approval stage.
    pub license_status: String,
    /// Whether a filter rule annotated the chunk's code with a caution;
    /// content-derived, so it survives a release
    /// (docs/implementation/07 §Injection filter).
    pub code_caution: bool,
    /// Whether the filter flagged the chunk for operator review; does not
    /// block the serve (docs/implementation/07 §Injection filter).
    pub review_flagged: bool,
    /// The RFC 3339 time the source content was fetched (`sources.fetched_at`).
    pub fetched_at: String,
    /// The ingest adapter kind that produced the source (`sources.kind`).
    pub adapter: String,
    /// The extractor that produced the chunk text (`chunks.extractor`,
    /// docs/implementation/07 §Segmentation algorithm).
    pub extractor: String,
}

impl Hit {
    /// The URL a result cites: the linked page URL when the chunk
    /// carries one, else the source origin URL.
    #[must_use]
    pub fn result_source_url(&self) -> &str {
        self.page_url.as_deref().unwrap_or(&self.source_url)
    }

    /// The chunk's page URL path relative to the source root, when the
    /// chunk carries a usable page URL — the page part a `docs://` ref
    /// qualifies it with (docs/implementation/08 §Ref derivation).
    #[must_use]
    pub fn page_path(&self) -> Option<String> {
        self.page_url
            .as_deref()
            .and_then(devdocs_model::docref::page_path)
    }
}

/// Reads a `chunks.section_path` JSON string array out of a row column.
pub(crate) fn section_path(
    row: &rusqlite::Row<'_>,
    idx: usize,
    chunk_id: i64,
) -> rusqlite::Result<Vec<String>> {
    let raw: String = row.get(idx)?;
    serde_json::from_str(&raw).map_err(|source| {
        rusqlite::Error::FromSqlConversionFailure(
            idx,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::other(format!(
                "chunk {chunk_id}: section_path is not a JSON string array: {source}"
            ))),
        )
    })
}

/// The chunk and source columns both queries share, in a fixed order:
/// `chunk_id, source_id, library, version, section_path, symbol, text,
/// token_count, content_hash, origin_url, commit_sha, license_status,
/// page_url, code_caution, review_flagged` at indices 0..15, then
/// `extractor, adapter, fetched_at` at indices 15..18.
struct BaseColumns {
    chunk_id: i64,
    source_id: i64,
    library: String,
    version: String,
    section_path: Vec<String>,
    symbol: Option<String>,
    text: String,
    token_count: u32,
    content_hash: [u8; 32],
    source_url: String,
    source_commit: Option<String>,
    license_status: String,
    page_url: Option<String>,
    code_caution: bool,
    review_flagged: bool,
    extractor: String,
    adapter: String,
    fetched_at: String,
}

/// Reads [`BaseColumns`] from a row laid out at the shared column order.
fn base_columns(row: &rusqlite::Row<'_>) -> rusqlite::Result<BaseColumns> {
    let chunk_id: i64 = row.get(0)?;
    Ok(BaseColumns {
        chunk_id,
        source_id: row.get(1)?,
        library: row.get(2)?,
        version: row.get(3)?,
        section_path: section_path(row, 4, chunk_id)?,
        symbol: row.get(5)?,
        text: row.get(6)?,
        token_count: row.get(7)?,
        content_hash: hash_bytes(row, 8)?,
        source_url: row.get(9)?,
        source_commit: row.get(10)?,
        license_status: row.get(11)?,
        page_url: row.get(12)?,
        code_caution: row.get(13)?,
        review_flagged: row.get(14)?,
        extractor: row.get(15)?,
        adapter: row.get(16)?,
        fetched_at: row.get(17)?,
    })
}

/// Reads a `chunks.content_hash` BLOB into the fixed-size sha256 array.
fn hash_bytes(row: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<[u8; 32]> {
    let raw: Vec<u8> = row.get(idx)?;
    let bytes: [u8; 32] = raw.try_into().map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(
            idx,
            rusqlite::types::Type::Blob,
            Box::new(std::io::Error::other("content_hash is not 32 bytes")),
        )
    })?;
    Ok(bytes)
}

/// Maps an FTS row laid out at the shared column order to a [`Hit`] with
/// its `snippet()` fragment and bm25 rank (indices 18, 19).
fn fts_hit(row: &rusqlite::Row<'_>) -> rusqlite::Result<Hit> {
    let base = base_columns(row)?;
    Ok(Hit {
        chunk_id: base.chunk_id,
        source_id: base.source_id,
        library: base.library,
        version: base.version,
        section_path: base.section_path,
        symbol: base.symbol,
        symbol_kind: None,
        snippet: Some(row.get(18)?),
        text: base.text,
        token_count: base.token_count,
        rank: Some(row.get(19)?),
        content_hash: base.content_hash,
        source_url: base.source_url,
        source_commit: base.source_commit,
        license_status: base.license_status,
        page_url: base.page_url,
        code_caution: base.code_caution,
        review_flagged: base.review_flagged,
        fetched_at: base.fetched_at,
        adapter: base.adapter,
        extractor: base.extractor,
    })
}

/// Maps a non-FTS row (symbol lookups, full-chunk reads) laid out at the
/// shared column order to a [`Hit`] with no snippet and no rank.
fn plain_hit(row: &rusqlite::Row<'_>) -> rusqlite::Result<Hit> {
    let base = base_columns(row)?;
    Ok(Hit {
        chunk_id: base.chunk_id,
        source_id: base.source_id,
        library: base.library,
        version: base.version,
        section_path: base.section_path,
        symbol: base.symbol,
        symbol_kind: row.get(18)?,
        snippet: None,
        text: base.text,
        token_count: base.token_count,
        rank: None,
        content_hash: base.content_hash,
        source_url: base.source_url,
        source_commit: base.source_commit,
        license_status: base.license_status,
        page_url: base.page_url,
        code_caution: base.code_caution,
        review_flagged: base.review_flagged,
        fetched_at: base.fetched_at,
        adapter: base.adapter,
        extractor: base.extractor,
    })
}

/// The chunk and source column list every serving query shares, in the
/// fixed order the row readers ([`base_columns`]) index: `chunk_id`,
/// `source_id`, `library`, `version`, `section_path`, the symbol slot,
/// `text`, `token_count`, `content_hash`, `origin_url`, `commit_sha`,
/// `license_status`, `page_url`, `code_caution`, `review_flagged` at
/// indices 0..15, then `extractor`, the source `kind` as `adapter`, and
/// `fetched_at` at indices 15..18. Each query appends its query-specific
/// suffix columns behind them. The `$symbol` slot is the only difference
/// between [`BASE_COLUMNS`] and [`SYMBOL_BASE_COLUMNS`], so a column
/// added to one list cannot silently miss the other.
macro_rules! base_columns {
    ($symbol:literal) => {
        concat!(
            "c.chunk_id, c.source_id, s.library, s.version, c.section_path, ",
            $symbol,
            "c.text, c.token_count, c.content_hash, s.origin_url, s.commit_sha, \
             s.license_status, c.page_url, c.code_caution, c.review_flagged, \
             c.extractor, s.kind AS adapter, s.fetched_at"
        )
    };
}

/// The chunk and source column list, naming the chunk's primary symbol.
const BASE_COLUMNS: &str = base_columns!("c.symbol, ");

/// [`BASE_COLUMNS`] with `sym.symbol` in the `c.symbol` slot, for the
/// queries that drive off the `symbols` table: the hit then names the
/// matched symbol, not the chunk's primary symbol, so `Hit::symbol` and
/// `Hit::symbol_kind` describe the same row.
const SYMBOL_BASE_COLUMNS: &str = base_columns!("sym.symbol, ");

/// The FTS suffix columns behind [`BASE_COLUMNS`]: the `snippet()` fragment
/// at index 18 and the bm25 rank at index 19, with the documented weights.
const FTS_COLUMNS: &str = "snippet(chunks_fts, 1, '<mark>', '</mark>', '…', 16), \
     bm25(chunks_fts, 5.0, 1.0)";

/// The FROM/JOIN of the FTS queries: the fts table driving the chunk and
/// source joins.
const FTS_FROM: &str = "chunks_fts \
     JOIN chunks c ON c.chunk_id = chunks_fts.rowid \
     JOIN sources s ON s.source_id = c.source_id";

/// The WHERE clause shared by the three FTS shapes, before the scoping
/// predicate: the FTS match plus the active-source filter, then the
/// `{license_clause}` placeholder ([`UNSERVED_LICENSE_CLAUSE`]) that drops
/// unserved-license sources at query time
/// (docs/implementation/09 §License gate enforcement points, point 3),
/// then the `{quarantine_clause}` placeholder
/// ([`UNSERVED_QUARANTINE_CLAUSE`]) that drops quarantined chunks
/// (docs/implementation/07 §Injection filter).
const FTS_MATCH_CLAUSE: &str =
    "chunks_fts MATCH ?1 AND s.active = 1 {license_clause} {quarantine_clause}";

/// The library-scoped predicate, bound to `?3`, appended to
/// [`FTS_MATCH_CLAUSE`] before the limit — so the limit counts
/// same-library hits only. `COLLATE NOCASE` matches the retrieval-side
/// filter it replaces.
const FTS_LIBRARY_PREDICATE: &str = " AND s.library = ?3 COLLATE NOCASE";

/// The version-scoped predicate, bound to `?3`, appended to
/// [`FTS_MATCH_CLAUSE`] before the limit — the version-only fallback
/// path, where the request names a version but no library
/// (docs/implementation/08 §Version resolution, step 4). The comparison
/// is exact, like [`SOURCE_SQL`].
const FTS_VERSION_PREDICATE: &str = " AND s.version = ?3";

/// The source-scoped predicate, bound to `?3`, appended to
/// [`FTS_MATCH_CLAUSE`] before the limit — the exact-version serving path.
const FTS_SOURCE_PREDICATE: &str = " AND s.source_id = ?3";

/// The FROM/JOIN of the symbol lookup: the symbol table driving the chunk
/// and source joins.
/// The FROM/JOIN of the symbol lookup: the symbol table driving the chunk
/// and source joins. CROSS JOIN pins the loop order sym-first (SQLite
/// §Query planner, manual control of join order): every mode constrains
/// `sym.symbol` indexably, and the free reorder would otherwise drive from
/// `sources` and filter the symbol predicate per row instead of through
/// the symbol indexes.
const SYMBOL_FROM: &str = "symbols sym \
     CROSS JOIN chunks c ON c.chunk_id = sym.chunk_id \
     CROSS JOIN sources s ON s.source_id = c.source_id";

/// The symbol-lookup WHERE clause: the exact symbol of one source, active
/// only, with the unserved-license and quarantine placeholders.
const SYMBOL_CLAUSE: &str =
    "sym.symbol = ?1 AND c.source_id = ?2 AND s.active = 1 {license_clause} {quarantine_clause}";

/// How a symbol query matches the stored `symbols.symbol` values, from the
/// strongest shape down (docs/implementation/08 §Retrieval ladder, the
/// symbol exact step).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolMatch {
    /// The whole identifier, byte-exact.
    Exact,
    /// The identifier starts with the query, case-sensitively — the
    /// completion shape (`useR` matches `useRouter`).
    CaseSensitivePrefix,
    /// The identifier equals the query or starts with it,
    /// case-insensitively; exact matches rank before prefixes.
    CaseInsensitive,
}

/// The source narrowing of a symbol query, the
/// [`Store::search_fts_library`]/[`Store::search_fts_source`] shapes
/// carried as one argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SymbolScope {
    /// Every active source.
    All,
    /// Active sources of one library, case-insensitive on the name.
    Library(String),
    /// One exact source id.
    Source(i64),
}

/// Escapes `prefix` for a SQLite `GLOB` pattern head, so the identifier
/// characters `[`, `*`, and `?` match themselves.
fn glob_escape(prefix: &str) -> String {
    prefix
        .replace('[', "[[]")
        .replace('*', "[*]")
        .replace('?', "[?]")
}

/// Escapes `prefix` for a SQLite `LIKE` pattern head under the `\` escape,
/// so `%` and `_` in an identifier match themselves.
fn like_escape(prefix: &str) -> String {
    prefix
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// The WHERE predicate, the match-quality expression, and the escaped
/// match pattern of one symbol-match mode. `?1` binds the raw identifier
/// (equality and match quality); the complete pattern sits at
/// `pattern_idx` in the prefix modes (bound whole, not concatenated in
/// SQL, so LIKE and GLOB can use a prefix index) and Exact carries none —
/// the serving query passes 3 (the pattern sits behind the `LIMIT ?2`),
/// the unbounded count passes 2. The quality expression orders exact
/// matches before prefixes, inside the per-chunk pick and across chunks.
fn match_shape(
    mode: SymbolMatch,
    symbol: &str,
    pattern_idx: usize,
) -> (String, String, Option<String>) {
    match mode {
        SymbolMatch::Exact => (
            String::from("sym.symbol = ?1"),
            String::from("(sym.symbol = ?1)"),
            None,
        ),
        SymbolMatch::CaseSensitivePrefix => (
            format!("sym.symbol GLOB ?{pattern_idx}"),
            String::from("(sym.symbol = ?1)"),
            Some(format!("{}*", glob_escape(symbol))),
        ),
        SymbolMatch::CaseInsensitive => (
            // The prefix pattern already covers the exact match, so the
            // predicate is the LIKE alone — one indexable term. The
            // quality expression keeps exact matches ahead of prefixes.
            format!("sym.symbol LIKE ?{pattern_idx} ESCAPE '\\'"),
            String::from("(sym.symbol = ?1 COLLATE NOCASE)"),
            Some(format!("{}%", like_escape(symbol))),
        ),
    }
}

/// The scope WHERE clause and its bind value at `?idx`.
fn scope_filter(scope: SymbolScope, idx: usize) -> (String, Option<rusqlite::types::Value>) {
    match scope {
        SymbolScope::All => (String::new(), None),
        SymbolScope::Library(library) => (
            format!(" AND s.library = ?{idx} COLLATE NOCASE"),
            Some(rusqlite::types::Value::from(library)),
        ),
        SymbolScope::Source(source_id) => (
            format!(" AND s.source_id = ?{idx}"),
            Some(rusqlite::types::Value::from(source_id)),
        ),
    }
}

impl Store {
    /// The symbol-lookup ladder over active sources: matches `symbol` per
    /// `mode`, narrowed to `scope`, best match quality first with ties in
    /// the lower chunk id. One hit per chunk — the per-chunk pick keeps the
    /// best-quality row (exact before prefix, then lowest symbol) — so the
    /// limit counts chunks, not symbol rows. `offset` skips that many
    /// ranked chunks — the pagination window past the retrieval head; the
    /// ordering stays deterministic in the mode and scope. The
    /// unserved-license clause drops sources that cannot serve content at
    /// query time
    /// (docs/implementation/09 §License gate enforcement points, point 3),
    /// and the unserved-quarantine clause drops quarantined chunks
    /// (docs/implementation/07 §Injection filter).
    pub fn search_symbols(
        &self,
        symbol: &str,
        mode: SymbolMatch,
        scope: SymbolScope,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Hit>, StoreError> {
        let mut hits = Vec::new();
        self.visit_symbols(symbol, mode, scope, limit, offset, |hit, _| {
            hits.push(hit);
            Ok(())
        })?;
        Ok(hits)
    }

    /// Streams symbol matches in stable rank order.
    ///
    /// # Errors
    /// Returns a store error if the query or visitor fails.
    pub fn visit_symbols(
        &self,
        symbol: &str,
        mode: SymbolMatch,
        scope: SymbolScope,
        limit: u32,
        offset: u32,
        mut visit: impl FnMut(Hit, u32) -> Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        // `?1` is always the raw identifier (equality and match quality),
        // `?2` the limit; the escaped match pattern sits at `?3` in the
        // prefix modes, the scope value takes the next index when the
        // scope narrows, and the offset follows the last used index.
        let (predicate, quality, pattern) = match_shape(mode, symbol, 3);
        let scope_idx = 3 + usize::from(pattern.is_some());
        let (scope_clause, scope_value) = scope_filter(scope, scope_idx);
        let offset_idx = 3 + usize::from(pattern.is_some()) + usize::from(scope_value.is_some());
        let mut bind = vec![
            rusqlite::types::Value::from(symbol.to_owned()),
            rusqlite::types::Value::from(i64::from(limit)),
        ];
        if let Some(pattern) = pattern {
            bind.push(rusqlite::types::Value::from(pattern));
        }
        // Deterministic in the mode and scope only, so `prepare_cached`
        // keeps one entry per mode and scope variant.
        let sql = format!(
            "SELECT * FROM (\
                 SELECT {SYMBOL_BASE_COLUMNS}, sym.kind, {quality} AS quality, \
                        ROW_NUMBER() OVER (\
                            PARTITION BY c.chunk_id \
                            ORDER BY {quality} DESC, sym.symbol, sym.kind\
                        ) AS rn \
                 FROM {SYMBOL_FROM} \
                 WHERE ({predicate}) AND s.active = 1 {LICENSE_PLACEHOLDER}\
                       {QUARANTINE_PLACEHOLDER}{scope_clause}\
             ) \
             WHERE rn = 1 \
             ORDER BY quality DESC, chunk_id \
             LIMIT ?2 OFFSET ?{offset_idx}"
        )
        .replace(LICENSE_PLACEHOLDER, UNSERVED_LICENSE_CLAUSE)
        .replace(QUARANTINE_PLACEHOLDER, UNSERVED_QUARANTINE_CLAUSE);
        let conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        let mut stmt = conn.prepare_cached(&sql)?;
        if let Some(value) = scope_value {
            bind.push(value);
        }
        bind.push(rusqlite::types::Value::from(i64::from(offset)));
        let rows = stmt.query_map(rusqlite::params_from_iter(bind), plain_hit)?;
        let mut rank = offset;
        for row in rows {
            rank = rank.saturating_add(1);
            visit(row?, rank)?;
        }
        Ok(())
    }
}

/// The FROM/JOIN of the full-chunk read: chunk and source, no symbol table.
const SOURCE_CHUNKS_FROM: &str = "chunks c \
     JOIN sources s ON s.source_id = c.source_id";

/// The full-chunk-read WHERE clause: every chunk of one active source,
/// with the unserved-license and quarantine placeholders.
const SOURCE_CHUNKS_CLAUSE: &str =
    "c.source_id = ?1 AND s.active = 1 {license_clause} {quarantine_clause}";

/// Composes one FTS query from a WHERE clause: the shared projection, the
/// FTS join, the clause, and the bm25 ordering with the limit. Deterministic
/// in `where_clause`, so the same shape yields the same SQL string on every
/// call and `prepare_cached` stays effective.
fn fts_sql(where_clause: &str) -> String {
    format!(
        "SELECT {BASE_COLUMNS}, {FTS_COLUMNS} \
         FROM {FTS_FROM} \
         WHERE {where_clause} \
         ORDER BY bm25(chunks_fts, 5.0, 1.0) \
         LIMIT ?2"
    )
    .replace(LICENSE_PLACEHOLDER, UNSERVED_LICENSE_CLAUSE)
    .replace(QUARANTINE_PLACEHOLDER, UNSERVED_QUARANTINE_CLAUSE)
}

/// Composes the pinned-source-set clause: [`FTS_MATCH_CLAUSE`] plus
/// `s.source_id IN (…)` with one placeholder per source id behind `?3`.
/// Deterministic per set size, so the same size yields the same SQL string
/// on every call and `prepare_cached` stays effective — one cache entry
/// per set size.
fn fts_source_set_clause(count: usize) -> String {
    // Explicit indices, like [`FTS_LIBRARY_PREDICATE`]: the IN list sits
    // before the `LIMIT ?2` tail, so bare `?` placeholders would take
    // indices 2 and up and collide with the limit's.
    let placeholders = (3..)
        .take(count)
        .map(|n| format!("?{n}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("{FTS_MATCH_CLAUSE} AND s.source_id IN ({placeholders})")
}

/// Composes the quarantined-match count query from a WHERE clause: the
/// shared chunk-id projection, the FTS join, the clause, and the bm25
/// ordering with the limit. Like [`fts_sql`], but the quarantine
/// placeholder substitutes [`QUARANTINED_ONLY_CLAUSE`] — the count reads
/// exactly the rows the serving queries drop. Deterministic in
/// `where_clause`, so `prepare_cached` stays effective.
fn quarantined_sql(where_clause: &str) -> String {
    format!(
        "SELECT c.chunk_id \
         FROM {FTS_FROM} \
         WHERE {where_clause} \
         ORDER BY bm25(chunks_fts, 5.0, 1.0) \
         LIMIT ?2"
    )
    .replace(LICENSE_PLACEHOLDER, UNSERVED_LICENSE_CLAUSE)
    .replace(QUARANTINE_PLACEHOLDER, QUARANTINED_ONLY_CLAUSE)
}

/// Composes one ordinal-ordered query (symbol lookups, full-chunk reads):
/// one projection column list, one query-specific suffix column at index
/// 13, the FROM/JOIN, and the clause. Deterministic in its arguments, so
/// the same shape yields the same SQL string on every call and
/// `prepare_cached` stays effective.
fn plain_sql(columns: &str, from_clause: &str, where_clause: &str, suffix_column: &str) -> String {
    format!(
        "SELECT {columns}, {suffix_column} \
         FROM {from_clause} \
         WHERE {where_clause} \
         ORDER BY c.ordinal"
    )
    .replace(LICENSE_PLACEHOLDER, UNSERVED_LICENSE_CLAUSE)
    .replace(QUARANTINE_PLACEHOLDER, UNSERVED_QUARANTINE_CLAUSE)
}

/// The source lookup SQL: the lowest active source id for one exact
/// `(library, version)` pair, case-insensitive on the library. The
/// `open`/`verify` ref paths resolve through it so one ref always serves
/// the same source.
const SOURCE_SQL: &str = "SELECT source_id FROM sources \
     WHERE library = ?1 COLLATE NOCASE AND version = ?2 AND active = 1 \
     ORDER BY source_id \
     LIMIT 1";

/// The source-set lookup SQL: every active source id for one exact
/// `(library, version)` pair, case-insensitive on the library, lowest
/// first. Several active origins per pair are representable
/// (docs/implementation/06-data-model.md, §Schema).
const SOURCES_SQL: &str = "SELECT source_id FROM sources \
     WHERE library = ?1 COLLATE NOCASE AND version = ?2 AND active = 1 \
     ORDER BY source_id";

/// The version listing SQL: every active source of one library, newest
/// publication first.
const LIBRARY_SQL: &str = "SELECT DISTINCT s.version FROM sources s \
     WHERE s.library = ?1 COLLATE NOCASE AND s.active = 1 \
     ORDER BY s.version DESC";

impl Store {
    /// Streams full-text matches in deterministic rank order.
    ///
    /// # Errors
    /// Returns a store error if the query fails.
    pub fn visit_fts(
        &self,
        match_expr: &str,
        scope: FtsScope<'_>,
        mut visit: impl FnMut(Hit, u32) -> Result<(), StoreError>,
    ) -> Result<bool, StoreError> {
        let mut bind = vec![
            rusqlite::types::Value::from(match_expr.to_owned()),
            rusqlite::types::Value::from(i64::from(u32::MAX)),
        ];
        let clause = match scope {
            FtsScope::All => FTS_MATCH_CLAUSE.to_owned(),
            FtsScope::Library(library) => {
                bind.push(rusqlite::types::Value::from(library.to_owned()));
                format!("{FTS_MATCH_CLAUSE}{FTS_LIBRARY_PREDICATE}")
            }
            FtsScope::Source(source) => {
                bind.push(rusqlite::types::Value::from(source));
                format!("{FTS_MATCH_CLAUSE}{FTS_SOURCE_PREDICATE}")
            }
            FtsScope::Version(version) => {
                bind.push(rusqlite::types::Value::from(version.to_owned()));
                format!("{FTS_MATCH_CLAUSE}{FTS_VERSION_PREDICATE}")
            }
            FtsScope::LibraryVersion(library, version) => {
                bind.push(rusqlite::types::Value::from(library.to_owned()));
                bind.push(rusqlite::types::Value::from(version.to_owned()));
                format!("{FTS_MATCH_CLAUSE} AND s.library = ?3 COLLATE NOCASE AND s.version = ?4")
            }
            FtsScope::Sources(sources) => {
                if sources.is_empty() {
                    return Ok(false);
                }
                bind.extend(sources.iter().copied().map(rusqlite::types::Value::from));
                fts_source_set_clause(sources.len())
            }
        };
        let sql = fts_sql(&clause).replace(
            "ORDER BY bm25(chunks_fts, 5.0, 1.0)",
            "ORDER BY bm25(chunks_fts, 5.0, 1.0), c.chunk_id",
        );
        let conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(bind), fts_hit)?;
        let mut rank = 0_u32;
        for row in rows {
            rank = rank.saturating_add(1);
            visit(row?, rank)?;
        }
        Ok(rank != 0)
    }

    /// Full-text search over active sources with the documented bm25
    /// weights. A source whose license state cannot serve content — a
    /// terminal refusal or the under-review state — drops out at
    /// query time (docs/implementation/09 §License gate enforcement
    /// points, point 3), even when its withdrawal never ran.
    ///
    /// `match_expr` should come from the query builder — it is bound as a
    /// parameter, never interpolated.
    pub fn search_fts(&self, match_expr: &str, limit: u32) -> Result<Vec<Hit>, StoreError> {
        let conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        let sql = fts_sql(FTS_MATCH_CLAUSE);
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(params![match_expr, limit], fts_hit)?;
        rows.collect::<Result<Vec<Hit>, _>>()
            .map_err(StoreError::Sql)
    }

    /// Full-text search scoped to one library, with the same bm25 weights
    /// and ordering as [`Store::search_fts`].
    ///
    /// The library predicate applies before the limit, so the limit counts
    /// same-library hits only. The comparison is case-insensitive
    /// (`COLLATE NOCASE`), matching the retrieval-side filter it replaces.
    pub fn search_fts_library(
        &self,
        match_expr: &str,
        library: &str,
        limit: u32,
    ) -> Result<Vec<Hit>, StoreError> {
        let conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        let sql = fts_sql(&format!("{FTS_MATCH_CLAUSE}{FTS_LIBRARY_PREDICATE}"));
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(params![match_expr, limit, library], fts_hit)?;
        rows.collect::<Result<Vec<Hit>, _>>()
            .map_err(StoreError::Sql)
    }

    /// Exact-symbol lookup over active sources.
    pub fn lookup_symbol(
        &self,
        symbol: &str,
        src: devdocs_model::SourceId,
    ) -> Result<Vec<Hit>, StoreError> {
        let conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        let sql = plain_sql(SYMBOL_BASE_COLUMNS, SYMBOL_FROM, SYMBOL_CLAUSE, "sym.kind");
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(params![symbol, src.0], plain_hit)?;
        rows.collect::<Result<Vec<Hit>, _>>()
            .map_err(StoreError::Sql)
    }

    /// Full-text search scoped to one source id — the exact-version
    /// serving path. Same weights and ordering as [`Store::search_fts`].
    pub fn search_fts_source(
        &self,
        match_expr: &str,
        source_id: i64,
        limit: u32,
    ) -> Result<Vec<Hit>, StoreError> {
        let conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        let sql = fts_sql(&format!("{FTS_MATCH_CLAUSE}{FTS_SOURCE_PREDICATE}"));
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(params![match_expr, limit, source_id], fts_hit)?;
        rows.collect::<Result<Vec<Hit>, _>>()
            .map_err(StoreError::Sql)
    }

    /// Full-text search scoped to one exact version across every active
    /// source that serves it — the version-only fallback path, where the
    /// request names a version but no library. Same weights and ordering
    /// as [`Store::search_fts`].
    pub fn search_fts_version(
        &self,
        match_expr: &str,
        version: &str,
        limit: u32,
    ) -> Result<Vec<Hit>, StoreError> {
        let conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        let sql = fts_sql(&format!("{FTS_MATCH_CLAUSE}{FTS_VERSION_PREDICATE}"));
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(params![match_expr, limit, version], fts_hit)?;
        rows.collect::<Result<Vec<Hit>, _>>()
            .map_err(StoreError::Sql)
    }

    /// Full-text search scoped to the given source ids — the
    /// pinned-version serving path over every origin that serves the
    /// `(library, version)` pair. Same weights and ordering as
    /// [`Store::search_fts`]. An empty set serves nothing.
    pub fn search_fts_sources(
        &self,
        match_expr: &str,
        source_ids: &[i64],
        limit: u32,
    ) -> Result<Vec<Hit>, StoreError> {
        if source_ids.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        let sql = fts_sql(&fts_source_set_clause(source_ids.len()));
        let mut stmt = conn.prepare_cached(&sql)?;
        let mut bind = Vec::with_capacity(source_ids.len() + 2);
        bind.push(rusqlite::types::Value::from(match_expr.to_owned()));
        bind.push(rusqlite::types::Value::from(i64::from(limit)));
        bind.extend(
            source_ids
                .iter()
                .map(|id| rusqlite::types::Value::from(*id)),
        );
        let rows = stmt.query_map(rusqlite::params_from_iter(bind), fts_hit)?;
        rows.collect::<Result<Vec<Hit>, _>>()
            .map_err(StoreError::Sql)
    }

    /// Counts the quarantined chunks an FTS expression matches within the
    /// scope, bounded by `limit` (docs/implementation/07 §Injection
    /// filter): the miss classification reads this when the serving rungs
    /// fused empty, to answer `quarantined_only` instead of
    /// `low_confidence`. Non-empty `source_ids` scope the count to the
    /// pinned source set, then a `library` name narrows it
    /// case-insensitively, and neither gives the every-active-source
    /// scope — the same narrowing the serving FTS queries apply, only
    /// counting the rows those queries drop (`quarantined = 1`).
    ///
    /// # Errors
    /// [`StoreError::Sql`] on query failures.
    pub fn count_quarantined_matches(
        &self,
        match_expr: &str,
        library: Option<&str>,
        source_ids: &[i64],
        limit: u32,
    ) -> Result<usize, StoreError> {
        if source_ids.is_empty() && library.is_none() {
            return self.count_quarantined_in(FTS_MATCH_CLAUSE, params![match_expr, limit]);
        }
        if !source_ids.is_empty() {
            let clause = fts_source_set_clause(source_ids.len());
            let mut bind = Vec::with_capacity(source_ids.len() + 2);
            bind.push(rusqlite::types::Value::from(match_expr.to_owned()));
            bind.push(rusqlite::types::Value::from(i64::from(limit)));
            bind.extend(
                source_ids
                    .iter()
                    .map(|id| rusqlite::types::Value::from(*id)),
            );
            return self.count_quarantined_in(&clause, rusqlite::params_from_iter(bind));
        }
        self.count_quarantined_in(
            &format!("{FTS_MATCH_CLAUSE}{FTS_LIBRARY_PREDICATE}"),
            params![match_expr, limit, library.unwrap_or_default()],
        )
    }

    /// Counts the quarantined chunks a symbol-ladder attempt matches in
    /// `scope` (docs/implementation/07 §Injection filter). The miss
    /// classification reads this beside
    /// [`Store::count_quarantined_matches`] when the serving rungs fused
    /// empty. A quarantined-symbol-only match then answers
    /// `quarantined_only` instead of `low_confidence` or
    /// `symbol_absent`. The composition mirrors [`Store::search_symbols`]
    /// — the same match predicate, scope narrowing, and unserved-license
    /// clause. It counts only the rows that query drops
    /// (`quarantined = 1`), one per distinct chunk. The count is
    /// unbounded: the miss path only needs the non-zero answer, and the
    /// symbol rows it scans are already index-bounded by the match
    /// predicate.
    ///
    /// # Errors
    /// [`StoreError::Sql`] on query failures.
    pub fn count_quarantined_symbol_matches(
        &self,
        symbol: &str,
        mode: SymbolMatch,
        scope: SymbolScope,
    ) -> Result<usize, StoreError> {
        let (predicate, _quality, pattern) = match_shape(mode, symbol, 2);
        let scope_idx = 2 + usize::from(pattern.is_some());
        let (scope_clause, scope_value) = scope_filter(scope, scope_idx);
        let mut bind = vec![rusqlite::types::Value::from(symbol.to_owned())];
        if let Some(pattern) = pattern {
            bind.push(rusqlite::types::Value::from(pattern));
        }
        let sql = format!(
            "SELECT COUNT(DISTINCT c.chunk_id) \
             FROM {SYMBOL_FROM} \
             WHERE ({predicate}) AND s.active = 1 {LICENSE_PLACEHOLDER}\
                   {QUARANTINE_PLACEHOLDER}{scope_clause}"
        )
        .replace(LICENSE_PLACEHOLDER, UNSERVED_LICENSE_CLAUSE)
        .replace(QUARANTINE_PLACEHOLDER, QUARANTINED_ONLY_CLAUSE);
        let conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        let mut stmt = conn.prepare_cached(&sql)?;
        if let Some(value) = scope_value {
            bind.push(value);
        }
        let count: i64 = stmt.query_row(rusqlite::params_from_iter(bind), |row| row.get(0))?;
        Ok(usize::try_from(count).unwrap_or(usize::MAX))
    }

    /// Runs one composed quarantined-match count query: the scope clause
    /// carries the `{license_clause}` and `{quarantine_clause}`
    /// placeholders, which [`quarantined_sql`] substitutes; the caller's
    /// bind list carries the match expression at `?1` and the limit at
    /// `?2`, then any scope values.
    ///
    /// # Errors
    /// [`StoreError::Sql`] on query failures.
    fn count_quarantined_in(
        &self,
        clause: &str,
        bind: impl rusqlite::Params,
    ) -> Result<usize, StoreError> {
        let conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        let sql = quarantined_sql(clause);
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(bind, |row| row.get::<_, i64>(0))?;
        let mut count = 0usize;
        for row in rows {
            row.map_err(StoreError::Sql)?;
            count += 1;
        }
        Ok(count)
    }

    /// Every chunk of one source in ordinal order — the `open` read path.
    pub fn source_chunks(&self, source_id: i64) -> Result<Vec<Hit>, StoreError> {
        let conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        let sql = plain_sql(
            BASE_COLUMNS,
            SOURCE_CHUNKS_FROM,
            SOURCE_CHUNKS_CLAUSE,
            "NULL",
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(params![source_id], plain_hit)?;
        rows.collect::<Result<Vec<Hit>, _>>()
            .map_err(StoreError::Sql)
    }

    /// The active source id for one exact `(library, version)` pair,
    /// case-insensitive on the library; `None` when no active source
    /// serves that pair. When several active origins serve the pair
    /// (docs/implementation/06-data-model.md, §Schema), the lowest
    /// source id returns, so one ref always serves one source.
    pub fn find_source(&self, library: &str, version: &str) -> Result<Option<i64>, StoreError> {
        let conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        let mut stmt = conn.prepare_cached(SOURCE_SQL)?;
        let mut rows = stmt.query(params![library, version])?;
        match rows.next()? {
            Some(row) => Ok(Some(row.get(0)?)),
            None => Ok(None),
        }
    }

    /// Every active source id for one exact `(library, version)` pair,
    /// case-insensitive on the library, lowest first. The schema's UNIQUE
    /// (library, version, kind, `origin_url`) key allows several active
    /// origins per pair, and the pinned search scope serves them all.
    pub fn find_sources(&self, library: &str, version: &str) -> Result<Vec<i64>, StoreError> {
        let conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        let mut stmt = conn.prepare_cached(SOURCES_SQL)?;
        let rows = stmt.query_map(params![library, version], |row| row.get(0))?;
        rows.collect::<Result<Vec<i64>, _>>()
            .map_err(StoreError::Sql)
    }

    /// The exact versions one active library serves, in descending version
    /// order.
    pub fn library_versions(&self, library: &str) -> Result<Vec<String>, StoreError> {
        let conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        let mut stmt = conn.prepare_cached(LIBRARY_SQL)?;
        let rows = stmt.query_map(params![library], |row| row.get::<_, String>(0))?;
        rows.collect::<Result<Vec<String>, _>>()
            .map_err(StoreError::Sql)
    }
}
