---
type: guide
title: Data Model
description: The complete SQLite schema for devdocs, the FTS5 configuration, the migration system, and the hashing policy. Targets SQLite 3.54 bundled in rusqlite 0.41.
tags: [devdocs, sqlite, fts5, schema, migrations]
timestamp: 2026-12-12T00:00:00Z
resource: docs
derives-from: [docs/research]
---

# Data Model

One SQLite file holds everything (research: architecture.md §L3). The schema below is migration `0001_init.sql`. Later migrations extend it. The metadata tuple `(library, version, source_url, commit_sha, content_hash, section_path, symbol, text)` from the research bundle appears as columns across `sources` and `chunks` (research: architecture.md §L3, GLMC Rec. 1).

## Connection pragmas

The store sets these on every open:

```sql
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = ON;
PRAGMA temp_store = MEMORY;
PRAGMA mmap_size = 134217728;   -- 128 MiB
```

WAL plus `synchronous = NORMAL` fits the single-user local profile. The file mode is 0600 and the directory mode is 0700 ([09](09-security-implementation.md)).

## Schema

```sql
-- meta: tool + schema bookkeeping
CREATE TABLE meta (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
INSERT INTO meta(key, value) VALUES ('schema_created_at', strftime('%Y-%m-%dT%H:%M:%SZ','now'));

-- sources: one row per (library, version, origin)
CREATE TABLE sources (
  source_id      INTEGER PRIMARY KEY,
  library        TEXT NOT NULL,
  version        TEXT NOT NULL,
  kind           TEXT NOT NULL CHECK (kind IN ('llms_txt','git','openapi','html')),
  origin_url     TEXT NOT NULL,
  commit_sha     TEXT,
  license        TEXT,                       -- SPDX id or 'unknown'
  license_status TEXT NOT NULL CHECK (license_status IN (
      'pending_review','approved_fetch','approved_index','approved_embed',
      'approved_cache','approved_snippet','denied','expired','revoked')),
  fetched_at     TEXT NOT NULL,              -- RFC 3339 UTC
  active         INTEGER NOT NULL DEFAULT 0, -- 1 after a successful publish
  UNIQUE (library, version, kind, origin_url)
);
CREATE INDEX idx_sources_library ON sources(library);
CREATE INDEX idx_sources_active  ON sources(active);

-- chunks: normalized retrieval units
CREATE TABLE chunks (
  chunk_id     INTEGER PRIMARY KEY,
  source_id    INTEGER NOT NULL REFERENCES sources(source_id) ON DELETE CASCADE,
  content_hash BLOB NOT NULL,               -- sha256, 32 raw bytes
  section_path TEXT NOT NULL,               -- JSON array of breadcrumb strings
  symbol       TEXT,                        -- exact symbol or NULL
  text         TEXT NOT NULL,               -- body, contextual header prepended
  token_count  INTEGER NOT NULL,
  ordinal      INTEGER NOT NULL,
  UNIQUE (source_id, ordinal)
);
CREATE INDEX idx_chunks_symbol ON chunks(source_id, symbol) WHERE symbol IS NOT NULL;
CREATE INDEX idx_chunks_hash   ON chunks(content_hash);

-- chunks_content: view over chunks that spells the FTS5 columns by name.
-- FTS5 external-content reads resolve the FTS5 column names (title, body)
-- against the content table, so the view derives them without storing
-- derived columns in chunks.
CREATE VIEW chunks_content AS
  SELECT chunk_id,
         section_path || ' ' || COALESCE(symbol, '') AS title,
         text AS body
  FROM chunks;

-- chunks_fts: FTS5 external-content index over chunks_content
CREATE VIRTUAL TABLE chunks_fts USING fts5(
  title,
  body,
  content='chunks_content',
  content_rowid='chunk_id',
  tokenize="porter unicode61 remove_diacritics 2 tokenchars '-_'"
);

-- keep the FTS index in sync with chunks
CREATE TRIGGER chunks_ai AFTER INSERT ON chunks BEGIN
  INSERT INTO chunks_fts(rowid, title, body)
  VALUES (new.chunk_id,
          new.section_path || ' ' || COALESCE(new.symbol, ''),
          new.text);
END;
CREATE TRIGGER chunks_ad AFTER DELETE ON chunks BEGIN
  INSERT INTO chunks_fts(chunks_fts, rowid, title, body)
  VALUES ('delete', old.chunk_id,
          old.section_path || ' ' || COALESCE(old.symbol, ''),
          old.text);
END;

-- symbols: exact-symbol lookup
CREATE TABLE symbols (
  symbol     TEXT NOT NULL,
  chunk_id   INTEGER NOT NULL REFERENCES chunks(chunk_id) ON DELETE CASCADE,
  kind       TEXT NOT NULL,                 -- 'function','method','class','struct','enum','trait','type','interface','constant','variable','module'
  PRIMARY KEY (symbol, chunk_id)
);
CREATE INDEX idx_symbols_chunk ON symbols(chunk_id);
-- migration 0002: case-insensitive prefix matching for the symbol ladder;
-- the column collation stays BINARY so exact mode matches byte-exact
CREATE INDEX idx_symbols_symbol_nocase ON symbols(symbol COLLATE NOCASE);
-- session_trajectory: per-session served-chunk dedup (phase 2)
CREATE TABLE session_trajectory (
  session_id TEXT NOT NULL,
  chunk_id   INTEGER NOT NULL REFERENCES chunks(chunk_id) ON DELETE CASCADE,
  served_at  TEXT NOT NULL,
  PRIMARY KEY (session_id, chunk_id)
);
```

`session_trajectory` keeps the served chunk ids and cascades when a chunk is deleted. Migration `0007_session_hashes.sql` adds `session_hashes`, keyed by session and SHA-256 hash, and backfills it from the existing trajectory. It records canonical chunk-body hashes and non-empty rendered snippet hashes. These rows survive chunk replacement, so a later ingest cannot erase session history. Since older rows do not contain the snippets already served, the migration also marks those session IDs in `session_legacy`; those sessions must use a new ID. Migration `0008_search_revision.sql` increments a revision when source, chunk, or symbol rows change. Session searches compare this revision and their session history before they claim results. Neither table has a TTL or eviction; a prune command is future work. The serving contract is in docs/implementation/08 §Session dedup.

## Sync metadata (migrations 0010 and 0011)

Early sync builds used versions 9 and 10 before migration 0009 added vector storage. The migration runner checks the sync tables, generation column, and validator triggers under the write lock. For either early schema it creates the missing vector table and keeps the sync data. A version 9 sync database then runs the root validator migration.

`sync_state` stores the last successful check and the 32-byte corpus fingerprint for each source. `sync_etags` stores one root validator per source ID under the fixed key `root`; it does not store the requested URL as a key. Each source ID identifies its complete root URL, including its query. Migration `0011_root_etag.sql` keeps only the prior validator whose URL exactly matches that source and replaces its URL key with `root`. Insert and update guards reject other keys, including writes from older binaries. Both are tied to the source row; no response body is stored. A source generation counter starts at zero and advances when an existing source is republished or an unchanged check succeeds. An unchanged check compares the generation and fingerprint inside a transaction and rechecks license state before it updates the metadata. It does not replace chunks, but it invalidates a checked publish that observed the previous generation. A fresh publish writes the metadata with the chunks in the same transaction. A publish without metadata removes the old metadata.

`library_activity` stores the most recent query time per library. It stores no query text or session ID. Refresh policy determines the activity window (docs/implementation/07 §Refresh policy).

## License-gate state (migration 0004)

Migration `0004_license_gate.sql` adds one column to `sources`:

```sql
ALTER TABLE sources ADD COLUMN license_expires_at TEXT;
```

The column is nullable and non-destructive: existing sources carry no expiry and keep their state. The date is `YYYY-MM-DD`. The expiry sweep at every read path and the sync gate flips rows whose recorded expiry has passed to `expired` (docs/implementation/07 §Expiry sweep). A new version row inherits the library's latest stored date. A fresh library takes the configured date. The publish never clobbers an operator-stamped date (docs/implementation/07 §Atomic publish).

The store is authoritative for the mutable license state: `sources.license_status`, `sources.license_expires_at`, and the audit lines in `meta`. After the row exists, the store rules. A fresh library's first publish seeds the `license_expires_at` column from the config entry (docs/implementation/07 §License gate). A passed configured date that would seed a NULL column refuses at the fetch gate instead (docs/implementation/07 §License gate). An audit row keys `audit:<rfc3339 nanosecond timestamp>` — the timestamp carries a fixed 9-digit subsecond field, so the key shape never depends on the nanosecond value — and a same-instant collision takes a `-<n>` suffix on the key. The value is `(audit:<ts>, library, from, to, operator[, note])`; `from` joins the distinct row states with `|` when the library's rows disagree (docs/implementation/07 §License gate). The value is a human-readable trail recorded verbatim and is not machine-parsed.

The `LicenseStatus::can_transition_to` test in `crates/devdocs-model/src/source.rs` mirrors the docs/07 transition table move for move — 24 legal moves, everything else refused.
## Symbol columns

The publish path fills both symbol surfaces ([07](07-ingest-pipeline.md) §Symbol extraction):

- `chunks.symbol` carries the primary symbol of the chunk: the extracted symbol whose whole name equals one `›`-separated breadcrumb segment of the header (case-insensitive), else the first extracted symbol, else NULL.
- The `symbols` table carries every extracted symbol of the chunk. Writes use `INSERT OR IGNORE`, so the `(symbol, chunk_id)` primary key makes a repeat publish idempotent inside the same transaction.

The extraction pass emits this kind vocabulary: `function`, `method`, `class`, `struct`, `enum`, `trait`, `type`, `interface`, `constant`, `variable`, `module`. A grammar that names no node kind for a construct does not emit a row for it.

Later migration `0003_page_url.sql` adds the linked-page URL to chunks. The column is nullable: git-repo chunks carry NULL (docs/implementation/07 §llms.txt adapter).

```sql
ALTER TABLE chunks ADD COLUMN page_url TEXT;
```

Later migration `0005_quarantine_flags.sql` adds the quality-pass flags to chunks (docs/implementation/07 §Injection filter). The migration is non-destructive: existing chunks carry the defaults and stay served.

```sql
ALTER TABLE chunks ADD COLUMN quarantined INTEGER NOT NULL DEFAULT 0;
ALTER TABLE chunks ADD COLUMN review_flagged INTEGER NOT NULL DEFAULT 0;
ALTER TABLE chunks ADD COLUMN rule_names TEXT;
ALTER TABLE chunks ADD COLUMN code_caution INTEGER NOT NULL DEFAULT 0;
```

- `chunks.quarantined` marks a chunk the injection filter refused. Every serving query carries `AND c.quarantined = 0`, so a quarantined chunk never serves, not even on an exact-text match. An operator release clears the flag (docs/implementation/07 §Injection filter).
- `chunks.review_flagged` marks a chunk that serves but needs operator review. The flag does not block the serve; the chunk shows up in the quarantine list.
- `chunks.rule_names` records the filter rules that fired, comma-joined. NULL when no rule fired.
- `chunks.code_caution` annotates content-derived code caution. The flag is not review state and survives a release.

Later migration `0006_chunk_extractor.sql` adds the extractor identity to chunks (docs/implementation/07 §Segmentation algorithm). The migration is non-destructive: existing chunks carry the default and stay served.

```sql
ALTER TABLE chunks ADD COLUMN extractor TEXT NOT NULL DEFAULT 'segment';
```

- `chunks.extractor` names the extractor that produced the chunk text (docs/implementation/07 §Segmentation algorithm). The value lands at ingest. Both shipped ingest paths segment through the one shared segmenter, so the default backfills legacy rows with their true extractor.
- `sources.kind` names the ingest adapter and `sources.fetched_at` the fetch time. Retrieval joins both into the result envelope with no new columns (docs/implementation/08 §Result envelope).

## FTS5 design decisions

Verified against the SQLite 3.54 FTS5 documentation on 2026-10-28.

- External content through the `chunks_content` view over `chunks`. FTS5 content reads resolve the FTS5 column names against the content object (`SELECT <content_rowid>, <cols> FROM <content>`), and `chunks` names its columns `section_path`, `symbol`, and `text`, so a bare `content='chunks'` cannot serve `snippet()`; the view supplies `title` and `body` by name. The external-content form supports `snippet()` for the stored text; contentless tables return NULL from `snippet()` columns.
- The `delete` trigger form shown above is the documented sync method for external-content tables.
- Tokenizer: `porter unicode61 remove_diacritics 2 tokenchars '-_'`. Porter stems English prose. `remove_diacritics 2` handles multi-diacritic codepoints. Code symbols keep `-` and `_` inside tokens, so `use_router` and `use-route` tokenize whole.
- The `title` column carries the breadcrumb plus the symbol. It gets the high weight in ranking. The `body` column carries the text.
- Ranking uses per-column weights: `bm25(chunks_fts, 5.0, 1.0)`. Title matches outrank body matches 5 to 1.
- The ingest path can also use `INSERT INTO chunks_fts(chunks_fts, rank) VALUES ('rank', 'bm25(5.0, 1.0)')` to fix the weights for the connection instead of passing them per query. The retrieve layer passes them per query so the weights stay visible in code.

## Optional vector table (feature `embeddings`, phase 3)

```sql
CREATE TABLE chunks_vec (
  chunk_id INTEGER PRIMARY KEY REFERENCES chunks(chunk_id) ON DELETE CASCADE,
  vec      BLOB NOT NULL,      -- binary-quantized: 1 bit per dimension + fp32 norm
  dims     INTEGER NOT NULL
);
```

Migration `0009_chunks_vec.sql` creates the table in every build so that the schema version stays the same when a user changes build features. Each blob packs one sign bit per dimension, least-significant bit first: a non-negative value sets the bit. The packed bits are followed by the vector norm as a little-endian IEEE 754 `f32`. The `meta` keys `embedding_model`, `embedding_dimensions`, and `embedding_generation` record the vector identity. The generation value is `binary-sign-le-f32-v1:{model}:{dims}`. A publish refuses an identity change while vectors from another source remain.

The planned query-side scan runs in-process over the blobs (hamming distance on bytes). sqlite-vec stays out of the dependency tree while it is dormant (verified 2026-10-28: last release 2026-05-18, pre-v1.0). A separate measurement with SQLite 3.50.4 used 6,512,640 bytes (6.21 MiB) for `chunks_vec` with 100,000 rows of 52-byte blobs. That measurement excludes chunk text and FTS storage. The migration test checks that the full schema and 100,000 vector rows fit within 20 MiB; it does not assert the exact table measurement. The scan latency remains a gate to verify when query-side search lands.

## Migrations

- Files live in `crates/devdocs-store/migrations/` (inside the crate, so `cargo publish` packages them) and embed with `include_str!` into `devdocs-store`.
- Names: `NNNN_description.sql`, numbered from `0001`.
- The runner reads `PRAGMA user_version` and applies pending files in order inside one transaction each, then sets `user_version` to the applied number.
- Rules:
  1. Applied migrations never change. A schema change is a new migration.
  2. Every migration is idempotent under failure because it runs in one transaction. SQLite DDL is transactional.
  3. `devdocs db migrate` runs at CLI start and at MCP server start. It is fast (one read of `user_version`) and safe to run concurrently thanks to the write lock.
  4. Destructive migrations (drops) require a `--force` flag on `devdocs db migrate` for that migration only, recorded in the migration header comment.
  5. Migration tests cover the up direction on a temp file, the no-op re-run on an up-to-date database, and rollback of a failed migration inside its transaction. There is no down direction to test: applied migrations never change (rule 1), so a failure rolls back to the previous version's schema and nothing else exists to roll back to.

Runner signature in `devdocs-store`:

```rust
pub fn migrate(conn: &mut Connection) -> Result<Vec<AppliedMigration>, StoreError>;
```

## Hashing policy

- `chunks.content_hash` is SHA-256 of the canonical chunk body (the text without the contextual header, UTF-8 bytes, LF line endings). SHA-256 is the interop choice: provenance verifiers and upstream artifacts use it (research: retrieval-design.md §3.8).
- Exact dedup during ingest compares SHA-256 across the whole corpus. The hot path may use blake3 for an in-memory pre-filter because it is faster, then confirm with SHA-256. blake3 hashes never leave the process.
- `verify_doc` re-derives the hash of a stored chunk and compares it to the stored value. A mismatch means the index drifted. The tool reports `HASH_MISMATCH` and offers a re-sync.

## Metadata mapping

| Research tuple element | Column(s) |
|---|---|
| library | `sources.library` |
| version | `sources.version` |
| source_url | `COALESCE(chunks.page_url, sources.origin_url)` |
| commit_sha | `sources.commit_sha` |
| content_hash | `chunks.content_hash` (hex in results) |
| section_path | `chunks.section_path` (JSON array) |
| symbol | `chunks.symbol` + `symbols` table |
| text | `chunks.text` |
| license_status | `sources.license_status` (research: security-licensing.md §3 state machine) |
| trust / freshness | `sources.fetched_at` + refresh policy ([07](07-ingest-pipeline.md)) |
