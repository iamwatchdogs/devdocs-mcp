---
type: guide
title: Implementation Plan
description: The step-by-step build order for devdocs with concrete commands, module sketches, and function signatures, plus the risk register and the do-not-build list.
tags: [devdocs, implementation, plan, risks]
timestamp: 2026-12-11T00:00:00Z
resource: docs
derives-from: [docs/research]
---

# Implementation Plan

This file is the build order for milestones M0 to M12 ([12](12-roadmap-milestones.md)). Each step lists the work, the key signatures, and the tests to write. Sketches are binding for names and shape, not for every line.

## M0 — Scaffold (1 day)

1. Run the commands in [02](02-project-scaffolding.md). Create every config file from that file verbatim.
2. Add the workspace `Cargo.toml` and the member templates. Build once: `cargo build --workspace`.
3. Create `ci.yml` from [11](11-ci-cd-release.md). Push. Verify CI green on the empty workspace.
4. Commit. `lefthook install`.

Done when: CI green, `just ci` passes locally.

## M1 — CLI skeleton (2 days)

Work in `crates/devdocs/src` and `devdocs-model`.

1. Error model first:

```rust
// devdocs-model/src/error.rs
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("usage: {0}")]
    Usage(String),
    #[error("no result: {reason:?}")]
    NoResult { reason: MissReason },
    #[error("upstream: {0}")]
    Upstream(#[from] UpstreamError),
    #[error("budget exceeded")]
    BudgetExceeded,
}
```

2. The exit-code mapper is a table test: each `Error` variant maps to 0/1/2/3/4.
3. clap enum with all commands from [08](08-retrieval-interfaces.md), most returning `todo!()` placeholders that exit 0 and print the envelope shape. The `todo` lint warns. Acceptable for one milestone.
4. clap usage errors: catch the parse error, print `{"error":"USAGE",...}` on stderr, exit 1. This implements the remap decision in [05](05-architecture.md).
5. Config load: precedence chain from [05](05-architecture.md). `config show` prints merged JSON. Add the schema struct with serde defaults so unknown keys fail validation.

Tests: one assert_cmd test per exit code. Config precedence test with temp dirs. Snapshot of `config show`.

## M2 — Store layer (2 days)

Work in `devdocs-store`.

1. Migration runner ([06](06-data-model.md)):

```rust
pub fn migrate(conn: &mut Connection) -> Result<Vec<AppliedMigration>, StoreError>;
pub struct Store { /* Mutex<Connection> */ }
impl Store {
    pub fn open(path: &Path) -> Result<Store, StoreError>;          // pragmas + mode checks
    pub fn publish_generation(&self, src: &SourceRecord, chunks: &[NewChunk]) -> Result<(), StoreError>;
    pub fn search_fts(&self, match_expr: &str, limit: u32) -> Result<Vec<Hit>, StoreError>;
    pub fn lookup_symbol(&self, symbol: &str, src: SourceId) -> Result<Vec<Hit>, StoreError>;
}
```

2. `publish_generation` implements the atomic swap from [07](07-ingest-pipeline.md) inside one transaction.
3. `search_fts` binds the MATCH expression. The builder is a separate pure function owned by this milestone, so proptest can hammer it. [08](08-retrieval-interfaces.md) §Rungs fixes the construction.

Tests: migration up/down on a temp file. FTS5 bm25-weight and snippet behavior. Publish-then-search round trip. Concurrent open with WAL.

## M3 — llms.txt ingest end-to-end (4 days)

Work in `devdocs-ingest`.

1. Fetch guard first, before any adapter. It is the foundation ([09](09-security-implementation.md)):

```rust
pub struct FetchGuard { /* config */ }
impl FetchGuard {
    pub fn client(&self) -> Result<reqwest::Client, GuardError>;
    pub fn check(&self, url: &Url) -> Result<(), GuardError>;
    pub async fn get(&self, url: &Url) -> Result<Bytes, GuardError>;  // caps + timeouts
}
```

The custom `Resolve` impl returns one pinned address. A connect-time validator re-checks the IP. wiremock tests cover: redirect chains, blocklist hits, byte caps, timeouts.

2. License gate: parse `[sources]`, state machine transitions, deny-by-default error.
3. llms.txt v2 parser: H1, blockquote, H2 sections, link lines, `rel="alternate"` markdown preference, subpath scoping. Feed the three fixture shapes from [04](04-testing-strategy.md).
4. Segmentation: comrak parse, heading walk, text-splitter packing, sourcepos cross-check, contextual headers.
5. Wire `devdocs add <llms.txt url>` end to end behind a `--fixture` flag that replays recorded responses instead of network (keeps CI offline). Real network use stays manual until M6.

Tests: property tests for the guard. Segmentation snapshots. `LLMS_TXT_EMPTY` fallback. Publish atomicity under a forced failure.

The M3b hardening completes the milestone: v2 link relations (index hints, `Link:` headers, HTML `<link>` elements) with markdown-twin preference and an HTML-path fallback, breadth-first subpath scoping where the most specific index governs, the `llms-full.txt` probe with one pre-built export per scope, the markdown chrome strip (pattern rules plus the 60% frequency rule), corpus-wide SHA-256 page dedup, the ingest event report under `--verbose` and `--json`, and parse snapshots over the three fixture shapes (docs/implementation/07 §llms.txt adapter, §Normalization pipeline).

## M4 — Search and result shape (3 days)

Work in `devdocs-retrieve` and the CLI.

1. Resolver: lockfile table from [08](08-retrieval-interfaces.md). Start with Cargo.lock, package-lock.json, pyproject/uv.lock, go.mod.

```rust
pub fn resolve(query: &Query, ctx: &ProjectContext) -> Resolved { /* library, version, status */ }
```

2. Planner and rungs: symbol rung returns empty for now. FTS5 rung live. Fusion with one rung is identity.
3. Budget packer with the properties from [08](08-retrieval-interfaces.md). `truncated` and `next_cursor` logic.
4. `devdocs search|open|verify|list|versions` fully live against the store.
5. Result envelope serialization with serde. Snapshot the exact JSON for one fixture query.

Tests: budget properties (proptest). Resolver precedence. Version-status policy (`verified`/`alias`/`fallback`/`absent`). CLI end-to-end JSON snapshots.

The skill companion is its own ticket (#22): a content change updates the skill file and the skill-companion prose in [08](08-retrieval-interfaces.md) §CLI contract in the same change.

## M5 — Symbol index (3 days)

Work in `devdocs-ingest` (extraction) and `devdocs-retrieve` (rung). All four steps landed on 2026-11-06. The implemented shape lives in [07](07-ingest-pipeline.md) §Symbol extraction and [08](08-retrieval-interfaces.md) §Rungs.

1. Landed. Grammar registry with feature-gated grammars (rust, go, python, javascript. TS deferred — see [01](01-tech-stack-decision.md)). The aggregate feature `symbols` carries all four and is default-on.
2. Landed, with one extension. Extraction runs during segmentation: for each fenced code block, parse with the fence-info language, walk for definition nodes, emit `(symbol, kind, line)`. Store to `symbols`. Unknown fence info skips, counts, and reports in ingest events; missing fence info skips without counting or reporting. The events carry two counters — `unknown_fence_languages` (a named language outside the known set) and `unsupported_fence_languages` (a symbol-capable language whose grammar feature is off).
3. Landed. Query-side normalization: strip trailing balanced call, index, and generic groups (`useRouter()` → `useRouter`), keep dots, then try exact, the last dot-segment of a dotted form as a second exact attempt, case-sensitive prefix, case-insensitive.
4. Landed. The symbol rung is live in the planner's fusion list. `devdocs symbol` serves the rung alone; an empty fusion is the `symbol_absent` miss — `quarantined_only` when the only matches sit on quarantined chunks (M11a) ([08](08-retrieval-interfaces.md)).

Tests: per-grammar extraction fixtures (a known sample file per language with the expected symbol list). Symbol recall measured on the pilot golden set (the first partial gate run). The pilot run waits for the fixture corpus; the numbers it reports today are placeholders ([14](14-benchmark-eval.md)).

Decision against the risk register: extraction landed without the trait. The regex fallback is not built. A trait earns its seat only when a second extraction source exists — the structured-source half of ingest step 6 is that trigger.

## M6 — Git adapter (3 days)

1. `GitSource` implementing `IngestAdapter` with the argv rules from [07](07-ingest-pipeline.md).
2. Tag pin, commit pin with SHA-fetch fallback, rev-parse provenance.
3. Docs-only walk with the `ignore` crate and the extension allowlist.
4. `devdocs add https://github.com/OWNER/REPO --version v1.2.3` end to end.
5. Marked `#[ignore]` integration test against one small public repo, run manually.

Tests: fixture repos built by testkit (tag, branch, commit pins). Argv builder unit tests (no shell ever). Fallback path with a local bare repo that rejects SHA fetches.

## M7 — License gate full (2 days)

1. All four enforcement points from [09](09-security-implementation.md), each as a separate store/retrieve check with its own test.
2. `devdocs source approve|deny|list` with audit lines in `meta`.
3. Expiry and revocation: a source with `expired` disappears from results at query time.

Tests: transition table (every legal and illegal move). The revoke-then-query drop. Attribution emission for an attribution-required fixture.

## M8 — MCP adapter (2 days)

All three steps landed on 2026-11-12. The settled shape lives in [08](08-retrieval-interfaces.md) §MCP adapter. The workspace declares rmcp 3.12.0 and the lockfile resolves 3.12.0. History: the first exact 3.8.0 pin failed `cargo deny` on RUSTSEC-2026-0462, so the lock resolved 3.9.0. The 3.12.0 bump turns rmcp's default features off; chrono leaves the lock (RUSTSEC-2026-0543, unmaintained), and the 0543 deny ignore entry goes with it.

1. Landed, with one extension. The shared command wiring (store open, error maps, attribution) moved into `devdocs-retrieve::wiring`, so the CLI commands and the MCP tools run the same steps. The server in `devdocs-mcp` carries the three tools, the four annotations, and the instructions text.
2. Landed, with one extension. The identical-results gate runs on a 50-query corpus in `crates/devdocs/tests/mcp_contract.rs`. It spawns the CLI binary, so it lives in the `devdocs` crate, not in `devdocs-mcp`. The in-process protocol tests (schemas, annotations, instructions, error envelopes, the byte ceiling) live in `crates/devdocs-mcp/tests/schema.rs`.
3. Landed. `devdocs mcp --transport stdio` serves JSON-RPC on stdout. `crates/devdocs/tests/mcp_stdio.rs` spawns the binary and holds the stdout-purity and startup-migration tests.

## M9 — Packaging (2 days)

1. `release.yml` and `publish.yml` from [11](11-ci-cd-release.md). Trusted publishing configured on crates.io.
2. README and CONTRIBUTING with the PR checklist from [03](03-code-quality-toolchain.md).
3. Tag `v0.1.0`. Verify artifacts, checksums, smoke test, publish PR.

## M10 — Phase 1 gate run (3 days)

1. Grow the golden set to 45+ questions across at least 3 libraries and 4 task types ([14](14-benchmark-eval.md)).
2. Run the harness. Produce the gate report.
3. Fix what the gate surfaces. Re-run. The gate table must show PASS or a documented triage before Phase 2 starts.

All three steps landed on 2026-11-13. The golden set holds 48 questions across next.js 16.2.9, zod 4.6.7 (recorded via llms.txt), and serde 1.0.229 (git-tag fixture replay), covering seven of the 8 task types (the poisoned case is not yet in the corpus; the tracked report records this). The official gate run (`just eval-corpus && just eval`, run dir `2026-11-13-pilot-7`) reads PASS on every Phase 1 row — symbol recall 1.000, hit@5 1.000, p95 48.9 ms, version correctness 1.000, cost $0 — with the Retrieval-failures row INCONCLUSIVE and `just eval` exiting 2 by design until the baseline lands. The −49% gate needs the failure-rate baseline, step 5 of M11 below. The Phase 1 gate report records that baseline. The version-correctness definition was fixed before the run: abstentions leave the denominator ([01](01-tech-stack-decision.md)). The tracked gate report, the CLI demo, and the MCP spot-check live at `eval/reports/2026-11-13-pilot/`.

## M11 — Quality pass (4 days)

The ticket set splits the milestone: M11a (#16) owns steps 1 and 2, M11b (#19) owns steps 3 to 5.

1. Injection filter v0 with the rule table from [07](07-ingest-pipeline.md). Quarantine ops.
2. Secret redaction at ingest and at output ([09](09-security-implementation.md)).
3. Session dedup (`session_trajectory`) and `--session`.
4. Surface trust metadata (`fetched_at`, extractor identity) in results.
5. Landed. The Retrieval-failures gate row measures the fresh failure rate against the rate the Phase 1 gate report records — a −49% relative delta when that baseline is above 0.000. When the baseline is 0.000, a fresh rate of 0.000 is INCONCLUSIVE and any fresh failure is FAIL, because the relative delta is undefined. `devdocs eval run --baseline-report` points the gate at another tracked report; a missing or unparseable baseline report reads INCONCLUSIVE ([14](14-benchmark-eval.md) §Gate table).

## M12 — Embeddings optional (5 days)

The ticket set splits the milestone: M12a (#17) owns step 1, M12b (#20) owns steps 2 and 3, and the sync ticket (#21) owns step 4.

Issue `#106` delivered `devdocs-store::ort_runtime`, the `fastembed` `7.8.0` and `ort` `=2.0.0-rc.15` pins, and `-embeddings` release archives. It also added CLI and MCP startup checks ahead of `#17`. Issue `#17` adds the vector schema (`0009_chunks_vec.sql`) and ingest embeddings in step 1. Query-side vector search, hybrid scoring, and the hybrid gate remain in steps 2 and 3.

1. Feature `embeddings`: fastembed with bge-small-en-v1.5. Embed at ingest. Store binary-quantized blobs ([06](06-data-model.md)).
2. Query-side embedding and the vector rung. RRF fusion live with k = 60.
3. Gate: hit@3 improves on the golden set at p95 < 400 ms. The feature-off build is byte-identical in behavior to M11.
4. Sync (#21): the explicit `devdocs sync [library]` command ([07](07-ingest-pipeline.md) §Refresh policy). No daemon and no background service (§Do-not-build list).

## Risk register

| Risk | Likelihood | Impact | Mitigation |
|---|---|---|---|
| tree-sitter grammar churn breaks extraction | Medium | Medium | Pinned binding 0.25.8 + grammar pins. Landed without the extraction trait: the regex fallback is not built, and the structured-source half of ingest step 6 is the trigger to add the seam. TS already deferred |
| FTS5 query builder produces invalid MATCH on odd input | Medium | Low | Property test with an escaper. Every token quoted. The monthly fuzz campaign is a recorded deferral with a trigger ([12](12-roadmap-milestones.md) §Deferred work register) |
| reqwest DNS hook changes in a future 0.x | Low | High | The guard wraps reqwest behind one type. The connect-time re-check is independent code that works with or without the hook |
| rust-trafilatura or dom_smoothie stalls | Low | Low | Both are interchangeable behind the extractor boundary. Htmd is the noted alternate ([10](10-dependency-audit.md)) |
| rmcp breaking changes (3.x moved fast: 16 releases in 2026) | Medium | Medium | Caret range `3.12.0`; the deny gate refused an exact pin on the then-open RUSTSEC-2026-0462 (fixed in 3.9.0). Contract tests catch behavior drift at bump time ([08](08-retrieval-interfaces.md)). rmcp folds EOF and read errors into one `ConnectionClosed`; devdocs distinguishes them in a transport wrapper that captures the stdin read error ([08](08-retrieval-interfaces.md)) |
| Golden set too small to trust the gates | Medium | High | Grow to GPT2-style sizing (300 tasks) before any external adoption claim ([14](14-benchmark-eval.md)) |
| Solo-project bus factor | High | Medium | This guide is the bus insurance: every decision and command is written down. CI is the enforcer |
| SQLite FTS5 edge cases on CJK or mixed-script docs | Medium | Low | unicode61 covers most. Note the limitation in README. Trigram tokenizer is a documented future option |

## Do-not-build list

1. No plugin system. The adapter trait is the extension point.
2. No daemon, no background service. One process per command. The explicit `devdocs sync` command (#21) keeps sync on-demand.
3. No remote registry or sync service. Config is local files.
4. No LLM calls anywhere in the core. Retrieval is deterministic. Cost stays $0 per query.
5. No HTML crawl in Phase 1, and only with robots plus license gates later.
6. No TypeScript symbols until the grammar conflict resolves.
7. No telemetry, ever, in the local profile.
