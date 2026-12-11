//! `kind: wasm` on the local runtime, through the real binary.
#![cfg(unix)]

use std::path::Path;
use std::process::{Command, Output};

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn run(dir: &Path, yaml: &str, env: &[(&str, &str)]) -> Output {
    let f = dir.join("flow.yaml");
    std::fs::write(&f, yaml).unwrap();
    let mut c = Command::new(env!("CARGO_BIN_EXE_noetl"));
    c.arg("run").arg(&f).args(["-r", "local", "--json"]).env("HOME", dir);
    for (k, v) in env {
        c.env(k, v);
    }
    c.output().unwrap()
}

fn flow(tool: &str) -> String {
    format!(
        "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: flow\nworkload:\n  who: wasm\nworkflow:\n  - step: start\n    tool: {tool}\n    next: [ {{ step: show }} ]\n  - step: show\n    tool: {{ kind: shell, cmds: [ \"echo got={{{{ start.greeting }}}}\" ] }}\n"
    )
}

#[test]
fn echo_module_returns_its_rendered_input() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("echo.wat"), noetl_wasm_host::ECHO_PLUGIN_WAT).unwrap();
    let o = run(
        dir.path(),
        &flow("{ kind: wasm, module: echo.wat, input: { greeting: \"hi {{ workload.who }}\" } }"),
        &[],
    );
    assert!(o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("got=hi wasm"), "{}", text(&o));
}

#[test]
fn an_ungranted_import_fails_to_instantiate() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("fs.wat"),
        r#"(module
  (import "wasi_snapshot_preview1" "fd_write" (func (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (func (export "alloc") (param i32) (result i32) (i32.const 1024))
  (func (export "run") (param i32 i32) (result i64) (i64.const 0)))"#,
    )
    .unwrap();
    let o = run(dir.path(), &flow("{ kind: wasm, module: fs.wat }"), &[]);
    assert!(!o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("instantiate"), "{}", text(&o));
}

#[test]
fn a_spinning_module_is_stopped_by_fuel() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("spin.wat"),
        r#"(module
  (memory (export "memory") 1)
  (func (export "alloc") (param i32) (result i32) (i32.const 1024))
  (func (export "run") (param i32 i32) (result i64) (loop $l (br $l)) (i64.const 0)))"#,
    )
    .unwrap();
    let o = run(
        dir.path(),
        &flow("{ kind: wasm, module: spin.wat }"),
        &[("NOETL_WASM_FUEL", "1000000")],
    );
    assert!(!o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("NOETL_WASM_FUEL"), "{}", text(&o));
}

#[test]
fn a_plugin_reference_needs_the_distributed_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let o = run(
        dir.path(),
        &flow("{ kind: wasm, plugin: { path: system/x, version: 1 } }"),
        &[],
    );
    assert!(!o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("--runtime distributed"), "{}", text(&o));
}

#[test]
fn a_missing_export_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("echo.wat"), noetl_wasm_host::ECHO_PLUGIN_WAT).unwrap();
    let o = run(dir.path(), &flow("{ kind: wasm, module: echo.wat, entry: nope }"), &[]);
    assert!(!o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("nope"), "{}", text(&o));
}

#[test]
fn denied_capability_calls_return_status_3() {
    // Calls noetl.result_put and returns its status as a one-byte string digit.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("put.wat"),
        r#"(module
  (import "noetl" "result_put" (func $put (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 16) "k")
  (func (export "alloc") (param i32) (result i32) (i32.const 1024))
  (func (export "run") (param i32 i32) (result i64)
    (i32.store8 (i32.const 64)
      (i32.add (i32.const 48) (call $put (i32.const 16) (i32.const 1) (i32.const 16) (i32.const 1))))
    (i64.or (i64.shl (i64.const 64) (i64.const 32)) (i64.const 1))))"#,
    )
    .unwrap();
    let yaml = "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: flow\nworkflow:\n  - step: start\n    tool: { kind: wasm, module: put.wat }\n";
    let o = run(dir.path(), yaml, &[]);
    assert!(o.status.success(), "{}", text(&o));
    // CAP_ERR_DENIED is 3; the module returns it as the digit "3".
    assert!(text(&o).contains("\"start\": \"3\""), "{}", text(&o));
}

#[test]
fn module_and_plugin_together_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let o = run(
        dir.path(),
        &flow("{ kind: wasm, module: x.wasm, plugin: { path: system/x, version: 1 } }"),
        &[],
    );
    assert!(!o.status.success() && text(&o).contains("not both"), "{}", text(&o));
}

#[test]
fn a_missing_module_file_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let o = run(dir.path(), &flow("{ kind: wasm, module: nope.wasm }"), &[]);
    assert!(!o.status.success() && text(&o).contains("nope.wasm"), "{}", text(&o));
}

#[test]
fn compile_refuses_a_wasm_step() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("echo.wat"), noetl_wasm_host::ECHO_PLUGIN_WAT).unwrap();
    let f = dir.path().join("flow.yaml");
    std::fs::write(&f, flow("{ kind: wasm, module: echo.wat }")).unwrap();
    let o = Command::new(env!("CARGO_BIN_EXE_noetl"))
        .arg("compile")
        .arg(&f)
        .arg("-o")
        .arg(dir.path().join("flow.noetl"))
        .arg("-q")
        .env("HOME", dir.path())
        .output()
        .unwrap();
    assert!(!o.status.success(), "{}", text(&o));
    assert!(
        text(&o).contains("kind: wasm in a bundle is not supported"),
        "{}",
        text(&o)
    );
    assert!(!dir.path().join("flow.noetl").exists());
}
