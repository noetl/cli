//! The local runtime follows the server dialect (plan issue #6, PR 4).
//!
//! Playbooks are parsed and validated by the server's own parser
//! (`noetl-orchestrate-core`), and the local runtime runs loops, `set`,
//! every `next` form and tool pipelines with the server's semantics.  What it
//! cannot run that way is refused at load time; what the server rejects but
//! the local runtime keeps for a transition window is a `warning[dialect]`.
//!
//! In-process runs check behaviour; the real binary checks stderr findings,
//! strict mode and `noetl dsl validate`.

use noetl::PlaybookRunner;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "noetl-parity-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

const HEAD: &str = "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: parity\n  path: tests/parity\n";

fn write(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("playbook.yaml");
    std::fs::write(&path, format!("{HEAD}{body}")).unwrap();
    path
}

fn run_ok(path: PathBuf) -> noetl::RunOutcome {
    let _scrub = noetl_executor::secret_scrubber::test_lock();
    PlaybookRunner::new(path).with_quiet(true).run().expect("playbook runs")
}

fn run_target(path: PathBuf, target: &str) -> noetl::RunOutcome {
    let _scrub = noetl_executor::secret_scrubber::test_lock();
    PlaybookRunner::new(path)
        .with_quiet(true)
        .with_target(Some(target.to_string()))
        .run()
        .expect("playbook runs")
}

fn run_err(path: PathBuf) -> String {
    let _scrub = noetl_executor::secret_scrubber::test_lock();
    format!(
        "{:#}",
        PlaybookRunner::new(path)
            .with_quiet(true)
            .run()
            .expect_err("playbook must not run")
    )
}

fn result<'a>(o: &'a noetl::RunOutcome, step: &str) -> &'a str {
    o.step_results
        .get(step)
        .map(|s| s.trim())
        .unwrap_or_else(|| panic!("no result for {step}: {:?}", o.step_results))
}

/// The trimmed stdout of a successful shell result: the worker's object with
/// exactly `exit_code` 0, `stdout` and `stderr` (noetl/cli#133); `None` for
/// any other value.
fn shell_stdout(value: &serde_json::Value) -> Option<String> {
    let obj = value.as_object()?;
    let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
    keys.sort_unstable();
    if keys != ["exit_code", "stderr", "stdout"] || obj["exit_code"] != 0 {
        return None;
    }
    Some(obj["stdout"].as_str()?.trim().to_string())
}

/// A shell step's (or a sub-playbook step's whose child ended in a shell
/// step) trimmed stdout.  The result itself is the worker's `{"exit_code",
/// "stdout", "stderr"}` object, stdout untrimmed (noetl/cli#133).
fn stdout_of(o: &noetl::RunOutcome, step: &str) -> String {
    let value: serde_json::Value = serde_json::from_str(result(o, step)).expect("a JSON result");
    match shell_stdout(&value) {
        Some(stdout) => stdout,
        None => panic!("{step}: not a successful shell result: {value}"),
    }
}

/// `value` with every shell result object in it (a loop's items, a
/// pipeline's tasks) replaced by its trimmed stdout.
fn stdouts(value: &serde_json::Value) -> serde_json::Value {
    if let Some(stdout) = shell_stdout(value) {
        return serde_json::Value::String(stdout);
    }
    match value {
        serde_json::Value::Array(items) => serde_json::Value::Array(items.iter().map(stdouts).collect()),
        serde_json::Value::Object(map) => {
            serde_json::Value::Object(map.iter().map(|(k, v)| (k.clone(), stdouts(v))).collect())
        }
        other => other.clone(),
    }
}

fn noetl(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_noetl"))
        .args(args)
        .env("HOME", dir)
        .env("NOETL_LOCAL_DIR", dir.join("local"))
        .env_remove("NOETL_LOCAL_STRICT")
        .env_remove("NOETL_TOOL_KIND_MCP")
        .env_remove("NOETL_TOOL_KIND_AGENT")
        .output()
        .expect("noetl binary runs")
}

fn dialect_lines(stderr: &str) -> Vec<&str> {
    stderr.lines().filter(|l| l.starts_with("warning[dialect]:")).collect()
}

// --------------------------------------------------------------------------
// Loops
// --------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sequential_loop_runs_every_item_and_downstream_sees_the_list() {
    let dir = scratch("loop");
    let pb = write(
        &dir,
        r#"workload:
  items: [a, b, c]
workflow:
  - step: start
    loop:
      in: "{{ workload.items }}"
      iterator: item
    tool:
      kind: shell
      cmds:
        - echo "{{ item }}-{{ iter._index }}/{{ _total }}"
    next: after
  - step: after
    tool:
      kind: shell
      cmds:
        - printf '%s' '{{ start.result }}'
"#,
    );
    let o = run_ok(pb);
    assert_eq!(o.executed_steps, vec!["start", "after"]);
    // Each item is the shell step's `{exit_code, stdout, stderr}` object.
    let list: serde_json::Value = serde_json::from_str(result(&o, "start")).unwrap();
    assert_eq!(stdouts(&list), serde_json::json!(["a-0/3", "b-1/3", "c-2/3"]));
    assert_eq!(
        list[0],
        serde_json::json!({"exit_code": 0, "stdout": "a-0/3\n", "stderr": ""})
    );
    let seen: serde_json::Value = serde_json::from_str(&stdout_of(&o, "after")).unwrap();
    assert_eq!(seen, list, "the next step sees the aggregated list");
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loop_items_that_are_objects_expose_their_fields() {
    let dir = scratch("loop-obj");
    let pb = write(
        &dir,
        r#"workflow:
  - step: start
    loop:
      in: '{{ [{"id": 7}, {"id": 9}] }}'
      iterator: row
    tool:
      kind: shell
      cmds:
        - echo "{{ row.id }}:{{ iter.row.id }}"
"#,
    );
    let o = run_ok(pb);
    let list: serde_json::Value = serde_json::from_str(result(&o, "start")).unwrap();
    assert_eq!(stdouts(&list), serde_json::json!(["7:7", "9:9"]));
    std::fs::remove_dir_all(&dir).ok();
}

/// The aggregated result of a one-step loop over `in_yaml` (a YAML scalar),
/// with `workload` (YAML mapping lines, indented two spaces) bound, echoing
/// `body` per item: the list of each item's (trimmed) stdout.
fn loop_over(workload: &str, in_yaml: &str, body: &str) -> serde_json::Value {
    let dir = scratch("loop-in");
    let pb = write(
        &dir,
        &format!(
            "workload:\n{workload}  _unused: 0\nworkflow:\n  - step: start\n    loop:\n      in: {in_yaml}\n      iterator: it\n    tool:\n      kind: shell\n      cmds:\n        - echo \"{body}\"\n"
        ),
    );
    let o = run_ok(pb);
    let list: serde_json::Value = serde_json::from_str(result(&o, "start")).unwrap();
    std::fs::remove_dir_all(&dir).ok();
    stdouts(&list)
}

/// Review r8 #2: `in:` text is read like the server's `render_to_value` +
/// `evaluate_loop` (orchestrate-core 0.2.1): valid JSON containers are
/// containers; any other text is a string split on commas / newlines.
/// YAML-shaped text is never parsed as YAML.  A workload list or map
/// referenced whole is that value, as on the server.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loop_in_text_follows_the_server_evaluator_not_yaml() {
    let it = "{{ it }}";
    let kv = "{{ it.key }}={{ it.value }}";
    // Valid JSON array literal, and JSON array / object text in a string.
    assert_eq!(loop_over("", r#"'["a", "b"]'"#, it), serde_json::json!(["a", "b"]));
    assert_eq!(
        loop_over("  t: '[\"a\", \"b\"]'\n", "'{{ workload.t }}'", it),
        serde_json::json!(["a", "b"])
    );
    assert_eq!(
        loop_over("  t: '{\"a\": 1, \"b\": 2}'\n", "'{{ workload.t }}'", kv),
        serde_json::json!(["a=1", "b=2"])
    );
    // A workload list / map referenced whole iterates the value.
    assert_eq!(
        loop_over("  l: [a, b]\n", "'{{ workload.l }}'", it),
        serde_json::json!(["a", "b"])
    );
    assert_eq!(
        loop_over("  m: {a: 1, b: 2}\n", "'{{ m }}'", kv),
        serde_json::json!(["a=1", "b=2"])
    );
    // YAML-flow-shaped but invalid JSON: a string, split on commas.
    assert_eq!(loop_over("", r#""[a, b]""#, it), serde_json::json!(["[a", "b]"]));
    assert_eq!(
        loop_over("  t: '[a, b]'\n", "'{{ workload.t }}'", it),
        serde_json::json!(["[a", "b]"])
    );
    assert_eq!(
        loop_over("  t: '{a: 1, b: 2}'\n", "'{{ workload.t }}'", it),
        serde_json::json!(["{a: 1", "b: 2}"])
    );
    // A YAML block sequence in a string: split on newlines, not parsed.
    assert_eq!(
        loop_over("  t: \"- a\\n- b\"\n", "'{{ workload.t }}'", it),
        serde_json::json!(["- a", "- b"])
    );
    // A plain comma string; a number is a range (the echoed numbers are
    // stdout text: a shell result is no longer parsed as JSON).
    assert_eq!(loop_over("", r#""x, y,,z""#, it), serde_json::json!(["x", "y", "z"]));
    assert_eq!(loop_over("", "'3'", it), serde_json::json!(["0", "1", "2"]));
}

/// Review r8 #2: the server reads `True` / `None` `in:` text as a boolean /
/// null, which is not iterable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loop_in_text_that_the_server_reads_as_a_scalar_is_refused() {
    for (in_yaml, kind) in [("'True'", "boolean"), ("'None'", "null")] {
        let dir = scratch("loop-scalar");
        let pb = write(
            &dir,
            &format!("workflow:\n  - step: start\n    loop:\n      in: {in_yaml}\n      iterator: x\n    tool: {{ kind: noop }}\n"),
        );
        let msg = run_err(pb);
        assert!(
            msg.contains(&format!("did not evaluate to an iterable (got {kind})")),
            "{in_yaml}: {msg}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[test]
fn parallel_loop_runs_sequentially_with_one_warning() {
    let dir = scratch("parallel");
    let pb = write(
        &dir,
        &format!(
            r#"workload:
  out: "{out}"
workflow:
  - step: start
    loop:
      in: "[1, 2, 3]"
      iterator: n
      spec: {{ mode: parallel, max_in_flight: 3 }}
    tool:
      kind: shell
      cmds:
        - echo "{{{{ n }}}}" >> "{{{{ workload.out }}}}/order.txt"
"#,
            out = dir.display()
        ),
    );
    let out = noetl(&dir, &["run", "-r", "local", pb.to_str().unwrap()]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let lines = dialect_lines(&stderr);
    // One local finding, plus the core's own `max_in_flight` ignored-field
    // warning (the server does not read it either).
    assert_eq!(lines.len(), 2, "{stderr}");
    assert_eq!(
        lines.iter().filter(|l| l.contains("runs sequentially locally")).count(),
        1,
        "{stderr}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.contains("'loop.spec.max_in_flight' is parsed but ignored")),
        "{stderr}"
    );
    let order = std::fs::read_to_string(dir.join("order.txt")).unwrap();
    assert_eq!(order.split_whitespace().collect::<Vec<_>>(), vec!["1", "2", "3"]);
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cursor_loop_is_refused_at_load_time() {
    let dir = scratch("cursor");
    let pb = write(
        &dir,
        "workflow:\n  - step: start\n    loop:\n      iterator: row\n      cursor: { kind: postgres, claim: 'select 1' }\n      spec: { mode: cursor }\n    tool: { kind: noop }\n",
    );
    let msg = run_err(pb);
    assert!(msg.contains("`mode: cursor` needs the distributed runtime"), "{msg}");
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loop_over_an_undefined_variable_fails_loudly() {
    let dir = scratch("loop-undef");
    let pb = write(
        &dir,
        "workflow:\n  - step: start\n    loop:\n      in: '{{ workload.nope }}'\n      iterator: x\n    tool: { kind: noop }\n",
    );
    let msg = run_err(pb);
    assert!(
        msg.contains("loop step 'start'") && msg.contains("workload.nope"),
        "{msg}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

// --------------------------------------------------------------------------
// next: every form
// --------------------------------------------------------------------------

fn noop_step(name: &str) -> String {
    format!("  - step: {name}\n    tool: {{ kind: noop }}\n")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bare_next_and_a_list_of_names_route_like_the_server() {
    let dir = scratch("names");
    let pb = write(
        &dir,
        &format!(
            "workflow:\n  - step: start\n    tool: {{ kind: noop }}\n    next: hub\n  - step: hub\n    tool: {{ kind: noop }}\n    next: [left, right]\n{}{}",
            noop_step("left"),
            noop_step("right")
        ),
    );
    let o = run_ok(pb);
    // noop steps have a result (`{status: ok, message: noop}`), like on the
    // worker, so they are in executed_steps.
    assert!(o.status == "ok");
    for s in ["start", "hub", "left", "right"] {
        assert!(o.executed_steps.iter().any(|e| e == s), "{s}: {:?}", o.executed_steps);
    }
    std::fs::remove_dir_all(&dir).ok();

    let dir = scratch("names-shell");
    let echo = |n: &str| format!("  - step: {n}\n    tool: {{ kind: shell, cmds: [echo {n}] }}\n");
    let pb = write(
        &dir,
        &format!(
            "workflow:\n  - step: start\n    tool: {{ kind: shell, cmds: [echo s] }}\n    next: hub\n  - step: hub\n    tool: {{ kind: shell, cmds: [echo h] }}\n    next: [left, right]\n{}{}",
            echo("left"),
            echo("right")
        ),
    );
    let o = run_ok(pb);
    assert_eq!(o.executed_steps, vec!["start", "hub", "left", "right"]);
    std::fs::remove_dir_all(&dir).ok();
}

fn router_playbook(dir: &Path, mode: &str) -> PathBuf {
    let echo = |n: &str| format!("  - step: {n}\n    tool: {{ kind: shell, cmds: [echo {n}] }}\n");
    write(
        dir,
        &format!(
            r#"workflow:
  - step: start
    tool: {{ kind: shell, cmds: [echo s] }}
    next:
      spec: {{ mode: {mode} }}
      arcs:
        - step: never
          when: "{{{{ 1 == 2 }}}}"
        - step: a
          when: "{{{{ 1 == 1 }}}}"
        - step: b
{a}{b}{never}"#,
            a = echo("a"),
            b = echo("b"),
            never = echo("never")
        ),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn router_exclusive_takes_the_first_match_and_inclusive_takes_all() {
    let dir = scratch("router");
    let o = run_ok(router_playbook(&dir, "exclusive"));
    assert_eq!(o.executed_steps, vec!["start", "a"]);
    let o = run_ok(router_playbook(&dir, "inclusive"));
    assert_eq!(o.executed_steps, vec!["start", "a", "b"]);
    std::fs::remove_dir_all(&dir).ok();
}

/// Review r8 #1: a raw compact comparison (`when: n>5`, no `{{ }}`, no
/// spaces) stops the run in a step guard and in a transition, like the
/// spaced and templated forms, instead of being read as a truthy string.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_compact_relational_when_is_refused_in_guards_and_transitions() {
    let echo = |n: &str| format!("  - step: {n}\n    tool: {{ kind: shell, cmds: [echo {n}] }}\n");
    for (cond, op) in [("n>5", ">"), ("n>=5", ">="), ("n<5", "<"), ("n<=5", "<=")] {
        let dir = scratch("raw-rel-guard");
        let pb = write(
            &dir,
            &format!(
                "workload:\n  n: 3\nworkflow:\n  - step: start\n    when: \"{cond}\"\n    tool: {{ kind: shell, cmds: [echo s] }}\n    next: b\n{}",
                echo("b")
            ),
        );
        let msg = run_err(pb);
        assert!(msg.contains(&format!("relational operator `{op}`")), "{cond}: {msg}");
        std::fs::remove_dir_all(&dir).ok();

        let dir = scratch("raw-rel-arc");
        let pb = write(
            &dir,
            &format!(
                "workload:\n  n: 3\nworkflow:\n  - step: start\n    tool: {{ kind: shell, cmds: [echo s] }}\n    next:\n      arcs:\n        - step: b\n          when: \"{cond}\"\n        - step: c\n{}{}",
                echo("b"),
                echo("c")
            ),
        );
        let msg = run_err(pb);
        assert!(msg.contains(&format!("relational operator `{op}`")), "{cond}: {msg}");
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// Review r8 #1: a rendered markup value and a quoted operator are data, not
/// comparisons, in a guard and in a transition.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rendered_markup_and_quoted_operators_in_when_still_route() {
    let dir = scratch("raw-markup");
    let pb = write(
        &dir,
        r#"workload:
  html: "<b>x</b>"
  n: 3
workflow:
  - step: start
    when: "{{ workload.html }}"
    tool: { kind: shell, cmds: [echo s] }
    next:
      arcs:
        - step: never
          when: "n == 'a<b'"
        - step: b
          when: "{{ workload.html }}"
  - step: never
    tool: { kind: shell, cmds: [echo never] }
  - step: b
    tool: { kind: shell, cmds: [echo b] }
"#,
    );
    let o = run_ok(pb);
    assert_eq!(o.executed_steps, vec!["start", "b"]);
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn target_list_follows_step_next_mode_and_merges_args() {
    let dir = scratch("targets");
    let pb = write(
        &dir,
        r#"workflow:
  - step: start
    spec: { next_mode: inclusive }
    tool: { kind: shell, cmds: [echo s] }
    next:
      - step: a
        args: { greeting: hi }
      - step: b
  - step: a
    tool: { kind: shell, cmds: ["echo {{ greeting }}-{{ ctx.greeting }}-[{{ args.greeting }}]"] }
  - step: b
    tool: { kind: shell, cmds: [echo b] }
"#,
    );
    let o = run_ok(pb);
    assert_eq!(o.executed_steps, vec!["start", "a", "b"]);
    // Codex r3: the server merges target `args` as top-level keys only
    // (`ctx.k` through its render-time `ctx` shim); there is no `args.k`,
    // which renders empty (chainable undefined, noetl/cli#130).
    assert_eq!(stdout_of(&o, "a"), "hi-hi-[]");
    std::fs::remove_dir_all(&dir).ok();
}

/// Review r1: fan-out branches get their own copy of the context, as on the
/// server (it clones the producer context per transition).  Target `args`,
/// arc `set` and a branch's step `set` do not reach a sibling.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fan_out_branches_do_not_see_each_others_bindings() {
    let dir = scratch("fan-out-isolation");
    let router = write(
        &dir,
        r#"workflow:
  - step: start
    tool: { kind: shell, cmds: [echo s] }
    next:
      spec: { mode: inclusive }
      arcs:
        - step: a
          set: { from_arc: A }
        - step: b
  - step: a
    tool: { kind: shell, cmds: ["echo a {{ from_arc }}"] }
    set: { from_a: yes }
  - step: b
    tool: { kind: shell, cmds: ["echo b [{{ from_arc }}] [{{ from_a }}]"] }
"#,
    );
    let o = run_ok(router);
    assert_eq!(o.executed_steps, vec!["start", "a", "b"]);
    assert_eq!(stdout_of(&o, "a"), "a A", "the arc `set` reaches its own target");
    assert_eq!(stdout_of(&o, "b"), "b [] []", "undefined in the sibling: empty");

    let targets = write(
        &dir,
        r#"workflow:
  - step: start
    spec: { next_mode: inclusive }
    tool: { kind: shell, cmds: [echo s] }
    next:
      - step: a
        args: { k: one }
      - step: b
  - step: a
    tool: { kind: shell, cmds: ["echo a {{ k }}"] }
  - step: b
    tool: { kind: shell, cmds: ["echo b [{{ k }}] [{{ ctx.k }}]"] }
"#,
    );
    let o = run_ok(targets);
    assert_eq!(stdout_of(&o, "a"), "a one");
    assert_eq!(stdout_of(&o, "b"), "b [] []");
    std::fs::remove_dir_all(&dir).ok();
}

/// Review r2: a workflow that defines an `end` step runs its tool (cleanup /
/// aggregation), as the server dispatches a defined `end`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_defined_end_step_runs_its_action() {
    let dir = scratch("end-action");
    let marker = dir.join("cleaned.txt");
    let pb = write(
        &dir,
        &format!(
            r#"workflow:
  - step: start
    tool: {{ kind: shell, cmds: [echo s] }}
    next: end
  - step: end
    tool: {{ kind: shell, cmds: ["echo done > '{m}'; echo ended {{{{ start.stdout }}}}"] }}
"#,
            m = marker.display()
        ),
    );
    let o = run_ok(pb);
    assert_eq!(o.executed_steps, vec!["start", "end"]);
    assert_eq!(stdout_of(&o, "end"), "ended s");
    assert_eq!(std::fs::read_to_string(&marker).unwrap().trim(), "done");
    std::fs::remove_dir_all(&dir).ok();
}

/// Review r2: every fan-out branch forks from one snapshot of the producer,
/// so a later branch does not see an earlier sibling's results (neither
/// `{{ a.result }}` nor `{{ a.<field> }}`), while the run outcome still
/// records every branch's result.  `a`'s object is a `kind: noop` `result:`
/// (a shell step's JSON stdout is no longer read as its result,
/// noetl/cli#133); `start`'s output is its `stdout`, trimmed because the
/// newline would end the `echo` command mid-line.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fan_out_branches_do_not_see_each_others_results() {
    let dir = scratch("fan-out-results");
    let pb = write(
        &dir,
        r#"workflow:
  - step: start
    tool: { kind: shell, cmds: [echo s] }
    next: [a, b]
  - step: a
    tool: { kind: noop, result: { v: 1 } }
  - step: b
    tool: { kind: shell, cmds: ["echo b [{{ a.result }}] [{{ a.v }}] [{{ start.stdout | trim }}]"] }
"#,
    );
    let o = run_ok(pb);
    assert_eq!(o.executed_steps, vec!["start", "a", "b"]);
    assert_eq!(stdout_of(&o, "b"), "b [] [] [s]", "a sibling's result renders empty");
    assert!(result(&o, "a").contains("\"v\""), "a's result is kept");
    assert_eq!(o.final_result.as_deref().map(str::trim), Some(result(&o, "b")));
    std::fs::remove_dir_all(&dir).ok();
}

/// Review r1: a step whose `when` is false is skipped and its own `next` is
/// followed, taking the first matching transition only (orchestrate-core's
/// enable-guard chain), with that transition's args applied.  The skipped
/// step's `set` is not applied.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_false_step_when_follows_the_skipped_steps_next() {
    let dir = scratch("when-false");
    let pb = write(
        &dir,
        r#"workflow:
  - step: start
    tool: { kind: shell, cmds: [echo s] }
    next: gated
  - step: gated
    when: "{{ 1 == 2 }}"
    spec: { next_mode: inclusive }
    tool: { kind: shell, cmds: [echo gated] }
    set: { leaked: yes }
    next:
      - step: never
        when: "{{ 1 == 2 }}"
      - step: after
        args: { via: skip }
      - step: other
  - step: after
    tool: { kind: shell, cmds: ["echo after-{{ via }}-[{{ leaked }}]"] }
  - step: other
    tool: { kind: shell, cmds: [echo other] }
  - step: never
    tool: { kind: shell, cmds: [echo never] }
"#,
    );
    let o = run_ok(pb);
    assert_eq!(
        o.executed_steps,
        vec!["start", "after"],
        "first match only, gated skipped"
    );
    assert_eq!(stdout_of(&o, "after"), "after-skip-[]");

    // No matching transition after the skip ends the branch.
    let pb = write(
        &dir,
        "workflow:\n  - step: start\n    tool: { kind: shell, cmds: [echo s] }\n    next: gated\n  - step: gated\n    when: \"{{ false }}\"\n    tool: { kind: shell, cmds: [echo g] }\n",
    );
    let o = run_ok(pb);
    assert_eq!(o.executed_steps, vec!["start"]);
    std::fs::remove_dir_all(&dir).ok();
}

/// Review r11 #1 (owner decision): an unbound name in a guard is undefined,
/// rendered `""` by the server, so the guard is false, in a step `when` and in
/// a transition `when`.  That matches the server, so there is no finding and
/// `--strict` runs it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unbound_guard_is_false_like_the_server() {
    let dir = scratch("unbound-guard");
    let pb = write(
        &dir,
        &format!(
            r#"workload:
  flag: go
workflow:
  - step: start
    tool: {{ kind: shell, cmds: [echo s] }}
    next:
      - step: never
        when: "{{{{ missing }}}}"
      - step: gated
  - step: gated
    when: "{{{{ missing.x }}}}"
    tool: {{ kind: shell, cmds: [echo g] }}
    next: after
  - step: after
    when: "{{{{ flag }}}}"
    tool: {{ kind: shell, cmds: ["touch {ran}"] }}
  - step: never
    tool: {{ kind: shell, cmds: [echo never] }}
"#,
            ran = dir.join("RAN").display()
        ),
    );
    let o = run_ok(pb.clone());
    assert_eq!(o.executed_steps, vec!["start", "after"]);
    std::fs::remove_file(dir.join("RAN")).unwrap();

    let out = noetl(&dir, &["run", "-r", "local", "--strict", pb.to_str().unwrap()]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(dialect_lines(&stderr).is_empty(), "{stderr}");
    assert!(dir.join("RAN").exists(), "--strict ran the playbook");

    // A mixed guard's undefined token renders "" too (the guard itself is a
    // mixed-guard finding, so this runs without --strict).
    let pb = write(
        &dir,
        "workflow:\n  - step: start\n    tool: { kind: shell, cmds: [echo s] }\n    next:\n      - step: never\n        when: \"{{ missing }} {{ missing.x }}\"\n      - step: other\n  - step: never\n    tool: { kind: shell, cmds: [echo n] }\n  - step: other\n    tool: { kind: shell, cmds: [echo o] }\n",
    );
    assert_eq!(run_ok(pb).executed_steps, vec!["start", "other"]);
    std::fs::remove_dir_all(&dir).ok();
}

// --------------------------------------------------------------------------
// Step `args` (review r1 BLOCKER): the tool's input, as on the server
// --------------------------------------------------------------------------

/// The server ships step `args` with the command and the worker makes it the
/// tool's own `args` (its input) when the tool sets none.  For `kind:
/// playbook` that is the child's input: its workload.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_args_become_the_tool_input_of_a_direct_tool() {
    let dir = scratch("step-args");
    let child = dir.join("child.yaml");
    std::fs::write(
        &child,
        format!(
            "{HEAD}workload:\n  greeting: default\n  n: 0\nworkflow:\n  - step: start\n    tool: {{ kind: shell, cmds: [\"echo {{{{ workload.greeting }}}}:{{{{ workload.n }}}}\"] }}\n"
        ),
    )
    .unwrap();
    let pb = write(
        &dir,
        &format!(
            r#"workload:
  who: world
workflow:
  - step: start
    args:
      greeting: "hi-{{{{ workload.who }}}}"
      n: 3
    tool:
      kind: playbook
      path: "{child}"
      return_result: true
"#,
            child = child.display()
        ),
    );
    let o = run_ok(pb);
    // The child's result is its shell step's object.
    assert_eq!(stdout_of(&o, "start"), "hi-world:3");
    std::fs::remove_dir_all(&dir).ok();
}

/// The worker copies step `args` into the tool config as the tool's `args`
/// for every kind but `container` (noetl/worker `executor/command.rs`,
/// `tool_kind_treats_args_as_argv`), and each noetl-tools tool reads that
/// field with its own meaning.  `kind: agent` reads it as `input`
/// (`AgentConfig.input`, `alias = "args"`): the remote agent's input.  Here
/// too, rendered with the step's context, as the worker renders the config.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_args_become_the_agent_input_as_on_the_worker() {
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/agents/send"))
        .and(body_partial_json(serde_json::json!({
            "agent": "echo",
            "input": { "k": "from-step-world", "n": 3 }
        })))
        .respond_with(ResponseTemplate::new(202).set_body_json(serde_json::json!({ "task_id": "t1" })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/agents/tasks/t1"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "status": "completed", "result": "ok" })),
        )
        .mount(&server)
        .await;

    let dir = scratch("step-args-agent");
    let pb = write(
        &dir,
        &format!(
            r#"workload:
  who: world
workflow:
  - step: start
    args:
      k: "from-step-{{{{ workload.who }}}}"
      n: 3
    tool:
      kind: agent
      framework: remote
      remote: {{ endpoint: "{uri}", protocol: noetl, agent: echo }}
"#,
            uri = server.uri()
        ),
    );
    let out = noetl(&dir, &["run", "-r", "local", pb.to_str().unwrap()]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        dialect_lines(&stderr).is_empty(),
        "the agent reads step args: no finding\n{stderr}"
    );
    server.verify().await;

    // On another framework a non-empty `input` is the agent tool's own
    // configuration error, as on the worker: proof the args reached it.
    let pb = write(
        &dir,
        "workflow:\n  - step: start\n    args: {k: v}\n    tool: {kind: agent, framework: claude, model: m, prompt: p}\n",
    );
    let err = run_err(pb);
    assert!(
        err.contains("`remote:` / `input:` belong to `framework: remote`"),
        "{err}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// Kinds whose noetl-tools config has no `args` field (`shell`, `http`,
/// `duckdb`) receive the step `args` on the worker and drop it; a pipeline's
/// `task_sequence` reads each task's own `input:`, not the envelope `args`;
/// a tool with its own input keeps it.  Templates see no `args` variable on
/// the worker (its render context is the server's `render_context` plus the
/// `ctx`/`workload` shims), so `{{ args.k }}` renders empty here too (chainable
/// undefined).  The local runtime does the same and says so; `--strict`
/// refuses it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_args_a_tool_does_not_read_follow_the_worker_and_are_findings() {
    let dir = scratch("step-args-unread");
    let child = dir.join("child.yaml");
    std::fs::write(
        &child,
        format!(
            "{HEAD}workflow:\n  - step: start\n    tool: {{ kind: shell, cmds: [\"echo {{{{ workload.k }}}}\"] }}\n"
        ),
    )
    .unwrap();
    let pb = write(
        &dir,
        &format!(
            r#"workflow:
  - step: start
    args: {{ k: from-step }}
    tool: {{ kind: shell, cmds: ["echo [{{{{ k }}}}][{{{{ args.k }}}}]"] }}
    next: own
  - step: own
    args: {{ k: from-step }}
    tool:
      kind: playbook
      path: "{child}"
      input: {{ k: from-tool }}
      return_result: true
    next: piped
  - step: piped
    args: {{ k: from-step }}
    tool:
      - name: only
        kind: shell
        cmds: ["echo [{{{{ k }}}}]"]
"#,
            child = child.display()
        ),
    );
    let out = noetl(&dir, &["run", "-r", "local", pb.to_str().unwrap()]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let lines = dialect_lines(&stderr);
    assert_eq!(lines.len(), 3, "{stderr}");
    assert!(
        lines[0].contains("step 'start': step `args` is not read by `kind: shell`")
            && lines[0].contains("the worker hands it to the tool as its `args`"),
        "{stderr}"
    );
    assert!(
        lines[1].contains("step 'own': step `args` is ignored because the tool sets its own `input`"),
        "{stderr}"
    );
    assert!(
        lines[2].contains("step 'piped': step `args` is not read by a tool pipeline"),
        "{stderr}"
    );

    let o = run_ok(pb.clone());
    assert_eq!(stdout_of(&o, "start"), "[][]");
    assert_eq!(stdout_of(&o, "own"), "from-tool");
    let piped: serde_json::Value = serde_json::from_str(result(&o, "piped")).unwrap();
    assert_eq!(stdouts(&piped), serde_json::json!({"only": "[]"}));

    let out = noetl(&dir, &["run", "-r", "local", "--strict", pb.to_str().unwrap()]);
    assert!(!out.status.success());

    // http and duckdb: the same finding (load time; nothing runs).
    let other = dir.join("other.yaml");
    std::fs::write(
        &other,
        format!(
            "{HEAD}workflow:\n  - step: start\n    args: {{k: v}}\n    tool: {{kind: http, url: \"http://127.0.0.1:9/\"}}\n    next: db\n  - step: db\n    args: {{k: v}}\n    tool: {{kind: duckdb, query: \"select 1\"}}\n"
        ),
    )
    .unwrap();
    let out = noetl(
        &dir,
        &["dsl", "validate", "--runtime", "local", other.to_str().unwrap()],
    );
    let text = String::from_utf8_lossy(&out.stdout);
    for kind in ["http", "duckdb"] {
        assert!(
            text.contains(&format!("step `args` is not read by `kind: {kind}`")),
            "{kind}:\n{text}"
        );
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// r10 #1: `kind: duckdb` takes the server grammar: `command:` (canonical;
/// `query:` stays an alias), `db_path:`, and typed positional `params`
/// rendered once (`{{ workload.n }}` bound to 41 binds the number 41).  A step
/// without SQL is an error, not a successful no-op.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duckdb_takes_command_and_typed_params() {
    let dir = scratch("duckdb-command");
    let pb = write(
        &dir,
        "workload:\n  n: 41\nworkflow:\n  - step: start\n    tool: {kind: duckdb, db_path: t.duckdb, command: \"select ? as n, ? as b, ? as z, ? as s\", params: [\"{{ workload.n }}\", true, null, x]}\n    next: alias\n  - step: alias\n    tool: {kind: duckdb, db_path: t.duckdb, query: \"select ? as m\", params: [2.5]}\n",
    );
    if cfg!(feature = "duckdb-integration") {
        let o = run_ok(pb);
        // The worker's `{columns, rows, row_count}` (noetl/cli#133).
        let start: serde_json::Value = serde_json::from_str(result(&o, "start")).unwrap();
        assert_eq!(
            start["rows"],
            serde_json::json!([{"n": 41, "b": true, "z": null, "s": "x"}]),
            "{start}"
        );
        assert_eq!(start["row_count"], 1, "{start}");
        assert!(start["columns"].is_array(), "{start}");
        let alias: serde_json::Value = serde_json::from_str(result(&o, "alias")).unwrap();
        assert_eq!(alias["rows"], serde_json::json!([{"m": 2.5}]), "{alias}");
        assert_eq!(alias["row_count"], 1, "{alias}");
        assert!(dir.join("t.duckdb").exists(), "db_path is the database file");
    } else {
        let err = run_err(pb);
        assert!(err.contains("duckdb-integration"), "{err}");
    }

    let none = dir.join("none.yaml");
    std::fs::write(
        &none,
        format!("{HEAD}workflow:\n  - step: start\n    tool: {{kind: duckdb, db: \":memory:\"}}\n"),
    )
    .unwrap();
    let err = run_err(none);
    assert!(err.contains("no SQL"), "{err}");
    std::fs::remove_dir_all(&dir).ok();
}

/// Review r11 #3 (owner decision): the local default database file stays, but
/// a duckdb tool without `db_path` (local `.noetl/state.duckdb`, worker
/// in-memory) or with the CLI-only `db:` (the worker ignores it) is ONE
/// `local_runtime` finding; `--strict` refuses it before any step runs.
#[test]
fn duckdb_database_divergence_is_one_finding_per_tool() {
    let dir = scratch("duckdb-db");
    let pb = write(
        &dir,
        &format!(
            r#"workflow:
  - step: start
    tool: {{ kind: shell, cmds: ["touch {ran}"] }}
    next: implicit
  - step: implicit
    tool: {{ kind: duckdb, command: "select 1" }}
    next: cli_db
  - step: cli_db
    tool: {{ kind: duckdb, db: x.duckdb, command: "select 1" }}
    next: explicit
  - step: explicit
    tool: {{ kind: duckdb, db_path: y.duckdb, command: "select 1" }}
    next: piped
  - step: piped
    tool:
      - name: q
        kind: duckdb
        command: "select 1"
      - name: r
        kind: duckdb
        db_path: ":memory:"
        command: "select 1"
"#,
            ran = dir.join("RAN").display()
        ),
    );
    let out = noetl(
        &dir,
        &["dsl", "validate", "--runtime", "local", "--json", pb.to_str().unwrap()],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let found: Vec<(String, String)> = v[0]["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|w| w["rule"] == "local_runtime")
        .map(|w| {
            (
                w["path"].as_str().unwrap().to_string(),
                w["message"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    let paths: Vec<&str> = found.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(
        paths,
        vec![
            "workflow[1].tool.db_path",
            "workflow[2].tool.db",
            "workflow[4].tool[0].db_path"
        ],
        "{v:#}"
    );
    assert!(
        found[0].1.contains(".noetl/state.duckdb") && found[0].1.contains("in-memory"),
        "{}",
        found[0].1
    );
    assert!(
        found[1].1.contains("CLI-only") && found[1].1.contains("Use `db_path:`"),
        "{}",
        found[1].1
    );

    // Normal run: the findings print as warnings (the run itself needs the
    // embedded engine, so only the findings are checked here).
    let out = noetl(&dir, &["run", "-r", "local", pb.to_str().unwrap()]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let lines: Vec<&str> = dialect_lines(&stderr)
        .into_iter()
        .filter(|l| l.contains("duckdb") || l.contains("db_path"))
        .collect();
    assert_eq!(lines.len(), 3, "{stderr}");
    std::fs::remove_file(dir.join("RAN")).ok();

    let out = noetl(&dir, &["run", "-r", "local", "--strict", pb.to_str().unwrap()]);
    assert!(!out.status.success());
    assert!(!dir.join("RAN").exists(), "a step ran under --strict");
    std::fs::remove_dir_all(&dir).ok();
}

/// CLI-only step `input:` is a deprecated alias of step `args:` (removed in
/// 10.0.0): it reaches a tool that reads `args` (here the child playbook's
/// workload) and, during the window, still binds `input.<key>`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_input_is_a_deprecated_alias_of_step_args() {
    let dir = scratch("step-input-alias");
    let child = dir.join("child.yaml");
    std::fs::write(
        &child,
        format!(
            "{HEAD}workload:\n  k: default\nworkflow:\n  - step: start\n    tool: {{ kind: shell, cmds: [\"echo {{{{ workload.k }}}}\"] }}\n"
        ),
    )
    .unwrap();
    let pb = write(
        &dir,
        &format!(
            r#"workflow:
  - step: start
    input: {{ k: from-input }}
    tool:
      kind: playbook
      path: "{child}"
      return_result: true
    next: legacy
  - step: legacy
    input: {{ k: bound }}
    tool: {{ kind: shell, cmds: ["echo {{{{ input.k }}}}"] }}
"#,
            child = child.display()
        ),
    );
    let o = run_ok(pb.clone());
    assert_eq!(stdout_of(&o, "start"), "from-input");
    assert_eq!(stdout_of(&o, "legacy"), "bound");

    let out = noetl(&dir, &["run", "-r", "local", pb.to_str().unwrap()]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let lines = dialect_lines(&stderr);
    // One deprecation per step; the alias never adds a "not read" finding.
    assert_eq!(lines.len(), 2, "{stderr}");
    for l in &lines {
        assert!(
            l.contains("step-level `input:` is a deprecated alias of step `args:`")
                && l.contains("will be removed in 10.0.0"),
            "{l}"
        );
    }
    std::fs::remove_dir_all(&dir).ok();
}

// --------------------------------------------------------------------------
// set
// --------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_set_and_arc_set_use_the_server_scope_rules() {
    let dir = scratch("set");
    let pb = write(
        &dir,
        r#"workflow:
  - step: start
    tool:
      kind: noop
      result: { n: 5 }
    set:
      ctx.total: "{{ output.n }}"
      plain: "{{ result.n }}x"
      other.k: kept
    next:
      arcs:
        - step: report
          set:
            iter.flag: "{{ total }}-arc"
  - step: report
    tool:
      kind: shell
      cmds:
        - echo "{{ total }} {{ ctx.total }} {{ plain }} {{ other.k }} {{ flag }} {{ start.n }}"
"#,
    );
    let o = run_ok(pb);
    assert_eq!(stdout_of(&o, "report"), "5 5 5x kept 5-arc 5");
    std::fs::remove_dir_all(&dir).ok();
}

/// Review r11 #2: structured step and arc `set:` values render like the
/// server's core `render_value`: object keys are rendered, every string leaf
/// is typed (numbers, booleans, blank -> null), nested containers recurse.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn structured_set_values_render_keys_and_types_like_the_server() {
    let dir = scratch("set-structured");
    let pb = write(
        &dir,
        r#"workload:
  field: total
workflow:
  - step: start
    tool:
      kind: noop
      result: { n: 5, ok: true }
    set:
      ctx.payload:
        "{{ field }}": "{{ output.n }}"
        flag: "{{ output.ok }}"
        off: "False"
        blank: ""
        nested: { list: ["{{ output.n }}", x, 2, null] }
      ctx.n: "{{ output.n }}"
    next:
      arcs:
        - step: report
          set:
            iter.arc:
              "{{ field }}_arc": "{{ payload.total }}"
              b: "true"
  - step: report
    tool:
      kind: shell
      cmds:
        - echo '{{ payload | tojson }}|{{ arc | tojson }}|{{ payload.total }}|{{ n }}|{{ ctx.n }}'
"#,
    );
    let o = run_ok(pb);
    let report = stdout_of(&o, "report");
    let parts: Vec<&str> = report.split('|').collect();
    assert_eq!(parts.len(), 5, "{parts:?}");
    let payload: serde_json::Value = serde_json::from_str(parts[0]).unwrap();
    assert_eq!(
        payload,
        serde_json::json!({"total": 5, "flag": true, "off": false, "blank": null, "nested": {"list": [5, "x", 2, null]}})
    );
    let arc: serde_json::Value = serde_json::from_str(parts[1]).unwrap();
    assert_eq!(arc, serde_json::json!({"total_arc": 5, "b": true}));
    assert_eq!(&parts[2..], ["5", "5", "5"], "fields and scope stripping as before");
    std::fs::remove_dir_all(&dir).ok();
}

// --------------------------------------------------------------------------
// Tool pipelines
// --------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pipeline_runs_in_order_with_forward_data_by_label() {
    let dir = scratch("pipeline");
    let pb = write(
        &dir,
        r#"workflow:
  - step: start
    tool:
      - name: first
        kind: noop
        result: { v: 1 }
        set:
          carried: "{{ output.v }}"
      - second:
          kind: shell
          command: echo "got {{ first.v }}"
      - name: third
        kind: shell
        cmds: ["echo {{ carried }}"]
    next: after
  - step: after
    tool: { kind: shell, cmds: ["echo [{{ carried }}] {{ start.second.stdout }}"] }
"#,
    );
    let o = run_ok(pb);
    let r: serde_json::Value = serde_json::from_str(result(&o, "start")).unwrap();
    // A shell task's result is its `{exit_code, stdout, stderr}` object
    // (noetl/cli#133), so `third`'s echoed `1` is stdout text.
    assert_eq!(
        stdouts(&r),
        serde_json::json!({"first": {"v": 1}, "second": "got 1", "third": "1"})
    );
    assert_eq!(
        stdout_of(&o, "after"),
        "[] got 1",
        "task `set` does not outlive the step; the step result exposes each label"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// Review r13: an object task result without its own `data` is also visible
/// to later tasks as `<label>.data` (the worker's synthetic alias); a result
/// with a real `data` keeps it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pipeline_task_result_has_the_worker_data_alias() {
    let dir = scratch("pipeline-data");
    let pb = write(
        &dir,
        r#"workflow:
  - step: start
    tool:
      - name: first
        kind: noop
        result: { v: 1 }
      - name: wrapped
        kind: noop
        result: { data: { m: 2 } }
      - name: second
        kind: shell
        cmds: ["echo {{ first.data.v }} {{ first.v }} {{ wrapped.data.m }}"]
"#,
    );
    let o = run_ok(pb);
    let r: serde_json::Value = serde_json::from_str(result(&o, "start")).unwrap();
    assert_eq!(
        stdouts(&r),
        serde_json::json!({"first": {"v": 1}, "wrapped": {"data": {"m": 2}}, "second": "1 1 2"})
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// Review r13: a task's dotted `set:` key writes into the object at its root
/// (the worker's `set_nested_var`), so later tasks see the merged object; a
/// two-part key whose root is not an object is dropped, as on the worker.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pipeline_task_set_nests_dotted_keys_like_the_worker() {
    let dir = scratch("pipeline-nested-set");
    let pb = write(
        &dir,
        r#"workflow:
  - step: start
    tool:
      - name: a
        kind: noop
        result: { v: 1 }
        set:
          acc.n: "{{ output.v }}"
          acc.deep.k: x
          flat: plain
      - name: b
        kind: noop
        set:
          acc.m: 2
          flat.sub: lost
      - name: c
        kind: shell
        cmds: ["echo '{{ acc }}|{{ acc.n }} {{ acc.deep.k }} {{ acc.m }}|{{ flat }} [{{ flat.sub }}]'"]
"#,
    );
    let o = run_ok(pb);
    let r = stdouts(&serde_json::from_str(result(&o, "start")).unwrap());
    let c = r["c"].as_str().unwrap_or_else(|| panic!("{r}"));
    let parts: Vec<&str> = c.split('|').collect();
    assert_eq!(parts.len(), 3, "{parts:?}");
    let acc: serde_json::Value = serde_json::from_str(parts[0]).unwrap();
    assert_eq!(acc, serde_json::json!({"n": 1, "deep": {"k": "x"}, "m": 2}));
    assert_eq!(parts[1], "1 x 2");
    assert_eq!(parts[2], "plain []");
    std::fs::remove_dir_all(&dir).ok();
}

/// Review r13: like the worker's `task_sequence`, a task's `input:` is
/// rendered and bound before its own tool is rendered (here the `path` of a
/// `kind: playbook` task), for that task only; `args:` is read the same way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pipeline_task_input_drives_its_own_tool_config() {
    let dir = scratch("pipeline-input");
    std::fs::write(
        dir.join("child.yaml"),
        format!("{HEAD}workflow:\n  - step: start\n    tool: {{ kind: shell, cmds: [\"echo child\"] }}\n"),
    )
    .unwrap();
    let pb = write(
        &dir,
        r#"workload:
  file: child
workflow:
  - step: start
    tool:
      - name: sub
        kind: playbook
        input:
          target: "{{ workload.file }}.yaml"
        path: "{{ target }}"
        return_result: true
      - name: say
        kind: shell
        args: { who: "{{ sub.stdout }}" }
        cmds: ["echo got {{ who }} [{{ target }}]"]
      - name: later
        kind: shell
        cmds: ["echo [{{ who }}]"]
"#,
    );
    let o = run_ok(pb);
    let r = stdouts(&serde_json::from_str(result(&o, "start")).unwrap());
    assert_eq!(r["say"], "got child []", "{r}");
    assert_eq!(r["later"], "[]", "a task's input is gone after the task");
    std::fs::remove_dir_all(&dir).ok();
}

/// Review r2: the pipeline item shape is the core parser's call (serde's
/// `PipelineItem`, flat tried first), so `{kind: {kind: shell, ...}}` is a
/// nested task labelled `kind`, as on the server, not a malformed flat task.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pipeline_task_labelled_kind_is_nested_like_the_server() {
    let dir = scratch("pipeline-kind-label");
    let pb = write(
        &dir,
        r#"workflow:
  - step: start
    tool:
      - kind:
          kind: shell
          cmds: [echo k]
      - name: after
        kind: shell
        cmds: ["echo got {{ kind.stdout }}"]
"#,
    );
    let o = run_ok(pb);
    let r: serde_json::Value = serde_json::from_str(result(&o, "start")).unwrap();
    assert_eq!(stdouts(&r), serde_json::json!({"kind": "k", "after": "got k"}));
    std::fs::remove_dir_all(&dir).ok();
}

/// Review r14: an unnamed flat task and an explicitly empty nested label.
const UNLABELLED_PIPELINE: &str = r#"workflow:
  - step: start
    tool:
      - kind: shell
        cmds: [echo a]
        set: {x: "{{ output.stdout }}"}
      - "":
          kind: shell
          cmds: [echo b]
      - name: after
        kind: shell
        cmds: ["echo got {{ x }}"]
"#;

/// Review r14: absent and empty pipeline labels are accepted by the core
/// parser (its serializer sends `""`), so both `dsl validate` runtimes accept
/// them too.
#[test]
fn unlabelled_pipeline_tasks_validate_like_the_core() {
    let core = noetl_orchestrate_core::parse::parse_playbook(&format!("{HEAD}{UNLABELLED_PIPELINE}"))
        .expect("core accepts it");
    let wire = serde_json::to_value(&core.workflow[0].tool).unwrap();
    let labels: Vec<&str> = wire
        .as_array()
        .expect("a pipeline")
        .iter()
        .map(|t| t.as_object().unwrap().keys().next().unwrap().as_str())
        .collect();
    assert_eq!(labels, vec!["", "", "after"], "{wire:#}");

    let dir = scratch("unlabelled-validate");
    let pb = write(&dir, UNLABELLED_PIPELINE);
    for runtime in ["distributed", "local"] {
        let out = noetl(
            &dir,
            &["dsl", "validate", "--runtime", runtime, "--json", pb.to_str().unwrap()],
        );
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(out.status.success() && v[0]["valid"] == true, "{runtime}: {v:#}");
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// Review r14: unnamed tasks run locally like on the worker: the result sits
/// under `""` (a later unnamed task replaces it), the label is not bound, and
/// the task's `set:` still reaches later tasks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unlabelled_pipeline_tasks_run_like_the_worker() {
    let dir = scratch("unlabelled-run");
    let pb = write(&dir, UNLABELLED_PIPELINE);
    let o = run_ok(pb);
    let r: serde_json::Value = serde_json::from_str(result(&o, "start")).unwrap();
    assert_eq!(stdouts(&r), serde_json::json!({"": "b", "after": "got a"}));
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_eval_is_refused_not_skipped() {
    let dir = scratch("eval");
    let pb = write(
        &dir,
        r#"workflow:
  - step: start
    tool:
      - name: a
        kind: shell
        cmds: [echo a]
        eval:
          - expr: "{{ outcome.status == 'error' }}"
            do: retry
"#,
    );
    let msg = run_err(pb);
    assert!(
        msg.contains("tool `eval:` flow control") && msg.contains("not supported by the local runtime"),
        "{msg}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

// --------------------------------------------------------------------------
// Transition shim
// --------------------------------------------------------------------------

#[test]
fn case_still_routes_with_a_deprecation_warning() {
    let dir = scratch("case");
    let pb = write(
        &dir,
        r#"workflow:
  - step: start
    tool: { kind: shell, cmds: [echo s] }
    case:
      - when: "{{ 1 == 1 }}"
        then:
          - step: done
  - step: done
    tool: { kind: shell, cmds: [echo d] }
"#,
    );
    let out = noetl(&dir, &["run", "-r", "local", "--json", pb.to_str().unwrap()]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let outcome: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(outcome["executed_steps"], serde_json::json!(["start", "done"]));

    let out = noetl(&dir, &["run", "-r", "local", pb.to_str().unwrap()]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let lines = dialect_lines(&stderr);
    assert_eq!(lines.len(), 1, "{stderr}");
    assert!(
        lines[0].contains("step 'start': `case:` is rejected by the server"),
        "{}",
        lines[0]
    );
    std::fs::remove_dir_all(&dir).ok();
}

fn legacy_next(dir: &Path, action: &str) -> PathBuf {
    let echo = |n: &str| format!("  - step: {n}\n    tool: {{ kind: shell, cmds: [echo {n}] }}\n");
    write(
        dir,
        &format!(
            r#"workload:
  action: {action}
workflow:
  - step: start
    tool: {{ kind: shell, cmds: [echo s] }}
    next:
      - when: "{{{{ workload.action == 'a' }}}}"
        then:
          - step: a
      - when: "{{{{ workload.action == 'b' }}}}"
        then:
          - step: b
      - step: fallback
{}{}{}"#,
            echo("a"),
            echo("b"),
            echo("fallback")
        ),
    )
}

#[test]
fn legacy_when_then_next_routes_as_before_with_a_warning() {
    let dir = scratch("legacy-next");
    for (action, expect) in [("a", "a"), ("b", "b"), ("z", "fallback")] {
        let pb = legacy_next(&dir, action);
        let out = noetl(&dir, &["run", "-r", "local", "--json", pb.to_str().unwrap()]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{stderr}");
        let outcome: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            outcome["executed_steps"],
            serde_json::json!(["start", expect]),
            "{action}"
        );
    }
    let out = noetl(&dir, &["run", "-r", "local", legacy_next(&dir, "a").to_str().unwrap()]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let lines = dialect_lines(&stderr);
    assert_eq!(lines.len(), 1, "{stderr}");
    assert!(
        lines[0].contains("step 'start': legacy `next: [{when, then}]`"),
        "{}",
        lines[0]
    );

    // The server's verdict: invalid.
    let out = noetl(
        &dir,
        &[
            "dsl",
            "validate",
            "--runtime",
            "distributed",
            legacy_next(&dir, "a").to_str().unwrap(),
        ],
    );
    assert!(!out.status.success());
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_next_that_does_not_translate_exactly_is_refused() {
    let dir = scratch("legacy-next-bad");
    let pb = write(
        &dir,
        "workflow:\n  - step: start\n    tool: { kind: noop }\n    next:\n      - when: '{{ true }}'\n        then:\n          - step: a\n            when: '{{ false }}'\n  - step: a\n    tool: { kind: noop }\n",
    );
    let msg = run_err(pb);
    assert!(
        msg.contains("next[0].then[0]: only plain `{step: <name>}` targets"),
        "{msg}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

fn no_start(dir: &Path, entry: Option<&str>) -> PathBuf {
    let executor = entry
        .map(|e| format!("executor:\n  spec:\n    entry_step: {e}\n"))
        .unwrap_or_default();
    let echo = |n: &str| format!("  - step: {n}\n    tool: {{ kind: shell, cmds: [echo {n}] }}\n");
    write(dir, &format!("{executor}workflow:\n{}{}", echo("a"), echo("b")))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn entry_precedence_is_target_then_start_then_entry_step_then_first() {
    let dir = scratch("entry");
    // No start, no entry_step: workflow[0].
    assert_eq!(run_ok(no_start(&dir, None)).executed_steps, vec!["a"]);
    // entry_step.
    assert_eq!(run_ok(no_start(&dir, Some("b"))).executed_steps, vec!["b"]);
    // --target beats everything.
    assert_eq!(run_target(no_start(&dir, Some("b")), "a").executed_steps, vec!["a"]);
    // A real `start` beats entry_step.
    let pb = write(
        &dir,
        "executor:\n  spec:\n    entry_step: b\nworkflow:\n  - step: b\n    tool: { kind: shell, cmds: [echo b] }\n  - step: start\n    tool: { kind: shell, cmds: [echo s] }\n",
    );
    assert_eq!(run_ok(pb).executed_steps, vec!["start"]);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn missing_start_and_missing_tool_warn() {
    let dir = scratch("shim-warn");
    let pb = write(
        &dir,
        "workflow:\n  - step: first\n    tool: { kind: shell, cmds: [echo f] }\n    next: bare\n  - step: bare\n",
    );
    let out = noetl(&dir, &["run", "-r", "local", pb.to_str().unwrap()]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let lines = dialect_lines(&stderr);
    assert_eq!(lines.len(), 2, "{stderr}");
    assert!(
        lines
            .iter()
            .any(|l| l.contains("no step named `start`") && l.contains("'first'")),
        "{stderr}"
    );
    assert!(
        lines.iter().any(|l| l.contains("step 'bare': a step without `tool:`")),
        "{stderr}"
    );
    // Owner decision (Dec 4 2026): one removal promise for every deprecated
    // form, the same text as the `case:` warning.
    for l in &lines {
        assert!(l.contains(noetl::local_dialect::CASE_REMOVAL), "{l}");
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn unknown_keys_warn_and_strict_refuses_before_any_step() {
    let dir = scratch("unknown");
    let pb = write(
        &dir,
        &format!(
            "workflow:\n  - step: start\n    retries: 3\n    tool: {{ kind: shell, cmds: ['touch \"{}/RAN\"'] }}\n",
            dir.display()
        ),
    );
    let out = noetl(&dir, &["run", "-r", "local", pb.to_str().unwrap()]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let lines = dialect_lines(&stderr);
    assert_eq!(lines.len(), 1, "{stderr}");
    assert!(
        lines[0].contains("step 'start': unknown key 'workflow[0].retries'"),
        "{}",
        lines[0]
    );
    std::fs::remove_file(dir.join("RAN")).unwrap();

    let out = noetl(&dir, &["run", "-r", "local", "--strict", pb.to_str().unwrap()]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(
        stderr.contains("error[dialect]:") && stderr.contains("retries"),
        "{stderr}"
    );
    assert!(!dir.join("RAN").exists(), "a step ran under --strict");
    std::fs::remove_dir_all(&dir).ok();
}

// --------------------------------------------------------------------------
// noetl dsl validate
// --------------------------------------------------------------------------

#[test]
fn dsl_validate_local_vs_distributed_verdicts() {
    let dir = scratch("validate");
    let clean = dir.join("clean.yaml");
    std::fs::write(
        &clean,
        format!("{HEAD}workflow:\n  - step: start\n    tool: {{ kind: shell, command: echo hi }}\n"),
    )
    .unwrap();
    let case = dir.join("case.yaml");
    std::fs::write(
        &case,
        format!(
            "{HEAD}workflow:\n  - step: start\n    tool: {{ kind: noop }}\n    case:\n      - when: '{{{{ true }}}}'\n        then: [{{ step: start }}]\n"
        ),
    )
    .unwrap();
    let provider = dir.join("provider.yaml");
    std::fs::write(
        &provider,
        format!("{HEAD}workflow:\n  - step: start\n    tool: {{ kind: provider, provider: gcp, action: noop }}\n"),
    )
    .unwrap();
    let files = [
        clean.to_str().unwrap(),
        case.to_str().unwrap(),
        provider.to_str().unwrap(),
    ];

    // Local: all three load (case with a warning).
    let mut args = vec!["dsl", "validate", "--runtime", "local", "--json"];
    args.extend(files);
    let out = noetl(&dir, &args);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(v.as_array().unwrap().iter().all(|f| f["valid"] == true), "{v:#}");
    assert_eq!(v[1]["warnings"].as_array().unwrap().len(), 1);

    // Local strict: the case warning becomes an error.
    let mut args = vec!["dsl", "validate", "--strict"];
    args.extend(files);
    assert!(!noetl(&dir, &args).status.success());

    // Distributed: the server's verdict. Clean passes, case and provider fail.
    let mut args = vec!["dsl", "validate", "--runtime", "distributed", "--json"];
    args.extend(files);
    let out = noetl(&dir, &args);
    assert!(!out.status.success(), "case and provider are invalid on the server");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v[0]["valid"], true, "{v:#}");
    assert_eq!(v[1]["valid"], false);
    assert!(
        v[1]["errors"][0]
            .as_str()
            .unwrap()
            .contains("'case' blocks are not allowed"),
        "{v:#}"
    );
    assert_eq!(v[2]["valid"], false);
    assert!(
        v[2]["errors"][0]
            .as_str()
            .unwrap()
            .contains("kind 'provider' runs only on the local CLI runtime; the server rejects it"),
        "{v:#}"
    );

    // Human output names each file and ends with a summary.
    let mut args = vec!["dsl", "validate", "--runtime", "distributed"];
    args.extend(files);
    let text = String::from_utf8_lossy(&noetl(&dir, &args).stdout).to_string();
    assert!(
        text.contains("ok   ") && text.contains("FAIL ") && text.contains("1 valid, 2 invalid"),
        "{text}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// Review r1: the shim takes `executor:` and the CLI-only tool specs out
/// before the core parse, so the core cannot see a typo inside them.  The
/// shim reports unknown keys there itself, with the path, as warnings
/// (errors under --strict).
#[test]
fn unknown_keys_in_cli_only_constructs_are_findings_with_their_path() {
    let dir = scratch("cli-only-unknown");
    let pb = write(
        &dir,
        r#"executor:
  profile: local
  specc: { entry_step: start }
  spec: { entry_stepp: start }
  requires: { tool: [shell] }
workflow:
  - step: start
    tool: { kind: auth, provider: gcp, scope: [x] }
    next: out
  - step: out
    tool:
      kind: sink
      formt: json
      target: { type: file, path: out.json, mode: append }
    next: piped
  - step: piped
    tool:
      - name: p
        kind: provider
        provider: gcp
        action: noop
        dryrun: true
"#,
    );
    let out = noetl(&dir, &["dsl", "validate", "--json", pb.to_str().unwrap()]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let paths: Vec<&str> = v[0]["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|w| w["rule"] == "unknown_key")
        .map(|w| w["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        paths,
        vec![
            "executor.specc",
            "executor.spec.entry_stepp",
            "executor.requires.tool",
            "workflow[0].tool.scope",
            "workflow[1].tool.formt",
            "workflow[1].tool.target.mode",
            "workflow[2].tool[0].dryrun",
        ],
        "{v:#}"
    );
    let msgs = v[0]["warnings"].to_string();
    assert!(
        msgs.contains("unknown key 'workflow[1].tool.formt' is ignored"),
        "{msgs}"
    );

    let out = noetl(&dir, &["dsl", "validate", "--strict", pb.to_str().unwrap()]);
    assert!(
        !out.status.success(),
        "--strict refuses unknown keys in CLI-only constructs"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// Review r2: a key of a shared tool kind that the local decode would drop
/// (`commmand:` on a shell tool, which otherwise runs an empty tool that
/// "succeeds") is a `local_runtime` finding with its path, single tool and
/// pipeline task alike; `--strict` refuses it before any step runs.
#[test]
fn locally_discarded_keys_of_shared_tool_kinds_are_findings() {
    let dir = scratch("shared-discarded");
    let pb = write(
        &dir,
        &format!(
            r#"workflow:
  - step: start
    tool: {{ kind: shell, commmand: echo unsafe }}
    next: piped
  - step: piped
    tool:
      - name: p
        kind: http
        url: http://127.0.0.1:9/x
        set: {{ ok: yes }}
        bodyy: x
      - q:
          kind: shell
          cmds: ['touch "{d}/RAN"']
          input: {{ a: 1 }}
"#,
            d = dir.display()
        ),
    );
    let out = noetl(&dir, &["dsl", "validate", "--json", pb.to_str().unwrap()]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let ws = v[0]["warnings"].as_array().unwrap();
    let paths: Vec<&str> = ws
        .iter()
        .filter(|w| w["rule"] == "local_runtime")
        .map(|w| w["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        paths,
        // A task's `input:` is read (bound for the task, review r13).
        vec!["workflow[0].tool.commmand", "workflow[1].tool[0].bodyy"],
        "{v:#}"
    );
    let msgs = v[0]["warnings"].to_string();
    assert!(
        msgs.contains("'workflow[0].tool.commmand' is not read by the local `kind: shell` tool"),
        "{msgs}"
    );

    let out = noetl(&dir, &["run", "-r", "local", "--strict", pb.to_str().unwrap()]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(
        stderr.contains("error[dialect]:") && stderr.contains("commmand"),
        "{stderr}"
    );
    assert!(!dir.join("RAN").exists(), "a step ran under --strict");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn dsl_validate_walks_directories_for_playbooks_only() {
    let dir = scratch("validate-dir");
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::write(
        dir.join("sub/pb.yaml"),
        format!("{HEAD}workflow:\n  - step: start\n    tool: {{ kind: noop }}\n"),
    )
    .unwrap();
    std::fs::write(dir.join("sub/deploy.yaml"), "apiVersion: apps/v1\nkind: Deployment\n").unwrap();
    let out = noetl(&dir, &["dsl", "validate", "--json", dir.join("sub").to_str().unwrap()]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 1, "{v:#}");
    std::fs::remove_dir_all(&dir).ok();
}

/// Review r1: quiet (`--json`) wins over `--verbose`.  Loops, pipelines,
/// routing, fan-out, a skipped step, a sub-playbook and dialect findings all
/// stay off stderr; the one `runtime:` provenance line is all there is, and
/// stdout is only the JSON outcome.
#[test]
fn json_with_verbose_keeps_stderr_free_of_progress() {
    let dir = scratch("json-verbose");
    let child = dir.join("child.yaml");
    std::fs::write(
        &child,
        format!(
            "{HEAD}workflow:\n  - step: start\n    vars: {{ v: x }}\n    tool: {{ kind: shell, cmds: [echo child] }}\n"
        ),
    )
    .unwrap();
    let pb = write(
        &dir,
        &format!(
            r#"workflow:
  - step: start
    loop: {{ in: "[1, 2]", iterator: n, spec: {{ mode: parallel }} }}
    tool: {{ kind: shell, cmds: ["echo {{{{ n }}}}"] }}
    next:
      spec: {{ mode: inclusive }}
      arcs:
        - step: piped
        - step: gated
          when: "{{{{ 1 == 1 }}}}"
        - step: never
          when: "{{{{ 1 == 2 }}}}"
  - step: piped
    tool:
      - {{ name: one, kind: shell, cmds: [echo 1] }}
      - {{ name: two, kind: shell, cmds: [echo 2] }}
  - step: gated
    when: "{{{{ false }}}}"
    tool: {{ kind: noop }}
    next: sub
  - step: sub
    tool: {{ kind: playbook, path: "{child}", return_result: true }}
  - step: never
    tool: {{ kind: noop }}
"#,
            child = child.display()
        ),
    );
    let out = noetl(
        &dir,
        &["run", "-r", "local", "--json", "--verbose", pb.to_str().unwrap()],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(
        stderr, "runtime: local (--runtime flag)\n",
        "quiet stderr with --verbose"
    );
    let outcome: serde_json::Value = serde_json::from_slice(&out.stdout).expect("stdout is only the JSON outcome");
    assert_eq!(outcome["status"], "ok");
    assert_eq!(
        outcome["executed_steps"],
        serde_json::json!(["start", "piped", "sub"]),
        "{outcome:#}"
    );

    // Without --json, --verbose does print progress (the gate is quiet, not
    // verbose).
    let out = noetl(&dir, &["run", "-r", "local", "--verbose", pb.to_str().unwrap()]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("Loop over 2 item(s)"), "{stderr}");
    assert!(stderr.contains("skipped (when guard"), "{stderr}");
    std::fs::remove_dir_all(&dir).ok();
}

/// Review r2: the README states the quiet-mode contract the test above
/// enforces: warnings are suppressed, the one `runtime:` provenance line is
/// not.
#[test]
fn readme_documents_the_quiet_mode_provenance_exception() {
    let readme = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("README.md")).unwrap();
    let flat = readme.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        flat.contains("Warnings are suppressed in quiet mode")
            && flat.contains("still prints its one `runtime: …` provenance line to stderr"),
        "README must document that quiet mode keeps the runtime provenance line"
    );
    assert!(
        !flat.contains("keeps stderr free of human output"),
        "README must not claim quiet stderr is empty"
    );
}

/// Review r1: a directory with one valid playbook and one broken file must
/// not pass.  Malformed or unreadable YAML is an invalid verdict (non-zero
/// exit), not "not a playbook"; well-formed non-playbook YAML (including a
/// multi-document manifest) is still skipped.
#[test]
fn dsl_validate_reports_malformed_and_unreadable_yaml_in_a_directory() {
    let dir = scratch("validate-broken");
    let tree = dir.join("tree");
    std::fs::create_dir_all(&tree).unwrap();
    std::fs::write(
        tree.join("a_ok.yaml"),
        format!("{HEAD}workflow:\n  - step: start\n    tool: {{ kind: noop }}\n"),
    )
    .unwrap();
    std::fs::write(
        tree.join("b_broken.yaml"),
        format!("{HEAD}workflow:\n  - step: start\n    tool: {{ kind: noop\n"),
    )
    .unwrap();
    std::fs::write(
        tree.join("c_manifests.yaml"),
        "apiVersion: v1\nkind: ConfigMap\n---\napiVersion: v1\nkind: Secret\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let locked = tree.join("d_locked.yaml");
        std::fs::write(&locked, format!("{HEAD}workflow: []\n")).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    }
    // Root can read a 0o000 file; only expect the unreadable verdict when the
    // permission bit actually bites.
    let locked_bites = cfg!(unix) && std::fs::read(tree.join("d_locked.yaml")).is_err();

    let out = noetl(&dir, &["dsl", "validate", "--json", tree.to_str().unwrap()]);
    assert!(!out.status.success(), "a broken file must fail the run");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let got: Vec<(String, bool)> = v
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            let name = Path::new(f["file"].as_str().unwrap())
                .file_name()
                .unwrap()
                .to_string_lossy()
                .to_string();
            (name, f["valid"].as_bool().unwrap())
        })
        .collect();
    let mut want = vec![("a_ok.yaml".to_string(), true), ("b_broken.yaml".to_string(), false)];
    if locked_bites {
        want.push(("d_locked.yaml".to_string(), false));
    }
    assert_eq!(got, want, "{v:#}");
    assert!(
        v[1]["errors"][0].as_str().unwrap().contains("not well-formed YAML"),
        "{v:#}"
    );
    if locked_bites {
        assert!(
            v[2]["errors"][0].as_str().unwrap().contains("cannot read file"),
            "{v:#}"
        );
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(tree.join("d_locked.yaml"), std::fs::Permissions::from_mode(0o644)).ok();
    }
    std::fs::remove_dir_all(&dir).ok();
}

// --------------------------------------------------------------------------
// Tool `retry:` (noetl/tools#127): one retry engine, in noetl-tools
// --------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_retry_block_is_accepted_and_a_success_runs_once() {
    let dir = scratch("retry");
    let log = dir.join("runs.log");
    let pb = write(
        &dir,
        &format!(
            r#"workflow:
  - step: start
    tool:
      kind: shell
      command: "echo run >> {log} && echo done"
      retry: {{max_retries: 2, initial_delay_ms: 1}}
    next: p
  - step: p
    tool:
      - {{name: a, kind: shell, cmds: ["echo a"], retry: {{max_retries: 1}}}}
"#,
            log = log.display()
        ),
    );
    let out = run_ok(pb);
    assert_eq!(stdout_of(&out, "start"), "done");
    assert_eq!(
        std::fs::read_to_string(&log).unwrap().lines().count(),
        1,
        "a success runs once"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn malformed_tool_retry_refuses_the_playbook_before_any_step() {
    let dir = scratch("retry-bad");
    let ran = dir.join("RAN");
    let pb = write(
        &dir,
        &format!(
            "workflow:\n  - step: start\n    tool: {{ kind: shell, command: 'touch {}', retry: 3 }}\n",
            ran.display()
        ),
    );
    let err = run_err(pb);
    assert!(err.contains("workflow[0].tool.retry"), "{err}");
    assert!(!ran.exists(), "a step ran");
    std::fs::remove_dir_all(&dir).ok();
}

/// Codex r3: workload keys have the server's shape (`state::build_context`):
/// visible bare, as `workload.k`, and as `ctx.k` (the server's `ctx` shim),
/// nested fields included, and in a step `when:`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workload_keys_are_visible_bare_and_namespaced_like_the_server() {
    let dir = scratch("workload-shape");
    let pb = write(
        &dir,
        r#"workload:
  who: world
  db: { host: h1 }
workflow:
  - step: start
    when: "{{ who == 'world' }}"
    tool: { kind: shell, cmds: ["echo {{ who }}/{{ workload.who }}/{{ ctx.who }}/{{ db.host }}/{{ workload.db.host }}"] }
"#,
    );
    let o = run_ok(pb);
    assert_eq!(o.executed_steps, vec!["start"]);
    assert_eq!(stdout_of(&o, "start"), "world/world/world/h1/h1");
    std::fs::remove_dir_all(&dir).ok();
}

/// Codex r4 finding 4: an override (`--set`, with or without the
/// `workload.` prefix) replaces the default under EVERY alias (`k`,
/// `workload.k`, `ctx.k`), and in a step `when:`; untouched keys keep their
/// default under every alias.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workload_overrides_reach_every_alias_in_the_parent() {
    let dir = scratch("workload-override");
    let pb = write(
        &dir,
        r#"workload:
  k: default
  other: keep
workflow:
  - step: start
    when: "{{ k != 'default' }}"
    tool: { kind: shell, cmds: ["echo {{ k }}/{{ workload.k }}/{{ ctx.k }}/{{ other }}/{{ workload.other }}/{{ ctx.other }}"] }
"#,
    );
    for key in ["k", "workload.k"] {
        let vars = std::collections::HashMap::from([(key.to_string(), "over".to_string())]);
        let scrub_lock = noetl_executor::secret_scrubber::test_lock();
        let o = PlaybookRunner::new(pb.clone())
            .with_quiet(true)
            .with_variables(vars)
            .run()
            .expect("playbook runs");
        drop(scrub_lock);
        assert_eq!(o.executed_steps, vec!["start"], "--set {key}=over");
        assert_eq!(
            stdout_of(&o, "start"),
            "over/over/over/keep/keep/keep",
            "--set {key}=over"
        );
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// Codex r4 finding 4, child side: a sub-playbook's `input` (and the step
/// `args` that becomes it) overrides the child's defaults under every alias;
/// child keys the input does not set keep their defaults under every alias;
/// and the parent's own `--set` override does not leak into the child's
/// workload key of the same name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sub_playbook_input_overrides_every_alias_in_the_child() {
    let dir = scratch("workload-override-child");
    let child = dir.join("child.yaml");
    std::fs::write(
        &child,
        format!(
            "{HEAD}workload:\n  k: child-default\n  j: jd\n  shared: child-own\nworkflow:\n  - step: start\n    tool: {{ kind: shell, cmds: [\"echo {{{{ k }}}}/{{{{ workload.k }}}}/{{{{ ctx.k }}}}/{{{{ j }}}}/{{{{ workload.j }}}}/{{{{ ctx.j }}}}/{{{{ shared }}}}/{{{{ workload.shared }}}}/{{{{ ctx.shared }}}}\"] }}\n"
        ),
    )
    .unwrap();
    let pb = write(
        &dir,
        &format!(
            r#"workload:
  who: parent
  shared: parent-default
workflow:
  - step: start
    tool:
      kind: playbook
      path: "{child}"
      input: {{ k: "from-{{{{ who }}}}" }}
      return_result: true
    next: via_args
  - step: via_args
    args: {{ k: "args-{{{{ workload.who }}}}" }}
    tool:
      kind: playbook
      path: "{child}"
      return_result: true
"#,
            child = child.display()
        ),
    );
    let vars = std::collections::HashMap::from([("shared".to_string(), "parent-set".to_string())]);
    let scrub_lock = noetl_executor::secret_scrubber::test_lock();
    let o = PlaybookRunner::new(pb)
        .with_quiet(true)
        .with_variables(vars)
        .run()
        .expect("playbook runs");
    drop(scrub_lock);
    assert_eq!(
        stdout_of(&o, "start"),
        "from-parent/from-parent/from-parent/jd/jd/jd/child-own/child-own/child-own"
    );
    assert_eq!(
        stdout_of(&o, "via_args"),
        "args-parent/args-parent/args-parent/jd/jd/jd/child-own/child-own/child-own"
    );
    std::fs::remove_dir_all(&dir).ok();
}
