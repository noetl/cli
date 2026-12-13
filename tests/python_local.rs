//! `kind: python` on the local runtime, with the worker's semantics
//! (noetl-tools 6.4.0 `PythonTool`): the `result` global, a legacy `main()`,
//! `input:` as the alias of `args:`, a top-level `return`, `{stdout, stderr}`
//! when no result is set, a failing script's scrubbed output tail, a timeout
//! that kills what the script started, `env:` / `cwd:`, args templated from
//! an earlier step, and a script loaded from a `file` source.
//!
//! Every test returns early, with a note, when the interpreter
//! (`$PYTHON_PATH`, else `python3`) is not on PATH.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const HEADER: &str = "apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: python_local }
workload: { greeting: hello, factor: 3, rows: [{ id: 7 }, b] }
";

fn have_python() -> bool {
    let python = noetl_executor::tools_bridge::default_python();
    let found = Command::new(&python)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !found {
        eprintln!("skipping: `{python}` is not on PATH");
    }
    found
}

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

/// One playbook run through the binary.
struct Run {
    ok: bool,
    stdout: String,
    stderr: String,
    elapsed: Duration,
}

impl Run {
    fn all(&self) -> String {
        format!("{}\n{}", self.stdout, self.stderr)
    }

    fn assert_ok(&self) {
        assert!(self.ok, "run failed:\n{}", self.all());
    }

    /// A step's result, parsed when it is JSON (a string result is stored as
    /// is).
    fn result(&self, name: &str) -> serde_json::Value {
        let envelope: serde_json::Value = serde_json::from_str(&self.stdout)
            .unwrap_or_else(|e| panic!("not one JSON envelope ({e}):\n{}", self.all()));
        let text = envelope["step_results"][name]
            .as_str()
            .unwrap_or_else(|| panic!("no result for step {name}:\n{}", self.all()))
            .to_string();
        serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text))
    }
}

/// A fresh scratch directory owned by one test (tests run in parallel).
fn scratch(name: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("noetl-python-{}-{}-{}", name, std::process::id(), seq));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("pb")).unwrap();
    dir.canonicalize().unwrap()
}

/// Writes `HEADER` + `body` to `<scratch>/pb/p.yaml` and runs it with
/// `--json` from `<scratch>` (so the CLI's working directory is not the
/// playbook's).
fn run_in(dir: &Path, body: &str, env: &[(&str, &str)]) -> Run {
    let file = dir.join("pb").join("p.yaml");
    std::fs::write(&file, format!("{HEADER}{body}")).unwrap();
    let file = file.to_string_lossy().into_owned();
    let started = Instant::now();
    let out = noetl_bin(dir, &["run", "-r", "local", "--json", &file], env);
    Run {
        ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        elapsed: started.elapsed(),
    }
}

fn run(name: &str, body: &str, env: &[(&str, &str)]) -> Run {
    let dir = scratch(name);
    let run = run_in(&dir, body, env);
    std::fs::remove_dir_all(&dir).ok();
    run
}

#[test]
fn result_global_main_input_alias_and_top_level_return() {
    if !have_python() {
        return;
    }
    let run = run(
        "shapes",
        r#"workflow:
  - step: start
    tool:
      kind: python
      args: { n: "{{ workload.factor }}", who: "{{ workload.greeting }}" }
      code: |
        result = {"double": n * 2, "who": who, "same": input_data["who"]}
    next: [ { step: with_main } ]
  - step: with_main
    tool:
      kind: python
      args: { a: 6, b: 7 }
      code: |
        def main(a, b):
            return {"product": a * b}
    next: [ { step: with_input } ]
  - step: with_input
    tool:
      kind: python
      input: { name: py, tags: [x, y] }
      code: |
        result = {"name": name, "tags": tags, "keys": sorted(input_data)}
    next: [ { step: with_return } ]
  - step: with_return
    tool:
      kind: python
      input: { v: 41 }
      code: |
        # a comment first
        return {"v": input_data["v"] + 1}
"#,
        &[],
    );
    run.assert_ok();
    assert_eq!(
        run.result("start"),
        serde_json::json!({"double": 6, "who": "hello", "same": "hello"})
    );
    assert_eq!(run.result("with_main"), serde_json::json!({"product": 42}));
    assert_eq!(
        run.result("with_input"),
        serde_json::json!({"name": "py", "tags": ["x", "y"], "keys": ["name", "tags"]})
    );
    assert_eq!(run.result("with_return"), serde_json::json!({"v": 42}));
}

#[test]
fn print_only_gives_stdout_and_stderr() {
    if !have_python() {
        return;
    }
    let run = run(
        "printonly",
        r#"workflow:
  - step: start
    tool:
      kind: python
      code: |
        import sys
        print("to stdout")
        sys.stderr.write("to stderr\n")
"#,
        &[],
    );
    run.assert_ok();
    assert_eq!(
        run.result("start"),
        serde_json::json!({"stdout": "to stdout\n", "stderr": "to stderr\n"})
    );
}

/// A nonzero exit fails the step with the output tail, and a secret the
/// script printed (an `env:` value from the credential store) is masked
/// everywhere the run prints.
#[test]
fn nonzero_exit_fails_with_the_scrubbed_tail() {
    if !have_python() {
        return;
    }
    let secret = "py-local-secret-80c3e1";
    let run = run(
        "exit",
        r#"workflow:
  - step: start
    tool:
      kind: python
      env:
        TOKEN: "{{ keychain.pysecret }}"
      code: |
        import os, sys
        print("tok=" + os.environ["TOKEN"])
        sys.stderr.write("failing with " + os.environ["TOKEN"] + "\n")
        sys.exit(3)
"#,
        &[("NOETL_CREDENTIAL_PYSECRET", secret)],
    );
    assert!(!run.ok, "the step must fail:\n{}", run.all());
    let all = run.all();
    assert!(all.contains("Python script exited with code 3"), "{all}");
    assert!(all.contains("failing with [REDACTED]"), "{all}");
    assert!(all.contains("tok=[REDACTED]"), "{all}");
    assert!(!all.contains(secret), "the secret leaked:\n{all}");
}

/// A secret in a successful step's result (and its printed output) is masked
/// in the envelope, like a shell step's.
#[test]
fn secret_in_a_result_is_scrubbed() {
    if !have_python() {
        return;
    }
    let secret = "py-local-result-secret-2f9d";
    let run = run(
        "resultsecret",
        r#"workflow:
  - step: start
    tool:
      kind: python
      env:
        TOKEN: "{{ keychain.pyresult }}"
      code: |
        import os
        print("printed " + os.environ["TOKEN"])
        result = {"tok": os.environ["TOKEN"], "len": len(os.environ["TOKEN"])}
"#,
        &[("NOETL_CREDENTIAL_PYRESULT", secret)],
    );
    run.assert_ok();
    let got = run.result("start");
    assert_eq!(got["tok"], "[REDACTED]", "{got}");
    assert_eq!(got["len"], secret.len(), "{got}");
    assert!(!run.all().contains(secret), "the secret leaked:\n{}", run.all());
}

/// `timeout_seconds` fails the step fast and kills the interpreter's whole
/// process group: a subprocess the script started does not survive.
#[cfg(unix)]
#[test]
fn timeout_kills_a_spawned_grandchild() {
    if !have_python() {
        return;
    }
    let dir = scratch("timeout");
    let pid_file = dir.join("child.pid");
    let body = format!(
        r#"workflow:
  - step: start
    tool:
      kind: python
      timeout_seconds: "{{{{ workload.factor }}}}"
      code: |
        import subprocess, time
        p = subprocess.Popen(["sleep", "60"])
        with open(r"{}", "w") as f:
            f.write(str(p.pid))
        time.sleep(60)
"#,
        pid_file.display()
    );
    let run = run_in(&dir, &body, &[]);
    assert!(!run.ok, "the step must fail:\n{}", run.all());
    assert!(run.elapsed < Duration::from_secs(20), "took {:?}", run.elapsed);
    let all = run.all();
    assert!(
        all.contains("Python script timed out (Execution timed out after 3 seconds)"),
        "{all}"
    );
    let pid = std::fs::read_to_string(&pid_file).expect("pid file");
    let pid = pid.trim().to_string();
    std::fs::remove_dir_all(&dir).ok();
    let alive = || {
        Command::new("kill")
            .args(["-0", pid.as_str()])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    // The killed `sleep` is reparented and reaped; allow for that.
    let deadline = Instant::now() + Duration::from_secs(5);
    while alive() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(!alive(), "the script's child {pid} survived the timeout");
}

/// `env:` values render like the shell `env:` (string values only, as on the
/// worker); a relative `cwd:` resolves against the playbook's directory.
#[test]
fn env_and_cwd_apply() {
    if !have_python() {
        return;
    }
    let dir = scratch("envcwd");
    std::fs::create_dir_all(dir.join("pb").join("work")).unwrap();
    let run = run_in(
        &dir,
        r#"workflow:
  - step: start
    tool:
      kind: python
      cwd: work
      env:
        GREETING: "{{ workload.greeting }}"
        PADDED: " kept "
      code: |
        import os
        result = {
            "env": [os.environ["GREETING"], os.environ["PADDED"]],
            "cwd": os.path.realpath(os.getcwd()),
        }
"#,
        &[],
    );
    let want = dir.join("pb").join("work").canonicalize().unwrap();
    std::fs::remove_dir_all(&dir).ok();
    run.assert_ok();
    let got = run.result("start");
    assert_eq!(got["env"], serde_json::json!(["hello", " kept "]));
    assert_eq!(got["cwd"], serde_json::json!(want.display().to_string()));
}

/// `cwd:` is typed like the server renders it: one that is (or renders)
/// `null` / `None` is no working directory, not `<playbook>/null`.
#[test]
fn null_cwd_is_no_working_directory() {
    if !have_python() {
        return;
    }
    for value in ["\"null\"", "\"None\"", "\"{{ first.d }}\""] {
        let dir = scratch("nullcwd");
        let body = format!(
            "workflow:\n  - step: first\n    tool: {{ kind: python, code: \"result = {{'d': None}}\" }}\n    next: [ \
             {{ step: second }} ]\n  - step: second\n    tool:\n      kind: python\n      cwd: {value}\n      code: \
             \"import os\\nresult = {{'cwd': os.getcwd()}}\"\n"
        );
        let run = run_in(&dir, &body, &[]);
        std::fs::remove_dir_all(&dir).ok();
        run.assert_ok();
        let cwd = run.result("second")["cwd"].as_str().unwrap_or_default().to_string();
        assert!(!cwd.ends_with("null") && !cwd.ends_with("None"), "{value}: {cwd}");
    }
}

/// A `cwd:` that is (or renders) a number or boolean fails the step, as the
/// worker's string `PythonConfig.cwd` refuses it, before the script runs.
#[test]
fn non_string_cwd_is_refused() {
    for value in ["\"7\"", "\"{{ workload.factor }}\"", "\"true\""] {
        let dir = scratch("numcwd");
        std::fs::create_dir_all(dir.join("pb").join("7")).unwrap();
        std::fs::create_dir_all(dir.join("pb").join("3")).unwrap();
        std::fs::create_dir_all(dir.join("pb").join("true")).unwrap();
        let body = format!(
            "workflow:\n  - step: start\n    tool:\n      kind: python\n      cwd: {value}\n      code: \
             \"print('ran-the-script')\"\n"
        );
        let out = run_in(&dir, &body, &[]);
        std::fs::remove_dir_all(&dir).ok();
        assert!(!out.ok, "{value}: {}", out.all());
        assert!(
            out.all().contains("`cwd:` must be a directory path"),
            "{value}: {}",
            out.all()
        );
        assert!(!out.all().contains("ran-the-script"), "{value}: {}", out.all());
    }
}

/// The worker's python `env:` is a string map: a number, literal or rendered
/// from a template, fails the step locally too, before the script runs.
#[test]
fn env_number_fails_like_on_the_worker() {
    for value in ["7", "\"{{ workload.factor }}\"", "true"] {
        let body = format!(
            "workflow:\n  - step: start\n    tool:\n      kind: python\n      env: {{ N: {value} }}\n      code: \
             \"print('ran-the-script')\"\n"
        );
        let out = run("envnum", &body, &[]);
        assert!(!out.ok, "{value}: {}", out.all());
        assert!(out.all().contains("env.N must be a string"), "{value}: {}", out.all());
        assert!(!out.all().contains("ran-the-script"), "{value}: {}", out.all());
    }
}

/// Args templated from an earlier step's result keep their types: a number
/// stays a number, an object or list stays structured.
#[test]
fn args_templated_from_a_previous_step_stay_typed() {
    if !have_python() {
        return;
    }
    let run = run(
        "templated",
        r#"workflow:
  - step: first
    tool:
      kind: python
      code: |
        result = {"n": 5, "items": [1, 2, 3], "meta": {"tag": "t1"}}
    next: [ { step: second } ]
  - step: second
    tool:
      kind: python
      input:
        n: "{{ first.n }}"
        items: "{{ first.items }}"
        whole: "{{ first.result }}"
      code: |
        result = {
            "n_type": type(n).__name__,
            "sum": sum(items),
            "tag": whole["meta"]["tag"],
        }
    next: [ { step: third } ]
  - step: third
    tool:
      kind: shell
      command: 'echo "{{ second.sum }} {{ second.tag }}"'
"#,
        &[],
    );
    run.assert_ok();
    assert_eq!(
        run.result("second"),
        serde_json::json!({"n_type": "int", "sum": 6, "tag": "t1"})
    );
    assert_eq!(run.result("third")["stdout"], "6 t1\n");
}

/// `script: {uri, source: {type: file}}` loads the script with noetl-tools'
/// loader; a relative `uri` resolves against the playbook's directory.
#[test]
fn script_file_source_relative_to_the_playbook() {
    if !have_python() {
        return;
    }
    let dir = scratch("scriptfile");
    std::fs::create_dir_all(dir.join("pb").join("scripts")).unwrap();
    std::fs::write(
        dir.join("pb").join("scripts").join("calc.py"),
        "def main(x):\n    return {'from_file': x * 10}\n",
    )
    .unwrap();
    let run = run_in(
        &dir,
        r#"workflow:
  - step: start
    tool:
      kind: python
      args: { x: 4 }
      script:
        uri: scripts/calc.py
        source: { type: file }
    next: [ { step: inline } ]
  - step: inline
    tool:
      kind: python
      script:
        uri: inline
        source: { type: inline, code: "result = {'inline': True}" }
"#,
        &[],
    );
    std::fs::remove_dir_all(&dir).ok();
    run.assert_ok();
    assert_eq!(run.result("start"), serde_json::json!({"from_file": 40}));
    assert_eq!(run.result("inline"), serde_json::json!({"inline": true}));
}

/// A python source that cannot load is refused before any step runs, and a
/// misspelt `script.source` key is a `local_runtime` warning.
#[test]
fn bad_sources_are_refused_at_load() {
    let dir = scratch("badsrc");
    let missing = run_in(
        &dir,
        r#"workflow:
  - step: start
    tool: { kind: python, script: { source: { type: file } } }
"#,
        &[],
    );
    assert!(!missing.ok, "{}", missing.all());
    assert!(missing.all().contains("requires `script.uri`"), "{}", missing.all());

    let file = dir.join("pb").join("p.yaml");
    let body = "workflow:\n  - step: start\n    tool:\n      kind: python\n      script: { uri: inline, source: { type: inline, code: 'x = 1', endpiont: e } }\n";
    std::fs::write(&file, format!("{HEADER}{body}")).unwrap();
    let file = file.to_string_lossy().into_owned();
    let out = noetl_bin(&dir, &["dsl", "validate", "--runtime", "local", &file], &[]);
    let all = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::remove_dir_all(&dir).ok();
    assert!(all.contains("script.source.endpiont"), "{all}");
}

/// A python tool as a loop body sees the iteration's bindings as globals
/// (and in `input_data`), like the server's `build_iteration_command`, which
/// writes `<iterator>`, `_index` and `_total` into the tool's `args` over
/// any authored key of the same name.
#[test]
fn loop_bindings_are_python_globals() {
    if !have_python() {
        return;
    }
    let run = run(
        "loopargs",
        r#"workflow:
  - step: start
    loop:
      in: "{{ workload.rows }}"
      iterator: row
    tool:
      kind: python
      args: { row: authored, keep: "{{ workload.factor }}" }
      code: |
        result = {"row": row, "i": _index, "n": _total, "keep": keep, "same": input_data["row"]}
"#,
        &[],
    );
    run.assert_ok();
    assert_eq!(
        run.result("start"),
        serde_json::json!([
            {"row": {"id": 7}, "i": 0, "n": 2, "keep": 3, "same": {"id": 7}},
            {"row": "b", "i": 1, "n": 2, "keep": 3, "same": "b"},
        ])
    );
}

/// `script.source.timeout` may be a template, as on the distributed path
/// (the server renders the python config before noetl-tools types it); one
/// that renders to something other than whole seconds fails before the
/// script runs, and a bad literal fails at load.
#[test]
fn templated_source_timeout() {
    if !have_python() {
        return;
    }
    let ok = run(
        "srctimeout",
        r#"workflow:
  - step: start
    tool:
      kind: python
      script:
        uri: inline
        source: { type: inline, code: "result = 'ran'", timeout: "{{ workload.factor }}" }
"#,
        &[],
    );
    ok.assert_ok();
    assert_eq!(ok.result("start"), serde_json::json!("ran"));

    let bad = run(
        "srctimeoutbad",
        r#"workflow:
  - step: start
    tool:
      kind: python
      script:
        uri: inline
        source: { type: inline, code: "print('ran-the-script')", timeout: "{{ workload.greeting }}" }
"#,
        &[],
    );
    assert!(!bad.ok, "{}", bad.all());
    assert!(bad.all().contains("`script.source.timeout:`"), "{}", bad.all());
    assert!(!bad.all().contains("ran-the-script"), "{}", bad.all());

    let literal = run(
        "srctimeoutlit",
        r#"workflow:
  - step: start
    tool:
      kind: python
      script: { uri: inline, source: { type: inline, code: "print('ran-the-script')", timeout: soon } }
"#,
        &[],
    );
    let all = literal.all();
    assert!(!literal.ok, "{all}");
    assert!(all.contains("`script.source.timeout:`"), "{all}");
    assert!(!all.contains("ran-the-script"), "{all}");
}

/// An explicit `python:` that is (or renders) blank or `null` is refused,
/// as on the worker, instead of silently running under `$PYTHON_PATH` /
/// `python3`; only an absent `python:` defaults.
#[test]
fn blank_interpreter_is_refused() {
    if !have_python() {
        return;
    }
    for value in ["\"\"", "\"   \"", "\"null\"", "\"{{ first.py }}\""] {
        let body = format!(
            "workflow:\n  - step: first\n    tool: {{ kind: python, code: \"result = {{'py': ''}}\" }}\n    next: [ {{ \
             step: second }} ]\n  - step: second\n    tool:\n      kind: python\n      python: {value}\n      code: \
             \"print('ran-the-script')\"\n"
        );
        let out = run("blankpy", &body, &[]);
        assert!(!out.ok, "{value}: {}", out.all());
        assert!(out.all().contains("`python:` is blank"), "{value}: {}", out.all());
        assert!(!out.all().contains("ran-the-script"), "{value}: {}", out.all());
    }
}

/// Serves `body` over HTTP on 127.0.0.1 for each of `n` connections; the
/// URL of the server.
fn serve(body: &'static str, n: usize) -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming().take(n) {
            let Ok(mut stream) = stream else { continue };
            let mut buf = Vec::new();
            let mut chunk = [0u8; 1024];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(k) => buf.extend_from_slice(&chunk[..k]),
                }
            }
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    format!("http://{addr}")
}

/// An `http` source whose `endpoint` renders blank is unset, as the server
/// types it, so noetl-tools' loader falls back to `script.uri`.
#[test]
fn http_source_blank_endpoint_falls_back_to_uri() {
    if !have_python() {
        return;
    }
    let url = serve("result = {'fetched': x}\n", 1);
    let body = format!(
        "workflow:\n  - step: first\n    tool: {{ kind: python, code: \"result = {{'ep': ''}}\" }}\n    next: [ {{ step: \
         second }} ]\n  - step: second\n    tool:\n      kind: python\n      args: {{ x: 5 }}\n      script:\n        uri: \
         {url}/s.py\n        source: {{ type: http, endpoint: \"{{{{ first.ep }}}}\", timeout: \"5\" }}\n"
    );
    let no_proxy = [("NO_PROXY", "127.0.0.1"), ("no_proxy", "127.0.0.1")];
    let out = run("blankendpoint", &body, &no_proxy);
    out.assert_ok();
    assert_eq!(out.result("second"), serde_json::json!({"fetched": 5}));
}

/// A literal blank `source.type` is the default `inline` at load and at
/// dispatch, as the server types blank as null before noetl-tools reads it.
#[test]
fn blank_literal_source_type_is_inline() {
    if !have_python() {
        return;
    }
    let run = run(
        "blanktype",
        r#"workflow:
  - step: start
    tool:
      kind: python
      script: { uri: "", source: { type: "", code: "result = 'inline'" } }
"#,
        &[],
    );
    run.assert_ok();
    assert_eq!(run.result("start"), serde_json::json!("inline"));
}

/// `input:` keys and string values keep their surrounding whitespace, as the
/// distributed command renderer passes them (literal and templated).
#[test]
fn args_keep_surrounding_whitespace() {
    if !have_python() {
        return;
    }
    let run = run(
        "argspad",
        r#"workflow:
  - step: start
    tool:
      kind: python
      input:
        lit: "  padded  "
        tpl: " {{ workload.greeting }} "
        " spaced key ": 1
      code: |
        result = {"lit": lit, "tpl": input_data["tpl"], "keys": sorted(input_data)}
"#,
        &[],
    );
    run.assert_ok();
    assert_eq!(
        run.result("start"),
        serde_json::json!({"lit": "  padded  ", "tpl": " hello ", "keys": [" spaced key ", "lit", "tpl"]})
    );
}

/// A templated `uri` does not defer a source error it cannot repair (an
/// unknown literal `source.type`, an inline source without `code`), nor does
/// a templated `source.type` that no type can load: the playbook is refused
/// before any step runs, so the earlier side-effecting step never runs.
#[test]
fn unrepairable_sources_are_refused_despite_templates() {
    let cases = [
        (
            "script: { uri: \"{{ workload.greeting }}\", source: { type: typo } }",
            "`source.type: typo` is unknown",
        ),
        ("script: { uri: \"{{ workload.greeting }}\" }", "has no `code`"),
        (
            "script: { source: { type: \"{{ workload.greeting }}\" } }",
            "is unknown",
        ),
    ];
    for (script, expected) in cases {
        let dir = scratch("unrepairable");
        let body = format!(
            "workflow:\n  - step: first\n    tool: {{ kind: shell, command: \"touch marker\" }}\n    next: [ {{ step: \
             second }} ]\n  - step: second\n    tool: {{ kind: python, {script} }}\n"
        );
        let out = run_in(&dir, &body, &[]);
        let marker = dir.join("pb").join("marker").exists() || dir.join("marker").exists();
        std::fs::remove_dir_all(&dir).ok();
        assert!(!out.ok, "{script}: {}", out.all());
        assert!(out.all().contains(expected), "{script}: {}", out.all());
        assert!(!marker, "{script}: the first step ran before the refusal");
    }
}

/// A quoted literal source location that types as a non-string (`uri: "7"`,
/// `endpoint: "true"`) would fail at dispatch; it is refused when the
/// playbook loads, so the earlier side-effecting step never runs.
#[test]
fn typed_non_string_source_locations_are_refused_at_load() {
    let cases = [
        (
            "script: { uri: \"7\", source: { type: file } }",
            "`script.uri:` must be a string",
        ),
        (
            "script: { uri: \"http://h/s.py\", source: { type: http, endpoint: \"true\" } }",
            "`script.source.endpoint:` must be a string",
        ),
    ];
    for (script, expected) in cases {
        let dir = scratch("typedsrc");
        let body = format!(
            "workflow:\n  - step: first\n    tool: {{ kind: shell, command: \"touch marker\" }}\n    next: [ {{ step: \
             second }} ]\n  - step: second\n    tool: {{ kind: python, {script} }}\n"
        );
        let out = run_in(&dir, &body, &[]);
        let marker = dir.join("pb").join("marker").exists() || dir.join("marker").exists();
        std::fs::remove_dir_all(&dir).ok();
        assert!(!out.ok, "{script}: {}", out.all());
        assert!(out.all().contains(expected), "{script}: {}", out.all());
        assert!(!marker, "{script}: the first step ran before the refusal");
    }
}

/// `code:` is typed like the server types every config string: one that
/// renders blank or `null` (literal or templated) is no code, so the
/// configured `script` source runs instead of an empty script.
#[test]
fn blank_or_null_code_falls_back_to_the_script() {
    if !have_python() {
        return;
    }
    let run = run(
        "blankcode",
        r#"workflow:
  - step: first
    tool: { kind: python, code: "result = {'c': ''}" }
    next: [ { step: literal } ]
  - step: literal
    tool:
      kind: python
      code: "null"
      script: { source: { type: inline, code: "result = 'from script'" } }
    next: [ { step: templated } ]
  - step: templated
    tool:
      kind: python
      code: "{{ first.c }}"
      script: { source: { type: inline, code: "result = 'templated fallback'" } }
"#,
        &[],
    );
    run.assert_ok();
    assert_eq!(run.result("literal"), serde_json::json!("from script"));
    assert_eq!(run.result("templated"), serde_json::json!("templated fallback"));
}

/// A `code:` that types as a number or boolean is refused, as the worker's
/// `PythonConfig` refuses it: a literal one when the playbook loads, a
/// templated one at dispatch.
#[test]
fn non_string_code_is_refused() {
    let dir = scratch("numcode");
    let literal = run_in(
        &dir,
        r#"workflow:
  - step: start
    tool: { kind: python, code: "42" }
"#,
        &[],
    );
    std::fs::remove_dir_all(&dir).ok();
    assert!(!literal.ok, "{}", literal.all());
    assert!(literal.all().contains("`code:` must be a string"), "{}", literal.all());

    if !have_python() {
        return;
    }
    let templated = run(
        "numcodetpl",
        r#"workflow:
  - step: start
    tool: { kind: python, code: "{{ workload.factor }}" }
"#,
        &[],
    );
    assert!(!templated.ok, "{}", templated.all());
    assert!(
        templated.all().contains("`code:` must be a string"),
        "{}",
        templated.all()
    );
}

/// The `script:` strings keep their surrounding whitespace, as the
/// distributed renderer keeps a string that stays a string: a padded `uri`
/// names the padded file, and a padded templated `source.type` is unknown.
#[test]
fn script_strings_keep_surrounding_whitespace() {
    if !have_python() {
        return;
    }
    let dir = scratch("scriptpad");
    std::fs::write(dir.join("pb").join(" calc.py "), "result = 'padded file'\n").unwrap();
    std::fs::write(dir.join("pb").join("calc.py"), "result = 'trimmed file'\n").unwrap();
    let run = run_in(
        &dir,
        r#"workflow:
  - step: start
    tool:
      kind: python
      script: { uri: " calc.py ", source: { type: file } }
"#,
        &[],
    );
    run.assert_ok();
    assert_eq!(run.result("start"), serde_json::json!("padded file"));

    let padded_type = run_in(
        &dir,
        r#"workflow:
  - step: first
    tool: { kind: python, code: "result = {'t': ' file '}" }
    next: [ { step: second } ]
  - step: second
    tool:
      kind: python
      script: { uri: calc.py, source: { type: "{{ first.t }}" } }
"#,
        &[],
    );
    std::fs::remove_dir_all(&dir).ok();
    assert!(!padded_type.ok, "{}", padded_type.all());
    assert!(
        padded_type.all().contains("`source.type:  file ` is unknown"),
        "{}",
        padded_type.all()
    );
}
