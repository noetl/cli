//! `kind: playbook` on the local runtime hands the child's result to the
//! parent when `return_result: true` (same field as the cluster's
//! noetl-tools `PlaybookConfig`); without it the call is async and its
//! result is the start payload `{status: "started", path, async: true}`.
//!
//! A child step's result has the worker's shape (noetl/cli#133): a shell
//! step's is the `{"exit_code", "stdout", "stderr"}` object, so the child's
//! JSON object comes from a `kind: noop` `result:`.

use noetl::PlaybookRunner;
use std::path::PathBuf;

const CHILD: &str = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: child
workflow:
  - step: start
    next:
      - step: first
  - step: first
    tool:
      kind: shell
      cmds:
        - echo "first-{{ workload.word }}"
    next:
      - step: last
  - step: last
    tool:
      kind: noop
      result:
        word: "{{ workload.word }}"
        n: 3
"#;

fn fixture(name: &str, parent: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!("noetl-pbres-{}-{}", name, std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("child.yaml"), CHILD).unwrap();
    std::fs::write(dir.join("parent.yaml"), parent).unwrap();
    (dir.clone(), dir.join("parent.yaml"))
}

/// A successful shell step's result (noetl/cli#133): the worker's
/// `{"exit_code": 0, "stdout", "stderr"}` object; returns its raw stdout.
fn shell_stdout(result: &str) -> String {
    let value: serde_json::Value = serde_json::from_str(result).expect("a shell result is JSON");
    assert_eq!(value["exit_code"], 0, "{result}");
    assert_eq!(value["stderr"], "", "{result}");
    value["stdout"].as_str().expect("stdout is a string").to_string()
}

fn run(path: PathBuf) -> anyhow::Result<noetl::RunOutcome> {
    let _scrub = noetl_executor::secret_scrubber::test_lock();
    PlaybookRunner::new(path).with_quiet(true).run()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn return_result_hands_child_final_result_to_parent() {
    let (dir, parent) = fixture(
        "final",
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: parent
workflow:
  - step: start
    next:
      - step: call
  - step: call
    tool:
      kind: playbook
      path: child.yaml
      input:
        word: hi
      return_result: true
    vars:
      n: "{{ result.n }}"
    next:
      - step: use
  - step: use
    tool:
      kind: shell
      cmds:
        - echo "n={{ vars.n }}"
"#,
    );
    let outcome = run(parent).expect("parent runs");
    assert_eq!(outcome.status, "ok");
    let call: serde_json::Value = serde_json::from_str(&outcome.step_results["call"]).unwrap();
    assert_eq!(call["word"], "hi");
    assert_eq!(call["n"], 3);
    // The child's JSON result is addressable through `vars:` like any step.
    assert_eq!(shell_stdout(&outcome.step_results["use"]), "n=3\n");
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn result_step_selects_a_named_child_step() {
    let (dir, parent) = fixture(
        "named",
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: parent
workflow:
  - step: start
    next:
      - step: call
  - step: call
    tool:
      kind: playbook
      path: child.yaml
      input:
        word: yo
      return_result: true
      result_step: first
    next:
      - step: use
  - step: use
    tool:
      kind: shell
      cmds:
        - echo "saw {{ call.stdout | trim }}"
"#,
    );
    let outcome = run(parent).expect("parent runs");
    // The named child step is a shell step: its result is the worker's
    // object, stdout untrimmed, and the parent reads `call.stdout`.
    let call: serde_json::Value = serde_json::from_str(&outcome.step_results["call"]).unwrap();
    assert_eq!(
        call,
        serde_json::json!({"exit_code": 0, "stdout": "first-yo\n", "stderr": ""})
    );
    assert_eq!(shell_stdout(&outcome.step_results["use"]), "saw first-yo\n");
    std::fs::remove_dir_all(&dir).ok();
}

/// Without `return_result: true` the call is async on the server: the
/// worker's `PlaybookTool` returns the start payload `{status, execution_id,
/// path, async: true}`, which is the step's result.  Locally it is the same
/// minus the server-only child `execution_id` (codex r3 #1), never the
/// child's own result.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_return_result_the_step_result_is_the_start_payload() {
    let (dir, parent) = fixture(
        "legacy",
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: parent
workflow:
  - step: start
    next:
      - step: call
  - step: call
    tool:
      kind: playbook
      path: child.yaml
      input:
        word: zz
"#,
    );
    let outcome = run(parent).expect("parent runs");
    assert_eq!(outcome.status, "ok");
    let payload = serde_json::json!({"status": "started", "path": "child.yaml", "async": true});
    let call: serde_json::Value = serde_json::from_str(&outcome.step_results["call"]).unwrap();
    assert_eq!(call, payload, "{:?}", outcome.step_results);
    // The last step with a result is the call.
    let last: serde_json::Value = serde_json::from_str(outcome.final_result.as_deref().unwrap()).unwrap();
    assert_eq!(last, payload);
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_result_step_is_an_error_not_an_empty_result() {
    let (dir, parent) = fixture(
        "missing",
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: parent
workflow:
  - step: start
    next:
      - step: call
  - step: call
    tool:
      kind: playbook
      path: child.yaml
      input:
        word: q
      return_result: true
      result_step: nope
"#,
    );
    let err = run(parent).expect_err("a typo in result_step must fail the run");
    let msg = format!("{err:#}");
    assert!(msg.contains("result_step `nope`"), "{msg}");
    assert!(
        msg.contains("first, last"),
        "lists the steps that did produce results: {msg}"
    );
    std::fs::remove_dir_all(&dir).ok();
}
