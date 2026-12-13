//! A failed `kind: shell` step on the local runtime (noetl/cli#185): the error
//! carries the process's captured stderr / stdout, not just the exit code, and
//! a registered secret in that output is masked.

use std::path::{Path, PathBuf};
use std::process::Command;

fn noetl_bin(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_noetl"));
    cmd.args(args)
        .current_dir(dir)
        .env("HOME", dir)
        .env("NOETL_LOCAL_DIR", dir.join("local"))
        .env("NOETL_CREDENTIALS_DIR", dir.join("creds"))
        .env_remove("NOETL_LOCAL_STRICT")
        .env_remove("RUST_LOG");
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().expect("noetl binary runs")
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("noetl-sh-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Run a one-step playbook whose shell `command` is `command`; it must fail.
/// Returns stdout + stderr.
fn run_failing(name: &str, command: &str, env: &[(&str, &str)]) -> String {
    let dir = scratch(name);
    let file = dir.join("p.yaml");
    let yaml = format!(
        "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: {{ name: shell_err }}\nworkflow:\n  - step: start\n    \
         tool:\n      kind: shell\n      command: '{command}'\n"
    );
    std::fs::write(&file, yaml).unwrap();
    let out = noetl_bin(&dir, &["run", "-r", "local", "--json", file.to_str().unwrap()], env);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success(), "the step must fail:\n{stdout}\n{stderr}");
    std::fs::remove_dir_all(&dir).ok();
    format!("{stdout}\n{stderr}")
}

/// noetl/cli#133: a successful step's stderr is not dropped either; the step
/// result is the worker's `{exit_code, stdout, stderr}`, both streams as
/// captured (not trimmed).
#[test]
fn stderr_of_a_successful_step_is_in_the_result() {
    let dir = scratch("ok-stderr");
    let file = dir.join("p.yaml");
    let yaml = "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: { name: shell_ok }\nworkflow:\n  \
                - step: start\n    tool:\n      kind: shell\n      \
                command: 'echo out-29; echo warn-from-stderr-31 >&2'\n";
    std::fs::write(&file, yaml).unwrap();
    let out = noetl_bin(&dir, &["run", "-r", "local", "--json", file.to_str().unwrap()], &[]);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "the step must succeed:\n{stdout}\n{stderr}");
    std::fs::remove_dir_all(&dir).ok();
    let envelope: serde_json::Value = serde_json::from_str(&stdout).expect("one JSON envelope");
    let text = envelope["step_results"]["start"].as_str().expect("a stored result");
    let result: serde_json::Value = serde_json::from_str(text).expect("a JSON shell result");
    assert_eq!(
        result,
        serde_json::json!({"exit_code": 0, "stdout": "out-29\n", "stderr": "warn-from-stderr-31\n"})
    );
}

#[test]
fn stderr_of_a_failed_step_is_in_the_error() {
    let out = run_failing("stderr", "echo boom-from-stderr-17 >&2; exit 1", &[]);
    assert!(out.contains("Command failed with exit code: 1"), "{out}");
    assert!(out.contains("boom-from-stderr-17"), "{out}");
}

#[test]
fn stdout_of_a_failed_step_is_in_the_error() {
    let out = run_failing("stdout", "echo only-on-stdout-23; exit 1", &[]);
    assert!(out.contains("Command failed with exit code: 1"), "{out}");
    assert!(out.contains("only-on-stdout-23"), "{out}");
}

/// A value resolved from the local credential store (here through
/// `{{ keychain.<alias> }}`) is registered with the scrubber, so the failed
/// step's output shows the mask, never the secret.
#[test]
fn a_secret_in_the_output_is_masked() {
    let secret = "shell-out-secret-6e02b9";
    let out = run_failing(
        "secret",
        "echo \"leak={{ keychain.shellsec }}\" >&2; exit 1",
        &[("NOETL_CREDENTIAL_SHELLSEC", secret)],
    );
    assert!(out.contains("Command failed with exit code: 1"), "{out}");
    assert!(out.contains("leak=[REDACTED]"), "{out}");
    assert!(!out.contains(secret), "secret leaked:\n{out}");
}
