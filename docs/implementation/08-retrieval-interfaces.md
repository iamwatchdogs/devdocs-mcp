---
type: guide
title: Retrieval and Interfaces (L3 + L4)
description: The hybrid retrieval pipeline, version resolution, budget enforcement, fallback ladder, the result shape, the full CLI contract, and the MCP adapter.
tags: [devdocs, retrieval, cli, mcp, rrf, max-tokens]
timestamp: 2026-12-12T00:00:00Z
resource: docs
derives-from: [docs/research]
---

# Retrieval and Interfaces (L3 + L4)

## Query pipeline

One operation is the normal path: `search` with optional filters. Explicit library resolution is for ambiguity only (research: architecture.md, one-request fast path).

```text
Query → resolve (library, version) → plan rungs → execute rungs
      → RRF fusion (k=60) → budget pack → result envelope
```

## Version resolution

Order, highest first:

1. Explicit `--library` / `--version` flags (or MCP parameters).
2. Project lockfiles in the current directory or parents. Parsed per this table:

| File | Parser | Notes |
|---|---|---|
| `Cargo.lock` | toml | `[package] name, version` rows |
| `package-lock.json` | serde_json | `packages` map keys strip `node_modules/` |
| `pnpm-lock.yaml` | serde_yaml_ng | `importers` and `packages` sections |
| `uv.lock` | toml | `[[package]]` rows |
| `pyproject.toml` | toml | `[project] dependencies` for the request, lockfile for the pin |
| `go.mod` | internal line parser | `require (...)` blocks |
| `Gemfile.lock` | internal line parser | `GEM specs` section (deferred in [12](12-roadmap-milestones.md) §Deferred work register) |

3. Query text mentions (`next.js 16`) as a weak hint. A leading `v` on a mention version is stripped, so the hint matches the index's bare version spelling.
4. Fallback: no library filter. Search all approved sources. An explicit version that the index carries narrows the fallback to that version; an absent version follows the fallback ladder (§Version policy). A library the lockfile or a query mention named that is absent from the index degrades to this fallback too — the flag layer is the only source that names a library hard.

The precedence applies per field: a flag beats the lockfile in the field it fills, and a field the flags leave open falls to the lockfile — but a lockfile entry never donates its version to a library a flag named unless the entry is that library.

A pinned scope serves every active origin of one exact `(library, version)` pair — the schema allows several origins per pair (docs/implementation/06-data-model.md). `open` and `verify` resolve refs through the lowest source id, so one ref always serves one source.

Policy (research: retrieval-design.md §3.4): never serve `latest` silently when a version was requested. The result carries `requested_version`, `served_version`, and `version_status`:

| Status | Meaning |
|---|---|
| `verified` | Served version equals the requested exact version |
| `alias` | Requested `latest` or a major alias, resolved by the declared rule, stated in the result |
| `fallback` | Requested version absent. Served the nearest available version, named in the result. Counts as a miss for grading |
| `absent` | Library absent from the index and named by an explicit flag. Exit 2 with `miss_reason` |

The declared rules the implementation applies: the alias rule serves the highest active version, and the highest active version within the requested major for a major alias (`16`); a request with no version at all serves the highest active version under the same alias rule. The fallback rule serves the nearest available version — same major first, closest numeric distance `|Δmajor|·10⁶ + |Δminor|·10³ + |Δpatch|`; with no shared major the same distance rule applies across majors, so the closest major serves.

Migration questions: when the query matches a migration pattern ("upgrade", "migrate", "breaking changes"), the planner retrieves both the served version and the nearest older version and labels them (research: retrieval-design.md §3.4).

## Rungs

1. **Symbol exact.** `SELECT ... FROM symbols JOIN chunks` on the normalized identifier. Cheap, decisive for API names. Exact identifiers beat dense retrieval for API names (research: retrieval-design.md §3.1). The rung normalizes the query first: trim it, then strip trailing balanced `(...)`, `[...]`, and `<...>` groups repeatedly (`useRouter()` becomes `useRouter`). Dots stay: `obj.method` keeps its path. The ladder tries, in order: exact, the last dot-segment of a dotted form as a second exact attempt, case-sensitive prefix, case-insensitive. The first non-empty list wins. The rung requests 4× the hit count for fusion headroom, the same shape the FTS rung applies. The case-insensitive rung folds ASCII only — SQLite's NOCASE/LIKE fold ASCII letters, so an identifier cased with non-ASCII letters must match its stored case. When the request resolves to a library (§Version resolution), the rung pins to that library's served version's sources; otherwise it scans the resolved scope.
2. **FTS5 BM25.** Build the MATCH expression from the query: split on whitespace, drop operators, wrap each token as a quoted literal, append `*` to the last token of each run for prefix matching. Example: query `rewrite proxy request` becomes `"rewrite" "proxy" "request" *`. This construction is a property-tested invariant ([04](04-testing-strategy.md)). Ranking: `bm25(chunks_fts, 5.0, 1.0)` with `LIMIT` at 4× the requested hits for fusion headroom. Attach `snippet(chunks_fts, 1, '⟦', '⟧', '…', 12)` for highlight offsets.
3. **Vector scan** (feature `embeddings`, phase 3). Embed the query with the same model that built the index, scan `chunks_vec` in-process by hamming distance, take the top 4× hits. Issue `#106` ships the dynamic ONNX Runtime loader (`devdocs-store::ort_runtime`) and startup checks ahead of `#17` and `#20`. Issue `#17` adds the vector schema (`0009_chunks_vec.sql`) and ingest embeddings. Query-side vector search and hybrid scoring remain for `#20`.

## Fusion and budget

Reciprocal rank fusion with k = 60: `score(d) = Σ_rungs 1 / (60 + rank_rung(d))`. Ties break by lower chunk id (stable order, property-tested). The Redis production eval measured hybrid hit@3 at 0.96 against vector-only 0.88 with this mechanism (research: retrieval-design.md §3.1).

The budget packer walks results in fusion order, accumulates stored `token_count` values, and stops before `max_tokens`. Properties: rank 1 always fits (a result larger than the whole budget is chunked at open time, never dropped). The envelope sets `truncated: true` and a `next_cursor` when content remains. The packer never silently drops the top result (research: retrieval-design.md §3.6). The same exception governs `open`: the chunk's first line always serves, so an `open` page can exceed `--max-tokens` by one line rather than deliver an empty page.

`max_tokens` default: 2000. The research bundle records a contested spread — DS says 2000 to 4000, GEM's reference uses 1000, GLMP recommends a 1000 to 2000 server-side ceiling. This design takes GLMP's ceiling and DS's floor: 2000, enforced server-side in both the CLI and the MCP path. Per-profile overrides live in config (research: retrieval-design.md §3.6. Recorded, not averaged).

## Fallback ladder

Entered only on low confidence or an explicit `miss_reason` match (research: retrieval-design.md §3.7). The v1 tool implements rungs 1 and 2 in-process and refuses past them:

1. Local exact symbol index
2. Local hybrid docs index
3. (refused: external fetch) Official documentation page fetch — a future, explicitly gated feature
4. (refused) Official GitHub source search
5. (refused) General web search

A cold miss returns `not_indexed` with a sync hint. An abstention is a valid result (research: retrieval-design.md §3.7).

`miss_reason` values: `not_indexed`, `version_absent`, `license_blocked`, `quarantined_only`, `low_confidence`, `symbol_absent` — the last one the exact symbol lookup's miss when the target resolved but no symbol matched (hint names `devdocs search <symbol>`), and `quarantined_only` the miss when the rungs matched only quarantined chunks — the injection filter held every match — with the hint naming `devdocs db quarantine list` (docs/implementation/07 §Injection filter). The JSON error on exit 2 carries `miss_reason` and a `hint`; a cold miss — the library or the requested version absent — carries `error = "PKG_NOT_INDEXED"`; a license-blocked miss carries `error = "NOT_AVAILABLE"` with `miss_reason: license_blocked` (docs/implementation/09 §License gate enforcement points); every other valid-query miss `error = "NO_RESULT"` (docs/implementation/05 §Error model).

## Result envelope

The unified shape for CLI JSON and MCP structured output (research: retrieval-design.md §3.8). `source_url` is the chunk's page URL when the chunk carries one, else the source origin URL (docs/implementation/07 §llms.txt adapter):

```json
{
  "results": [{
    "ref": "docs://next.js/v16.2.9/docs/proxy@routing/proxy#rewrite",
    "title": "Proxy rewrite",
    "section": "Routing > Proxy",
    "snippet": "...",
    "examples": [{"language": "tsx", "code": "..."}],
    "source_url": "https://nextjs.org/docs/proxy",
    "source_commit": "a1b2c3...",
    "requested_version": "16",
    "served_version": "16.2.9",
    "version_status": "verified",
    "content_hash": "<hex sha256>",
    "license_status": "approved_snippet",
    "fetched_at": "2026-10-28T00:00:00Z",
    "adapter": "llms_txt",
    "extractor": "segment",
    "confidence": 0.94,
    "token_count": 142,
    "code_caution": false
  }],
  "truncated": false,
  "next_cursor": null,
  "served_at": "2026-10-28T00:00:00Z"
}
```

`fetched_at` is the RFC 3339 time the source content was fetched, from `sources.fetched_at` ([06](06-data-model.md) §Schema). `adapter` names the ingest adapter kind that produced the source — the `sources.kind` value (`llms_txt`, `git`, `openapi`, or `html`). `extractor` names the extractor that produced the chunk text, recorded at ingest ([06](06-data-model.md) §Migrations, migration 0006). The three keys are always present: the columns are NOT NULL, so identical-DB output stays byte-identical (docs/implementation/08 §CLI contract).

`code_caution` appears only when a filter rule annotated the chunk's code with a caution — the key is absent from the JSON when false, so identical-DB output stays byte-identical (docs/implementation/07 §Injection filter). A review-flagged chunk still serves, but its fused confidence carries the fixed × 0.5 penalty (docs/implementation/07 §Injection filter). The served snippet and page text pass through the output-side secret redaction (docs/implementation/09 §Secrets and redaction).

## Session dedup

With `--session <id>` (and the `session` parameter on MCP `search_docs`), the search core excludes previously served content using the session's chunk-body and rendered-snippet hashes (docs/implementation/06 §Schema). Identical content from different chunks and identical non-empty snippets are served once per session. Metadata-only hits with empty snippets can repeat: their hidden text has not been served, so its hashes are not recorded. A later license upgrade can therefore expose that text. The first eligible match retains fused order.

The cursor cuts the fused order before served content is removed. The budget pack operates only on eligible candidates, so `truncated` and `next_cursor` describe content that can still be served. If all candidates were served, search returns a successful empty envelope with no cursor. Session searches stream each retrieval rung from a stable snapshot and fuse the results in a private disk-backed temporary database. The fusion database is limited to 256 MiB; if it fills, the search returns an error and records no results. SQLite can use additional temporary space to sort full-text and symbol matches.

Sessions with history from before migration `0007` return a usage error because their earlier rendered snippets cannot be reconstructed. The error asks for a new session ID.

The core selects results in a read snapshot, then checks the index revision and session history and records the selected page in one SQLite immediate transaction. A changed revision or session history causes a retry, so simultaneous CLI or MCP searches cannot serve the same content in one session. Both interfaces use the same core. Only packed results are recorded. Human CLI search displays metadata but does not record unseen snippet text; JSON search records the snippets it returns. Human search and open output include fetched time, adapter, and extractor for each result. A sessionless search reads and writes no trajectory state. A successful search attempts to record the names of returned libraries and the time for the refresh policy; it does not record query text. A recording failure is logged and does not prevent the search result from being returned, so activity may remain unrecorded. `open`, `verify`, and `symbol` do not use sessions. Session history has no TTL or eviction in v1; session IDs never reach logs.

Ref derivation: `docs://<library>/v<version>/<page>@<path>[#<fragment>]` — the page part qualifies the served page and is optional. The page is the chunk's page URL path relative to the source root (the path component of the linked page URL after the authority); a chunk without a usable page URL derives the page-less form. A chunk with an empty section path (content before the first heading), and any path segment whose heading has no ASCII alphanumerics (non-ASCII or punctuation-only text slugs to empty), gets the placeholder segment `index` in its path — `docs://<library>/v<version>/index`. A symbol that slugs to empty leaves the fragment out.

Ref resolution (`open`, `verify`): the ref's full section path matches first, restricted to the ref's pinned page when it names one — a section title another page shares cannot win. When nothing matches exactly, the resolution falls back deliberately: the fragment names a symbol, then a section title, and finally the last path segment matches the last section segment of any chunk; when several candidates remain, the lowest chunk id serves. The page part only ever narrows: a page-pinned ref whose page serves no full-path match falls through the same ladder unchanged, and a page-less ref resolves exactly as before.

## CLI contract

Commands:

| Command | Purpose |
|---|---|
| `devdocs add <source> [--version V] [--kind K] [--fixture DIR] [--record-to DIR]` | Ingest a source through the ladder; `--fixture` replays offline (llms.txt: recorded responses, git: a materialized fixture tree, [07](07-ingest-pipeline.md) §Live-response recording and §Git adapter), `--record-to` records them |
| `devdocs sync [library]` | Refresh stale approved sources; `--fixture DIR` replays ingest fixtures offline |
| `devdocs list [--json]` | List indexed libraries and versions |
| `devdocs search "query" [--library L] [--version V] [--limit N] [--cursor C] [--max-tokens T] [--session SESSION_ID] [--json]` | Hybrid search; `--session` down-ranks already-served chunks within that session (§Session dedup) |
| `devdocs symbol <library[@version]> <symbol> [--cursor C] [--json]` | Exact symbol lookup |
| `devdocs open <ref> [--cursor C] [--max-tokens T] [--json]` | Read one section by ref |
| `devdocs verify <ref> [--json]` | Re-derive and compare the content hash |
| `devdocs versions <library> [--json]` | List the active versions a library serves |
| `devdocs source approve <library> <stage> [--note N] [--operator O] [--expires D]` | Move the library to the stage, stamp the operator, record the expiry |
| `devdocs source deny <library> [--note N] [--operator O]` | Record the refusal |
| `devdocs source list` | Registry entries with their store-authoritative states; runs the expiry sweep first |
| `devdocs skill install [--path P] [--force]` | Write the SKILL.md companion file |
| `devdocs mcp [--transport stdio]` | Start the MCP server on stdio |
| `devdocs db migrate|vacuum|stats` | Database operations |
| `devdocs db quarantine list` | List the chunks the injection filter quarantined or flagged for review (docs/implementation/07 §Injection filter); `--json` carries chunk id, library, version, section path, rule names, state, ordinal, and page URL |
| `devdocs db quarantine release <chunk_id> [--operator O] [--note N]` | Release a reviewed chunk back into serving, with the audit line in `meta`; the audit operator defaults to `operator:cli`; an unknown or unflagged chunk refuses with USAGE exit 1 |
| `devdocs config init|show|validate|path` | Configuration operations |
| `devdocs eval run <suite> [--db PATH] [--config PATH] [--golden-dir DIR] [--runs-dir DIR] [--devdocs-bin PATH] [--json]` | Run a golden-set suite through the eval harness; prints the gate table, or the `--json` outcome object; exit 2 on any gate FAIL or INCONCLUSIVE ([14](14-benchmark-eval.md) §Harness flow) |

Global flags: `--json` (machine output on stdout), `--db <path>`, `--config <path>`, `--max-tokens <n>`, `--timeout-ms <n>`, `--verbose` (trace logs on stderr), `--quiet`.

Bulk `sync` continues past license refusals. Its report includes successful results. JSON output includes a `refusals` array with each refused library; the field is omitted when empty. Human output uses text lines instead. When any source is refused and no other failure stops the run, the command prints the report on stdout, prints the first refusal's error envelope on stderr, and exits 3. A named sync retains the existing immediate refusal and prints no report. Other failures stop the command; the accumulated report, including earlier refusals, is not printed, although completed updates remain stored.

`devdocs mcp` serves until the client closes stdin; the server then exits 0 with no error output, also when stdin closes before the initialize handshake. A stdin read failure before the initialize handshake exits 3 and prints the `UPSTREAM_ERROR` envelope on stderr.

When a binary has `--features embeddings` and `index.embeddings = true`, `search` and `mcp` initialize the runtime before opening the store. `add` opens the store and checks the license gate first, then initializes the runtime before ingest. The call returns the shared `ort::environment::Environment` handle for `fastembed`. `resolve_ort_library_path` requires `ORT_DYLIB_PATH` to name an absolute ONNX Runtime `1.31.0` library path. Absent or incompatible libraries return `StoreError::EmbeddingsRuntime` as `UPSTREAM_ERROR` (exit `3`).

`add` dispatches on the source kind (docs/implementation/07 §Priority ladder): an explicit `--kind` wins, then the config `[sources.<name>].kind`, then `llms_txt`. Accepted kinds today: `llms_txt` and `git`. For `git` (docs/implementation/07 §Git adapter), the `--version` value is the pin and is required — a value of exactly 40 hex characters pins a commit, anything else pins a tag, and a leading `-` is refused as a `USAGE` error (exit 1) before any git invocation; a non-SHA pin that names no tag fails as a `USAGE` error (exit 1, `GIT_PIN_NOT_TAG`) from the tag fetch; the docs walk reads the config `[ingest] git_extensions` key. A successful `add --json` report carries `commit_sha` (the captured commit, `null` for `llms_txt`), and every `list --json` item carries `commit_sha: string | null`.

Contract properties (research: architecture.md §L4, GEM §5 checklist):

- JSON mode: `--json` prints the result envelope to stdout and nothing else. Logs always go to stderr.
- Non-TTY auto-detection: no spinners, no colors, no tables when stdout is not a terminal. Progress goes to stderr as plain lines.
- Bounded output everywhere: `--max-tokens` caps every read path. `--limit` caps result count (default 8).
- Deterministic ordering: fusion order, ties by chunk id. Identical DB state gives byte-identical `--json` output. Byte-identity excludes the `served_at` wall-clock field (the comparison rule for the CLI, the MCP (#12), and the embeddings (#20) tickets). With a session id, identity is defined per identical DB **and** identical trajectory state; the sessionless rule — DB state alone — is unchanged, because a sessionless run reads and writes no trajectory state (§Session dedup).
- Pagination: `--cursor C` resumes a truncated page — for `search` the cursor is the last served chunk id, for `open` the character offset into the chunk.
- Exit codes 0/1/2/3/4 per [05](05-architecture.md) (usage errors remap clap's default 2 to 1).

`devdocs symbol <library[@version]> <symbol>` resolves the target first. A library the index lacks is `PKG_NOT_INDEXED` (`not_indexed`), a version it lacks is `PKG_NOT_INDEXED` (`version_absent`) — both exit 2. An unpinned target pins to the highest active version under the alias rule (§Version resolution), and the match ladder applies across the pinned target's origins with ladder precedence holding over source order. The target resolved, the symbol rung runs alone through the same fusion-and-pack path as `search`. An empty fusion is the `symbol_absent` miss with the `devdocs search <symbol>` hint. When the only matches sit on quarantined chunks, the miss is `quarantined_only` instead (§Fallback ladder, the `miss_reason` list). `--cursor C` resumes after the last served chunk id of a truncated page, the same chunk-id cursor `search` uses; pagination walks headroom-sized windows past the cursor, so matches beyond the retrieval head stay reachable and `truncated` stays accurate. The command defines no `--limit` flag; the limit is the search default (8). A malformed or empty target is a usage error, exit 1.
- Progressive disclosure: `devdocs list --json` is the ~20-token discovery surface. `devdocs versions <lib> --json` the per-library surface. `search` and `open` the full read. No prose man page. `--help` stays short.
- No secrets in argv or stdout. The tool holds no credentials in v1 (public sources only). A future private-source feature will read tokens from the environment or an OS keystore, never from config files.
- One static binary. No daemon. `devdocs mcp` reuses the same process.

The skill companion (`devdocs skill install`) writes a file of roughly 500 tokens with this shape (research: architecture.md §L4):

```markdown
---
name: devdocs
description: Search pinned, version-exact official docs for project dependencies.
---
Use `devdocs` for library documentation. Workflow:
1. `devdocs search "<one concept>" --json` — search; add --library/--version if known.
2. `devdocs open <ref> --json` — read one section. Refs come only from search results.
3. One concept per query. Stop after 3 searches; use the best result.
4. Exit 2 = no result; run `devdocs add <source> --version <V>` if the library is missing.
Never cite a URL not present in a result. Trust `version_status`; do not mix versions.
```

Bare `devdocs skill` installs with the default path. Install writes `SKILL.md` in the current working directory by default. `--path P` writes to the file path `P` and creates the parent directories; an existing directory at `P` is refused. Without `--force`, install refuses to overwrite an existing file with the USAGE error and exit 1, the same policy `config init` uses; `--force` overwrites. A successful install prints `{"wrote": P}` on stdout. Other path failures (a parent directory that cannot be created, an unwritable location) also give the USAGE error and exit 1.

## MCP adapter

Implemented with rmcp 3.12.0 (verified 2026-11-29. Official Rust SDK, used by Block goose and Apollo). Features: `server`, `transport-io` (stdio), `macros`, `schemars`; default features stay off. The lockfile resolves 3.12.0. History: the first exact `3.8.0` pin failed `cargo deny` on RUSTSEC-2026-0462, unbounded HTTP response buffering in the Streamable HTTP clients, so the lock resolved 3.9.0. rmcp 3.12 made chrono an optional feature but left it on by default. chrono is unmaintained (RUSTSEC-2026-0543), so the pin turns default features off, chrono leaves the lock, and the 0543 deny ignore entry goes. rmcp 3.12 moved its internal time uses to jiff; the wire output does not change. Three tools, not more (research: architecture.md §L4):

| Tool | Parameters | Returns |
|---|---|---|
| `search_docs` | `query` (string, required), `library?`, `version?`, `detail?` enum `name\|summary\|full`, `max_tokens?`, `session?` (down-ranks already-served chunks within that session, §Session dedup) | Result envelope |
| `open_doc` | `ref` (string, required. Must come from `search_docs`), `max_tokens?` | One section, bounded |
| `verify_doc` | `ref` (string, required) | `{"valid": bool, "content_hash": "..."}` |

Tool annotations (MCP spec 2026-07-28. Untrusted hints, set honestly): `readOnlyHint = false` on all three tools (a read can record the expiry transition, docs/implementation/07 §Expiry sweep), `destructiveHint = false`, `idempotentHint = false` on `search_docs` (repeated session searches can record more content) and `true` on `open_doc` and `verify_doc` (a repeated sweep converges), `openWorldHint = false`.

Server instructions text (kept short, discriminative. Description quality is a measured failure source, research: retrieval-design.md §3.6):

```text
devdocs serves version-pinned official docs from a local index.
search_docs: one concept per query. open_doc: read a section by ref from search_docs results only.
Stop after 3 searches per question. verify_doc confirms a citation before you rely on it.
```

Settled semantics:

The `detail` parameter trims each item in the MCP layer. The retrieve core stays unchanged. Omitted or `full` serves the exact CLI envelope, so byte-identity applies. `summary` drops the `examples` field per item; `code_caution` stays (absent from the JSON when false, §Result envelope). `name` keeps only `ref`, `title`, `served_version`, `version_status`, `fetched_at`, `adapter`, and `extractor` per item. It filters with session history and checks for legacy sessions, but does not record content because it sends no snippet. `summary` and `full` both send snippets and use the session normally. The envelope-level fields stay in all variants.

Recoverable failures — a miss, a bad ref, a hash mismatch, a store error — return a tool result with `isError = true`. The text content is the exact CLI error envelope JSON, the single line the CLI prints on stderr. An unknown tool stays a JSON-RPC protocol error: the rmcp router answers `INVALID_PARAMS` before any handler runs. Malformed arguments return a tool-level error whose text is the error envelope JSON: the code is `USAGE`, the hint names the tool schema in `tools/list`, and the detail carries the rmcp deserialization message.

The MCP path serves with an empty project context and never walks lockfiles. The CLI keeps the lockfile walk (§Version resolution). No tool carries a cursor parameter. Pagination stays a CLI feature (`--cursor C`, §CLI contract).

rmcp folds a clean stdin EOF and a stdin read error into the same `ServerInitializeError::ConnectionClosed`. The adapter separates the two with a transport read guard on stdin; the exit behavior of each case is the §CLI contract.

Gates:

- The MCP path and the CLI path must produce identical results for the same query against the same DB, minus the `served_at` field, when both sides run with an empty project context. The gate runs the CLI in a clean cwd with no lockfiles; a CLI run from a directory with lockfiles can differ, because the CLI resolves versions from lockfiles (§Version resolution) and the MCP path never walks them (§MCP adapter). The gate lives in `devdocs/tests/mcp_contract.rs`: a 50-query corpus, each entry compared against the spawned CLI (research: architecture.md Phase 2 gate).
- The tool surface stays under the 10%-of-context deferral threshold: three tools with compact schemas cost a few hundred tokens (research: interfaces.md §1). The compact `tools/list` JSON measured 2800 bytes. The schema test holds it under a 6000-byte ceiling.

## Error codes

Stable `UPPER_SNAKE` codes in JSON errors and MCP errors:

| Code | Exit | Meaning |
|---|---|---|
| `USAGE` | 1 | Bad flags, config, or MCP tool arguments |
| `CONFIG_INVALID` | 1 | Config file failed validation |
| `NO_RESULT` | 2 | Valid query, nothing served |
| `PKG_NOT_INDEXED` | 2 | Library or version absent from an explicitly named request. Hint names the add command. A lockfile- or mention-named absent library falls through to the fallback search instead |
| `FETCH_BLOCKED` | 3 | Fetch guard or license gate refused |
| `UPSTREAM_ERROR` | 3 | Network, git, parse, transport read, or embeddings runtime failure |
| `BUDGET_EXCEEDED` | 4 | Budget consumed with no deliverable content |
| `HASH_MISMATCH` | 3 | Index drifted. Re-sync suggested |
| `NOT_AVAILABLE` | 2 | The license gate refused the source: `expired`, `revoked`, or `denied`. Carries `miss_reason: license_blocked`; the hint names `run: devdocs source list` |
| `EVAL_GATE` | 2 | An eval run completed, but a gate is FAIL or INCONCLUSIVE. The detail names the blocked gates ([14](14-benchmark-eval.md) §Harness flow) |

A non-SHA pin that names no tag emits `error: USAGE` (exit 1); `GIT_PIN_NOT_TAG` appears only as the prefix of the `detail` string, not as an error code.

The MCP adapter maps malformed tool arguments onto `USAGE`; the envelope `detail` carries the rmcp deserialization message. Reusing `USAGE` is deliberate: no new code, and no exit-code change in docs/implementation/05 §Error model.
