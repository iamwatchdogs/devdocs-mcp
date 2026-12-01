# Phase 2 gate report — pilot — 2026-11-29

Correction (2026-11-30): the original run reported PASS for Retrieval
failures under a no-regression rule. That rule does not establish the
required relative improvement from a zero baseline. The gate row below
is re-evaluated as INCONCLUSIVE; the recorded measurements are unchanged.

Reproducibility header (the tracked record of the M11b measurement run. The
run artifacts in `eval/runs/` are gitignored scratch, this file is the
permanent copy):

- Run date: 2026-11-29 (`eval/runs/2026-11-29-pilot`, produced by
  `just eval-corpus && just eval`; the original run exited 0 under the
  superseded no-regression rule).
- Harness version: `devdocs-eval 0.1.0` (`manifest.json` field `tool`).
- Repo git SHA at run time: `78cce59` (branch `m11b-session-trust`; the
  commit that computes the Retrieval-failures row against the tracked
  baseline report).
- Failure-rate baseline: the Phase 1 gate report
  (`eval/reports/2026-11-13-pilot/report.md`) records 0.000 — 48/48
  questions passed — so the relative delta is undefined
  (docs/implementation/14 §Gate table).
- Suite hash: `8c379f480823200df2c9c55a69a3a9e133a9e32a6448d012b159ddf45e5594c3`
  (identical to the Phase 1 re-pinned hash: the golden set did not move).
- Database hash: `4f221dc8fc9af59bdb4e66c9dedbcbacc465dd574fe4de346633f8ce4b1f6bf2`
  (the fixture-rebuilt `eval/runs/corpus.db`, offline; the db hash is not a
  reproducibility target).
- Corpus (from `manifest.json`):

  | Library | Version | Kind | Commit |
  |---|---|---|---|
  | next.js | 16.2.9 | llms_txt | — (recorded via llms.txt) |
  | serde | 1.0.229 | git | `7fc3b4c30c94f73a96ebd1553f2b090d928fc3a8` |
  | zod | 4.6.7 | llms_txt | — (recorded via llms.txt) |

- Host: macOS, aarch64, 8 cores, `Mac14,7`.
- Question count: 48 across seven task-type categories.
- Curation record: 116 minutes (`eval/golden/pilot.meta.json`,
  `curation_minutes`).

This report is the current no-regression reference: later gate reports
carry their deltas against the numbers this page records.


## Gate table

| Gate | Measured | Threshold | Phase | Status |
|---|---|---|---|---|
| Symbol recall | 1.000 (5/5) | ≥ 0.95 | 1 | PASS |
| hit@5 | 1.000 (39/39) | ≥ 0.8 | 1 | PASS |
| p95 latency | 29.0 ms (subprocess `devdocs search`, after one warmup) | < 400 ms | 1 | PASS |
| Cost per 1,000 queries | $0.00 | ≤ $0.20 frontier-class | 3 | PASS |
| Retrieval failures | 0.000 (0/48) fresh vs 0.000 baseline (delta undefined) | −49% vs the Phase 1 gate baseline (delta undefined when baseline is 0.000) | 2 | INCONCLUSIVE |
| Version correctness | 1.000 (44/44) | ≥ 0.99 | 1 | PASS |

A gate that is not PASS blocks the phase transition (docs/implementation/14 §Gate table).

## Metrics

| Metric | Value |
|---|---|
| hit@5 | 1.000 (39/39) |
| symbol recall | 1.000 (5/5) |
| p95 latency | 29.0 ms (subprocess `devdocs search`, after one warmup) |
| failure rate | 0.000 (0/48) |
| version correctness | 1.000 (44/44) |
| cost per query | $0.00 (local BM25; ingest embedding cost counted in Phase 3) |

## Per-task-type breakdown

| task_type | n | pass | fail |
|---|---|---|---|
| exact_api | 19 | 19 | 0 |
| how_to | 12 | 12 | 0 |
| discovery | 5 | 5 | 0 |
| migration | 3 | 3 | 0 |
| multi_library | 3 | 3 | 0 |
| agent_task | 2 | 2 | 0 |
| unanswerable | 4 | 4 | 0 |

## Curation

- curation minutes: 116 (suite sidecar)

## Phase 0 baseline (pre-devdocs docs workflow)

- recorded: 2026-11-02
- workflow: the current (pre-devdocs) docs workflow: hosted docs MCP plus web search over vendor docs pages
- schema rent: 550–1400 tokens per tool — research: interfaces.md §1 (GEM §4 single-tool band)
  - raw multi-tool MCP dumps run 17,600–80,000 tokens (GLMP §1); a 1–2-tool docs surface costs 600–1,200 tokens, close to an 800-token CLI SKILL.md
- per-query cost: hosted API $1.66 / raw MCP $3.66 per 1,000 queries — research: interfaces.md §1 (GLMP Ch.9 cost model)
  - frontier list pricing ($3/M in, $15/M out); hosted API = 1,500-token schema + 4,000-token response + 300 output; raw MCP = 26,000-token schema rent amortized over a 10-query session (2,600 input/query) + 500 in / 1,500 out; modeled estimates, not invoices (GLMP Ch.9 Table 6)

Re-run the probe quarterly and on the reversal conditions (docs/implementation/14 §Standing re-measurement).

## Corpus

- suite: pilot — sha256 8c379f480823200df2c9c55a69a3a9e133a9e32a6448d012b159ddf45e5594c3
- database: sha256 4f221dc8fc9af59bdb4e66c9dedbcbacc465dd574fe4de346633f8ce4b1f6bf2
- pipeline: the live hybrid pipeline through devdocs-retrieve — the symbol rung and the FTS5 BM25 rung fused with RRF (docs/implementation/08 §Rungs)
- CLI search path: the timed call is the live end-to-end `devdocs search` subprocess. The p95 row times process start through retrieval; the warmup call is excluded.
## Triage

The Retrieval-failures row computes against the failure rate the Phase 1
gate report records (0.000). This run failed no question, but the relative
delta is undefined, so the corrected row is INCONCLUSIVE and blocks the
phase transition (docs/implementation/14 §Gate table). The original run
exited 0 under the superseded rule; a new run with these measurements
exits 2. A new comparable baseline with a nonzero failure rate is needed to
measure a relative improvement; expanding the suite alone does not change
the recorded Phase 1 baseline (docs/implementation/14 §Scaling up). No threshold moved — the protocol
forbids widening a margin to fit the data. The p95 row is threshold-judged;
the specific number is host noise.
