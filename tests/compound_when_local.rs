//! noetl/cli#112 — a compound `when:` on a `next.arcs` entry fired when it
//! evaluated to false, and the run still exited 0.
//!
//! The playbook is the issue's repro: one arc, both operands `"false"`, so
//! `false and false` must not reach `fired`. The single-comparison control
//! (same operands, no `and`) already behaved, and `or` of two false operands
//! failed the same way `and` did.

use noetl::PlaybookRunner;
use std::path::PathBuf;

fn write_playbook(name: &str, when: &str, a: &str, b: &str) -> (PathBuf, PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "noetl-when112-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let marker = dir.join("FIRED");
    let yaml = format!(
        r#"apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: {name}
  path: repro/{name}
executor:
  profile: local
  version: noetl-runtime/1
workload:
  out: "{out}"
  a: "{a}"
  b: "{b}"
workflow:
  - step: start
    desc: Single arc, so a false condition cannot be confused with an unreached step
    tool:
      kind: shell
      cmds:
        - echo start
    next:
      arcs:
        - step: fired
          when: '{when}'

  - step: fired
    desc: Should never run when the guard is false
    tool:
      kind: shell
      cmds:
        - |
          set -eu
          mkdir -p "{{{{ workload.out }}}}"
          touch "{{{{ workload.out }}}}/FIRED"
          echo fired
"#,
        out = dir.display(),
    );
    let path = dir.join("playbook.yaml");
    std::fs::write(&path, &yaml).unwrap();
    (dir, path, marker)
}

/// A shell step's stdout from its result (noetl/cli#133: the worker's
/// `{"exit_code", "stdout", "stderr"}` object, stdout untrimmed).
fn stdout_of(outcome: &noetl::RunOutcome, step: &str) -> Option<String> {
    let text = outcome.step_results.get(step)?;
    let result: serde_json::Value = serde_json::from_str(text).expect("a JSON result");
    assert_eq!(result["exit_code"], 0, "{step}: {result}");
    Some(result["stdout"].as_str().expect("stdout is a string").to_string())
}

fn run(path: PathBuf) -> noetl::RunOutcome {
    let _scrub = noetl_executor::secret_scrubber::test_lock();
    PlaybookRunner::new(path).with_quiet(true).run().expect("playbook runs")
}

/// The issue's repro. Both operands are `"false"`, so the arc must not fire
/// and `FIRED` must be absent. The run still exits successfully — the bug
/// was the fail-open direction, not a hard error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compound_and_of_two_false_operands_does_not_fire() {
    let (dir, path, marker) = write_playbook(
        "compound_when_and_false",
        r#"{{ workload.a == "true" and workload.b == "true" }}"#,
        "false",
        "false",
    );
    let outcome = run(path);
    assert_eq!(outcome.status, "ok");
    assert_eq!(stdout_of(&outcome, "start").as_deref(), Some("start\n"));
    assert!(
        !outcome.step_results.contains_key("fired"),
        "false and false took the arc; steps={:?}",
        outcome.executed_steps
    );
    assert!(!marker.exists(), "FIRED is present; it should not be");
    std::fs::remove_dir_all(&dir).ok();
}

/// `or` fails the same way: two false operands must not fire.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compound_or_of_two_false_operands_does_not_fire() {
    let (dir, path, marker) = write_playbook(
        "compound_when_or_false",
        r#"{{ workload.a == "true" or workload.b == "true" }}"#,
        "false",
        "false",
    );
    let outcome = run(path);
    assert_eq!(outcome.status, "ok");
    assert!(
        !outcome.step_results.contains_key("fired"),
        "false or false took the arc; steps={:?}",
        outcome.executed_steps
    );
    assert!(!marker.exists(), "FIRED is present; it should not be");
    std::fs::remove_dir_all(&dir).ok();
}

/// The guard must still open when the compound expression is actually true.
/// A fix that made every compound condition false would pass the repro and
/// break the path the condition exists for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compound_and_of_two_true_operands_fires() {
    let (dir, path, marker) = write_playbook(
        "compound_when_and_true",
        r#"{{ workload.a == "true" and workload.b == "true" }}"#,
        "true",
        "true",
    );
    let outcome = run(path);
    assert_eq!(outcome.status, "ok");
    assert_eq!(stdout_of(&outcome, "fired").as_deref(), Some("fired\n"));
    assert!(marker.exists(), "a true guard must take the arc");
    std::fs::remove_dir_all(&dir).ok();
}

/// One true operand is enough for `or`, and not enough for `and`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_true_operand_fires_or_and_not_and() {
    let (dir, path, marker) = write_playbook(
        "compound_when_or_one",
        r#"{{ workload.a == "true" or workload.b == "true" }}"#,
        "false",
        "true",
    );
    let outcome = run(path);
    assert_eq!(stdout_of(&outcome, "fired").as_deref(), Some("fired\n"));
    assert!(marker.exists());
    std::fs::remove_dir_all(&dir).ok();

    let (dir, path, marker) = write_playbook(
        "compound_when_and_one",
        r#"{{ workload.a == "true" and workload.b == "true" }}"#,
        "false",
        "true",
    );
    let outcome = run(path);
    assert!(
        !outcome.step_results.contains_key("fired"),
        "false and true took the arc; steps={:?}",
        outcome.executed_steps
    );
    assert!(!marker.exists());
    std::fs::remove_dir_all(&dir).ok();
}

/// Control from the issue: drop the `and` clause and the same operand
/// already kept the arc dark. This must stay dark.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_single_comparison_of_a_false_operand_does_not_fire() {
    let (dir, path, marker) = write_playbook("single_when_false", r#"{{ workload.a == "true" }}"#, "false", "false");
    let outcome = run(path);
    assert_eq!(outcome.status, "ok");
    assert!(!outcome.step_results.contains_key("fired"));
    assert!(!marker.exists());
    std::fs::remove_dir_all(&dir).ok();
}
