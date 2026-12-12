//! End-to-end CLI tests through the real binary: exit codes 0-4, the
//! usage remap, stdout purity, and the config subcommands
//! (docs/implementation/04 §CLI end-to-end).

// Tests use unwrap/expect for setup and asserts; a panic fails the test (tracked in #87).
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::{Path, PathBuf};

use common::{Env, output};
use serde_json::Value;

/// One `assert_cmd` test per exit code: 0 for a completed operation.
#[test]
fn exit_zero_when_config_show_succeeds() {
    let env = Env::new();
    let (code, stdout, stderr) = output(env.cmd(), &["config", "show"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stdout.contains("\"fetch\""), "stdout: {stdout}");
}

/// Exit 1 with the USAGE envelope when a flag does not parse; clap's
/// default exit 2 is never observable (docs/05 §Error model).
#[test]
fn exit_one_on_usage_error() {
    let env = Env::new();
    let (code, stdout, stderr) = output(env.cmd(), &["--nope"]);
    assert_eq!(code, 1);
    assert!(stdout.is_empty(), "stdout must stay clean: {stdout:?}");
    let error: Value = serde_json::from_str(stderr.trim())
        .unwrap_or_else(|e| panic!("stderr is not JSON: {stderr:?}: {e}"));
    assert_eq!(error["error"], "USAGE");
    assert!(
        error["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("--nope")
    );
}

/// Exit 2 for a valid query that serves nothing. The cold miss carries
/// `PKG_NOT_INDEXED` with the `not_indexed` reason; the plain
/// `NO_RESULT` code serves a valid-query miss
/// (docs/implementation/08 §Error codes).
#[test]
fn exit_two_on_no_result() {
    let mut env = Env::new();
    env.inject("PKG_NOT_INDEXED");
    let (code, stdout, stderr) = output(env.cmd(), &["list", "--json"]);
    assert_eq!(code, 2);
    assert_eq!(stdout, "");
    let error: Value = serde_json::from_str(stderr.trim()).expect("stderr is JSON");
    assert_eq!(error["error"], "PKG_NOT_INDEXED");
    assert_eq!(error["miss_reason"], "not_indexed");
    assert!(
        error["hint"]
            .as_str()
            .unwrap_or_default()
            .contains("devdocs add")
    );

    let mut env = Env::new();
    env.inject("NO_RESULT");
    let (code, _stdout, stderr) = output(env.cmd(), &["list", "--json"]);
    assert_eq!(code, 2);
    let error: Value = serde_json::from_str(stderr.trim()).expect("stderr is JSON");
    assert_eq!(error["error"], "NO_RESULT");
    assert_eq!(error["miss_reason"], "low_confidence");
}

/// Exit 3 for an upstream failure.
#[test]
fn exit_three_on_upstream_error() {
    let mut env = Env::new();
    env.inject("FETCH_BLOCKED");
    let (code, _stdout, stderr) = output(env.cmd(), &["list", "--json"]);
    assert_eq!(code, 3);
    let error: Value = serde_json::from_str(stderr.trim()).expect("stderr is JSON");
    assert_eq!(error["error"], "FETCH_BLOCKED");
}

/// Exit 4 when the budget is consumed with no deliverable content.
#[test]
fn exit_four_on_budget_exceeded() {
    let mut env = Env::new();
    env.inject("BUDGET_EXCEEDED");
    let (code, _stdout, stderr) = output(env.cmd(), &["list", "--json"]);
    assert_eq!(code, 4);
    let error: Value = serde_json::from_str(stderr.trim()).expect("stderr is JSON");
    assert_eq!(error["error"], "BUDGET_EXCEEDED");
}

/// `--help` exits 0 and registers every docs/08 command on one screen.
#[test]
fn help_registers_every_command() {
    let env = Env::new();
    let (code, stdout, _stderr) = output(env.cmd(), &["--help"]);
    assert_eq!(code, 0);
    assert!(
        stdout.lines().count() <= 30,
        "help fits one screen:\n{stdout}"
    );
    for name in [
        "add", "sync", "list", "search", "symbol", "open", "verify", "versions", "source", "skill",
        "mcp", "db", "config", "eval",
    ] {
        assert!(
            stdout.contains(&format!("  {name}")),
            "missing command {name}"
        );
    }
}

/// `--version` exits 0 and prints the crate version.
#[test]
fn version_prints_the_crate_version() {
    let env = Env::new();
    let (code, stdout, _stderr) = output(env.cmd(), &["--version"]);
    assert_eq!(code, 0);
    assert_eq!(
        stdout.trim(),
        format!("devdocs {}", env!("CARGO_PKG_VERSION"))
    );
}

/// `--json` keeps stdout to the single envelope line; stderr stays empty.
#[test]
fn json_stdout_stays_clean() {
    let env = Env::new();
    let (code, stdout, stderr) = output(env.cmd(), &["list", "--json"]);
    assert_eq!(code, 0);
    assert!(stderr.is_empty(), "stderr must stay empty: {stderr:?}");
    let value: Value = serde_json::from_str(stdout.trim()).expect("stdout is one JSON line");
    assert_eq!(value["results"], serde_json::json!([]));
    assert_eq!(value["truncated"], false);
    assert_eq!(value["next_cursor"], Value::Null);
    assert!(value["served_at"].is_string());
}

/// Non-TTY runs carry no ANSI escapes.
#[test]
fn non_tty_output_has_no_ansi() {
    let env = Env::new();
    let (code, stdout, stderr) = output(env.cmd(), &["--help"]);
    assert_eq!(code, 0);
    assert!(!stdout.contains('\u{1b}'), "no ANSI in stdout");
    assert!(!stderr.contains('\u{1b}'), "no ANSI in stderr");
}

/// `config init` writes the commented user file and refuses to overwrite
/// without an explicit force flag.
#[test]
fn config_init_refuses_overwrite_without_force() {
    let env = Env::new();
    let (code, _stdout, stderr) = output(env.cmd(), &["config", "init"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let user = env.root.join("config").join("devdocs").join("config.toml");
    let written = std::fs::read_to_string(&user).expect("user config written");
    assert!(written.contains("[fetch]"));
    assert!(written.contains("[search]"));

    // The refusal comes from the exclusive create, so it holds even when
    // the file appears after the command starts.
    let (code, stdout, stderr) = output(env.cmd(), &["config", "init"]);
    assert_eq!(code, 1);
    assert_eq!(stdout, "");
    let error: Value = serde_json::from_str(stderr.trim()).expect("stderr is JSON");
    assert_eq!(error["error"], "USAGE");
    assert!(
        error["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("--force")
    );

    let (code, _stdout, stderr) = output(env.cmd(), &["config", "init", "--force"]);
    assert_eq!(code, 0, "stderr: {stderr}");
}

/// `config init` maps a parent-create failure to `CONFIG_INVALID` carrying
/// the full config file path: the refusal is about the config file, even
/// when the io failure concerned its parent directory.
#[test]
fn config_init_names_the_config_path_when_the_parent_cannot_be_created() {
    let env = Env::new();
    // A file occupies the `devdocs` directory slot, so create_dir_all
    // fails before any file open happens.
    std::fs::create_dir_all(env.root.join("config")).expect("config home");
    std::fs::write(env.root.join("config").join("devdocs"), "a file").expect("blocker written");

    let (code, stdout, stderr) = output(env.cmd(), &["config", "init"]);
    assert_eq!(code, 1);
    assert_eq!(stdout, "");
    let error: Value = serde_json::from_str(stderr.trim()).expect("stderr is JSON");
    assert_eq!(error["error"], "CONFIG_INVALID");
    assert!(
        error["key_path"]
            .as_str()
            .unwrap_or_default()
            .ends_with("config.toml"),
        "stderr: {stderr}"
    );
    assert!(
        !error["detail"].as_str().unwrap_or_default().is_empty(),
        "stderr: {stderr}"
    );
}

/// `config validate <path>` reports the failing key path and exits 1.
#[test]
fn config_validate_reports_the_failing_key_path() {
    let env = Env::new();
    let bad = env.root.join("bad.toml");
    std::fs::write(&bad, "[fetch]\nconkurrency = 4\n").expect("write bad config");
    let bad = bad.display().to_string();
    let (code, stdout, stderr) = output(env.cmd(), &["config", "validate", &bad]);
    assert_eq!(code, 1);
    assert_eq!(stdout, "");
    let error: Value = serde_json::from_str(stderr.trim()).expect("stderr is JSON");
    assert_eq!(error["error"], "CONFIG_INVALID");
    assert_eq!(error["key_path"], "fetch.conkurrency");
}

/// `config validate` names the entry and the key for a bad source key.
#[test]
fn config_validate_names_the_source_entry_path() {
    let env = Env::new();
    let bad = env.root.join("sources.toml");
    std::fs::write(&bad, "[sources.nextjs]\nurll = \"https://x\"\n").expect("write bad config");
    let bad = bad.display().to_string();
    let (code, _stdout, stderr) = output(env.cmd(), &["config", "validate", &bad]);
    assert_eq!(code, 1);
    let error: Value = serde_json::from_str(stderr.trim()).expect("stderr is JSON");
    assert_eq!(error["error"], "CONFIG_INVALID");
    assert_eq!(error["key_path"], "sources.nextjs.urll");
}

/// `config validate` rejects a malformed source URL and names the entry.
#[test]
fn config_validate_rejects_a_bad_source_url() {
    let env = Env::new();
    let bad = env.root.join("urls.toml");
    std::fs::write(&bad, "[sources.nextjs]\nurl = \"not a url\"\n").expect("write bad config");
    let bad = bad.display().to_string();
    let (code, _stdout, stderr) = output(env.cmd(), &["config", "validate", &bad]);
    assert_eq!(code, 1);
    let error: Value = serde_json::from_str(stderr.trim()).expect("stderr is JSON");
    assert_eq!(error["error"], "CONFIG_INVALID");
    assert_eq!(error["key_path"], "sources.nextjs.url");
}

/// A missing explicit `--config` file fails instead of silently running on
/// defaults; a discovered devdocs.toml stays optional.
#[test]
fn missing_explicit_config_fails() {
    let env = Env::new();
    let missing = env.root.join("missing.toml");
    let missing = missing.display().to_string();
    let (code, stdout, stderr) = output(env.cmd(), &["config", "show", "--config", &missing]);
    assert_eq!(code, 1);
    assert_eq!(stdout, "");
    let error: Value = serde_json::from_str(stderr.trim()).expect("stderr is JSON");
    assert_eq!(error["error"], "CONFIG_INVALID");
    assert_eq!(error["key_path"], missing);
}

/// `mcp --transport` accepts only the documented `stdio` value.
#[test]
fn mcp_transport_rejects_unknown_values() {
    let env = Env::new();
    let (code, stdout, stderr) = output(env.cmd(), &["mcp", "--transport", "http"]);
    assert_eq!(code, 1);
    assert_eq!(stdout, "");
    let error: Value = serde_json::from_str(stderr.trim()).expect("stderr is JSON");
    assert_eq!(error["error"], "USAGE");
    assert!(
        error["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("stdio")
    );

    // The default transport serves: with no client ever speaking, stdin
    // closes before the initialize handshake and the server ends
    // normally — exit 0, and no error envelope on either stream.
    let (code, stdout, stderr) = output(env.cmd(), &["mcp"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(stdout, "");
    assert_eq!(stderr, "", "a clean close writes no error envelope");
}

/// `config validate` passes a well-formed file and exits 0.
#[test]
fn config_validate_accepts_a_valid_file() {
    let env = Env::new();
    let good = env.root.join("good.toml");
    std::fs::write(&good, "[search]\nlimit_default = 5\n").expect("write good config");
    let good = good.display().to_string();
    let (code, stdout, stderr) = output(env.cmd(), &["config", "validate", &good]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stdout.contains("\"valid\":true"));
}

/// The precedence chain over real files: user < project < env < flags.
#[test]
fn config_precedence_user_project_env_flags() {
    // The user layer: limit 5, concurrency 7.
    let mut env = Env::new();
    let user = env.root.join("config").join("devdocs");
    std::fs::create_dir_all(&user).expect("create user config dir");
    std::fs::write(
        user.join("config.toml"),
        "[search]\nlimit_default = 5\n\n[fetch]\nconcurrency = 7\n",
    )
    .expect("write user config");

    // The project layer: limit 3, concurrency 2.
    std::fs::write(
        env.root.join("devdocs.toml"),
        "[search]\nlimit_default = 3\n\n[fetch]\nconcurrency = 2\n",
    )
    .expect("write project config");

    // Project beats user.
    let (code, stdout, stderr) = output(env.cmd(), &["config", "show"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let shown: Value = serde_json::from_str(stdout.trim()).expect("stdout is JSON");
    assert_eq!(shown["search"]["limit_default"], 3, "project beats user");
    assert_eq!(shown["fetch"]["concurrency"], 2, "project beats user");

    // Env beats project.
    env.set("DEVDOCS_SEARCH_LIMIT_DEFAULT", "9");
    let (code, stdout, stderr) = output(env.cmd(), &["config", "show"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let shown: Value = serde_json::from_str(stdout.trim()).expect("stdout is JSON");
    assert_eq!(shown["search"]["limit_default"], 9, "env beats project");
    assert_eq!(
        shown["fetch"]["concurrency"], 2,
        "untouched key keeps its value"
    );

    // Flags beat env.
    env.set("DEVDOCS_FETCH_TIMEOUT_MS", "4242");
    let (code, stdout, stderr) = output(env.cmd(), &["config", "show", "--timeout-ms", "99"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let shown: Value = serde_json::from_str(stdout.trim()).expect("stdout is JSON");
    assert_eq!(shown["fetch"]["timeout_ms"], 99, "flags beat env");
    assert_eq!(shown["fetch"]["timeout_ms"], 99);
}

/// `DEVDOCS_HOME` overrides the index path and the data root.
#[test]
fn devdocs_home_overrides_the_data_root() {
    let env = Env::new();
    let (code, stdout, stderr) = output(env.cmd(), &["config", "path"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let paths: Value = serde_json::from_str(stdout.trim()).expect("stdout is JSON");
    let expected = env.root.join("data").join("docs.db");
    assert_eq!(
        paths["index_db"].as_str().expect("index_db is a string"),
        expected.display().to_string()
    );
    assert_eq!(
        paths["data_root"].as_str().expect("data_root is a string"),
        env.root.join("data").display().to_string()
    );
}

/// `config path` and `config show` agree on the index database when the
/// config files set `[index] path`.
#[test]
fn config_path_agrees_with_config_show_on_the_index_db() {
    let mut env = Env::new();
    env.without_home();
    let db = env.root.join("project.db");
    // A TOML literal string (single quotes) never processes escapes, so the
    // Windows backslash separators survive the round trip.
    std::fs::write(
        env.root.join("devdocs.toml"),
        format!("[index]\npath = '{}'\n", db.display()),
    )
    .expect("write project config");

    let (code, stdout, stderr) = output(env.cmd(), &["config", "path"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let paths: Value = serde_json::from_str(stdout.trim()).expect("stdout is JSON");
    assert_eq!(
        paths["index_db"].as_str().expect("index_db is a string"),
        db.display().to_string()
    );

    let (code, stdout, stderr) = output(env.cmd(), &["config", "show"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let shown: Value = serde_json::from_str(stdout.trim()).expect("stdout is JSON");
    assert_eq!(
        shown["index"]["path"].as_str().expect("path is a string"),
        db.display().to_string()
    );
}

/// `XDG_DATA_HOME` sets the data root when `DEVDOCS_HOME` is unset.
#[test]
fn xdg_data_home_sets_the_data_root() {
    let mut env = Env::new();
    env.without_home();
    let (code, stdout, stderr) = output(env.cmd(), &["config", "path"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let paths: Value = serde_json::from_str(stdout.trim()).expect("stdout is JSON");
    assert_eq!(
        paths["data_root"].as_str().expect("data_root is a string"),
        env.root.join("data").join("devdocs").display().to_string()
    );
}

/// `config show` prints the merged configuration as JSON (snapshot).
#[test]
fn config_show_snapshot() {
    let env = Env::new();
    let (code, stdout, stderr) = output(env.cmd(), &["config", "show"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let shown: Value = serde_json::from_str(stdout.trim()).expect("stdout is JSON");
    insta::assert_json_snapshot!(shown, {
        // The path is machine-specific and the user agent carries the crate
        // version, which release-plz bumps under this snapshot; both are
        // normalized so a version bump never red-eyes this test again.
        ".index.path" => "[DB_PATH]",
        ".fetch.user_agent" => "[USER_AGENT]",
    });
}

/// The index and page bodies the fixture replay serves. The index links
/// the printable HTML page only: its `Link` header names the markdown
/// twin, which is what gets ingested (llmstxt.org v2).
const INDEX: &str = concat!(
    "# Acme\n\n> Acme widgets documentation.\n\n",
    "## Guides\n\n",
    "- [Intro](https://docs.acme.test/intro.html): Start here\n"
);

const INTRO: &str = concat!(
    "# Intro\n\n",
    "The Acme SDK ships a client for every runtime.\n\n",
    "## Install\n\n",
    "Run the installer and export the key.\n"
);

/// Writes the fixture directory and returns its path.
fn write_fixture(env: &Env) -> PathBuf {
    let dir = env.root.join("fixture");
    std::fs::create_dir_all(&dir).expect("fixture dir");
    let responses = serde_json::json!([
        { "url": "https://docs.acme.test/llms.txt", "status": 200, "headers": {}, "body": INDEX },
        // The printable HTML page names its markdown twin in a `Link`
        // header (llmstxt.org v2), so the twin is what gets ingested.
        { "url": "https://docs.acme.test/intro.html", "status": 200, "headers": { "link": "<https://docs.acme.test/intro.md>; rel=\"alternate\"; type=\"text/markdown\"" }, "body": "<!doctype html><html><body>printable</body></html>" },
        { "url": "https://docs.acme.test/intro.md", "status": 200, "headers": {}, "body": INTRO },
    ]);
    std::fs::write(
        dir.join("manifest.json"),
        serde_json::to_string(&responses).expect("manifest serializes"),
    )
    .expect("manifest written");
    dir
}

/// Writes the config file, with or without the acme registry entry.
fn write_config(env: &Env, with_source: bool) -> PathBuf {
    let body = if with_source {
        concat!(
            "[sources.acme]\n",
            "kind = \"llms_txt\"\n",
            "url = \"https://docs.acme.test/llms.txt\"\n",
            "license = \"MIT\"\n"
        )
    } else {
        ""
    };
    let path = env.root.join("devdocs.toml");
    std::fs::write(&path, body).expect("config written");
    path
}

/// `add --fixture` runs the whole vertical slice offline: the store then
/// lists the source, and the chunks carry their hashes and breadcrumbs.
#[test]
fn add_with_a_fixture_ingests_offline() {
    let env = Env::new();
    let fixture = write_fixture(&env);
    let config = write_config(&env, true);
    let db = env.root.join("docs.db");

    let (code, stdout, stderr) = output(
        env.cmd(),
        &[
            "add",
            "https://docs.acme.test/llms.txt",
            "--fixture",
            fixture.to_str().expect("fixture path"),
            "--version",
            "1.0",
            "--json",
            "--config",
            config.to_str().expect("config path"),
            "--db",
            db.to_str().expect("db path"),
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let added: Value = serde_json::from_str(stdout.trim()).expect("stdout is JSON");
    assert_eq!(added["library"], "acme");
    assert_eq!(added["version"], "1.0");
    assert_eq!(
        added["events"]["markdown_twins_used"], 1,
        "the printable page ingested through its markdown twin: {added}"
    );
    assert!(added["chunks"].as_u64().expect("chunks") > 0);

    assert_list_names_acme(&env, &config, &db);
    assert_chunks_recorded(&db);
}

/// `list --json` names exactly the acme source, active at the index stage.
fn assert_list_names_acme(env: &Env, config: &std::path::Path, db: &std::path::Path) {
    let (code, stdout, stderr) = output(
        env.cmd(),
        &[
            "list",
            "--json",
            "--config",
            config.to_str().expect("config path"),
            "--db",
            db.to_str().expect("db path"),
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let list: Value = serde_json::from_str(stdout.trim()).expect("stdout is JSON");
    assert_eq!(list["results"].as_array().expect("results").len(), 1);
    assert_eq!(list["results"][0]["library"], "acme");
    assert_eq!(list["results"][0]["version"], "1.0");
    assert_eq!(list["results"][0]["kind"], "llms_txt");
    assert_eq!(list["results"][0]["license_status"], "approved_index");
    assert_eq!(list["results"][0]["active"], true);
}

/// The store-level assertions for the published intro page: chunks, hashes,
/// breadcrumbs, and the contextual header.
fn assert_chunks_recorded(db: &std::path::Path) {
    let chunks = devdocs_testkit::read_chunks(db).expect("chunks read");
    assert!(chunks.len() > 1, "index intro page yields several chunks");
    assert!(chunks.iter().all(|chunk| chunk.library == "acme"));
    for chunk in &chunks {
        assert_eq!(chunk.content_hash.len(), 32);
        // The stored text starts with the contextual header.
        assert!(
            chunk.text.starts_with("[acme 1.0 › "),
            "text: {}",
            chunk.text
        );
        // The breadcrumb is a JSON array of strings rooted at the page H1.
        let path: Vec<String> = serde_json::from_str(&chunk.section_path).expect("breadcrumb json");
        assert_eq!(path.first().map(String::as_str), Some("Intro"));
        // The header is excluded from the hash: strip it and re-derive.
        let body = chunk
            .text
            .split_once("\n\n")
            .map_or(chunk.text.as_str(), |(_, body)| body);
        assert_eq!(
            chunk.content_hash,
            devdocs_store::content_hash(body).to_vec()
        );
    }
    // The install section of the intro page carries its breadcrumb.
    assert!(
        chunks
            .iter()
            .any(|chunk| chunk.text.contains("installer") && chunk.section_path.contains("Install"))
    );
}

/// A source with no `[sources]` entry refuses with `FETCH_BLOCKED` before
/// anything moves: exit 3, no database file, no bytes.
#[test]
fn add_without_a_registry_entry_refuses_fetch_blocked() {
    let env = Env::new();
    let fixture = write_fixture(&env);
    let config = write_config(&env, false);
    let db = env.root.join("docs.db");
    assert!(!db.exists());

    let (code, stdout, stderr) = output(
        env.cmd(),
        &[
            "add",
            "https://docs.acme.test/llms.txt",
            "--fixture",
            fixture.to_str().expect("fixture path"),
            "--json",
            "--config",
            config.to_str().expect("config path"),
            "--db",
            db.to_str().expect("db path"),
        ],
    );
    assert_eq!(code, 3, "stdout: {stdout} stderr: {stderr}");
    assert!(stderr.contains("FETCH_BLOCKED"), "stderr: {stderr}");
    assert!(stdout.trim().is_empty(), "stdout stays clean: {stdout}");
    assert!(!db.exists(), "a refused add must not create the database");
}

/// An unsupported `--kind` is a usage error, never a silent flag drop: the
/// llms.txt pipeline must not run for a registered URL with an unknown
/// kind (`openapi` has no adapter yet).
#[test]
fn add_rejects_an_unsupported_kind() {
    let env = Env::new();
    let fixture = write_fixture(&env);
    let config = write_config(&env, true);
    let db = env.root.join("kind.db");

    let (code, stdout, stderr) = output(
        env.cmd(),
        &[
            "add",
            "https://docs.acme.test/llms.txt",
            "--kind",
            "openapi",
            "--fixture",
            fixture.to_str().expect("fixture path"),
            "--json",
            "--config",
            config.to_str().expect("config path"),
            "--db",
            db.to_str().expect("db path"),
        ],
    );
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    assert!(stderr.contains("not supported yet"), "stderr: {stderr}");
    assert!(!db.exists(), "a rejected add must not create the database");
}

/// `--record-to` records what `--fixture` replays; carrying both is a
/// broken invocation, refused before anything runs
/// (docs/implementation/07 §Live-response recording).
#[test]
fn add_refuses_record_to_with_a_fixture() {
    let env = Env::new();
    let fixture = write_fixture(&env);
    let record_dir = env.root.join("recorded");
    let config = write_config(&env, true);
    let db = env.root.join("conflict.db");

    let (code, stdout, stderr) = output(
        env.cmd(),
        &[
            "add",
            "https://docs.acme.test/llms.txt",
            "--fixture",
            fixture.to_str().expect("fixture path"),
            "--record-to",
            record_dir.to_str().expect("record path"),
            "--json",
            "--config",
            config.to_str().expect("config path"),
            "--db",
            db.to_str().expect("db path"),
        ],
    );
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    assert!(stderr.contains("--record-to"), "stderr: {stderr}");
    assert!(stdout.trim().is_empty(), "stdout stays clean: {stdout}");
    assert!(!db.exists(), "a refused add must not create the database");
    assert!(
        !record_dir.join("manifest.json").exists(),
        "a refused add must not write a manifest"
    );
}

/// `--record-to` records the llms.txt fetch path only; a git source has no
/// HTTP surface to record, so the flag refuses instead of dropping
/// silently.
#[test]
fn add_refuses_record_to_for_a_git_source() {
    let env = Env::new();
    let record_dir = env.root.join("recorded-git");
    let config = write_config(&env, true);
    let db = env.root.join("git-record.db");

    let (code, stdout, stderr) = output(
        env.cmd(),
        &[
            "add",
            "https://docs.acme.test/llms.txt",
            "--kind",
            "git",
            "--record-to",
            record_dir.to_str().expect("record path"),
            "--json",
            "--config",
            config.to_str().expect("config path"),
            "--db",
            db.to_str().expect("db path"),
        ],
    );
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    assert!(stderr.contains("--record-to"), "stderr: {stderr}");
    assert!(stdout.trim().is_empty(), "stdout stays clean: {stdout}");
    assert!(!db.exists(), "a refused add must not create the database");
    assert!(
        !record_dir.join("manifest.json").exists(),
        "a refused add must not write a manifest"
    );
}

/// Writes a fixture manifest from raw entry objects and returns its path.
fn write_manifest(env: &Env, entries: &Value) -> PathBuf {
    let dir = env.root.join("fixture-custom");
    std::fs::create_dir_all(&dir).expect("fixture dir");
    std::fs::write(dir.join("manifest.json"), entries.to_string()).expect("manifest written");
    dir
}

/// The `add` argument list for the acme fixture replay.
fn add_args<'a>(
    fixture: &'a std::path::Path,
    config: &'a std::path::Path,
    db: &'a std::path::Path,
    json: bool,
) -> Vec<&'a str> {
    let mut args = vec![
        "add",
        "https://docs.acme.test/llms.txt",
        "--fixture",
        fixture.to_str().expect("fixture path"),
    ];
    if json {
        args.push("--json");
    }
    args.extend([
        "--config",
        config.to_str().expect("config path"),
        "--db",
        db.to_str().expect("db path"),
    ]);
    args
}

/// The human (non-`--json`) output paths: `add` prints the indexed summary
/// and `list` prints one line per source.
#[test]
fn add_and_list_print_human_output_without_json() {
    let env = Env::new();
    let fixture = write_fixture(&env);
    let config = write_config(&env, true);
    let db = env.root.join("human.db");

    let (code, stdout, stderr) = output(env.cmd(), &add_args(&fixture, &config, &db, false));
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        stdout.contains("indexed acme latest: 1 pages,"),
        "stdout: {stdout}"
    );

    let (code, stdout, stderr) = output(
        env.cmd(),
        &[
            "list",
            "--config",
            config.to_str().expect("config path"),
            "--db",
            db.to_str().expect("db path"),
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        stdout.contains("acme latest (llms_txt · approved_index · active)"),
        "stdout: {stdout}"
    );
}

/// A guard refusal from the replay surfaces as `FETCH_BLOCKED` through the
/// ingest error mapping.
#[test]
fn add_maps_a_guard_refusal_to_fetch_blocked() {
    let env = Env::new();
    let fixture = write_manifest(
        &env,
        &serde_json::json!([
            { "url": "https://docs.acme.test/llms.txt", "status": 200, "headers": {}, "body": INDEX },
        ]),
    );
    // The recorded index body exceeds the 64-byte cap, so the replay
    // refuses with `BodyTooLarge` — a guard refusal.
    let config_path = env.root.join("tiny.toml");
    std::fs::write(
        &config_path,
        concat!(
            "[fetch]\n",
            "max_bytes = 64\n\n",
            "[sources.acme]\n",
            "kind = \"llms_txt\"\n",
            "url = \"https://docs.acme.test/llms.txt\"\n",
            "license = \"MIT\"\n"
        ),
    )
    .expect("config written");
    let db = env.root.join("guard.db");

    let (code, _stdout, stderr) = output(env.cmd(), &add_args(&fixture, &config_path, &db, true));
    assert_eq!(code, 3, "stderr: {stderr}");
    assert!(stderr.contains("FETCH_BLOCKED"), "stderr: {stderr}");
}

/// A recorded non-success status is a transport failure, not a refusal:
/// `UPSTREAM_ERROR`, matching the live path.
#[test]
fn add_maps_a_recorded_error_status_to_upstream_error() {
    let env = Env::new();
    let fixture = write_manifest(
        &env,
        &serde_json::json!([
            { "url": "https://docs.acme.test/llms.txt", "status": 503, "headers": {}, "body": INDEX },
        ]),
    );
    let config = write_config(&env, true);
    let db = env.root.join("status.db");

    let (code, _stdout, stderr) = output(env.cmd(), &add_args(&fixture, &config, &db, true));
    assert_eq!(code, 3, "stderr: {stderr}");
    assert!(stderr.contains("UPSTREAM_ERROR"), "stderr: {stderr}");
}

/// An index without link lines fails `LLMS_TXT_EMPTY`.
#[test]
fn add_maps_llms_txt_empty() {
    let env = Env::new();
    let fixture = write_manifest(
        &env,
        &serde_json::json!([
            { "url": "https://docs.acme.test/llms.txt", "status": 200, "headers": {}, "body": "# Acme\n\nNo links here.\n" },
        ]),
    );
    let config = write_config(&env, true);
    let db = env.root.join("empty.db");

    let (code, _stdout, stderr) = output(env.cmd(), &add_args(&fixture, &config, &db, true));
    assert_eq!(code, 3, "stderr: {stderr}");
    assert!(stderr.contains("LLMS_TXT_EMPTY"), "stderr: {stderr}");
}

/// A link that does not resolve fails with the parse error: an absolute
/// URL with an empty host cannot join.
#[test]
fn add_maps_an_unresolvable_link() {
    let env = Env::new();
    let fixture = write_manifest(
        &env,
        &serde_json::json!([
            { "url": "https://docs.acme.test/llms.txt", "status": 200, "headers": {}, "body": "# Acme\n\n- [Bad](http://:80/page.md)\n" },
        ]),
    );
    let config = write_config(&env, true);
    let db = env.root.join("link.db");

    let (code, _stdout, stderr) = output(env.cmd(), &add_args(&fixture, &config, &db, true));
    assert_eq!(code, 3, "stderr: {stderr}");
    assert!(stderr.contains("does not resolve"), "stderr: {stderr}");
}

/// An index whose only page carries no markdown twin fails with no
/// ingestable pages: the HTML path falls back and skips.
#[test]
fn add_maps_no_ingestable_pages() {
    let env = Env::new();
    let fixture = write_manifest(
        &env,
        &serde_json::json!([
            { "url": "https://docs.acme.test/llms.txt", "status": 200, "headers": {}, "body": "# Acme\n\n- [Printable](https://docs.acme.test/intro.html)\n" },
            { "url": "https://docs.acme.test/intro.html", "status": 200, "headers": {}, "body": "<!doctype html><html><body>printable</body></html>" },
        ]),
    );
    let config = write_config(&env, true);
    let db = env.root.join("nomd.db");

    let (code, _stdout, stderr) = output(env.cmd(), &add_args(&fixture, &config, &db, true));
    assert_eq!(code, 3, "stderr: {stderr}");
    assert!(stderr.contains("no ingestable pages"), "stderr: {stderr}");
}

/// A fixture directory without a manifest fails with the fixture error.
#[test]
fn add_maps_a_missing_manifest() {
    let env = Env::new();
    let dir = env.root.join("no-manifest");
    std::fs::create_dir_all(&dir).expect("fixture dir");
    let config = write_config(&env, true);
    let db = env.root.join("manifest.db");

    let (code, _stdout, stderr) = output(env.cmd(), &add_args(&dir, &config, &db, true));
    assert_eq!(code, 3, "stderr: {stderr}");
    assert!(stderr.contains("fixture"), "stderr: {stderr}");
}

/// A store path that is a directory fails through the store error mapping.
#[test]
fn list_fails_when_the_db_path_is_a_directory() {
    let env = Env::new();
    let config = write_config(&env, true);
    let db = env.root.join("as-dir.db");
    std::fs::create_dir_all(&db).expect("db dir");

    let (code, _stdout, stderr) = output(
        env.cmd(),
        &[
            "list",
            "--json",
            "--config",
            config.to_str().expect("config path"),
            "--db",
            db.to_str().expect("db path"),
        ],
    );
    assert_eq!(code, 3, "stderr: {stderr}");
    assert!(stderr.contains("UPSTREAM_ERROR"), "stderr: {stderr}");
}

/// A data directory the process cannot create fails before the store
/// opens.
#[cfg(unix)]
#[test]
fn list_fails_when_the_data_directory_cannot_be_created() {
    use std::os::unix::fs::PermissionsExt;

    let env = Env::new();
    let config = write_config(&env, true);
    let sealed = env.root.join("sealed");
    std::fs::create_dir_all(&sealed).expect("sealed dir");
    std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o500)).expect("mode set");

    // A root process ignores the permission bits, so the seal cannot hold
    // and the refusal never happens; skip loudly in that case.
    if std::fs::create_dir(sealed.join("probe")).is_ok() {
        std::fs::remove_dir(sealed.join("probe")).ok();
        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o755))
            .expect("mode restored");
        eprintln!("skipping: the process ignores directory permission bits");
        return;
    }

    let (code, _stdout, stderr) = output(
        env.cmd(),
        &[
            "list",
            "--json",
            "--config",
            config.to_str().expect("config path"),
            "--db",
            sealed
                .join("nested")
                .join("docs.db")
                .to_str()
                .expect("db path"),
        ],
    );
    std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o755))
        .expect("mode restored");
    assert_eq!(code, 3, "stderr: {stderr}");
    assert!(stderr.contains("UPSTREAM_ERROR"), "stderr: {stderr}");
}

/// `db migrate` runs the startup migration and is idempotent.
#[test]
fn db_migrate_runs_and_is_idempotent() {
    let env = Env::new();
    let db = env.root.join("migrate.db");

    let (code, stdout, stderr) = output(
        env.cmd(),
        &["db", "migrate", "--db", db.to_str().expect("db path")],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let result: Value = serde_json::from_str(stdout.trim()).expect("stdout is JSON");
    assert_eq!(result["schema_version"], 11);

    let (code, stdout, stderr) = output(
        env.cmd(),
        &["db", "migrate", "--db", db.to_str().expect("db path")],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let result: Value = serde_json::from_str(stdout.trim()).expect("stdout is JSON");
    assert_eq!(result["schema_version"], 11);
}

/// `list` on an empty store prints the empty envelope under `--json`.
#[test]
fn list_on_an_empty_store_prints_the_empty_envelope() {
    let env = Env::new();
    let (code, stdout, stderr) = output(env.cmd(), &["list", "--json"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let list: Value = serde_json::from_str(stdout.trim()).expect("stdout is JSON");
    assert_eq!(list["results"].as_array().expect("results").len(), 0);
    assert_eq!(list["truncated"], false);
    assert!(list["served_at"].is_string());
}

/// The `source` tests need an indexed corpus: the ingest bootstrap lands
/// at the publish floor (`approved_index`) and the operator walks the
/// progression from there (docs/implementation/07 §License gate).
fn source_env() -> (Env, PathBuf) {
    let (env, config) = common::indexed_env_at_index();
    (env, config)
}

/// One invocation against the indexed corpus: the `--json` envelope and
/// the config flags ride along so the tests read as one line per call.
fn source_cmd(env: &Env, cfg: [&str; 2], args: &[&str]) -> (i32, String, String) {
    let mut with_json = args.to_vec();
    with_json.extend(["--json", cfg[0], cfg[1]]);
    output(env.cmd(), &with_json)
}

/// The audit trail rows, in key order.
fn audit_lines(db: &std::path::Path) -> Vec<String> {
    let conn = rusqlite::Connection::open(db).expect("db opens");
    let mut statement = conn
        .prepare("SELECT value FROM meta WHERE key LIKE 'audit:%' ORDER BY key")
        .expect("prepare");
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0))
        .expect("query");
    rows.map(|row| row.expect("row")).collect()
}

/// `source approve` walks the full progression: each legal move exits 0
/// with the JSON transition report, and `source list` reports the final
/// state (AC3).
#[test]
fn source_approve_walks_the_full_progression() {
    let (env, config) = source_env();
    let cfg = ["--config", config.to_str().expect("config path")];
    for stage in ["approved_embed", "approved_cache", "approved_snippet"] {
        let (code, stdout, stderr) = output(
            env.cmd(),
            &[
                "source",
                "approve",
                "acme",
                stage,
                "--operator",
                "test",
                "--json",
                cfg[0],
                cfg[1],
            ],
        );
        assert_eq!(code, 0, "approve {stage}: {stderr}");
        let report: Value = serde_json::from_str(stdout.trim()).expect("stdout is JSON");
        assert_eq!(report["library"], "acme");
        assert_eq!(report["to"], stage);
        assert_eq!(report["operator"], "test");
    }
    let (code, stdout, stderr) = output(env.cmd(), &["source", "list", "--json", cfg[0], cfg[1]]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let list: Value = serde_json::from_str(stdout.trim()).expect("stdout is JSON");
    assert_eq!(list["results"][0]["status"], "approved_snippet");
}

/// An out-of-order approve is a typed refusal: exit 1, the USAGE envelope
/// carries the illegal-transition detail, and the stored state stays
/// unchanged (AC3).
#[test]
fn an_out_of_order_approve_exits_one_without_a_state_change() {
    let (env, config) = source_env();
    let cfg = ["--config", config.to_str().expect("config path")];
    let (code, stdout, stderr) = output(
        env.cmd(),
        &[
            "source",
            "approve",
            "acme",
            "approved_fetch",
            "--json",
            cfg[0],
            cfg[1],
        ],
    );
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    assert!(stdout.is_empty(), "stdout must stay clean: {stdout:?}");
    let error: Value = serde_json::from_str(stderr.trim()).expect("stderr is JSON");
    assert_eq!(error["error"], "USAGE");
    assert!(
        error["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("illegal license transition"),
        "stderr: {stderr}"
    );

    // The state never moved: the list still shows the index stage.
    let (code, stdout, stderr) = output(env.cmd(), &["source", "list", "--json", cfg[0], cfg[1]]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let list: Value = serde_json::from_str(stdout.trim()).expect("stdout is JSON");
    assert_eq!(list["results"][0]["status"], "approved_index");
}

/// An unknown stage name is a usage error, and so is approving a library
/// the store never indexed (AC8).
#[test]
fn unknown_stage_and_unknown_library_exit_one() {
    let (env, config) = source_env();
    let cfg = ["--config", config.to_str().expect("config path")];
    let (code, stdout, stderr) = output(
        env.cmd(),
        &[
            "source", "approve", "acme", "bogus", "--json", cfg[0], cfg[1],
        ],
    );
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    let error: Value = serde_json::from_str(stderr.trim()).expect("stderr is JSON");
    assert!(
        error["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("unknown license stage"),
        "stderr: {stderr}"
    );

    let (code, stdout, stderr) = output(
        env.cmd(),
        &[
            "source",
            "approve",
            "ghost",
            "approved_index",
            "--json",
            cfg[0],
            cfg[1],
        ],
    );
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    let error: Value = serde_json::from_str(stderr.trim()).expect("stderr is JSON");
    assert!(
        error["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("no indexed source"),
        "stderr: {stderr}"
    );
}

/// `source deny` moves the source onto `denied`; re-opening it as
/// `pending_review` is the one refusal exit and requires `--note`: exit 1
/// without, exit 0 with (AC8).
#[test]
fn denied_to_pending_review_needs_a_note() {
    let (env, config) = source_env();
    let cfg = ["--config", config.to_str().expect("config path")];
    let (code, stdout, stderr) = source_cmd(
        &env,
        cfg,
        &[
            "source",
            "deny",
            "acme",
            "--note",
            "robots disallow",
            "--operator",
            "test",
        ],
    );
    assert_eq!(code, 0, "deny: {stderr}");
    let report: Value = serde_json::from_str(stdout.trim()).expect("stdout is JSON");
    assert_eq!(report["to"], "denied");
    assert_eq!(report["note"], "robots disallow");

    // Without the note the re-open is a typed usage refusal.
    let (code, stdout, stderr) =
        source_cmd(&env, cfg, &["source", "approve", "acme", "pending_review"]);
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    let error: Value = serde_json::from_str(stderr.trim()).expect("stderr is JSON");
    assert!(
        error["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("requires a non-empty note"),
        "stderr: {stderr}"
    );

    // With the note the re-open lands.
    let (code, stdout, stderr) = source_cmd(
        &env,
        cfg,
        &[
            "source",
            "approve",
            "acme",
            "pending_review",
            "--note",
            "re-review after robots fix",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let report: Value = serde_json::from_str(stdout.trim()).expect("stdout is JSON");
    assert_eq!(report["from"], "denied");
    assert_eq!(report["to"], "pending_review");
}

/// `source list --json` joins the declarative config (url, license SPDX
/// id, attribution, expires) with the authoritative store state (status,
/// version, `fetched_at`) (AC3).
#[test]
fn source_list_json_shows_state_spdx_version_and_fetched_at() {
    let (env, config) = source_env();
    let cfg = ["--config", config.to_str().expect("config path")];
    let (code, stdout, stderr) = output(env.cmd(), &["source", "list", "--json", cfg[0], cfg[1]]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let list: Value = serde_json::from_str(stdout.trim()).expect("stdout is JSON");
    let entry = &list["results"][0];
    assert_eq!(entry["name"], "acme");
    assert_eq!(entry["license"], "MIT");
    assert_eq!(entry["attribution"], "© Acme Corp documentation");
    assert_eq!(entry["url"], "https://docs.acme.test/llms.txt");
    assert_eq!(entry["status"], "approved_index");
    // No config `expires` and no store stamp: nothing is enforced yet.
    assert!(entry["expires"].is_null(), "stdout: {stdout}");
    let versions = entry["versions"].as_array().expect("versions");
    assert_eq!(versions.len(), 2, "stdout: {stdout}");
    assert!(
        versions
            .iter()
            .all(|version| version["fetched_at"].is_string() && version["status"].is_string()),
        "stdout: {stdout}"
    );
}

/// `source approve --expires` stamps the expiry date on the moved rows,
/// and a date that does not parse is a usage error
/// (docs/implementation/07 §License gate).
#[test]
fn source_approve_expires_stamps_the_expiry() {
    let (env, config) = source_env();
    let cfg = ["--config", config.to_str().expect("config path")];

    // A malformed date refuses at the flag edge.
    let (code, stdout, stderr) = source_cmd(
        &env,
        cfg,
        &[
            "source",
            "approve",
            "acme",
            "approved_embed",
            "--expires",
            "not-a-date",
        ],
    );
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    let error: Value = serde_json::from_str(stderr.trim()).expect("stderr is JSON");
    assert!(
        error["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("YYYY-MM-DD"),
        "stderr: {stderr}"
    );

    // A legal move with a well-formed date stamps every row.
    let (code, stdout, stderr) = source_cmd(
        &env,
        cfg,
        &[
            "source",
            "approve",
            "acme",
            "approved_embed",
            "--expires",
            "2999-01-01",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let report: Value = serde_json::from_str(stdout.trim()).expect("stdout is JSON");
    assert_eq!(report["to"], "approved_embed");
    assert_eq!(report["expires"], "2999-01-01");

    // The store carries the stamp on every version row.
    let (code, stdout, stderr) = source_cmd(&env, cfg, &["versions", "acme"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stdout.contains("2999-01-01"), "stdout: {stdout}");
}

/// After `source approve --expires`, `source list` reports the stamped
/// date the store enforces (docs/implementation/07 §License gate).
#[test]
fn source_list_shows_the_stamped_expiry() {
    let (env, config) = source_env();
    let cfg = ["--config", config.to_str().expect("config path")];
    let (code, _stdout, stderr) = source_cmd(
        &env,
        cfg,
        &[
            "source",
            "approve",
            "acme",
            "approved_embed",
            "--expires",
            "2999-06-01",
            "--operator",
            "test",
        ],
    );
    assert_eq!(code, 0, "approve: {stderr}");

    let (code, stdout, stderr) = source_cmd(&env, cfg, &["source", "list"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let list: Value = serde_json::from_str(stdout.trim()).expect("stdout is JSON");
    assert_eq!(list["results"][0]["expires"], "2999-06-01");
}

/// `source list` shows the store-enforced expiry, not the declarative
/// config value: a config-only `expires` over indexed rows that carry no
/// store stamp must not read as if the store enforced it
/// (docs/implementation/07 §License gate).
#[test]
fn source_list_hides_a_config_expiry_the_store_never_stamped() {
    let (env, config) = source_env();
    let cfg = ["--config", config.to_str().expect("config path")];
    std::fs::write(
        &config,
        concat!(
            "[sources.\"acme\"]\n",
            "kind = \"llms_txt\"\n",
            "url = \"https://docs.acme.test/llms.txt\"\n",
            "license = \"MIT\"\n",
            "attribution = \"© Acme Corp documentation\"\n",
            "expires = \"2030-01-01\"\n"
        ),
    )
    .expect("config written");

    let (code, stdout, stderr) = source_cmd(&env, cfg, &["source", "list"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let list: Value = serde_json::from_str(stdout.trim()).expect("stdout is JSON");
    assert!(list["results"][0]["expires"].is_null(), "stdout: {stdout}");
}

/// The configured expiry stamps the first sync, and `source approve
/// --expires` keeps precedence over the seed: the second sync republishes
/// through the COALESCE seed and never clobbers the operator date
/// (docs/implementation/07 §License gate).
#[test]
fn sync_stamps_the_configured_expiry_and_approve_overrides_it() {
    let env = Env::new();
    let fixture = write_fixture(&env);
    let config = env.root.join("devdocs.toml");
    std::fs::write(
        &config,
        concat!(
            "[sources.acme]\n",
            "kind = \"llms_txt\"\n",
            "url = \"https://docs.acme.test/llms.txt\"\n",
            "license = \"MIT\"\n",
            "expires = \"2999-01-01\"\n"
        ),
    )
    .expect("config written");
    let db = env.root.join("expiry.db");
    let cfg = [
        "--config",
        config.to_str().expect("config path"),
        "--db",
        db.to_str().expect("db path"),
    ];

    // First sync: the bootstrap grant carries the configured date, the
    // publish seeds it, and `source list` reports the stamped date.
    let (code, _stdout, stderr) = output(env.cmd(), &add_args(&fixture, &config, &db, true));
    assert_eq!(code, 0, "first sync: {stderr}");
    let (code, stdout, stderr) = output(
        env.cmd(),
        &["source", "list", "--json", cfg[0], cfg[1], cfg[2], cfg[3]],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let list: Value = serde_json::from_str(stdout.trim()).expect("stdout is JSON");
    assert_eq!(
        list["results"][0]["expires"], "2999-01-01",
        "the first sync stamps the configured date: {stdout}"
    );
    assert_eq!(list["results"][0]["status"], "approved_index");

    // The operator approve overrides the seed with a later date.
    let (code, _stdout, stderr) = output(
        env.cmd(),
        &[
            "source",
            "approve",
            "acme",
            "approved_embed",
            "--expires",
            "2999-06-01",
            "--operator",
            "test",
            "--json",
            cfg[0],
            cfg[1],
            cfg[2],
            cfg[3],
        ],
    );
    assert_eq!(code, 0, "approve: {stderr}");

    // The second sync republishes through the COALESCE seed: the operator
    // date survives.
    let (code, _stdout, stderr) = output(env.cmd(), &add_args(&fixture, &config, &db, true));
    assert_eq!(code, 0, "second sync: {stderr}");
    let (code, stdout, stderr) = output(
        env.cmd(),
        &["source", "list", "--json", cfg[0], cfg[1], cfg[2], cfg[3]],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let list: Value = serde_json::from_str(stdout.trim()).expect("stdout is JSON");
    assert_eq!(
        list["results"][0]["expires"], "2999-06-01",
        "the operator date survives the second sync: {stdout}"
    );
}

/// A registered source whose configured expiry has already passed refuses
/// the first sync at the bootstrap guard: `add` exits 3 with
/// `FETCH_BLOCKED` and names the `sources.<name>.expires` key, and the
/// refused sync leaves no source row behind
/// (docs/implementation/07 §License gate).
#[test]
fn a_lapsed_configured_expiry_refuses_the_first_sync() {
    let env = Env::new();
    let fixture = write_fixture(&env);
    let config = env.root.join("devdocs.toml");
    std::fs::write(
        &config,
        concat!(
            "[sources.acme]\n",
            "kind = \"llms_txt\"\n",
            "url = \"https://docs.acme.test/llms.txt\"\n",
            "license = \"MIT\"\n",
            "expires = \"2026-01-01\"\n"
        ),
    )
    .expect("config written");
    let db = env.root.join("lapsed.db");
    let cfg = [
        "--config",
        config.to_str().expect("config path"),
        "--db",
        db.to_str().expect("db path"),
    ];

    let (code, stdout, stderr) = output(env.cmd(), &add_args(&fixture, &config, &db, true));
    assert_eq!(code, 3, "stdout: {stdout} stderr: {stderr}");
    assert!(stderr.contains("FETCH_BLOCKED"), "stderr: {stderr}");
    assert!(
        stderr.contains("sources.acme.expires"),
        "the refusal names the config key: {stderr}"
    );
    assert!(stdout.trim().is_empty(), "stdout stays clean: {stdout}");

    let (code, stdout, stderr) = output(
        env.cmd(),
        &["source", "list", "--json", cfg[0], cfg[1], cfg[2], cfg[3]],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let list: Value = serde_json::from_str(stdout.trim()).expect("stdout is JSON");
    assert!(
        list["results"][0]["versions"]
            .as_array()
            .expect("versions")
            .is_empty(),
        "a refused first sync must not leave a source row: {stdout}"
    );
}

/// A passed configured expiry refuses a sync that would seed it into a row
/// that records no date: `add` exits 3 with `FETCH_BLOCKED` naming the
/// `sources.<name>.expires` key, and the pre-seeded row keeps its NULL
/// expiry and its active flag — the refusal wrote nothing
/// (docs/implementation/07 §License gate).
#[test]
fn a_lapsed_configured_expiry_refuses_a_row_without_a_recorded_date() {
    let env = Env::new();
    let fixture = write_fixture(&env);
    let config = env.root.join("devdocs.toml");
    std::fs::write(
        &config,
        concat!(
            "[sources.acme]\n",
            "kind = \"llms_txt\"\n",
            "url = \"https://docs.acme.test/llms.txt\"\n",
            "license = \"MIT\"\n",
            "expires = \"2026-01-01\"\n"
        ),
    )
    .expect("config written");
    let db = env.root.join("undated.db");
    // The library already indexed one serving generation whose row records
    // no expiry: the publish's COALESCE would seed the configured date
    // into it on the next sync.
    devdocs_testkit::seed_source_status(&db, "acme", "1.0", "approved_index", None)
        .expect("undated row seeded");
    let conn = rusqlite::Connection::open(&db).expect("db opens");
    conn.execute("UPDATE sources SET active = 1", [])
        .expect("row activated");
    drop(conn);

    let (code, stdout, stderr) = output(env.cmd(), &add_args(&fixture, &config, &db, true));
    assert_eq!(code, 3, "stdout: {stdout} stderr: {stderr}");
    assert!(stderr.contains("FETCH_BLOCKED"), "stderr: {stderr}");
    assert!(
        stderr.contains("sources.acme.expires"),
        "the refusal names the config key: {stderr}"
    );
    assert!(stdout.trim().is_empty(), "stdout stays clean: {stdout}");

    // The row stays NULL-expiry and active: the gate refused before any
    // publish, so nothing was stamped and nothing swept.
    let conn = rusqlite::Connection::open(&db).expect("db opens");
    let (expires, active): (Option<String>, i64) = conn
        .query_row(
            "SELECT license_expires_at, active FROM sources WHERE library = 'acme'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("row reads");
    assert_eq!(expires, None, "the passed date must not seed the row");
    assert_eq!(active, 1, "the refusal must not deactivate the row");
}

/// The human `source list` output without `--json`: one line per
/// configured source joining the config with the store state. The CR-3
/// semantics hold on the human path too: an indexed library shows the
/// store-stamped expiry, a library without store rows shows the
/// declarative config value (docs/implementation/07 §License gate).
#[test]
fn source_list_without_json_prints_the_summary_lines() {
    let (env, config) = source_env();
    let cfg = ["--config", config.to_str().expect("config path")];

    // An indexed library shows the store-stamped date: the operator
    // approve stamps the expiry on the rows.
    let (code, _stdout, stderr) = output(
        env.cmd(),
        &[
            "source",
            "approve",
            "acme",
            "approved_embed",
            "--expires",
            "2999-06-01",
            "--operator",
            "test",
            cfg[0],
            cfg[1],
        ],
    );
    assert_eq!(code, 0, "approve: {stderr}");

    // A second, never-indexed entry carries no store rows: the config
    // `expires` shows, and the absent url and license render as the
    // fallbacks.
    std::fs::write(
        &config,
        concat!(
            "[sources.\"acme\"]\n",
            "kind = \"llms_txt\"\n",
            "url = \"https://docs.acme.test/llms.txt\"\n",
            "license = \"MIT\"\n",
            "attribution = \"© Acme Corp documentation\"\n",
            "\n",
            "[sources.\"ghost\"]\n",
            "expires = \"2030-01-01\"\n"
        ),
    )
    .expect("config written");

    let (code, stdout, stderr) = output(env.cmd(), &["source", "list", cfg[0], cfg[1]]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 2, "one line per entry: {stdout}");
    assert_eq!(
        lines[0],
        "acme approved_embed (MIT) · https://docs.acme.test/llms.txt · \
         expires 2999-06-01 · © Acme Corp documentation",
        "stdout: {stdout}"
    );
    assert_eq!(
        lines[1], "ghost pending_review (unknown) ·  · expires 2030-01-01",
        "stdout: {stdout}"
    );
}

/// A gate refusal carrying a terminal status withdraws the previously
/// published generation before the refusal returns: `add` after `source
/// deny` exits 3 with `FETCH_BLOCKED` and the store rows go inactive
/// (docs/implementation/09 §License gate enforcement points, point 3).
#[test]
fn add_on_a_denied_source_withdraws_the_published_generation() {
    let (env, config) = source_env();
    let cfg = ["--config", config.to_str().expect("config path")];
    let (code, _stdout, stderr) = source_cmd(
        &env,
        cfg,
        &[
            "source",
            "deny",
            "acme",
            "--note",
            "robots disallow",
            "--operator",
            "test",
        ],
    );
    assert_eq!(code, 0, "deny: {stderr}");

    // The re-sync attempt refuses at the gate and withdraws on the way out;
    // no fixture is needed, because nothing is ever fetched.
    let (code, stdout, stderr) = source_cmd(&env, cfg, &["add", "https://docs.acme.test/llms.txt"]);
    assert_eq!(code, 3, "stdout: {stdout} stderr: {stderr}");
    assert!(stderr.contains("FETCH_BLOCKED"), "stderr: {stderr}");

    let db = env.root.join("data").join("docs.db");
    let conn = rusqlite::Connection::open(&db).expect("db opens");
    let actives: Vec<i64> = conn
        .prepare("SELECT active FROM sources WHERE library = 'acme'")
        .expect("prepare")
        .query_map([], |row| row.get(0))
        .expect("query")
        .map(|row| row.expect("row"))
        .collect();
    assert!(!actives.is_empty(), "the published rows exist");
    assert!(
        actives.iter().all(|active| *active == 0),
        "every published row must withdraw: {actives:?}"
    );
}

/// `devdocs list` runs the expiry sweep like every read path: a source
/// with a passed expiry reports `expired` (docs/implementation/07 §Expiry
/// sweep).
#[test]
fn list_sweeps_a_passed_expiry() {
    let (env, _config) = source_env();
    let db = env.root.join("data").join("docs.db");
    devdocs_testkit::set_source_expiry(&db, "acme", "2026-01-01").expect("expiry set");

    let (code, stdout, stderr) = output(env.cmd(), &["list", "--json"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    let list: Value = serde_json::from_str(stdout.trim()).expect("stdout is JSON");
    let results = list["results"].as_array().expect("results");
    assert_eq!(results.len(), 2, "stdout: {stdout}");
    assert!(
        results.iter().all(|row| row["license_status"] == "expired"),
        "the sweep must flip both versions: {stdout}"
    );
}

/// A passed expiry blocks the operator moves: the sweep records the
/// `auto:expiry` flip before the transition read, the approve onto a
/// non-terminal stage refuses as an illegal move out of `expired`, and
/// `source deny` reads the same swept absorbing state and refuses too —
/// no forward move and no re-dating past the sweep
/// (docs/implementation/07 §Expiry sweep).
#[test]
fn transitions_sweep_a_passed_expiry_before_the_move() {
    let (env, config) = source_env();
    let cfg = ["--config", config.to_str().expect("config path")];
    let db = env.root.join("data").join("docs.db");
    devdocs_testkit::set_source_expiry(&db, "acme", "2026-01-01").expect("expiry set");

    // The sweep flips acme to `expired` first; expired cannot move forward.
    let (code, stdout, stderr) =
        source_cmd(&env, cfg, &["source", "approve", "acme", "approved_embed"]);
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    let error: Value = serde_json::from_str(stderr.trim()).expect("stderr is JSON");
    assert!(
        error["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("illegal license transition"),
        "stderr: {stderr}"
    );

    // The audit trail carries the auto:expiry line; the refused move wrote
    // nothing.
    let lines = audit_lines(&db);
    // One auto:expiry line per flipped row (acme has two versions); the
    // refused move wrote nothing.
    assert_eq!(lines.len(), 2, "lines: {lines:?}");
    assert!(
        lines.iter().all(|line| line.contains("auto:expiry")
            && line.contains(", acme, approved_index, expired, ")),
        "the sweep lines must land before the operator move: {lines:?}"
    );

    // `source deny` also reads the swept state: `expired` is absorbing, so
    // the move refuses too — no re-dating past the sweep.
    let deny = [
        "source",
        "deny",
        "acme",
        "--note",
        "takedown",
        "--operator",
        "test",
    ];
    let (code, stdout, stderr) = source_cmd(&env, cfg, &deny);
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    let error: Value = serde_json::from_str(stderr.trim()).expect("stderr is JSON");
    assert!(
        error["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("illegal license transition expired"),
        "stderr: {stderr}"
    );

    // The refused deny added no audit line.
    let lines = audit_lines(&db);
    assert_eq!(lines.len(), 2, "lines: {lines:?}");
    assert!(
        lines.iter().all(|line| line.contains("auto:expiry")),
        "only the sweep lines remain: {lines:?}"
    );
}

/// Sync replays the configured source offline and respects its refresh interval.
#[test]
fn sync_ingests_a_registered_source_and_skips_it_until_due() {
    let env = Env::new();
    let fixture = write_fixture(&env);
    let config = write_config(&env, true);
    let body = std::fs::read_to_string(&config).expect("config");
    std::fs::write(&config, body.replace("kind = \"llms_txt\"\n", "")).expect("config written");
    let db = env.root.join("sync.db");
    let args = [
        "sync",
        "acme",
        "--fixture",
        fixture.to_str().expect("fixture path"),
        "--json",
        "--config",
        config.to_str().expect("config path"),
        "--db",
        db.to_str().expect("db path"),
    ];
    let (code, stdout, stderr) = output(env.cmd(), &args);
    assert_eq!(code, 0, "stderr: {stderr}");
    let first: Value = serde_json::from_str(stdout.trim()).expect("JSON report");
    assert_eq!(first["results"][0]["status"], "refreshed");
    assert_eq!(first["results"][0]["library"], "acme");
    let (code, stdout, stderr) = output(env.cmd(), &args);
    assert_eq!(code, 0, "stderr: {stderr}");
    let second: Value = serde_json::from_str(stdout.trim()).expect("JSON report");
    assert_eq!(second["results"][0]["status"], "current");
}

fn run_fixture_sync(env: &Env, fixture: &Path, config: &Path, db: &Path) -> (i32, String, String) {
    output(
        env.cmd(),
        &[
            "sync",
            "acme",
            "--json",
            "--fixture",
            fixture.to_str().unwrap(),
            "--config",
            config.to_str().unwrap(),
            "--db",
            db.to_str().unwrap(),
        ],
    )
}

fn assert_fixture_sync_fails(env: &Env, fixture: &Path, config: &Path, db: &Path) {
    let (code, stdout, stderr) = run_fixture_sync(env, fixture, config, db);
    assert_eq!(code, 3, "stderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(stderr.contains("fixture"), "stderr: {stderr}");
}

fn search_acme_client(env: &Env, config: &Path, db: &Path) -> Value {
    let (code, stdout, stderr) = output(
        env.cmd(),
        &[
            "search",
            "client",
            "--library",
            "acme",
            "--json",
            "--config",
            config.to_str().unwrap(),
            "--db",
            db.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let report: Value = serde_json::from_str(stdout.trim()).unwrap();
    report["results"].clone()
}

fn active_sync_chunks(conn: &rusqlite::Connection) -> Vec<(i64, String)> {
    let mut statement = conn
        .prepare(
            "SELECT chunks.chunk_id, chunks.text FROM chunks JOIN sources USING (source_id) \
         WHERE sources.active = 1 ORDER BY chunks.chunk_id",
        )
        .unwrap();
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

#[test]
fn sync_propagates_ingest_failures_and_keeps_existing_content() {
    let env = Env::new();
    let fixture = write_fixture(&env);
    let missing = env.root.join("missing-fixture");
    let config = write_config(&env, true);
    let body = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, format!("{body}refresh_days = 0\n[sources.aaa]\nurl = \"https://denied.test/llms.txt\"\nlicense = \"MIT\"\nexpires = \"2000-01-01\"\n")).unwrap();
    let db = env.root.join("sync-failure.db");
    assert_fixture_sync_fails(&env, &missing, &config, &db);

    let (code, stdout, stderr) = run_fixture_sync(&env, &fixture, &config, &db);
    assert_eq!(code, 0, "stderr: {stderr}");
    let report: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(report["results"][0]["library"], "acme");
    devdocs_testkit::approve_source_to(
        &db,
        "acme",
        devdocs_model::LicenseStatus::ApprovedSnippet,
        "test",
    )
    .unwrap();
    let results_before = search_acme_client(&env, &config, &db);
    assert_ne!(results_before.as_array().unwrap().len(), 0);
    let conn = rusqlite::Connection::open(&db).unwrap();
    let before = active_sync_chunks(&conn);
    assert_ne!(before, Vec::new());

    assert_fixture_sync_fails(&env, &missing, &config, &db);
    assert_eq!(active_sync_chunks(&conn), before);
    assert_eq!(search_acme_client(&env, &config, &db), results_before);
}

#[test]
fn sync_prints_human_readable_refresh_status() {
    let env = Env::new();
    let fixture = write_fixture(&env);
    let config = write_config(&env, true);
    let db = env.root.join("sync-text.db");
    let args = [
        "sync",
        "acme",
        "--fixture",
        fixture.to_str().expect("fixture path"),
        "--config",
        config.to_str().expect("config path"),
        "--db",
        db.to_str().expect("db path"),
    ];
    let (code, stdout, stderr) = output(env.cmd(), &args);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(stdout.trim(), "acme latest: refreshed");

    let (code, stdout, stderr) = output(env.cmd(), &args);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(stdout.trim(), "acme latest: current");
}

#[test]
fn verbose_sync_labels_simulated_etag_matches_and_keeps_json_counter() {
    let env = Env::new();
    let fixture = write_fixture(&env);
    let manifest = fixture.join("manifest.json");
    let mut responses: Value = serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
    responses[0]["headers"]["etag"] = serde_json::json!("index-v1");
    std::fs::write(&manifest, serde_json::to_vec(&responses).unwrap()).unwrap();
    let config = write_config(&env, true);
    let body = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, format!("{body}refresh_days = 0\n")).unwrap();
    let db = env.root.join("sync-verbose.db");
    let args = [
        "sync",
        "--verbose",
        "--json",
        "--fixture",
        fixture.to_str().unwrap(),
        "--config",
        config.to_str().unwrap(),
        "--db",
        db.to_str().unwrap(),
    ];
    let (code, _, stderr) = output(env.cmd(), &args);
    assert_eq!(code, 0, "stderr: {stderr}");
    let (code, stdout, stderr) = output(env.cmd(), &args);
    assert_eq!(code, 0, "stderr: {stderr}");
    let report: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(
        report["results"][0]["ingest"]["events"]["not_modified_responses"],
        1
    );
    assert!(
        stderr.contains("HTTP 304 responses or simulated fixture ETag matches: 1"),
        "stderr: {stderr}"
    );
}

/// An explicit zero-day interval forces a check on each run.
#[test]
fn sync_refresh_override_takes_precedence() {
    let env = Env::new();
    let fixture = write_fixture(&env);
    let config = write_config(&env, true);
    let mut body = std::fs::read_to_string(&config).expect("config");
    body.push_str("refresh_days = 0\n");
    std::fs::write(&config, body).expect("config written");
    let db = env.root.join("sync-override.db");
    let args = [
        "sync",
        "--fixture",
        fixture.to_str().expect("fixture path"),
        "--json",
        "--config",
        config.to_str().expect("config path"),
        "--db",
        db.to_str().expect("db path"),
    ];
    for _ in 0..2 {
        let (code, stdout, stderr) = output(env.cmd(), &args);
        assert_eq!(code, 0, "stderr: {stderr}");
        let report: Value = serde_json::from_str(stdout.trim()).expect("JSON report");
        assert_eq!(report["results"][0]["status"], "refreshed");
    }
}

/// Lockfile membership and recent query activity select their shorter intervals.
#[test]
fn sync_uses_refresh_classes() {
    let env = Env::new();
    let fixture = write_fixture(&env);
    let config = write_config(&env, true);
    let db = env.root.join("sync-classes.db");
    let args = [
        "sync",
        "--fixture",
        fixture.to_str().expect("fixture path"),
        "--json",
        "--config",
        config.to_str().expect("config path"),
        "--db",
        db.to_str().expect("db path"),
    ];
    let run = || {
        let mut cmd = env.cmd();
        cmd.current_dir(&env.root);
        let (code, stdout, stderr) = output(cmd, &args);
        assert_eq!(code, 0, "stderr: {stderr}");
        serde_json::from_str::<Value>(stdout.trim()).expect("JSON report")
    };
    assert_eq!(run()["results"][0]["status"], "refreshed");
    let conn = rusqlite::Connection::open(&db).expect("database");
    conn.execute(
        "UPDATE sync_state SET checked_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-8 days')",
        [],
    )
    .expect("check time");
    assert_eq!(run()["results"][0]["status"], "current");
    conn.execute(
        "INSERT INTO library_activity(library, queried_at) VALUES ('acme', datetime('now'))",
        [],
    )
    .expect("activity");
    assert_eq!(run()["results"][0]["status"], "refreshed");
    conn.execute(
        "UPDATE sync_state SET checked_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-3 days')",
        [],
    )
    .expect("check time");
    std::fs::write(
        env.root.join("Cargo.lock"),
        "version = 3\n[[package]]\nname = \"acme\"\nversion = \"1.0.0\"\n",
    )
    .expect("lockfile");
    assert_eq!(run()["results"][0]["status"], "refreshed");
}

/// A denied source is blocked even when it is not due for a refresh.
#[test]
fn sync_blocks_a_denied_source_before_fetching() {
    let env = Env::new();
    let fixture = write_fixture(&env);
    let config = write_config(&env, true);
    let db = env.root.join("sync-denied.db");
    let args = [
        "sync",
        "acme",
        "--fixture",
        fixture.to_str().expect("fixture path"),
        "--json",
        "--config",
        config.to_str().expect("config path"),
        "--db",
        db.to_str().expect("db path"),
    ];
    let (code, _, stderr) = output(env.cmd(), &args);
    assert_eq!(code, 0, "stderr: {stderr}");
    let conn = rusqlite::Connection::open(&db).expect("database");
    conn.execute("UPDATE sources SET license_status = 'denied'", [])
        .expect("deny");
    let (code, stdout, stderr) = output(env.cmd(), &args);
    assert_eq!(code, 3, "stderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(stderr.contains("FETCH_BLOCKED"), "stderr: {stderr}");
}

#[test]
fn bulk_sync_reports_refusals_and_refreshes_approved_sources_in_any_order() {
    use std::fmt::Write as _;

    for refused_name in ["aaa", "zzz"] {
        let env = Env::new();
        let fixture = write_fixture(&env);
        let config = write_config(&env, true);
        let mut body = std::fs::read_to_string(&config).expect("config");
        write!(body, "\n[sources.{refused_name}]\nurl = \"https://refused.test/llms.txt\"\nlicense = \"MIT\"\nexpires = \"2000-01-01\"\n").expect("write to string");
        std::fs::write(&config, body).expect("config written");
        let db = env.root.join("bulk-sync.db");
        let args = [
            "sync",
            "--fixture",
            fixture.to_str().unwrap(),
            "--json",
            "--config",
            config.to_str().unwrap(),
            "--db",
            db.to_str().unwrap(),
        ];
        let (code, stdout, stderr) = output(env.cmd(), &args);
        assert_eq!(code, 3, "stdout: {stdout} stderr: {stderr}");
        let report: Value = serde_json::from_str(stdout.trim()).expect("JSON report");
        assert_eq!(report["results"][0]["library"], "acme");
        assert_eq!(report["results"][0]["status"], "refreshed");
        assert_eq!(report["refusals"][0]["library"], refused_name);
        assert!(report["refusals"][0].get("error").is_none());
        let error: Value = serde_json::from_str(stderr.lines().last().expect("error line"))
            .unwrap_or_else(|_| panic!("JSON error: {stderr}"));
        assert_eq!(error["error"], "FETCH_BLOCKED");
        let text_args = [
            "sync",
            "--fixture",
            fixture.to_str().unwrap(),
            "--config",
            config.to_str().unwrap(),
            "--db",
            db.to_str().unwrap(),
        ];
        let (code, stdout, stderr) = output(env.cmd(), &text_args);
        assert_eq!(code, 3, "stdout: {stdout} stderr: {stderr}");
        assert!(stdout.contains("acme latest: current"), "stdout: {stdout}");
        assert!(stdout.contains(refused_name), "stdout: {stdout}");
        assert!(stderr.contains("FETCH_BLOCKED"), "stderr: {stderr}");
    }
}

/// An unknown library fails before a fetch can start.
#[test]
fn sync_rejects_an_unknown_library() {
    let env = Env::new();
    let config = write_config(&env, true);
    let (code, stdout, stderr) = output(
        env.cmd(),
        &[
            "sync",
            "unknown",
            "--json",
            "--config",
            config.to_str().expect("config path"),
        ],
    );
    assert_eq!(code, 1, "stderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(stderr.contains("unknown source"), "stderr: {stderr}");
}

/// The `run_mcp` transport guard is public-API behavior: a caller that
/// skips clap gets the usage error instead of a silently started server
/// (`run_mcp` in `crates/devdocs/src/commands.rs`). The guard fires
/// before the runtime and the store open, so the call needs no seeded
/// index.
#[test]
fn run_mcp_rejects_a_transport_other_than_stdio() {
    let env = Env::new();
    let mut config = devdocs_testkit::base_config();
    config.index.path = env.root.join("data").join("docs.db");
    match devdocs::commands::run_mcp(&config, "websocket") {
        Err(devdocs_model::error::Error::Usage(detail)) => {
            assert!(
                detail.contains("only stdio is supported"),
                "detail: {detail}"
            );
        }
        other => panic!("expected a usage error, got: {other:?}"),
    }
}
