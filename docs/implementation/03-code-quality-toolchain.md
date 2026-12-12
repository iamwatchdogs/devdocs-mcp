---
type: guide
title: Code Quality Toolchain
description: The pinned toolchain, formatter policy, lint table, MSRV policy, docs policy, and the pull-request checklist for devdocs. Tool versions verified 2026-10-28, scan-gate tools 2026-11-12.
tags: [devdocs, toolchain, rustfmt, clippy, msrv, opengrep, lizard, jscpd, trivy]
timestamp: 2026-12-02T18:45:00Z
resource: docs
derives-from: [docs/research]
---

# Code Quality Toolchain

## Tool versions

All tools verified 2026-10-28, except the scan gates verified 2026-11-12. Install dev tools with `cargo binstall` where a prebuilt binary exists. The scan gates install outside cargo: `brew install trivy jscpd pipx`, `pipx install lizard`, and the opengrep install script (`curl -fsSL https://raw.githubusercontent.com/opengrep/opengrep/main/install.sh | bash`), which symlinks the binary into `~/.local/bin`.

| Tool | Version | Purpose |
|---|---|---|
| rustc | 1.100.1 (pinned) | Compiler |
| rustfmt | ships with toolchain | Format |
| clippy | ships with toolchain | Lint |
| cargo-nextest | 0.9.150 | Test runner |
| cargo-deny | 0.20.2 | License, advisory, source checks |
| cargo-audit | 0.22.2 | RustSec advisory scan |
| cargo-semver-checks | 0.51.0 | Public-API break detection for the lib crates |
| cargo-mutants | 27.1.0 | Mutation testing |
| cargo-machete | 0.9.2 | Unused dependency scan |
| cargo-llvm-cov | 0.9.1 | Coverage |
| insta | 1.49.0 | Snapshot tests |
| just | 1.59.0 | Task runner |
| lefthook | 2.2.2 | Git hooks |
| opengrep | 1.33.1 | Local SAST scan with committed rules |
| lizard | 1.26.0 | Complexity gate over the Rust crates |
| jscpd | 5.4.3 | Copy-paste detection over the Rust crates |
| trivy | 0.76.2 | Filesystem vuln and secret scan |

Maintenance notes from verification:

- criterion moved to the `criterion-rs` organization and is healthy again (0.8.2, commits through 2026-10).
- cargo-husky is unmaintained since 2020. lefthook replaced it here.
- Both cargo-machete and cargo-udeps are alive. machete is faster and stable-channel-only, so this project uses machete.

## Formatter policy

`rustfmt.toml` contains one line:

```toml
style_edition = "2024"
```

All other settings stay at the stable defaults. Two useful options (`imports_granularity`, `group_imports`) are nightly-only and would force a nightly rustfmt in CI. Do not enable them. Import order stays manual but tidy: std, external crates, workspace crates, with a blank line between groups.

Run `just fmt` before every commit. CI runs `just fmt-check` and blocks on drift.

## Lint table

The workspace lint table lives in the root `Cargo.toml` (see [02](02-project-scaffolding.md)). This section explains each choice.

| Lint | Level | Reason |
|---|---|---|
| `unsafe_code` (rust) | forbid | No exceptions in workspace code — `forbid`, not `deny`, because a local `#[allow(unsafe_code)]` overrode `deny` and carried raw libc FFI to the Codacy PR check during M2. Bundled SQLite and rustls cover the FFI surface, and the store's storage controls read `statfs(2)`/`geteuid(2)` through the safe `nix` wrappers (docs/implementation/09 §Local storage controls) |
| `missing_docs` (rust) | warn | Public API of lib crates needs doc comments |
| clippy `all` | warn | Default correctness and style set |
| clippy `pedantic` | warn | High-value extra checks. Noise is handled with targeted allows |
| clippy `unwrap_used`, `expect_used` | deny | A docs tool must not panic on untrusted input. Use typed errors |
| clippy `dbg_macro` | deny | Debug leftovers must not merge |
| clippy `todo` | warn | Visible in review. Convert to an issue before merge |
| `module_name_repetitions` | allow | Crate names repeat by design (`devdocs_store::Store`) |
| `missing_errors_doc`, `missing_panics_doc` | allow | Error docs live in the error enum, not per function |

Test-code exception. `unwrap_used` and `expect_used` stay deny at the workspace level, but each crate adds this to its `tests/` integration modules and `#[cfg(test)]` blocks:

```rust
#![allow(clippy::unwrap_used, clippy::expect_used)]
```

Place the allow at the top of test files only. Never in library code.

Clippy churn note. Clippy 1.91 through 1.100 renamed and moved several lints (for example `empty_enum` to `empty_enums`). When the pinned toolchain advances, run `cargo clippy --workspace --all-targets` and fix renamed keys in `[workspace.lints]` first. A renamed key produces a warning, not a silent skip.

## Toolchain and MSRV policy

- `rust-toolchain.toml` pins the exact dev toolchain (`1.100.1`). CI uses the same pin.
- `rust-version = "1.100.1"` is the MSRV (root `Cargo.toml`), enforced by `just msrv` against toolchain `1.100.1`.
- CI runs 1 MSRV job on toolchain `1.100.1`. That job runs `just msrv` (`--workspace --all-targets --locked` and `-p devdocs --no-default-features --features embeddings --all-targets`). The MSRV-aware resolver (stable since Cargo 1.84) picks compatible dependency versions.
- MSRV bumps are minor releases, not breaking. Bump only when a required dependency forces it. Record the bump in the release notes.
- The pinned toolchain advances on a schedule: at most once per quarter, with a full CI run and a clippy-key check.

## Doc policy

- `cargo doc --workspace --no-deps -D warnings` must pass. CI runs it.
- Every public item in a lib crate has a doc comment with at least one example or one sentence of intent.
- Every crate root module has a crate-level doc that states the responsibility and the dependency rules from [02](02-project-scaffolding.md).
- Internal docs use `//!` module docs over inline noise. A comment states a constraint the code cannot show. Nothing else.

## Git hooks

`lefthook.yml` (see [02](02-project-scaffolding.md)) runs four hooks, and every hook command delegates to a justfile recipe so hook flags (e.g. `--locked`) cannot drift from CI:

- `pre-commit` — fast, per commit: `cargo fmt` with auto-staged fixes, and clippy `-D warnings` via `just lint`. Both are gated to staged Rust and TOML files so docs-only commits skip them.
- `commit-msg` — the Conventional Commits regex (also enforced on PR titles by CI, see the `commits` job).
- `pre-push` — the CI-facing gate, once per push before workflows trigger: `fmt-check`, `lint`, `test`, `test-doc`, `docs`, plus `deny` only when `Cargo.toml`/`Cargo.lock` changed against the push target, plus `codacy` and the four scan gates `opengrep`, `trivy`, `lizard`, and `jscpd` (see below). This is the backstop that catches doc warnings, test failures, shared-code lints, Opengrep rule hits, hard-coded secrets, vulnerable lockfile dependencies, complexity outliers, and copy-paste before CI runs.
- `pre-merge-commit` — the full `just ci` gate, because a merge commit lands on the target branch directly and per-commit checks cannot cover its combined state.

`just codacy` runs the Codacy analysis CLI locally (`@codacy/analysis-cli`) with Opengrep over the main-branch diff — the same pattern engine behind the "Codacy Static Code Analysis" PR check, which for Rust is Opengrep only (Codacy runs no clippy). It is an optional gate, unlike the required tools: when `codacy-analysis` or its repo config (`.codacy/codacy.config.json`, generated once by `codacy-analysis init`) is absent, the check skips cleanly; findings fail the push. It is not part of `just ci` and not a CI job — the cloud app already analyzes every PR, so a CI job would duplicate it (gap named per the agent-ready-repo contract). The gate mirrors the local exclusion policy in `.codacy.yml`, including the `.github/**` and `**/migrations/**` exclusions: workflow security is owned by zizmor and CodeQL, and Codacy's pinning pattern misreads local `$`-prefixed action refs; the migration SQL is SQLite DDL that Codacy's analyzer misparses with a PostgreSQL grammar (then demands T-SQL session settings), so both stay out of analysis. The gate reads the gitignored `.codacy/codacy.config.json` snapshot that `codacy-analysis init` generates once; `analyze` never re-reads `.codacy.yml`. After changing `.codacy.yml`, refresh the snapshot with `codacy-analysis update-config` (or re-run `init`) before trusting the exclusions.

`just opengrep` runs the committed rule set in `.config/opengrep-rules` over the workspace. The gate never downloads rules, so it runs offline, and `--error` fails the push on any finding. It is not part of `just ci` and not a CI job — CodeQL owns SAST in CI and the Codacy PR check runs the same engine over the diff (gap named per the agent-ready-repo contract).

`just trivy` runs `trivy fs` with `--scanners vuln,secret --severity HIGH,CRITICAL --exit-code 1 --skip-dirs target`. The Rust crates are scanned through their `Cargo.lock`, and the rest of the tree is scanned for hard-coded secrets. LOW and MEDIUM findings stay visible but do not fail the gate; triage items go into `.trivyignore`. Trivy never scans its own active secret config, so the recipe appends a canary scan: `trivy-secret.yaml` is copied to a temp dir under a different name and scanned there, so a token planted in the config itself still reports. The residual limitation: the allow-rule regexes are global, so a token shaped exactly like a synthetic redaction fixture stays exempt even in the canary. It is not part of `just ci` and not a CI job — the dependency review workflow gates advisory bumps on PRs (gap named per the agent-ready-repo contract).

`just lizard` runs lizard over `crates/` with `-l rust -C 25 -L 150` and fails on any violation. The limits start above the current worst function (CCN 24, 103 lines), so the gate starts green; tighten them as the outliers refactor. Lizard's Rust lexer at or before ~1.19 (Codacy's pinned version included) loses the function end at an alphanumeric char literal (e.g. `'v'`) and merges that function's record into the following one; blank-line separation does not prevent it — quote the literal (`"v"`) or run Lizard >= 1.26 (see `crates/devdocs-model/src/docref.rs`). It is not part of `just ci` and not a CI job — Codacy lists Lizard as a non-gating complexity metric on PRs (gap named per the agent-ready-repo contract).

`just jscpd` runs jscpd over `crates/` with the `.jscpd.json` config: rust format, a 50-token minimum clone, `**/tests/**` excluded (fixture repetition is expected there), and a 3% clone-ratio threshold against a 1.5% baseline. A ratio above the threshold fails the push. It is not part of `just ci` and not a CI job — Codacy runs jscpd as a non-gating metric on PRs (gap named per the agent-ready-repo contract).

What hooks deliberately do not cover: code behind Linux-only `#[cfg]` gates is invisible to a macOS host, the msrv and coverage jobs are CI-only, and load-sensitive test races only reproduce on loaded CI runners. Review-tool classes also stay out of reach: CodeRabbit's semantic findings (edge-case regressions, mount-lookup shadowing, fail-open branches) are AI review, and none of them have a mechanical local equivalent. Those stay with the review bots and CI. Codacy's cloud Lizard metric stays non-gating; disabling it there is a Code-patterns setting in the Codacy UI, because the `.codacy.yml` file cannot enable or disable tools.

## Pull-request checklist

The author confirms each item before requesting review. The CI gates make most items mechanical.

1. `just ci` passes locally.
2. New public API has doc comments and appears in the crate docs.
3. New behavior has at least one test that fails without the change.
4. No new dependency without the checklist in [10](10-dependency-audit.md).
5. No lint allow without a comment that states the reason and the issue link.
6. Commit messages follow Conventional Commits.
7. If the change touches the CLI surface or the result shape, update [08](08-retrieval-interfaces.md) and add a snapshot test.
8. If the change touches the schema, add a migration (see [06](06-data-model.md)). Never edit an applied migration.

## Editor setup

rust-analyzer with default settings is sufficient. Recommended workspace settings (`.vscode/settings.json`):

```json
{
  "rust-analyzer.check.command": "clippy",
  "rust-analyzer.cargo.features": "all",
  "editor.formatOnSave": true
}
```

`check.command = "clippy"` surfaces lint findings inside the editor at the same level CI uses.
