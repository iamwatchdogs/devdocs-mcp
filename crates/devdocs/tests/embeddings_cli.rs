//! Offline regression tests for the `embeddings` runtime initialization
//! check across CLI commands (`search`, `add`).

#![cfg(feature = "embeddings")]
// Tests use unwrap/expect for setup and asserts; a panic fails the test (tracked in #87).
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{Env, output};
use serde_json::Value;

fn isolated_cmd(env: &Env) -> assert_cmd::Command {
    let original = env.std_cmd(&[]);
    let source = std::path::Path::new(env!("CARGO_BIN_EXE_devdocs"));
    let copy = env.root.join(source.file_name().expect("binary file name"));
    std::fs::copy(source, &copy).expect("copy binary");
    let mut cmd = std::process::Command::new(copy);
    cmd.current_dir(&env.root);
    for (key, value) in original.get_envs() {
        if let Some(value) = value {
            cmd.env(key, value);
        } else {
            cmd.env_remove(key);
        }
    }
    assert_cmd::Command::from_std(cmd)
}

fn parse_error_code(stderr: &str) -> String {
    let envelope: Value = serde_json::from_str(stderr.trim()).expect("stderr is JSON");
    envelope["error"]
        .as_str()
        .expect("error code string")
        .to_owned()
}

#[test]
fn search_with_embeddings_enabled_and_missing_ort_exits_three() {
    let mut env = Env::new();
    env.set("DEVDOCS_INDEX_EMBEDDINGS", "true");
    let mut cmd = isolated_cmd(&env);
    cmd.env_remove("ORT_DYLIB_PATH");

    let (code, stdout, stderr) = output(cmd, &["search", "test", "--json"]);
    assert_eq!(code, 3, "stdout: {stdout} stderr: {stderr}");
    assert!(stdout.trim().is_empty(), "stdout: {stdout}");
    assert_eq!(parse_error_code(&stderr), "UPSTREAM_ERROR");
}

#[test]
fn search_with_embeddings_enabled_and_invalid_ort_file_exits_three() {
    let mut env = Env::new();
    let bogus = env.root.join("bogus-ort.dylib");
    std::fs::write(&bogus, b"not a shared library").expect("write bogus file");
    env.set("DEVDOCS_INDEX_EMBEDDINGS", "true");
    env.set("ORT_DYLIB_PATH", bogus.to_str().expect("bogus path"));

    let (code, stdout, stderr) = output(env.cmd(), &["search", "test", "--json"]);
    assert_eq!(code, 3, "stdout: {stdout} stderr: {stderr}");
    assert!(stdout.trim().is_empty(), "stdout: {stdout}");
    assert_eq!(parse_error_code(&stderr), "UPSTREAM_ERROR");
}

#[test]
fn search_with_embeddings_enabled_and_empty_ort_override_exits_three() {
    let mut env = Env::new();
    env.set("DEVDOCS_INDEX_EMBEDDINGS", "true");
    env.set("ORT_DYLIB_PATH", "");

    let (code, stdout, stderr) = output(isolated_cmd(&env), &["search", "test", "--json"]);
    assert_eq!(code, 3, "stdout: {stdout} stderr: {stderr}");
    assert!(stdout.trim().is_empty(), "stdout: {stdout}");
    assert_eq!(parse_error_code(&stderr), "UPSTREAM_ERROR");
}

#[test]
fn add_with_embeddings_enabled_and_missing_ort_fails_before_network() {
    let mut env = Env::new();
    let config = env.root.join("devdocs.toml");
    std::fs::write(
        &config,
        concat!(
            "[sources.demo]\n",
            "kind = \"llms_txt\"\n",
            "url = \"https://example.com/llms.txt\"\n",
            "license = \"MIT\"\n"
        ),
    )
    .expect("write config");
    let db = env.root.join("data/docs.db");
    env.set("DEVDOCS_INDEX_EMBEDDINGS", "true");
    let mut cmd = isolated_cmd(&env);
    cmd.env_remove("ORT_DYLIB_PATH");

    let (code, stdout, stderr) = output(
        cmd,
        &[
            "add",
            "https://example.com/llms.txt",
            "--json",
            "--config",
            config.to_str().expect("config path"),
            "--db",
            db.to_str().expect("db path"),
        ],
    );
    assert_eq!(code, 3, "stdout: {stdout} stderr: {stderr}");
    assert!(stdout.trim().is_empty(), "stdout: {stdout}");
    assert_eq!(parse_error_code(&stderr), "UPSTREAM_ERROR");
    assert!(stderr.contains("ONNX Runtime"), "stderr: {stderr}");
}

#[test]
fn add_with_missing_runtime_withdraws_denied_sources_before_refusing() {
    for kind in ["llms_txt", "git"] {
        let (mut env, config) = common::indexed_env_at_index();
        let config_path = config.to_str().expect("config path");
        let (code, _, stderr) = output(
            env.cmd(),
            &[
                "source",
                "deny",
                "acme",
                "--note",
                "test",
                "--operator",
                "test",
                "--config",
                config_path,
            ],
        );
        assert_eq!(code, 0, "stderr: {stderr}");
        env.set("DEVDOCS_INDEX_EMBEDDINGS", "true");
        let mut cmd = isolated_cmd(&env);
        cmd.env_remove("ORT_DYLIB_PATH");
        let (code, _, stderr) = output(
            cmd,
            &[
                "add",
                "https://docs.acme.test/llms.txt",
                "--kind",
                kind,
                "--version",
                "1",
                "--json",
                "--config",
                config_path,
            ],
        );
        assert_eq!(code, 3, "stderr: {stderr}");
        assert_eq!(parse_error_code(&stderr), "FETCH_BLOCKED");
        let conn = rusqlite::Connection::open(env.root.join("data/docs.db")).expect("database");
        let active: i64 = conn
            .query_row(
                "SELECT count(*) FROM sources WHERE library = 'acme' AND active = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(active, 0, "kind: {kind}");
    }
}

#[test]
fn search_with_embeddings_disabled_ignores_missing_ort() {
    let mut env = Env::new();
    env.set("DEVDOCS_INDEX_EMBEDDINGS", "false");
    let mut cmd = env.cmd();
    cmd.env_remove("ORT_DYLIB_PATH");

    let (code, stdout, stderr) = output(
        cmd,
        &["search", "test", "--library", "missing-pkg", "--json"],
    );
    assert_eq!(code, 2, "stdout: {stdout} stderr: {stderr}");
    assert!(stdout.trim().is_empty(), "stdout: {stdout}");
    assert_eq!(parse_error_code(&stderr), "PKG_NOT_INDEXED");
}
