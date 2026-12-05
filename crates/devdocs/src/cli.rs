//! The command surface and the dispatch (docs/implementation/08 §CLI contract).
//!
//! Every command from docs/08 is registered here. Commands whose owning
//! milestones have not landed print the empty result envelope and exit 0;
//! `config` is real. The CLI edge in the binary entry point maps errors to
//! exit codes and JSON error envelopes on stderr.

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::PathBuf;

use clap::Subcommand;
use clap::builder::Styles;
use clap::builder::styling;
use devdocs_model::config;
use devdocs_model::{Config, Error, Overrides, empty_envelope};
use serde::Serialize;

/// One-screen help template colors (no color when stdout is not a TTY;
/// clap handles the TTY detection).
fn help_styles() -> Styles {
    styling::Styles::styled()
        .header(styling::AnsiColor::Yellow.on_default())
        .literal(styling::AnsiColor::Green.on_default())
        .placeholder(styling::AnsiColor::Cyan.on_default())
}

/// The `devdocs` command-line interface.
#[derive(Debug, clap::Parser)]
#[command(
    name = "devdocs",
    version,
    about = "Local documentation index for coding agents",
    disable_help_subcommand = true,
    subcommand_required = true,
    arg_required_else_help = true,
    styles = help_styles()
)]
pub struct Cli {
    /// Machine output on stdout; logs stay on stderr.
    #[arg(long, global = true)]
    pub json: bool,

    /// Override the index database path.
    #[arg(long, value_name = "PATH", global = true)]
    pub db: Option<PathBuf>,

    /// Use this config file instead of the project `devdocs.toml`.
    #[arg(long, value_name = "PATH", global = true)]
    pub config: Option<PathBuf>,

    /// Cap the output budget in tokens.
    #[arg(long, value_name = "N", global = true)]
    pub max_tokens: Option<u64>,

    /// Cap the fetch timeout in milliseconds.
    #[arg(long, value_name = "N", global = true)]
    pub timeout_ms: Option<u64>,

    /// Trace logs on stderr.
    #[arg(long, global = true)]
    pub verbose: bool,

    /// Silence diagnostics on stderr.
    #[arg(long, global = true)]
    pub quiet: bool,

    /// The command to run.
    #[command(subcommand)]
    pub command: Command,
}

/// Every devdocs command (docs/implementation/08 §CLI contract table).
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Ingest a source through the ladder.
    Add {
        /// The source to ingest, for example a GitHub URL.
        source: String,
        /// The version to pin.
        #[arg(long)]
        version: Option<String>,
        /// The source kind override.
        #[arg(long)]
        kind: Option<String>,
        /// Replay recorded responses from this directory instead of using
        /// the network (docs/implementation/13 §M3 step 5).
        #[arg(long, value_name = "DIR")]
        fixture: Option<PathBuf>,
        /// Record the live responses of this run into the directory, as a
        /// fixture replay for a later `--fixture` run
        /// (docs/implementation/07 §Live-response recording).
        #[arg(long, value_name = "DIR")]
        record_to: Option<PathBuf>,
    },
    /// Refresh stale approved sources.
    Sync {
        /// Restrict the refresh to one library.
        library: Option<String>,
        /// Replay recorded responses instead of using the network.
        #[arg(long, value_name = "DIR")]
        fixture: Option<PathBuf>,
    },
    /// List indexed libraries and versions (the discovery surface).
    List,
    /// Hybrid search over the local index.
    Search {
        /// The query text.
        query: String,
        /// Restrict to one library.
        #[arg(long)]
        library: Option<String>,
        /// Restrict to one version.
        #[arg(long)]
        version: Option<String>,
        /// Cap the result count.
        #[arg(long)]
        limit: Option<u32>,
        /// Resume after the last served chunk id from a truncated page.
        #[arg(long)]
        cursor: Option<u64>,
        // The down-rank contract: docs/implementation/08 §Session dedup.
        /// Serve under one session: already-served chunks down-rank
        /// behind unserved ones. The id stays local and never appears
        /// in logs.
        #[arg(long, value_name = "SESSION_ID")]
        session: Option<String>,
    },
    /// Exact symbol lookup.
    Symbol {
        /// The `library[@version]` to search.
        target: String,
        /// The symbol name.
        symbol: String,
        /// Resume after the last served chunk id from a truncated page.
        #[arg(long)]
        cursor: Option<u64>,
    },
    /// Read one section by ref.
    Open {
        /// The document ref, for example `docs://next.js/v16.2.9/proxy#rewrite`.
        doc_ref: String,
        /// Resume at the character offset from a truncated page.
        #[arg(long)]
        cursor: Option<u64>,
    },
    /// Re-derive and compare the content hash of a ref.
    Verify {
        /// The document ref to verify.
        doc_ref: String,
    },
    /// List available versions for a library.
    Versions {
        /// The library name.
        library: String,
    },
    /// License-registry operations.
    Source {
        /// The source operation.
        #[command(subcommand)]
        op: SourceOp,
    },
    /// Write the SKILL.md companion file.
    Skill {
        /// The skill operation; omit it to install.
        #[command(subcommand)]
        op: Option<SkillOp>,
    },
    /// Start the MCP server on stdio.
    Mcp {
        /// The transport, only `stdio` today.
        #[arg(
            long,
            default_value = "stdio",
            value_parser = clap::builder::PossibleValuesParser::new(["stdio"])
        )]
        transport: String,
    },
    /// Database operations.
    Db {
        /// The database operation.
        #[command(subcommand)]
        op: DbOp,
    },
    /// Configuration operations.
    Config {
        /// The config operation.
        #[command(subcommand)]
        op: ConfigOp,
    },
    /// Run a golden-set suite.
    Eval {
        /// The eval operation.
        #[command(subcommand)]
        op: EvalOp,
    },
}

/// `devdocs source <op>`.
#[derive(Debug, Subcommand)]
pub enum SourceOp {
    /// Approve a source in the license registry
    /// (docs/implementation/07 §License gate).
    Approve {
        /// The library name to approve.
        name: String,
        /// The license approval stage to move to, for example
        /// `approved_index`.
        stage: String,
        /// The audit note for the transition (required to re-open a
        /// denied source as `pending_review`).
        #[arg(long)]
        note: Option<String>,
        /// The operator stamping the audit line.
        #[arg(long)]
        operator: Option<String>,
        /// The expiry date (YYYY-MM-DD) the approval lapses at.
        #[arg(long)]
        expires: Option<String>,
    },
    /// Deny a source in the license registry
    /// (docs/implementation/07 §License gate).
    Deny {
        /// The library name to deny.
        name: String,
        /// The audit note for the transition.
        #[arg(long)]
        note: Option<String>,
        /// The operator stamping the audit line.
        #[arg(long)]
        operator: Option<String>,
    },
    /// List registry entries.
    List,
}

/// `devdocs skill <op>`.
#[derive(Debug, Subcommand)]
pub enum SkillOp {
    /// Write the SKILL.md companion file.
    Install {
        /// Where to write the file.
        #[arg(long, value_name = "PATH")]
        path: Option<PathBuf>,
        /// Overwrite an existing file.
        #[arg(long)]
        force: bool,
    },
}

/// `devdocs db <op>`.
#[derive(Debug, Subcommand)]
pub enum DbOp {
    /// Run pending schema migrations.
    Migrate {
        /// Admit destructive (drop) migrations for this run
        /// (docs/implementation/06 §Migrations).
        #[arg(long)]
        force: bool,
    },
    /// Reclaim space in the database file.
    Vacuum,
    /// Print database statistics.
    Stats,
    /// Quarantine operations.
    Quarantine {
        /// The quarantine operation.
        #[command(subcommand)]
        op: QuarantineOp,
    },
}

/// `devdocs db quarantine <op>`.
#[derive(Debug, Subcommand)]
pub enum QuarantineOp {
    /// List quarantined chunks.
    List,
    /// Release a flagged chunk back into serving after operator review
    /// (docs/implementation/07 §Injection filter).
    Release {
        /// The chunk id from the quarantine list.
        chunk_id: i64,
        /// The operator stamping the audit line.
        #[arg(long)]
        operator: Option<String>,
        /// The audit note for the release.
        #[arg(long)]
        note: Option<String>,
    },
}

/// `devdocs config <op>`.
#[derive(Debug, Subcommand)]
pub enum ConfigOp {
    /// Write the commented user config file.
    Init {
        /// Overwrite an existing file.
        #[arg(long)]
        force: bool,
    },
    /// Print the merged effective configuration as JSON.
    Show,
    /// Validate a config file and report the failing key path.
    Validate {
        /// Validate this file instead of the resolved layers.
        path: Option<PathBuf>,
    },
    /// Print the resolved config paths as JSON.
    Path,
}

/// `devdocs eval <op>`.
#[derive(Debug, Subcommand)]
pub enum EvalOp {
    /// Run one golden-set suite.
    Run {
        /// The suite name under the golden dir, or a direct `.jsonl` path.
        suite: String,
        /// The directory that holds the golden suites.
        #[arg(long, value_name = "DIR")]
        golden_dir: Option<PathBuf>,
        /// The directory that holds the run artifacts.
        #[arg(long, value_name = "DIR")]
        runs_dir: Option<PathBuf>,
        /// The `devdocs` binary for the harness subprocess pass; located
        /// when absent.
        #[arg(long, value_name = "PATH")]
        devdocs_bin: Option<PathBuf>,
        /// The tracked gate report whose recorded failure rate the
        /// Retrieval-failures gate compares against; the Phase 1 report
        /// under the eval root when absent.
        #[arg(long, value_name = "PATH")]
        baseline_report: Option<PathBuf>,
    },
}

/// Dispatch the parsed command.
///
/// # Errors
/// Returns the [`Error`] for the CLI edge to map to an exit code.
pub fn run(cli: &Cli) -> Result<(), Error> {
    match &cli.command {
        Command::Config { op } => run_config(cli, op),
        Command::Add {
            source,
            version,
            kind,
            fixture,
            record_to,
        } => run_add_command(
            cli,
            source,
            version.as_deref(),
            kind.as_deref(),
            fixture.as_deref(),
            record_to.as_deref(),
        ),
        Command::List => run_list_command(cli),
        Command::Db {
            op: DbOp::Migrate { force },
        } => run_db_migrate_command(cli, *force),
        Command::Db {
            op: DbOp::Quarantine { op },
        } => run_db_quarantine_command(cli, op),
        Command::Search {
            query,
            library,
            version,
            limit,
            cursor,
            session,
        } => run_search_command(
            cli,
            query,
            library.as_deref(),
            version.as_deref(),
            *limit,
            *cursor,
            session.as_deref(),
        ),
        Command::Open { doc_ref, cursor } => run_open_command(cli, doc_ref, *cursor),
        Command::Verify { doc_ref } => run_verify_command(cli, doc_ref),
        Command::Versions { library } => run_versions_command(cli, library),
        Command::Source { op } => run_source_command(cli, op),
        Command::Skill { op } => run_skill_command(op.as_ref()),
        Command::Symbol {
            target,
            symbol,
            cursor,
        } => run_symbol_command(cli, target, symbol, *cursor),
        Command::Mcp { transport } => run_mcp_command(cli, transport),
        Command::Eval { op } => run_eval_command(cli, op),
        Command::Sync { library, fixture } => {
            run_sync_command(cli, library.as_deref(), fixture.as_deref())
        }
        Command::Db { .. } => print_placeholder(),
    }
}

/// Runs `devdocs source <op>` (docs/implementation/08 §CLI contract):
/// approve and deny print the JSON transition report on stdout (stdout
/// carries only the result envelope), list joins the declarative config
/// with the authoritative store state.
fn run_source_command(cli: &Cli, op: &SourceOp) -> Result<(), Error> {
    let config = Config::load(&overrides(cli))?;
    match op {
        SourceOp::Approve {
            name,
            stage,
            note,
            operator,
            expires,
        } => {
            let report = crate::commands::run_source_approve(
                &config,
                name,
                stage,
                note.as_deref(),
                operator.as_deref(),
                expires.as_deref(),
            )?;
            print_line(&report)
        }
        SourceOp::Deny {
            name,
            note,
            operator,
        } => {
            let report = crate::commands::run_source_deny(
                &config,
                name,
                note.as_deref(),
                operator.as_deref(),
            )?;
            print_line(&report)
        }
        SourceOp::List => {
            let envelope = crate::commands::run_source_list(&config)?;
            if cli.json {
                print_line(&envelope)
            } else {
                write_stdout_text(&summarize_source_list(&envelope))
            }
        }
    }
}

/// Runs `devdocs add` and prints the ingest summary.
fn run_add_command(
    cli: &Cli,
    source: &str,
    version: Option<&str>,
    kind: Option<&str>,
    fixture: Option<&std::path::Path>,
    record_to: Option<&std::path::Path>,
) -> Result<(), Error> {
    // Only the llms.txt and git adapters exist in this slice; a silent
    // flag drop would run the wrong pipeline with no error.
    if let Some(kind) = kind
        && kind != "llms_txt"
        && kind != "git"
    {
        return Err(Error::Usage(format!(
            "--kind {kind} is not supported yet; this slice ingests llms_txt and git sources only"
        )));
    }
    let config = Config::load(&overrides(cli))?;
    let result = crate::commands::run_add(&config, source, version, kind, fixture, record_to)?;
    if cli.json {
        print_line(&result)
    } else {
        write_stdout_line(&summarize_add(&result))
    }
}

/// Runs `devdocs sync` and prints the refresh report.
fn run_sync_command(
    cli: &Cli,
    library: Option<&str>,
    fixture: Option<&std::path::Path>,
) -> Result<(), Error> {
    let config = Config::load(&overrides(cli))?;
    let report = crate::commands::run_sync(&config, library, fixture)?;
    if cli.json {
        print_line(&report)?;
    } else {
        for item in &report.results {
            write_stdout_line(&format!(
                "{} {}: {}",
                item.library, item.version, item.status
            ))?;
        }
        for refusal in &report.refusals {
            write_stdout_line(&format!("{}: license refused", refusal.library))?;
        }
    }
    if let Some(refusal) = report.refusals.first() {
        return Err(refusal.error.clone());
    }
    Ok(())
}

/// Runs `devdocs list` and prints the source envelope.
fn run_list_command(cli: &Cli) -> Result<(), Error> {
    let config = Config::load(&overrides(cli))?;
    let envelope = crate::commands::run_list(&config)?;
    if cli.json {
        print_line(&envelope)
    } else {
        for item in &envelope.results {
            let state = if item.active { "active" } else { "inactive" };
            write_stdout_line(&format!(
                "{} {} ({} · {} · {})",
                item.library, item.version, item.kind, item.license_status, state
            ))?;
        }
        Ok(())
    }
}

/// Runs `devdocs db migrate` and prints the result.
fn run_db_migrate_command(cli: &Cli, force: bool) -> Result<(), Error> {
    let config = Config::load(&overrides(cli))?;
    let result = crate::commands::run_db_migrate(&config, force)?;
    print_line(&result)
}

/// Runs `devdocs db quarantine <op>` (docs/implementation/08 §CLI
/// contract): `--json` prints the `serde_json` report on stdout, the human
/// mode prints one summary line per row or the release outcome.
fn run_db_quarantine_command(cli: &Cli, op: &QuarantineOp) -> Result<(), Error> {
    let config = Config::load(&overrides(cli))?;
    match op {
        QuarantineOp::List => {
            let rows = crate::commands::run_db_quarantine_list(&config)?;
            if cli.json {
                print_line(&crate::commands::quarantine_list_report(&rows))
            } else {
                write_stdout_text(&summarize_quarantine_list(&rows))
            }
        }
        QuarantineOp::Release {
            chunk_id,
            operator,
            note,
        } => {
            let from = crate::commands::run_db_quarantine_release(
                &config,
                *chunk_id,
                operator.as_deref(),
                note.as_deref(),
            )?;
            if cli.json {
                print_line(&crate::commands::quarantine_release_report(
                    *chunk_id,
                    &from,
                    operator.as_deref(),
                    note.as_deref(),
                ))?;
            } else {
                // defensive: the write-failure arm is not forgeable offline —
                // a closed pipe maps to success, and every other stdout
                // failure needs a broken terminal, which no test drives.
                write_stdout_line(&format!(
                    "released chunk {chunk_id} from {}{}",
                    from.as_str(),
                    note.as_deref()
                        .map(|note| format!(" — {note}"))
                        .unwrap_or_default()
                ))?;
            }
            Ok(())
        }
    }
}

/// Runs `devdocs eval run <suite>` (docs/implementation/14 §Harness flow):
/// proxies to the eval harness with the same flags — `--db` arrives on the
/// global flag layer, the rest are the subcommand's. The gate table (or
/// the `--json` outcome object) prints to stdout first; a run whose gate
/// table holds any FAIL or INCONCLUSIVE then fails with [`Error::EvalGate`]
/// for the exit code, so stdout keeps its result envelope on every exit.
fn run_eval_command(cli: &Cli, op: &EvalOp) -> Result<(), Error> {
    let EvalOp::Run {
        suite,
        golden_dir,
        runs_dir,
        devdocs_bin,
        baseline_report,
    } = op;
    let outcome = crate::commands::run_eval_run(
        suite,
        cli.db.as_deref(),
        golden_dir.as_deref(),
        runs_dir.as_deref(),
        devdocs_bin.as_deref(),
        cli.config.as_deref(),
        baseline_report.as_deref(),
    )?;
    if cli.json {
        print_line(&serde_json::json!({
            "run_dir": outcome.run_dir.display().to_string(),
            "metrics": outcome.metrics,
            "p95_ms": outcome.p95_ms,
            "gates": outcome.gates,
            "all_gates_pass": outcome.all_gates_pass,
        }))?;
    } else {
        write_stdout_text(&devdocs_eval::report::render_gate_table(&outcome.gates))?;
        let verdict = if outcome.all_gates_pass {
            "all gates PASS"
        } else {
            "gate failure"
        };
        write_stdout_line(&format!("run: {} — {verdict}", outcome.run_dir.display()))?;
    }
    if outcome.all_gates_pass {
        Ok(())
    } else {
        Err(Error::EvalGate {
            detail: blocked_gates(&outcome.gates),
        })
    }
}

/// One line naming every gate that did not PASS, for the
/// [`Error::EvalGate`] detail.
fn blocked_gates(gates: &[devdocs_eval::gates::Gate]) -> String {
    gates
        .iter()
        .filter(|gate| gate.status != devdocs_eval::gates::GateStatus::Pass)
        .map(|gate| format!("{} ({})", gate.gate, gate.status.label()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Runs `devdocs mcp --transport stdio` and serves until the client
/// disconnects. Nothing prints on stdout: stdout carries the JSON-RPC
/// protocol stream only (.agents/instructions/observability.instruction.md).
fn run_mcp_command(cli: &Cli, transport: &str) -> Result<(), Error> {
    let config = Config::load(&overrides(cli))?;
    crate::commands::run_mcp(&config, transport)
}

/// Runs `devdocs search` and prints the envelope.
fn run_search_command(
    cli: &Cli,
    query: &str,
    library: Option<&str>,
    version: Option<&str>,
    limit: Option<u32>,
    cursor: Option<u64>,
    session: Option<&str>,
) -> Result<(), Error> {
    let config = Config::load(&overrides(cli))?;
    let envelope = crate::commands::run_search_with_mode(
        &config,
        query,
        library,
        version,
        limit,
        cursor,
        session.map(|id| (id, cli.json)),
    )?;
    if cli.json {
        print_line(&envelope)
    } else {
        write_stdout_text(&summarize_search(&envelope))
    }
}

/// Runs `devdocs symbol` and prints the exact-lookup envelope.
fn run_symbol_command(
    cli: &Cli,
    target: &str,
    symbol: &str,
    cursor: Option<u64>,
) -> Result<(), Error> {
    let config = Config::load(&overrides(cli))?;
    let envelope = crate::commands::run_symbol(&config, target, symbol, cursor)?;
    if cli.json {
        print_line(&envelope)
    } else {
        write_stdout_text(&summarize_search(&envelope))
    }
}

/// Runs `devdocs open` and prints the served page.
fn run_open_command(cli: &Cli, doc_ref: &str, cursor: Option<u64>) -> Result<(), Error> {
    let config = Config::load(&overrides(cli))?;
    let envelope = crate::commands::run_open(&config, doc_ref, cursor)?;
    if cli.json {
        print_line(&envelope)
    } else {
        write_stdout_text(&summarize_open(&envelope))
    }
}

/// Runs `devdocs verify` and prints the verification outcome.
fn run_verify_command(cli: &Cli, doc_ref: &str) -> Result<(), Error> {
    let config = Config::load(&overrides(cli))?;
    let envelope = crate::commands::run_verify(&config, doc_ref)?;
    if cli.json {
        print_line(&envelope)
    } else {
        let item = envelope.results.first();
        write_stdout_line(&match item {
            Some(item) => format!(
                "{} verified ({})",
                escape_control(&item.doc_ref),
                item.content_hash
            ),
            // defensive: `verify` answers with exactly one result or an
            // error, so the envelope never arrives empty; the arm keeps
            // the match total.
            None => String::from("nothing to verify"),
        })
    }
}

/// Runs `devdocs versions` and prints the per-library discovery surface.
fn run_versions_command(cli: &Cli, library: &str) -> Result<(), Error> {
    let config = Config::load(&overrides(cli))?;
    let envelope = crate::commands::run_versions(&config, library)?;
    if cli.json {
        print_line(&envelope)
    } else {
        for item in &envelope.results {
            let state = if item.active { "active" } else { "inactive" };
            write_stdout_line(&format!(
                "{} {} ({} · {} · {})",
                item.library, item.version, item.kind, item.license_status, state
            ))?;
        }
        Ok(())
    }
}

/// The human-readable `source list` summary without `--json`: one line
/// per configured source, joined with the store state.
fn summarize_source_list(envelope: &devdocs_model::SourceListEnvelope) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    for entry in &envelope.results {
        let mut line = format!(
            "{} {} ({}) · {}",
            entry.name,
            entry.status,
            entry.license.as_deref().unwrap_or("unknown"),
            entry.url.as_deref().unwrap_or(""),
        );
        if let Some(expires) = &entry.expires {
            let _ = write!(line, " · expires {expires}");
        }
        if let Some(attribution) = &entry.attribution {
            let _ = write!(line, " · {attribution}");
        }
        let _ = writeln!(out, "{line}");
    }
    out
}

/// Re-escapes terminal control sequences in stored content as literal
/// text: every control character (`U+0000`–`U+001F`, `U+007F`–`U+009F`)
/// except newline and tab becomes its literal `\u{…}` spelling, which
/// neutralizes the sequences an indexed document can plant — a
/// quarantined chunk's rule names and section titles, a served snippet —
/// so the human output cannot repaint the terminal
/// (docs/implementation/09 §Secrets and redaction). Ingest normalization
/// keeps CR (`0x0d`) in text, so a raw CR in a served snippet would
/// overwrite the terminal line, and other C0 controls (BS, VT, …) mangle
/// output the same way. `U+009B` is the 8-bit CSI introducer terminals
/// honor, and `serde_json` does not escape C1 (only bytes below `0x20`),
/// so the C1 range needs its own pass on the JSON path too — the JSON
/// output gate rewrites the serialized line. Newlines and tabs stay
/// untouched — they shape the output.
#[must_use]
pub fn escape_control(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c == '\n' || c == '\t' || !c.is_control() {
            out.push(c);
        } else {
            let _ = write!(out, "\\u{{{:x}}}", c as u32);
        }
    }
    out
}

/// Replaces the raw C1 control characters (`U+0080`–`U+009F`) in a
/// serialized JSON line with their `\u00XX` escapes. `serde_json` emits C1
/// raw — they are valid JSON string content — but a terminal honors
/// `U+009B` as an 8-bit CSI introducer, so the byte must not reach
/// stdout. The byte pair only occurs inside JSON string literals (every
/// structural byte of the envelope is ASCII), so the rewrite keeps the
/// line valid JSON.
fn escape_json_c1(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    for c in line.chars() {
        if ('\u{80}'..='\u{9f}').contains(&c) {
            let _ = write!(out, "\\u{:04x}", c as u32);
        } else {
            out.push(c);
        }
    }
    out
}

/// The human-readable quarantine list without `--json`: one line per
/// flagged chunk, with the rule names and the section path — the section
/// titles are chunk content, so they render escaped
/// ([`escape_control`]).
fn summarize_quarantine_list(rows: &[devdocs_store::QuarantineRow]) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    for row in rows {
        let _ = writeln!(
            out,
            "{} {} {} [{} · {} · {}] {}",
            row.chunk_id,
            row.state.as_str(),
            escape_control(&row.section_path.join(" > ")),
            escape_control(&row.library),
            escape_control(&row.version),
            row.ordinal,
            escape_control(row.rule_names.as_deref().unwrap_or("no rules"))
        );
    }
    out
}

/// The human-readable search summary without `--json`: one line per
/// result, in fusion order, plus the truncation notice. The title is
/// chunk content, so it renders escaped ([`escape_control`]).
fn summarize_search(envelope: &devdocs_model::ResultEnvelope) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    for item in &envelope.results {
        let _ = writeln!(
            out,
            "{}  {}  [{} · {} · fetched {} · {} / {} · {} tokens]",
            escape_control(&item.doc_ref),
            escape_control(&item.title),
            escape_control(&item.served_version),
            item.version_status,
            escape_control(&item.fetched_at),
            escape_control(&item.adapter),
            escape_control(&item.extractor),
            item.token_count
        );
    }
    if envelope.truncated
        && let Some(cursor) = &envelope.next_cursor
    {
        let _ = writeln!(out, "…truncated; resume with --cursor {cursor}");
    }
    out
}

/// The human-readable `open` output: the served text, the attribution
/// line when one joins from the config, then the continuation notice when
/// the budget cut the chunk. The served text is chunk content, so it
/// renders escaped ([`escape_control`]).
fn summarize_open(envelope: &devdocs_model::ResultEnvelope) -> String {
    use std::fmt::Write as _;

    let mut out = envelope
        .results
        .first()
        .map(|item| escape_control(&item.snippet))
        .unwrap_or_default();
    if let Some(item) = envelope.results.first() {
        let _ = writeln!(
            out,
            "\nfetched {} · {} / {}",
            escape_control(&item.fetched_at),
            escape_control(&item.adapter),
            escape_control(&item.extractor)
        );
        if let Some(attribution) = &item.attribution {
            let _ = writeln!(out, "{}", escape_control(attribution));
        }
    }
    if envelope.truncated
        && let Some(cursor) = &envelope.next_cursor
    {
        let _ = writeln!(out, "\n…truncated; resume with --cursor {cursor}");
    }
    out
}

/// The human-readable one-line summary `add` prints without `--json`.
fn summarize_add(result: &serde_json::Value) -> String {
    let library = result
        .get("library")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("?");
    let version = result
        .get("version")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("?");
    let chunks = result
        .get("chunks")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let pages = result
        .get("pages")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    format!("indexed {library} {version}: {pages} pages, {chunks} chunks")
}

/// Runs the `skill` subcommands; a bare `devdocs skill` installs.
fn run_skill_command(op: Option<&SkillOp>) -> Result<(), Error> {
    match op {
        Some(SkillOp::Install { path, force }) => skill_install(path.as_deref(), *force),
        None => skill_install(None, false),
    }
}

/// Write the SKILL.md companion file; refuse to overwrite without force.
/// The create is exclusive when force is off, the same policy `config init`
/// carries, and every filesystem failure maps to USAGE with the io error
/// detail (docs/implementation/08 §The skill companion).
fn skill_install(path: Option<&std::path::Path>, force: bool) -> Result<(), Error> {
    let path = path.unwrap_or_else(|| std::path::Path::new("SKILL.md"));
    // The refusal happens before any write attempt, so an existing
    // directory is never touched.
    if path.is_dir() {
        return Err(Error::Usage(format!(
            "skill path {} is a directory; --path takes a file path",
            path.display()
        )));
    }
    write_exclusive(
        path,
        force,
        crate::commands::SKILL_MD,
        |target, e| match target {
            IoTarget::Parent(p) => Error::Usage(format!(
                "cannot create parent directory {}: {e}",
                p.display()
            )),
            IoTarget::File if e.kind() == std::io::ErrorKind::AlreadyExists => {
                Error::Usage(format!(
                    "skill file already exists at {}; pass --force to overwrite",
                    path.display()
                ))
            }
            IoTarget::File => Error::Usage(format!("cannot write {}: {e}", path.display())),
        },
    )
}

/// Which path of a [`write_exclusive`] target an io failure concerned: the
/// parent directory that had to be created, or the target file itself.
enum IoTarget<'a> {
    Parent(&'a std::path::Path),
    File,
}

/// Create the parent directories of `path`, then write `content` to it:
/// an exclusive create when `force` is off (no check-then-write race
/// window), a truncate when on. The caller maps each io failure through
/// `on_io`, which receives the [`IoTarget`] the failure concerned and
/// reads the [`std::io::ErrorKind::AlreadyExists`] kind off the error. On
/// success prints `{"wrote": path}` on stdout.
fn write_exclusive(
    path: &std::path::Path,
    force: bool,
    content: &str,
    on_io: impl Fn(IoTarget<'_>, std::io::Error) -> Error,
) -> Result<(), Error> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| on_io(IoTarget::Parent(parent), e))?;
    }
    let open = if force {
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
    } else {
        // Exclusive create: no check-then-write race window.
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
    };
    let mut file = open.map_err(|e| on_io(IoTarget::File, e))?;
    file.write_all(content.as_bytes())
        .map_err(|e| on_io(IoTarget::File, e))?;
    write_stdout_line(&serde_json::json!({"wrote": path.display().to_string()}).to_string())
}

/// Print the empty result envelope: the deliberate M1 placeholder that the
/// owning milestones replace (docs/implementation/13 §M1).
fn print_placeholder() -> Result<(), Error> {
    print_line(&empty_envelope())
}

/// Print one JSON value as a single line on stdout.
fn print_line<T: Serialize>(value: &T) -> Result<(), Error> {
    // A serialization failure of our own plain structs is a local bug, not
    // a fetch/network failure. docs/05 reserves exit 3 for fetch, network,
    // git, or parse failures; a local serialization bug is the closest
    // parse failure until docs/05 gains an internal-error kind.
    let line = serde_json::to_string(value).map_err(|e| Error::Upstream {
        code: devdocs_model::UpstreamCode::UpstreamError,
        detail: format!("cannot serialize the output: {e}"),
    })?;
    write_stdout_line(&escape_json_c1(&line))
}

/// Write raw text to stdout without panicking. A closed pipe (the reader
/// went away, for example `| head`) is a normal end for a CLI and maps to
/// success; any other write failure maps to the upstream code, the same
/// decision the envelope serialization carries. The envelope lines, the
/// help text, and the version text all go through here, so the policy
/// lives once.
///
/// # Errors
/// [`Error::Upstream`] when stdout fails for a reason other than a closed
/// pipe.
pub fn write_stdout_text(text: &str) -> Result<(), Error> {
    let mut stdout = std::io::stdout().lock();
    let result = stdout
        .write_all(text.as_bytes())
        .and_then(|()| stdout.flush());
    match result {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(Error::Upstream {
            code: devdocs_model::UpstreamCode::UpstreamError,
            detail: format!("cannot write to stdout: {e}"),
        }),
    }
}

/// Write one envelope line to stdout, newline included.
fn write_stdout_line(line: &str) -> Result<(), Error> {
    write_stdout_text(&format!("{line}\n"))
}

/// Build the flag layer from the parsed global flags.
fn overrides(cli: &Cli) -> Overrides {
    Overrides {
        config_path: cli.config.clone(),
        db_path: cli.db.clone(),
        max_tokens: cli.max_tokens,
        timeout_ms: cli.timeout_ms,
    }
}

/// Run the `config` subcommands.
fn run_config(cli: &Cli, op: &ConfigOp) -> Result<(), Error> {
    match op {
        ConfigOp::Show => {
            let conf = Config::load(&overrides(cli))?;
            print_line(&conf)
        }
        ConfigOp::Path => {
            let paths = Config::paths(&overrides(cli))?;
            print_line(&paths)
        }
        ConfigOp::Init { force } => config_init(&config::require_user_config_path()?, *force),
        ConfigOp::Validate { path } => config_validate(path.as_deref()),
    }
}

/// Write the commented user config file; refuse to overwrite without force.
/// The create is exclusive when force is off, so a concurrent run cannot
/// lose its file to a truncate (docs/08 defines no code for "file exists";
/// USAGE with exit 1 is the least-wrong documented code, and the detail
/// names --force).
fn config_init(path: &std::path::Path, force: bool) -> Result<(), Error> {
    // Every failure maps with the full config file path, even when the io
    // failure concerned the parent directory: the file-exists refusal
    // applies to the config file itself, and CONFIG_INVALID carries the
    // config path, not the parent's.
    write_exclusive(
        path,
        force,
        &user_config_template(),
        |target, e| match target {
            IoTarget::File if e.kind() == std::io::ErrorKind::AlreadyExists => {
                Error::Usage(format!(
                    "user config already exists at {}; pass --force to overwrite",
                    path.display()
                ))
            }
            _ => Error::ConfigInvalid {
                key_path: path.display().to_string(),
                reason: e.to_string(),
            },
        },
    )
}

/// Validate one file, or the resolved layer chain when no path is given.
fn config_validate(path: Option<&std::path::Path>) -> Result<(), Error> {
    if let Some(path) = path {
        Config::validate_file(path)?;
        write_stdout_line(
            &serde_json::json!({"valid": true, "path": path.display().to_string()}).to_string(),
        )?;
    } else {
        // No path given: the merged load validates every layer in turn.
        Config::load(&Overrides::default())?;
        write_stdout_line(&serde_json::json!({"valid": true}).to_string())?;
    }
    Ok(())
}

/// The commented template `config init` writes.
fn user_config_template() -> String {
    String::from(concat!(
        "# devdocs user configuration.\n",
        "# Precedence: flags > DEVDOCS_* environment > project devdocs.toml > this file > defaults.\n",
        "\n",
        "[fetch]\n",
        "concurrency = 4\n",
        "timeout_ms = 15000\n",
        "max_bytes = 20971520\n",
        "max_redirects = 3\n",
        "user_agent = \"devdocs/0.1 (+https://github.com/OWNER/devdocs-mcp)\"\n",
        "\n",
        "[index]\n",
        "# path = \"~/.local/share/devdocs/docs.db\"\n",
        "embeddings = false\n",
        "\n",
        "[search]\n",
        "max_tokens_default = 2000\n",
        "limit_default = 8\n",
        "rrf_k = 60\n",
        "\n",
        "# [sources.nextjs]\n",
        "# kind = \"llms_txt\"\n",
        "# url = \"https://nextjs.org/docs/llms.txt\"\n",
        "# license = \"MIT\"\n",
        "# expires = \"2027-11-06\"\n",
        "# refresh_days = 2\n",
    ))
}

#[cfg(test)]
mod tests {
    // Tests use unwrap/expect for setup and asserts; a panic fails the test (tracked in #87).
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::{escape_control, summarize_quarantine_list};
    use devdocs_store::{QuarantineRow, QuarantineState};

    #[test]
    fn a_c0_control_other_than_newline_and_tab_escapes_as_a_unicode_literal() {
        assert_eq!(
            escape_control("first\rreplacement"),
            "first\\u{d}replacement"
        );
        assert_eq!(escape_control("a\u{8}b"), "a\\u{8}b");
        assert_eq!(escape_control("\u{1b}[31m"), "\\u{1b}[31m");
        assert_eq!(escape_control("\u{9b}"), "\\u{9b}");
        assert_eq!(escape_control("a\nb\tc"), "a\nb\tc");
    }

    #[test]
    fn the_quarantine_list_escapes_control_characters_in_metadata_fields() {
        let row = QuarantineRow {
            chunk_id: 1,
            library: String::from("ac\rme"),
            version: String::from("1.0\u{8}"),
            section_path: vec![String::from("Guide")],
            rule_names: None,
            state: QuarantineState::Quarantined,
            ordinal: 0,
            page_url: None,
        };
        let out = summarize_quarantine_list(&[row]);
        assert!(out.contains("ac\\u{d}me · 1.0\\u{8}"));
    }
}
