//! noetl/cli#131: the server's step-result aliases on the local runtime.
//!
//! Real playbooks through the binary (`noetl run -r local --strict`), each
//! alias rendered through a shell `echo` and read by a `when:` guard:
//!
//! - `<step>.<field>` and the synthetic `<step>.data.<field>` (the user's
//!   data, orchestrate-core `build_context`);
//! - `steps.<step>`, the server's stored worker envelope: `steps.a.status`
//!   is `COMPLETED`, `steps.a.context.result.status` is `success`, and
//!   `steps.a.context.result.context.data.<field>` is the raw tool data
//!   (with the tool's top-level `stdout` / `stderr` / `exit_code` beside
//!   `data` for shell and python); `steps.a.<user field>` is undefined, as
//!   on the server;
//! - a loop step's `steps.<step>`, one `{status, context: {status}}` per
//!   iteration;
//! - the namespace wins over a step named `steps` and a workload key
//!   `steps`; a `set:` key `steps` wins over the namespace.
//!
//! None of these is a `local_runtime` finding any more (`--strict` runs
//! every playbook here).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

const HEADER: &str = "apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: step_result_aliases }
";

fn noetl(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_noetl"))
        .args(args)
        .current_dir(dir)
        .env("HOME", dir)
        .env("NOETL_LOCAL_DIR", dir.join("local"))
        .env("NOETL_CREDENTIALS_DIR", dir.join("creds"))
        .env_remove("NOETL_LOCAL_STRICT")
        .env_remove("RUST_LOG")
        .output()
        .expect("noetl binary runs")
}

/// A fresh scratch directory per test (tests run in parallel in one process).
fn scratch(name: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("noetl-aliases-{}-{}-{}", name, std::process::id(), seq));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

/// One playbook run through the binary.
struct Run {
    ok: bool,
    stdout: String,
    stderr: String,
}

impl Run {
    fn all(&self) -> String {
        format!("{}\n{}", self.stdout, self.stderr)
    }

    /// The `--json` envelope.
    fn envelope(&self) -> serde_json::Value {
        serde_json::from_str(&self.stdout).unwrap_or_else(|e| panic!("not one JSON envelope ({e}):\n{}", self.all()))
    }

    /// A step's result, parsed.
    fn result(&self, name: &str) -> serde_json::Value {
        let envelope = self.envelope();
        let text = envelope["step_results"][name]
            .as_str()
            .unwrap_or_else(|| panic!("step {name} has no result:\n{}", self.all()));
        serde_json::from_str(text).unwrap_or_else(|e| panic!("step {name} is not JSON ({e}): {text}"))
    }

    /// What a shell step echoed (its `stdout`, trimmed).
    fn echoed(&self, name: &str) -> String {
        self.result(name)["stdout"]
            .as_str()
            .unwrap_or_else(|| panic!("step {name} has no stdout:\n{}", self.all()))
            .trim()
            .to_string()
    }

    fn executed(&self) -> Vec<String> {
        self.envelope()["executed_steps"]
            .as_array()
            .expect("executed_steps")
            .iter()
            .map(|s| s.as_str().unwrap().to_string())
            .collect()
    }

    fn assert_ok(&self) {
        assert!(self.ok, "run failed:\n{}", self.all());
        assert!(
            !self.stderr.contains("warning[dialect]:"),
            "no finding expected:\n{}",
            self.all()
        );
    }
}

/// Runs `HEADER` + `body` with `--json --strict`.
fn run(name: &str, body: &str) -> Run {
    let dir = scratch(name);
    let file = dir.join("p.yaml");
    std::fs::write(&file, format!("{HEADER}{body}")).unwrap();
    let file = file.to_string_lossy().into_owned();
    let out = noetl(&dir, &["run", "-r", "local", "--json", "--strict", &file]);
    std::fs::remove_dir_all(&dir).ok();
    Run {
        ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// A chain of guarded steps, `g1 -> g2 -> ...`, each with one `when:`
/// guard: a step whose guard is false is skipped (its `next:` still
/// followed), so `executed_steps` lists the guards that held.
fn guard_chain(guards: &[&str]) -> String {
    let mut out = String::new();
    for (i, guard) in guards.iter().enumerate() {
        out.push_str(&format!(
            "  - step: g{n}\n    when: \"{guard}\"\n    tool: {{ kind: noop }}\n",
            n = i + 1
        ));
        if i + 1 < guards.len() {
            out.push_str(&format!("    next: g{}\n", i + 2));
        }
    }
    out
}

/// `{{ a.x }}`, `{{ a.data.x }}`, `{{ steps.a.status }}`,
/// `{{ steps.a.context.result.status }}` and
/// `{{ steps.a.context.result.context.data.x }}` through a shell `echo`
/// and a guard each; `steps.a.x` (a user field read on the envelope) is
/// undefined, as on the server, so its guard is false.
#[test]
fn every_alias_renders_in_shell_and_guards() {
    let mut body = String::from(
        r#"workflow:
  - step: start
    tool: { kind: noop, result: { x: 7, s: ok } }
    next: use
  - step: use
    tool:
      kind: shell
      command: echo "{{ start.x }} {{ start.data.x }} {{ steps.start.status }} {{ steps.start.context.result.status }} {{ steps.start.context.result.context.status }} {{ steps.start.context.result.context.data.x }} {{ steps.start.context.result.context.data.s }}"
    next: g1
"#,
    );
    body.push_str(&guard_chain(&[
        "{{ start.x == 7 }}",
        "{{ start.data.x == 7 }}",
        "{{ steps.start.status == 'COMPLETED' }}",
        "{{ steps.start.context.result.status == 'success' }}",
        "{{ steps.start.context.result.context.data.x == 7 }}",
        "{{ steps.start.x == 7 }}",
        "{{ steps.start.context.result.context.data.s == 'ok' }}",
    ]));
    let run = run("every", &body);
    run.assert_ok();
    assert_eq!(run.echoed("use"), "7 7 COMPLETED success success 7 ok", "{}", run.all());
    assert_eq!(
        run.executed(),
        ["start", "use", "g1", "g2", "g3", "g4", "g5", "g7"],
        "g6 (`steps.start.x`) is undefined on both runtimes: {}",
        run.all()
    );
}

/// A shell step's envelope carries the worker's `ToolResult`: `data` (the
/// `{exit_code, stdout, stderr}` object) and the same streams at top level
/// (its nondeterministic `duration_ms` is left out: the unit tests).
#[test]
fn a_shell_step_envelope_has_data_and_top_level_streams() {
    let mut body = String::from(
        r#"workflow:
  - step: sh
    tool: { kind: shell, command: "echo out-131; echo err-131 >&2" }
    next: use
  - step: use
    tool:
      kind: shell
      command: echo "{{ steps.sh.context.result.context.exit_code }} {{ steps.sh.context.result.context.data.exit_code }} {{ sh.exit_code }} {{ sh.data.exit_code }}"
    next: grab
  - step: grab
    tool:
      kind: noop
      result:
        stdout: "{{ steps.sh.context.result.context.stdout }}"
        stderr: "{{ steps.sh.context.result.context.stderr }}"
        data_stdout: "{{ steps.sh.context.result.context.data.stdout }}"
    next: g1
"#,
    );
    body.push_str(&guard_chain(&[
        "{{ steps.sh.context.result.context.exit_code == 0 }}",
        "{{ steps.sh.context.result.context.data.exit_code == 0 }}",
        "{{ steps.sh.context.result.status == 'success' }}",
    ]));
    let run = run("shell", &body);
    run.assert_ok();
    assert_eq!(run.echoed("use"), "0 0 0 0", "{}", run.all());
    let grabbed = run.result("grab");
    assert_eq!(grabbed["stdout"], "out-131", "{}", run.all());
    assert_eq!(grabbed["stderr"], "err-131", "{}", run.all());
    assert_eq!(grabbed["data_stdout"], "out-131", "{}", run.all());
    assert_eq!(run.executed(), ["sh", "use", "grab", "g1", "g2", "g3"], "{}", run.all());
}

/// A loop step's `steps.<name>` is one `{status: success, context: {status:
/// success}}` per iteration; `<name>` stays the list of results.
#[test]
fn a_loop_step_envelope_is_one_entry_per_iteration() {
    let mut body = String::from(
        r#"workload: { items: [1, 2] }
workflow:
  - step: each
    loop: { in: "{{ workload.items }}", iterator: item }
    tool: { kind: noop, result: { n: "{{ item }}" } }
    next: use
  - step: use
    tool:
      kind: shell
      command: echo "{{ steps.each.0.status }} {{ steps.each.1.context.status }}"
    next: g1
"#,
    );
    body.push_str(&guard_chain(&[
        "{{ steps.each.1.status == 'success' }}",
        "{{ steps.each.0.context.status == 'success' }}",
        "{{ steps.each.2.status == 'success' }}",
        "{{ each.1.n == 2 }}",
    ]));
    let run = run("loop", &body);
    run.assert_ok();
    assert_eq!(run.echoed("use"), "success success", "{}", run.all());
    assert_eq!(run.executed(), ["each", "use", "g1", "g2", "g4"], "{}", run.all());
}

/// The `steps` namespace wins over a step named `steps` and a workload key
/// `steps` (`workload.steps` still reads the key), in templates and guards,
/// and neither is a finding any more.
#[test]
fn the_namespace_wins_over_a_step_and_a_workload_key_named_steps() {
    let mut body = String::from(
        r#"workload: { steps: { a: from-workload } }
workflow:
  - step: a
    tool: { kind: noop, result: { x: 1 } }
    next: steps
  - step: steps
    tool: { kind: noop, result: { a: shadow, own: 2 } }
    next: use
  - step: use
    tool:
      kind: shell
      command: echo "{{ steps.a.status }} {{ steps.a.context.result.context.data.x }} {{ steps.steps.context.result.context.data.own }} {{ workload.steps.a }}"
    next: g1
"#,
    );
    body.push_str(&guard_chain(&[
        "{{ steps.a.status == 'COMPLETED' }}",
        "{{ steps.a == 'shadow' }}",
        "{{ steps.own == 2 }}",
        "{{ workload.steps.a == 'from-workload' }}",
    ]));
    let run = run("named-steps", &body);
    run.assert_ok();
    assert_eq!(run.echoed("use"), "COMPLETED 1 2 from-workload", "{}", run.all());
    assert_eq!(run.executed(), ["a", "steps", "use", "g1", "g4"], "{}", run.all());
}

/// A `set:` key `steps` (the server's durable `ctx`, laid over its context
/// last) wins over the namespace, also for a step completing afterwards.
#[test]
fn a_set_key_steps_wins_over_the_namespace() {
    let mut body = String::from(
        r#"workflow:
  - step: a
    tool: { kind: noop, result: { x: 1 } }
    set: { ctx.steps: mine }
    next: b
  - step: b
    tool: { kind: noop, result: { y: 2 } }
    next: use
  - step: use
    tool:
      kind: shell
      command: echo "{{ steps }} {{ b.y }}"
    next: g1
"#,
    );
    body.push_str(&guard_chain(&[
        "{{ steps == 'mine' }}",
        "{{ steps.b.status == 'COMPLETED' }}",
    ]));
    let run = run("set-steps", &body);
    run.assert_ok();
    assert_eq!(run.echoed("use"), "mine 2", "{}", run.all());
    assert_eq!(run.executed(), ["a", "b", "use", "g1"], "{}", run.all());
}

/// The `steps` namespace in the other expression sites: a loop `in:`, a
/// step `set:` and an arc `set:` (rendered against the producing step).
#[test]
fn the_namespace_resolves_in_loop_set_and_arc_set() {
    let body = r#"workflow:
  - step: src
    tool: { kind: noop, result: { items: [3, 4], label: L } }
    set: { ctx.label: "{{ steps.src.context.result.context.data.label }}" }
    next:
      arcs:
        - step: each
          set: { ctx.status_arg: "{{ steps.src.status }}" }
  - step: each
    loop: { in: "{{ steps.src.context.result.context.data.items }}", iterator: item }
    tool: { kind: noop, result: { v: "{{ item }}", s: "{{ status_arg }}" } }
    next: use
  - step: use
    tool:
      kind: shell
      command: echo "{{ label }}"
"#;
    let run = run("sites", body);
    run.assert_ok();
    assert_eq!(
        run.result("each"),
        serde_json::json!([{"v": 3, "s": "COMPLETED"}, {"v": 4, "s": "COMPLETED"}]),
        "{}",
        run.all()
    );
    assert_eq!(run.echoed("use"), "L", "{}", run.all());
}

/// A python step's envelope: the captured `result` as `data` (a string stays
/// a string) and the run's visible stdout at top level.  Skipped without
/// the interpreter.
#[test]
fn a_python_step_envelope_has_the_result_and_the_streams() {
    let python = noetl_executor::tools_bridge::default_python();
    if !Command::new(&python)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        eprintln!("skipping: `{python}` is not on PATH");
        return;
    }
    let mut body = String::from(
        r#"workflow:
  - step: py
    tool:
      kind: python
      code: |
        print("log-131")
        result = {"x": 3}
    next: grab
  - step: grab
    tool:
      kind: noop
      result:
        x: "{{ steps.py.context.result.context.data.x }}"
        stdout: "{{ steps.py.context.result.context.stdout }}"
        exit_code: "{{ steps.py.context.result.context.exit_code }}"
        user: "{{ py.x }} {{ py.data.x }}"
    next: g1
"#,
    );
    body.push_str(&guard_chain(&["{{ steps.py.context.result.context.data.x == 3 }}"]));
    let run = run("python", &body);
    run.assert_ok();
    assert_eq!(
        run.result("grab"),
        serde_json::json!({"x": 3, "stdout": "log-131", "exit_code": 0, "user": "3 3"}),
        "{}",
        run.all()
    );
    assert_eq!(run.executed(), ["py", "grab", "g1"], "{}", run.all());
}

/// `noetl dsl validate --runtime local` reports none of these references
/// (only the bracket forms stay findings: tests/dialect_warnings_local.rs).
#[test]
fn validate_reports_no_finding_for_dotted_aliases() {
    let dir = scratch("validate");
    let file = dir.join("p.yaml");
    std::fs::write(
        &file,
        format!(
            "{HEADER}workflow:
  - step: steps
    tool: {{ kind: noop }}
    next: a
  - step: a
    tool: {{ kind: shell, command: \"echo {{{{ steps.steps.status }}}} {{{{ steps.a.context.result.context.stdout }}}}\" }}
    next:
      - step: b
        when: \"{{{{ steps.a.status == 'COMPLETED' and a.data.stdout and steps.steps.context.result.context.data }}}}\"
  - step: b
    tool: {{ kind: noop }}
"
        ),
    )
    .unwrap();
    let out = noetl(
        &dir,
        &[
            "dsl",
            "validate",
            "--runtime",
            "local",
            "--strict",
            file.to_str().unwrap(),
        ],
    );
    let all = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::remove_dir_all(&dir).ok();
    assert!(out.status.success(), "{all}");
    assert!(!all.contains("local_runtime"), "{all}");
}
