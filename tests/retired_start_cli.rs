//! `noetl server start` / `noetl worker start` through the real binary.
//!
//! Runs the built `noetl` with an isolated HOME (a tempdir) holding a
//! deliberately malformed `~/.noetl/config.yaml`: the retired-`start` message
//! must still win (the config must not be loaded first), the exit status must
//! be non-zero, and nothing may be written under HOME.
#![cfg(unix)]

use std::path::Path;
use std::process::Command;

fn run_noetl(home: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_noetl"))
        .args(args)
        .env("HOME", home)
        .env_remove("NOETL_HOST")
        .env_remove("NOETL_PORT")
        .env_remove("NOETL_SERVER_URL")
        .output()
        .expect("run noetl")
}

fn home_with_malformed_config() -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    let dot = home.path().join(".noetl");
    std::fs::create_dir_all(&dot).unwrap();
    std::fs::write(dot.join("config.yaml"), "contexts: [this is: not: valid yaml\n").unwrap();
    home
}

fn snapshot(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = walk(dir)
        .into_iter()
        .map(|p| p.strip_prefix(dir).unwrap().display().to_string())
        .collect();
    out.sort();
    out
}

fn walk(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(walk(&path));
        }
        out.push(path);
    }
    out
}

/// Control: the malformed config really does break commands that load it, so
/// the `start` tests below exercise the masking scenario.
#[test]
fn the_malformed_config_breaks_config_loading_commands() {
    let home = home_with_malformed_config();
    let out = run_noetl(home.path(), &["context", "list"]);
    assert!(
        !out.status.success(),
        "expected a config parse failure; stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn server_start_fails_with_the_retirement_message_despite_a_bad_config() {
    let home = home_with_malformed_config();
    let before = snapshot(home.path());

    let out = run_noetl(home.path(), &["server", "start", "--init-db", "--port", "9999"]);
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert_eq!(out.status.code(), Some(1), "stderr: {stderr}");
    assert!(stderr.contains("`noetl server start` was removed"), "{stderr}");
    assert!(stderr.contains("noetl-control-plane"), "{stderr}");
    assert!(stderr.contains("/api/db/init"), "{stderr}");
    assert!(
        !stderr.contains("config.yaml"),
        "the config error must not mask it: {stderr}"
    );
    assert_eq!(snapshot(home.path()), before, "nothing may be written under HOME");
}

#[test]
fn worker_start_fails_with_the_retirement_message_despite_a_bad_config() {
    let home = home_with_malformed_config();
    let before = snapshot(home.path());

    let out = run_noetl(home.path(), &["worker", "start", "--max-workers", "4"]);
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert_eq!(out.status.code(), Some(1), "stderr: {stderr}");
    assert!(stderr.contains("`noetl worker start` was removed"), "{stderr}");
    assert!(stderr.contains("noetl-worker"), "{stderr}");
    assert!(!stderr.contains("python -m"), "{stderr}");
    assert_eq!(snapshot(home.path()), before, "nothing may be written under HOME");
}

#[test]
fn server_stop_without_a_pid_file_succeeds_despite_a_bad_config() {
    let home = home_with_malformed_config();
    let out = run_noetl(home.path(), &["server", "stop", "--force"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout.contains("No running NoETL server found"), "{stdout}");
}
