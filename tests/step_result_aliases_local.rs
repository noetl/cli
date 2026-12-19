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
//! these playbooks; every fixture starts at a step named `start`, since a
//! workflow without one is a deprecation finding `--strict` refuses).  Only
//! a `steps.<name>` read of a field the local envelope leaves out
//! (`context.command_id`, ...) is one.
//!
//! Also: an async `kind: playbook` call (no `return_result: true`) has its
//! start payload as result and envelope data; a step name that is no dotted
//! identifier has no `steps.<name>` binding; a pipeline's envelope `data` is each
//! task's raw worker `data`; a string result stays a string in `data`
//! (`kind: wasm`, a child playbook).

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
    run_with(name, body, &[], true)
}

/// Runs `HEADER` + `body` with `--json` (and `--strict` when `strict`),
/// with `files` (name, content) written next to the playbook first.
fn run_with(name: &str, body: &str, files: &[(&str, &str)], strict: bool) -> Run {
    let dir = scratch(name);
    for (file, content) in files {
        std::fs::write(dir.join(file), content).unwrap();
    }
    let file = dir.join("p.yaml");
    std::fs::write(&file, format!("{HEADER}{body}")).unwrap();
    let file = file.to_string_lossy().into_owned();
    let mut args = vec!["run", "-r", "local", "--json"];
    if strict {
        args.push("--strict");
    }
    args.push(&file);
    let out = noetl(&dir, &args);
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
/// (its nondeterministic `duration_ms` is left out: the unit tests).  The
/// streams are untrimmed (`out-131\n`), hence the `trim` filter.
#[test]
fn a_shell_step_envelope_has_data_and_top_level_streams() {
    let mut body = String::from(
        r#"workflow:
  - step: start
    tool: { kind: noop }
    next: sh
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
        stdout: "{{ steps.sh.context.result.context.stdout | trim }}"
        stderr: "{{ steps.sh.context.result.context.stderr | trim }}"
        data_stdout: "{{ steps.sh.context.result.context.data.stdout | trim }}"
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
    assert_eq!(
        run.executed(),
        ["start", "sh", "use", "grab", "g1", "g2", "g3"],
        "{}",
        run.all()
    );
}

/// A loop step's `steps.<name>` is one `{status: success, context: {status:
/// success}}` per iteration; `<name>` stays the list of results.
#[test]
fn a_loop_step_envelope_is_one_entry_per_iteration() {
    let mut body = String::from(
        r#"workload: { items: [1, 2] }
workflow:
  - step: start
    tool: { kind: noop }
    next: each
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
    assert_eq!(
        run.executed(),
        ["start", "each", "use", "g1", "g2", "g4"],
        "{}",
        run.all()
    );
}

/// The `steps` namespace wins over a step named `steps` and a workload key
/// `steps` (`workload.steps` still reads the key), in templates and guards,
/// and neither is a finding any more.
#[test]
fn the_namespace_wins_over_a_step_and_a_workload_key_named_steps() {
    let mut body = String::from(
        r#"workload: { steps: { a: from-workload } }
workflow:
  - step: start
    tool: { kind: noop }
    next: a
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
    assert_eq!(
        run.executed(),
        ["start", "a", "steps", "use", "g1", "g4"],
        "{}",
        run.all()
    );
}

/// A `set:` key `steps` (the server's durable `ctx`, laid over its context
/// last) wins over the namespace, also for a step completing afterwards.
#[test]
fn a_set_key_steps_wins_over_the_namespace() {
    let mut body = String::from(
        r#"workflow:
  - step: start
    tool: { kind: noop }
    next: a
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
    assert_eq!(run.executed(), ["start", "a", "b", "use", "g1"], "{}", run.all());
}

/// The `steps` namespace in the other expression sites: a loop `in:`, a
/// step `set:` and an arc `set:` (rendered against the producing step).
#[test]
fn the_namespace_resolves_in_loop_set_and_arc_set() {
    let body = r#"workflow:
  - step: start
    tool: { kind: noop }
    next: src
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

/// Codex r2 #1: the server's `steps` namespace exists in the first step,
/// before any step completed: an empty map (`length` 0, a mapping, `{}` as
/// JSON) in a tool template, a loop `in:` and the loop body; once a step
/// completed, a bare `steps` is the map of the envelopes.
#[test]
fn the_namespace_is_an_empty_map_in_the_first_step() {
    let body = r#"workflow:
  - step: start
    tool:
      kind: shell
      command: echo "{{ steps | length }} {{ steps is mapping }} {{ steps | tojson }}"
    next: later
  - step: later
    tool:
      kind: shell
      command: echo "{{ steps | length }} {{ steps | keys | join(',') }} {{ steps.start.status }}"
"#;
    let first = run("first-step", body);
    first.assert_ok();
    assert_eq!(first.echoed("start"), "0 True {}", "{}", first.all());
    assert_eq!(first.echoed("later"), "1 start COMPLETED", "{}", first.all());

    let body = r#"workflow:
  - step: start
    loop: { in: "{{ [steps | length, steps | length + 1] }}", iterator: item }
    tool: { kind: noop, result: { v: "{{ item }}", n: "{{ steps | length }}", m: "{{ steps is mapping }}" } }
"#;
    let looped = run("first-loop", body);
    looped.assert_ok();
    assert_eq!(
        looped.result("start"),
        serde_json::json!([{"v": 0, "n": 0, "m": true}, {"v": 1, "n": 0, "m": true}]),
        "{}",
        looped.all()
    );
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
  - step: start
    tool: { kind: noop }
    next: py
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
        stdout: "{{ steps.py.context.result.context.stdout | trim }}"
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
    assert_eq!(run.executed(), ["start", "py", "grab", "g1"], "{}", run.all());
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
  - step: start
    tool: {{ kind: noop }}
    next: steps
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

/// `steps.<name>` reads of the fields the local envelope leaves out
/// (`context.command_id`, `context.call_index`, the tool's `duration_ms`)
/// are `local_runtime` findings: `--strict` refuses the run before any step
/// runs, and `dsl validate --strict` fails; without `--strict` the run
/// warns and goes on.
#[test]
fn omitted_envelope_fields_are_refused_by_strict() {
    let body = r#"workflow:
  - step: start
    tool: { kind: noop, result: { x: 1 } }
    next: use
  - step: use
    tool:
      kind: shell
      command: echo "{{ steps.start.context.command_id }} {{ steps.start.context.result.context.duration_ms }}"
    next:
      - step: done
        when: "{{ steps.start.context.call_index == 0 }}"
  - step: done
    tool: { kind: noop }
"#;
    let strict = run("omitted-strict", body);
    assert!(!strict.ok, "strict run succeeded:\n{}", strict.all());
    let all = strict.all();
    for field in [
        "context.command_id",
        "context.result.context.duration_ms",
        "context.call_index",
    ] {
        assert!(all.contains(&format!("reads `{field}`")), "{field}:\n{all}");
    }

    let lax = run_with("omitted-lax", body, &[], false);
    assert!(lax.ok, "run failed:\n{}", lax.all());
    assert!(lax.executed().contains(&"use".to_string()), "{}", lax.all());

    let dir = scratch("omitted-validate");
    let file = dir.join("p.yaml");
    std::fs::write(&file, format!("{HEADER}{body}")).unwrap();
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
    assert!(!out.status.success(), "{all}");
    assert!(all.contains("reads `context.command_id`"), "{all}");
}

/// An async `kind: playbook` call (`return_result` omitted or false) has
/// the worker's async-start payload, minus the server-only child
/// `execution_id`, as its result and its envelope data both (codex r3 #1):
/// `call.*` / `call.data.*` and `steps.call.context.result.context.data.*`
/// are `{status: "started", path, async: true}`, as with the distributed
/// `PlaybookTool`; the child's own data does not leak into `call.*`.
#[test]
fn an_async_call_has_its_start_payload_as_result_and_envelope_data() {
    let child = "apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: child }
workflow:
  - step: start
    tool: { kind: noop, result: { c: 1 } }
";
    for return_result in ["", ", return_result: false"] {
        let mut body = format!(
            r#"workflow:
  - step: start
    tool: {{ kind: noop }}
    next: call
  - step: call
    tool: {{ kind: playbook, path: child.yaml{return_result} }}
    next: use
  - step: use
    tool:
      kind: noop
      result:
        status: "{{{{ steps.call.status }}}}"
        inner: "{{{{ steps.call.context.result.status }}}}"
        tool_result: "{{{{ steps.call.context.result.context }}}}"
        call_status: "{{{{ call.status }}}}"
        call_path: "{{{{ call.data.path }}}}"
    next: g1
"#
        );
        body.push_str(&guard_chain(&[
            "{{ steps.call.status == 'COMPLETED' }}",
            "{{ steps.call.context.result.context.status == 'success' }}",
            "{{ steps.call.context.result.context.data.status == 'started' }}",
            "{{ steps.call.context.result.context.data.path == 'child.yaml' }}",
            "{{ call.status == 'started' }}",
            "{{ call.data.path == 'child.yaml' }}",
            "{{ call.async }}",
            "{{ call.c == 1 }}",
        ]));
        let run = run_with("async-call", &body, &[("child.yaml", child)], true);
        run.assert_ok();
        assert_eq!(
            run.result("call"),
            serde_json::json!({"status": "started", "path": "child.yaml", "async": true}),
            "{return_result:?}: {}",
            run.all()
        );
        assert_eq!(
            run.result("use"),
            serde_json::json!({
                "status": "COMPLETED",
                "inner": "success",
                "tool_result": {
                    "status": "success",
                    "data": {"status": "started", "path": "child.yaml", "async": true},
                },
                "call_status": "started",
                "call_path": "child.yaml",
            }),
            "{return_result:?}: {}",
            run.all()
        );
        let executed = run.executed();
        for guard in ["g1", "g2", "g3", "g4", "g5", "g6", "g7"] {
            assert!(
                executed.contains(&guard.to_string()),
                "{return_result:?} {guard}: {}",
                run.all()
            );
        }
        assert!(
            !executed.contains(&"g8".to_string()),
            "{return_result:?}: the child's data is not the call's: {}",
            run.all()
        );
    }
}

/// An async `kind: playbook` pipeline task's value is its start payload too
/// (codex r3 #1), as the worker's `task_sequence` sees the `PlaybookTool`
/// result: a later task reads `{{ go.status }}`, the step result is
/// `{go: {status, path, async}, ...}`, the envelope data the same by label.
#[test]
fn an_async_pipeline_task_has_its_start_payload_as_value() {
    let child = "apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: child }
workflow:
  - step: start
    tool: { kind: noop, result: { c: 1 } }
";
    let mut body = String::from(
        r#"workflow:
  - step: start
    tool:
      - name: go
        kind: playbook
        path: child.yaml
      - name: seen
        kind: noop
        result:
          status: "{{ go.status }}"
          path: "{{ go.data.path }}"
    next: g1
"#,
    );
    body.push_str(&guard_chain(&[
        "{{ start.go.status == 'started' }}",
        "{{ steps.start.context.result.context.data.go.path == 'child.yaml' }}",
    ]));
    let run = run_with("async-task", &body, &[("child.yaml", child)], true);
    run.assert_ok();
    assert_eq!(
        run.result("start"),
        serde_json::json!({
            "go": {"status": "started", "path": "child.yaml", "async": true},
            "seen": {"status": "started", "path": "child.yaml"},
        }),
        "{}",
        run.all()
    );
    let executed = run.executed();
    for guard in ["g1", "g2"] {
        assert!(executed.contains(&guard.to_string()), "{guard}: {}", run.all());
    }
}

/// A step whose name is no dotted identifier (`my-step`) has no local
/// `steps.<name>` binding (codex r3 #3); a reference to it, dotted or
/// bracketed, is a `local_runtime` finding recommending a rename, which
/// `--strict` refuses.  Its own `<step>` result is unaffected.
#[test]
fn an_unsafe_step_name_has_no_namespace_binding() {
    let body = r#"workflow:
  - step: start
    tool: { kind: noop, result: { x: 1 } }
    next: my-step
  - step: my-step
    tool: { kind: noop, result: { y: 2 } }
    next: use
  - step: use
    tool:
      kind: noop
      result:
        dotted: "{{ steps.my-step.status }}"
        bracket: "{{ steps['my-step'].status }}"
"#;
    let strict = run_with("unsafe-strict", body, &[], true);
    assert!(!strict.ok, "strict run succeeded:\n{}", strict.all());
    let all = strict.all();
    assert!(
        all.contains("`steps.my-step`: `my-step` is no dotted identifier"),
        "{all}"
    );
    assert!(all.contains("Rename the step"), "{all}");

    // The dotted form is a subtraction (`steps.my - step.status`), as on the
    // server: minijinja refuses `undefined - undefined`, so the run fails
    // (noetl/cli#130).
    let dotted = run_with("unsafe-dotted", body, &[], false);
    assert!(!dotted.ok, "the dotted form rendered:\n{}", dotted.all());

    let lax = body.replace("        dotted: \"{{ steps.my-step.status }}\"\n", "");
    let run = run_with("unsafe", &lax, &[], false);
    assert!(run.ok, "run failed:\n{}", run.all());
    assert_eq!(run.result("my-step"), serde_json::json!({"y": 2}), "{}", run.all());
    let used = run.result("use");
    // Nothing binds `steps.my-step.*` locally: the bracket form renders empty.
    assert_ne!(used["bracket"], serde_json::json!("COMPLETED"), "{}", run.all());
}

/// The server-only parts of a `kind: playbook` call's envelope (codex r2 #1,
/// #3): the async call's child `execution_id` (data) and
/// `child_execution_id` (ToolResult), and the stored-result reference
/// (`context.result.reference`, any depth), are `local_runtime` findings
/// `--strict` refuses; the deterministic `data.status` / `path` / `async`
/// are not.
#[test]
fn server_only_playbook_call_fields_are_refused_by_strict() {
    let child = "apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: child }
workflow:
  - step: start
    tool: { kind: noop, result: { c: 1 } }
";
    let body = r#"workflow:
  - step: start
    tool: { kind: noop }
    next: call
  - step: call
    tool: { kind: playbook, path: child.yaml }
    next: use
  - step: use
    tool:
      kind: shell
      command: echo "{{ steps.call.context.result.context.data.execution_id }} {{ steps.call.context.result.context.child_execution_id }} {{ steps.call.context.result.reference.ref }}"
"#;
    let strict = run_with("call-strict", body, &[("child.yaml", child)], true);
    assert!(!strict.ok, "strict run succeeded:\n{}", strict.all());
    let all = strict.all();
    for field in [
        "context.result.context.data.execution_id",
        "context.result.context.child_execution_id",
        "context.result.reference",
    ] {
        assert!(all.contains(&format!("reads `{field}`")), "{field}:\n{all}");
    }

    let quiet = r#"workflow:
  - step: start
    tool: { kind: noop }
    next: call
  - step: call
    tool: { kind: playbook, path: child.yaml }
    next: use
  - step: use
    tool:
      kind: noop
      result:
        status: "{{ steps.call.context.result.context.data.status }}"
        path: "{{ steps.call.context.result.context.data.path }}"
"#;
    let run = run_with("call-quiet", quiet, &[("child.yaml", child)], true);
    assert!(run.ok, "run failed:\n{}", run.all());
    assert_eq!(
        run.result("use"),
        serde_json::json!({"status": "started", "path": "child.yaml"}),
        "{}",
        run.all()
    );
}

/// A pipeline's envelope `data` is the worker `task_sequence`'s: each task's
/// raw `ToolResult.data` by label, not the local step result, which reparses
/// a task's text (a wasm echo of the JSON string `"abc"`, quotes included,
/// stays that string in `data`; the step result reads it as `abc`).
#[cfg(unix)]
#[test]
fn a_pipeline_envelope_has_each_tasks_raw_data() {
    let body = r#"workflow:
  - step: start
    tool:
      - name: echo
        kind: wasm
        module: echo.wat
        input: '"abc"'
      - name: obj
        kind: noop
        result: { n: 1 }
    next: grab
  - step: grab
    tool:
      kind: noop
      result:
        tool_result: "{{ steps.start.context.result.context }}"
"#;
    let run = run_with(
        "pipeline",
        body,
        &[("echo.wat", noetl_wasm_host::ECHO_PLUGIN_WAT)],
        false,
    );
    assert!(run.ok, "run failed:\n{}", run.all());
    assert_eq!(
        run.result("grab")["tool_result"],
        serde_json::json!({
            "status": "success",
            "data": {"echo": "\"abc\"", "obj": {"n": 1}},
            "stdout": "",
            "stderr": "",
            "exit_code": 0,
        }),
        "{}",
        run.all()
    );
    assert_eq!(
        run.result("start"),
        serde_json::json!({"echo": "abc", "obj": {"n": 1}}),
        "{}",
        run.all()
    );
}

/// A string tool result stays a string in the envelope's `data`, even when
/// its text parses as JSON: a wasm module's text output (the JSON string
/// `"abc"`, quotes included) is not read back as `abc`.
#[cfg(unix)]
#[test]
fn a_wasm_string_result_stays_a_string_in_the_envelope() {
    let body = r#"workflow:
  - step: start
    tool: { kind: wasm, module: echo.wat, input: '"abc"' }
    next: grab
  - step: grab
    tool:
      kind: noop
      result:
        tool_result: "{{ steps.start.context.result.context }}"
"#;
    let run = run_with(
        "wasm-string",
        body,
        &[("echo.wat", noetl_wasm_host::ECHO_PLUGIN_WAT)],
        false,
    );
    assert!(run.ok, "run failed:\n{}", run.all());
    assert_eq!(
        run.result("grab")["tool_result"],
        serde_json::json!({"status": "success", "data": "\"abc\""}),
        "{}",
        run.all()
    );
}

/// A child playbook returning the string `"42"` (a python `result = "42"`):
/// the parent's envelope `data` is that string, not the number 42.
/// Skipped without the interpreter.
#[test]
fn a_child_playbook_string_result_stays_a_string_in_the_envelope() {
    let python = noetl_executor::tools_bridge::default_python();
    if !Command::new(&python)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        eprintln!("skipping: `{python}` is not on PATH");
        return;
    }
    let child = "apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: child }
workflow:
  - step: start
    tool:
      kind: python
      code: |
        result = \"42\"
";
    let body = r#"workflow:
  - step: start
    tool: { kind: noop }
    next: call
  - step: call
    tool: { kind: playbook, path: child.yaml, return_result: true }
    next: grab
  - step: grab
    tool:
      kind: noop
      result:
        tool_result: "{{ steps.call.context.result.context }}"
"#;
    let run = run_with("child-string", body, &[("child.yaml", child)], false);
    assert!(run.ok, "run failed:\n{}", run.all());
    assert_eq!(
        run.result("grab")["tool_result"],
        serde_json::json!({"status": "success", "data": "42"}),
        "{}",
        run.all()
    );
}

/// Codex r3 #1: a completed step's result replaces a workload key of the
/// same name in templates, as it does in the guards and on the server: with
/// workload `fetch: old` and step `fetch` returning `{x: 1}`, `{{ fetch }}`
/// is the step's result and `{{ fetch.x }}`, `{{ fetch.data.x }}` and
/// `{{ fetch.result }}` read it (the scalar parent used to hide them);
/// `{{ workload.fetch }}` still reads the workload key.
#[test]
fn a_step_result_replaces_a_same_named_workload_key_in_templates() {
    let mut body = String::from(
        r#"workload: { fetch: old }
workflow:
  - step: start
    tool: { kind: noop }
    next: fetch
  - step: fetch
    tool: { kind: noop, result: { x: 1 } }
    next: grab
  - step: grab
    tool:
      kind: noop
      result:
        bare: "{{ fetch }}"
        mapping: "{{ fetch is mapping }}"
        x: "{{ fetch.x }}"
        data_x: "{{ fetch.data.x }}"
        result: "{{ fetch.result }}"
        workload: "{{ workload.fetch }}"
    next: use
  - step: use
    tool:
      kind: shell
      command: echo "{{ fetch.x }} {{ fetch.data.x }} {{ fetch is mapping }} {{ workload.fetch }}"
    next: g1
"#,
    );
    body.push_str(&guard_chain(&[
        "{{ fetch.x == 1 }}",
        "{{ fetch.data.x == 1 }}",
        "{{ fetch is mapping }}",
        "{{ fetch == 'old' }}",
        "{{ workload.fetch == 'old' }}",
    ]));
    let run = run_with("workload-root", &body, &[], false);
    assert!(run.ok, "run failed:\n{}", run.all());
    let grabbed = run.result("grab");
    assert_eq!(grabbed["bare"]["x"], 1, "{}", run.all());
    assert_eq!(grabbed["bare"]["data"]["x"], 1, "{}", run.all());
    assert_eq!(grabbed["mapping"], true, "{}", run.all());
    assert_eq!(grabbed["x"], 1, "{}", run.all());
    assert_eq!(grabbed["data_x"], 1, "{}", run.all());
    assert_eq!(grabbed["result"], serde_json::json!({"x": 1}), "{}", run.all());
    assert_eq!(grabbed["workload"], "old", "{}", run.all());
    // The templates agree with the guards: g4 (`fetch == 'old'`) is the
    // only one false.
    assert_eq!(run.echoed("use"), "1 1 True old", "{}", run.all());
    assert_eq!(
        run.executed(),
        ["start", "fetch", "grab", "use", "g1", "g2", "g3", "g5"],
        "{}",
        run.all()
    );
}

/// Codex r3 #1: a `set:` written to a step's name before the step completes
/// still wins over its result (the server lays `set:` over the step
/// results), in templates and guards alike.
#[test]
fn a_set_key_still_wins_over_a_same_named_step_result() {
    let mut body = String::from(
        r#"workload: { fetch: old }
workflow:
  - step: start
    tool: { kind: noop }
    set: { ctx.fetch: from-set }
    next: fetch
  - step: fetch
    tool: { kind: noop, result: { x: 1 } }
    next: use
  - step: use
    tool:
      kind: shell
      command: echo "{{ fetch }} [{{ fetch.x }}]"
    next: g1
"#,
    );
    body.push_str(&guard_chain(&["{{ fetch == 'from-set' }}", "{{ fetch.x == 1 }}"]));
    let run = run_with("set-root", &body, &[], false);
    assert!(run.ok, "run failed:\n{}", run.all());
    assert_eq!(run.echoed("use"), "from-set []", "{}", run.all());
    assert_eq!(run.executed(), ["start", "fetch", "use", "g1"], "{}", run.all());
}
