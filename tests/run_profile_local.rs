//! `noetl run --profile`: the phase table on stderr, stdout unchanged.

use std::process::Command;

const PLAYBOOK: &str = r#"apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: profile_probe, path: tests/profile_probe }
workload: { who: world }
workflow:
  - step: start
    tool: { kind: noop, message: "hello {{ workload.who }}" }
    next:
      - step: end
        when: "{{ workload.who }} == 'world'"
  - step: end
    tool: { kind: noop, message: "done" }
"#;

fn run(args: &[&str], env: &[(&str, &str)]) -> std::process::Output {
    let dir = tempfile::tempdir().unwrap();
    let pb = dir.path().join("pb.yaml");
    std::fs::write(&pb, PLAYBOOK).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_noetl"));
    cmd.env("HOME", dir.path()).env_remove("NOETL_PROFILE");
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.arg("run").arg(&pb).args(["--runtime", "local"]).args(args);
    cmd.output().unwrap()
}

#[test]
fn profile_prints_the_phase_table_on_stderr_and_keeps_stdout_json() {
    let out = run(&["--profile", "--json"], &[]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stderr = String::from_utf8_lossy(&out.stderr);
    for label in [
        "profile:",
        "read",
        "parse + validate",
        "render",
        "conditions",
        "tool I/O",
        "runner other",
    ] {
        assert!(stderr.contains(label), "missing {label}: {stderr}");
    }
    let envelope: serde_json::Value = serde_json::from_slice(&out.stdout).expect("stdout is only the JSON envelope");
    assert_eq!(envelope["status"], "ok");
}

#[test]
fn the_env_var_turns_it_on_and_it_is_off_by_default() {
    let on = run(&["--json"], &[("NOETL_PROFILE", "1")]);
    assert!(String::from_utf8_lossy(&on.stderr).contains("profile:"));
    let off = run(&["--json"], &[]);
    assert!(!String::from_utf8_lossy(&off.stderr).contains("profile:"));
    let zero = run(&["--json"], &[("NOETL_PROFILE", "0")]);
    assert!(!String::from_utf8_lossy(&zero.stderr).contains("profile:"));
}
