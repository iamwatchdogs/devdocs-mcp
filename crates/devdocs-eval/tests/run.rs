//! End-to-end harness tests through the library API: a seeded fixture
//! database, a tiny suite, and the real `devdocs` binary for the
//! subprocess pass.

// Tests use unwrap/expect for setup and asserts; a panic fails the test (tracked in #87).
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use devdocs_eval::gates::GateStatus;
use devdocs_eval::run::{RunOptions, run};
#[cfg(unix)]
use devdocs_testkit::sh_quote;

/// Runs the fixture suite once and returns the outcome with its temp dir
/// and the fixture database path.
fn run_fixture() -> (
    tempfile::TempDir,
    std::path::PathBuf,
    devdocs_eval::run::RunOutcome,
) {
    let dir = tempfile::tempdir().unwrap();
    let (db, suite, runs) = common::fixture(dir.path());
    let outcome = run(&RunOptions {
        suite: suite.display().to_string(),
        db: Some(db.clone()),
        golden_dir: Some(dir.path().join("golden")),
        runs_dir: Some(runs),
        devdocs_bin: Some(common::devdocs_bin()),
        config: None,
        baseline_report: None,
    })
    .unwrap();
    (dir, db, outcome)
}

#[test]
fn a_run_scores_and_writes_parseable_artifacts() {
    use sha2::Digest as _;
    let (_dir, db, outcome) = run_fixture();

    for artifact in ["results.json", "report.md", "manifest.json"] {
        assert!(outcome.run_dir.join(artifact).is_file(), "{artifact}");
    }

    // The answered question passes; the unanswerable abstains; the absent
    // ref fails (partial counts as wrong).
    let results: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(outcome.run_dir.join("results.json")).unwrap(),
    )
    .unwrap();
    let rows = results["questions"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["score"]["passed"], serde_json::json!(true));
    assert_eq!(rows[0]["score"]["hit_at_5"], serde_json::json!(true));
    assert_eq!(rows[1]["score"]["passed"], serde_json::json!(true));
    assert_eq!(rows[2]["score"]["passed"], serde_json::json!(false));
    assert_ne!(
        rows[0]["in_process"]["hits"].as_array().unwrap().len(),
        0,
        "the answered question has hits"
    );

    // The manifest reconstructs the denominator.
    let manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(outcome.run_dir.join("manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["questions"], serde_json::json!(3));
    assert_eq!(manifest["suite"], serde_json::json!("fixture"));
    assert_eq!(manifest["db_hash"].as_str().unwrap().len(), 64);
    // db_hash is the SHA-256 of the database file itself, hashed once.
    let expected = {
        let bytes = std::fs::read(&db).unwrap();
        let digest = sha2::Sha256::digest(&bytes);
        devdocs_eval::suite::hex_digest(&digest)
    };
    assert_eq!(manifest["db_hash"], serde_json::json!(expected));
}

#[test]
fn the_artifacts_name_the_corpus_and_the_host() {
    let (_dir, _db, outcome) = run_fixture();

    // One corpus row per distinct source: the llms_txt carrier without a
    // commit sha and the git row with one (docs/implementation/14 §Run
    // artifacts, docs/implementation/06 §Schema).
    let results: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(outcome.run_dir.join("results.json")).unwrap(),
    )
    .unwrap();
    let corpus = results["corpus"].as_array().unwrap();
    assert_eq!(corpus.len(), 2, "{corpus:?}");
    let git = corpus
        .iter()
        .find(|entry| entry["kind"] == "git")
        .expect("the git source row");
    assert_eq!(git["library"], serde_json::json!("test-lib"));
    assert_eq!(git["version"], serde_json::json!("1.0.0"));
    assert_eq!(
        git["origin_url"],
        serde_json::json!("https://example.test/test-lib.git")
    );
    assert_eq!(git["commit_sha"], serde_json::json!(common::GIT_SHA));
    let llms = corpus
        .iter()
        .find(|entry| entry["kind"] == "llms_txt")
        .expect("the llms_txt source row");
    assert_eq!(llms["commit_sha"], serde_json::Value::Null);

    // The manifest mirrors the corpus and records the host spec.
    let manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(outcome.run_dir.join("manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["corpus"], results["corpus"]);
    let host = &manifest["host"];
    assert_eq!(host["os"].as_str().unwrap(), std::env::consts::OS);
    assert_eq!(host["arch"].as_str().unwrap(), std::env::consts::ARCH);
    assert!(host["cores"].as_u64().unwrap() > 0);
    assert!(host["cpu"].is_null() || host["cpu"].is_string());
}

#[test]
fn a_run_renders_the_report_and_judges_the_gates() {
    let (_dir, _db, outcome) = run_fixture();

    // The report carries the gate table, the breakdown, and the live-path
    // corpus note.
    let md = std::fs::read_to_string(outcome.run_dir.join("report.md")).unwrap();
    assert!(md.contains("## Gate table"));
    assert!(md.contains("exact_api"));
    assert!(
        md.contains("not recorded"),
        "no sidecar: minutes unrecorded"
    );
    assert!(md.contains("the live hybrid pipeline"));

    // Deterministic gates: hit@5 is 1/2 (the absent ref misses), symbol
    // recall is 1/1, and version correctness is 2/2 (the abstention leaves
    // the denominator; both served top hits are on-pin). The absent ref
    // keeps the table honest: not all PASS.
    let status = |name: &str| {
        outcome
            .gates
            .iter()
            .find(|g| g.gate == name)
            .unwrap()
            .status
    };
    assert_eq!(status("hit@5"), GateStatus::Fail);
    assert_eq!(status("Symbol recall"), GateStatus::Pass);
    assert_eq!(status("Version correctness"), GateStatus::Pass);
    assert_eq!(status("Cost per 1,000 queries"), GateStatus::Pass);
    assert!(!outcome.all_gates_pass);
}

/// The `--baseline-report` path feeds the Retrieval-failures gate: a
/// tracked report recording 1.000 turns the fixture's 1/3 fresh rate into
/// a −67% delta (PASS); an absent report leaves the row INCONCLUSIVE —
/// also a block.
#[test]
fn the_baseline_report_option_judges_the_failure_gate() {
    let dir = tempfile::tempdir().unwrap();
    let (db, suite, runs) = common::fixture(dir.path());
    let report = dir.path().join("tracked-report.md");
    // The fixture fails one of three questions (fresh 1/3), so a baseline
    // of 1.000 puts the run on the relative-delta branch at −67%.
    std::fs::write(
        &report,
        "| Retrieval failures | 1.000 (3/3) | −49% | 2 | PASS |\n",
    )
    .unwrap();
    let outcome = run(&RunOptions {
        suite: suite.display().to_string(),
        db: Some(db.clone()),
        golden_dir: Some(dir.path().join("golden")),
        runs_dir: Some(runs.clone()),
        devdocs_bin: Some(common::devdocs_bin()),
        config: None,
        baseline_report: Some(report.clone()),
    })
    .unwrap();
    let status = |name: &str, o: &devdocs_eval::run::RunOutcome| {
        o.gates.iter().find(|g| g.gate == name).unwrap().status
    };
    assert_eq!(status("Retrieval failures", &outcome), GateStatus::Pass);

    // The same suite without a readable baseline report: INCONCLUSIVE.
    let missing = dir.path().join("absent").join("report.md");
    let outcome = run(&RunOptions {
        suite: suite.display().to_string(),
        db: Some(db),
        golden_dir: Some(dir.path().join("golden")),
        runs_dir: Some(runs),
        devdocs_bin: Some(common::devdocs_bin()),
        config: None,
        baseline_report: Some(missing),
    })
    .unwrap();
    assert_eq!(
        status("Retrieval failures", &outcome),
        GateStatus::Inconclusive
    );
}

/// With no operator `--config`, the run dir holds the empty defaults
/// file every spawned child loaded (the child cannot fall back to
/// project discovery through its inherited cwd).
#[test]
fn a_run_without_a_config_writes_a_defaults_file_for_the_child() {
    let (_dir, _db, outcome) = run_fixture();
    let defaults = outcome.run_dir.join("child-defaults.toml");
    assert!(defaults.is_file(), "{}", defaults.display());
    assert_eq!(std::fs::read(&defaults).unwrap(), b"");
}

/// A stub `devdocs` that appends the value of every `--config` argument
/// to a log file and exits 0.
#[cfg(unix)]
fn config_recording_bin(dir: &std::path::Path, log: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("devdocs-config-recorder.sh");
    std::fs::write(
        &bin,
        format!(
            "#!/bin/sh\nwhile [ $# -gt 0 ] && [ \"$1\" != \"--config\" ]; do shift; done\n\
             printf '%s\\n' \"$2\" >> {}\n",
            sh_quote(log)
        ),
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

/// The config recorder's log redirection survives a quote in the log
/// path: the script POSIX-escapes the interpolated path, so `/bin/sh`
/// reads it back as one literal word (`$` and backticks included).
#[cfg(unix)]
#[test]
fn the_config_recorder_escapes_the_log_path() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("o'brien config log");
    config_recording_bin(dir.path(), &log);
    let script = std::fs::read_to_string(dir.path().join("devdocs-config-recorder.sh")).unwrap();
    assert!(script.contains(&sh_quote(&log)), "{script}");
}

/// With an operator `--config`, the run dir holds the snapshot the run
/// measured with: every spawned child — the warmup and one call per
/// question — received the run-dir `child-config.toml`, not the
/// operator's original path, so a mid-run edit of the original cannot
/// reach a timed child.
#[cfg(unix)]
#[test]
fn a_run_with_a_config_snapshots_it_and_every_child_loads_the_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let (db, suite, runs) = common::fixture(dir.path());
    let config = dir.path().join("corpus.toml");
    std::fs::write(&config, "[search]\nlimit_default = 3\n").unwrap();
    let log = dir.path().join("config-log");
    let outcome = run(&RunOptions {
        suite: suite.display().to_string(),
        db: Some(db),
        golden_dir: Some(dir.path().join("golden")),
        runs_dir: Some(runs),
        devdocs_bin: Some(config_recording_bin(dir.path(), &log)),
        config: Some(config.clone()),
        baseline_report: None,
    })
    .unwrap();

    // The snapshot lands in the run dir with the operator's bytes.
    let snapshot = outcome.run_dir.join("child-config.toml");
    assert!(snapshot.is_file(), "{}", snapshot.display());
    assert_eq!(
        std::fs::read(&snapshot).unwrap(),
        std::fs::read(&config).unwrap()
    );

    // Every spawned call received the snapshot path, never the original.
    let calls = std::fs::read_to_string(&log).unwrap();
    assert_eq!(calls.lines().count(), 4, "warmup + one per question");
    for line in calls.lines() {
        assert_eq!(std::path::Path::new(line), snapshot, "{line}");
        assert_ne!(std::path::Path::new(line), config, "{line}");
    }
}

#[test]
fn an_invalid_suite_is_input_error_exit_one() {
    let dir = tempfile::tempdir().unwrap();
    let suite_path = dir.path().join("bad.jsonl");
    std::fs::write(
        &suite_path,
        r#"{"id":"x","library":"next.js","version":"^1.0","task_type":"exact_api","question":"q","expect_refs":["docs://next.js/v1.0/proxy"],"grader":"ref_match","notes":"n"}"#,
    )
    .unwrap();
    let (db, _suite, runs) = common::fixture(dir.path());
    let outcome = run(&RunOptions {
        suite: suite_path.display().to_string(),
        db: Some(db),
        golden_dir: Some(dir.path().join("golden")),
        runs_dir: Some(runs),
        devdocs_bin: Some(common::devdocs_bin()),
        config: None,
        baseline_report: None,
    });
    let err = outcome.unwrap_err();
    assert_eq!(err.exit_code(), 1);
    assert!(err.to_string().contains("not an exact pin"), "{err}");
}

#[test]
fn a_manual_grader_suite_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let suite_path = dir.path().join("manual.jsonl");
    std::fs::write(
        &suite_path,
        r#"{"id":"m","library":"next.js","version":"16.2.9","task_type":"agent_task","question":"q","expect_refs":["docs://next.js/v16.2.9/proxy"],"grader":"manual","notes":"n"}"#,
    )
    .unwrap();
    let (db, _suite, runs) = common::fixture(dir.path());
    let outcome = run(&RunOptions {
        suite: suite_path.display().to_string(),
        db: Some(db),
        golden_dir: Some(dir.path().join("golden")),
        runs_dir: Some(runs),
        devdocs_bin: Some(common::devdocs_bin()),
        config: None,
        baseline_report: None,
    });
    let err = outcome.unwrap_err();
    assert_eq!(err.exit_code(), 1);
    assert!(err.to_string().contains("manual grader"), "{err}");
}

/// A stub `devdocs` that exits 1 immediately, standing in for a failing
/// CLI build.
#[cfg(unix)]
fn failing_bin(dir: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("devdocs-stub.sh");
    std::fs::write(&bin, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

#[cfg(unix)]
#[test]
fn a_failing_subprocess_call_fails_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let (db, suite, runs) = common::fixture(dir.path());
    let outcome = run(&RunOptions {
        suite: suite.display().to_string(),
        db: Some(db),
        golden_dir: Some(dir.path().join("golden")),
        runs_dir: Some(runs),
        devdocs_bin: Some(failing_bin(dir.path())),
        config: None,
        baseline_report: None,
    });
    let err = outcome.unwrap_err();
    assert_eq!(err.exit_code(), 3, "{err}");
    assert!(err.to_string().contains("exited 1"), "{err}");
}

#[test]
fn a_second_run_of_one_suite_gets_its_own_directory() {
    let dir = tempfile::tempdir().unwrap();
    let (db, suite, _runs) = common::fixture(dir.path());
    let options = |db: std::path::PathBuf| RunOptions {
        suite: suite.display().to_string(),
        db: Some(db),
        golden_dir: Some(dir.path().join("golden")),
        runs_dir: Some(dir.path().join("runs")),
        devdocs_bin: Some(common::devdocs_bin()),
        config: None,
        baseline_report: None,
    };
    let first = run(&options(db.clone())).unwrap();
    let second = run(&options(db)).unwrap();
    assert_ne!(first.run_dir, second.run_dir, "runs never share a dir");
    assert!(
        second.run_dir.to_string_lossy().ends_with("-2"),
        "the dedup suffix advances: {}",
        second.run_dir.display()
    );
}

#[test]
fn a_suite_resolves_by_name_from_the_golden_dir() {
    let dir = tempfile::tempdir().unwrap();
    let (db, _suite, runs) = common::fixture(dir.path());
    std::fs::create_dir_all(dir.path().join("golden")).unwrap();
    std::fs::copy(
        dir.path().join("fixture.jsonl"),
        dir.path().join("golden").join("fixture.jsonl"),
    )
    .unwrap();
    let outcome = run(&RunOptions {
        suite: "fixture".to_owned(),
        db: Some(db),
        golden_dir: Some(dir.path().join("golden")),
        runs_dir: Some(runs),
        devdocs_bin: Some(common::devdocs_bin()),
        config: None,
        baseline_report: None,
    })
    .unwrap();
    assert_eq!(outcome.metrics.failure_rate.total, 3);
}

#[test]
fn a_direct_suite_path_without_the_jsonl_suffix_keeps_its_stem() {
    let dir = tempfile::tempdir().unwrap();
    let (db, suite, runs) = common::fixture(dir.path());
    let renamed = dir.path().join("fixture.suite");
    std::fs::rename(&suite, &renamed).unwrap();
    let outcome = run(&RunOptions {
        suite: renamed.display().to_string(),
        db: Some(db),
        golden_dir: Some(dir.path().join("golden")),
        runs_dir: Some(runs),
        devdocs_bin: Some(common::devdocs_bin()),
        config: None,
        baseline_report: None,
    })
    .unwrap();
    // The manifest names the suite after the file stem.
    let manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(outcome.run_dir.join("manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["suite"], serde_json::json!("fixture"));
}

#[test]
fn a_baseline_record_reaches_the_manifest_and_the_report() {
    let dir = tempfile::tempdir().unwrap();
    let (db, _suite, runs) = common::fixture(dir.path());
    std::fs::create_dir_all(dir.path().join("golden")).unwrap();
    std::fs::copy(
        dir.path().join("fixture.jsonl"),
        dir.path().join("golden").join("fixture.jsonl"),
    )
    .unwrap();
    std::fs::create_dir_all(dir.path().join("baseline")).unwrap();
    std::fs::write(
        dir.path().join("baseline").join("phase0.json"),
        r#"{"recorded":"2026-11-01","workflow":"hosted docs MCP","schema_rent":{"band_tokens_per_tool":[550,1400],"source":"s","notes":"n"},"per_query_cost":{"hosted_api_usd_per_1000_queries":1.66,"raw_mcp_usd_per_1000_queries":3.66,"assumptions":"a","source":"s"}}"#,
    )
    .unwrap();
    let outcome = run(&RunOptions {
        suite: "fixture".to_owned(),
        db: Some(db),
        golden_dir: Some(dir.path().join("golden")),
        runs_dir: Some(runs),
        devdocs_bin: Some(common::devdocs_bin()),
        config: None,
        baseline_report: None,
    })
    .unwrap();
    let manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(outcome.run_dir.join("manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        manifest["baseline_hash"].as_str().unwrap().len(),
        64,
        "the manifest carries the baseline digest"
    );
    let md = std::fs::read_to_string(outcome.run_dir.join("report.md")).unwrap();
    assert!(md.contains("## Phase 0 baseline"), "{md}");
    assert!(md.contains("hosted docs MCP"), "{md}");
    assert!(md.contains("Re-run the probe quarterly"), "{md}");
}
