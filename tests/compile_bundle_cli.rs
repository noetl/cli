//! `noetl compile`, `noetl bundle inspect` and `noetl bundle verify` through
//! the real binary.
#![cfg(unix)]

use std::path::Path;
use std::process::Command;

fn noetl(home: &Path, cwd: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_noetl"))
        .args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .env_remove("NOETL_LOCAL_STRICT")
        .output()
        .expect("run noetl")
}

const MAIN: &str = "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: hello\n  version: 1.2.0\nworkflow:\n  - step: start\n    next:\n      - step: call\n  - step: call\n    tool:\n      kind: playbook\n      path: lib/child.yaml\n";
const CHILD: &str = "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: child\nworkflow:\n  - step: start\n    tool:\n      kind: shell\n      command: echo hi\n";

#[test]
fn compile_inspect_and_verify() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("lib")).unwrap();
    std::fs::write(dir.path().join("main.yaml"), MAIN).unwrap();
    std::fs::write(dir.path().join("lib/child.yaml"), CHILD).unwrap();

    let out = noetl(home.path(), dir.path(), &["compile", "main.yaml"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let bundle = dir.path().join("hello-1.2.0.noetl");
    let first = std::fs::read(&bundle).unwrap();

    let out = noetl(
        home.path(),
        dir.path(),
        &["compile", "main.yaml", "-o", "again.noetl", "-q"],
    );
    assert!(out.status.success());
    assert!(out.stdout.is_empty());
    assert_eq!(
        first,
        std::fs::read(dir.path().join("again.noetl")).unwrap(),
        "deterministic"
    );

    let out = noetl(
        home.path(),
        dir.path(),
        &["bundle", "inspect", "--json", "hello-1.2.0.noetl"],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["manifest"]["entry"], "src/main.yaml");
    assert_eq!(v["manifest"]["playbooks"].as_array().unwrap().len(), 2);
    assert_eq!(v["id"].as_str().unwrap().len(), 64);

    let out = noetl(home.path(), dir.path(), &["bundle", "verify", "hello-1.2.0.noetl"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("OK hello@1.2.0"));

    // One flipped byte in a member is caught.
    let mut bad = first.clone();
    let at = bad.windows(4).position(|w| w == b"echo").unwrap();
    bad[at] = b'E';
    std::fs::write(dir.path().join("bad.noetl"), bad).unwrap();
    let out = noetl(home.path(), dir.path(), &["bundle", "verify", "bad.noetl"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("does not match"));
}
