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
workload: { greeting: hello, factor: 3 }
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
