//! `tool: { kind: shell, command: ... }` runs on the local runtime, as ONE
//! process (noetl/tools#126). Before noetl/cli#122, `Tool::Shell` only knew
//! `cmds` (defaulting to empty), so a `command:` step silently ran nothing
//! (product-fix plan #11).
//!
//! A shell step's result is the worker's `{exit_code, stdout, stderr}` object,
//! stdout as captured (not trimmed, noetl/cli#133).

use noetl::PlaybookRunner;
use std::path::PathBuf;

/// The `stdout` of a shell step's stored result (its JSON object text).
fn shell_stdout(result: &str) -> String {
    let value: serde_json::Value = serde_json::from_str(result).expect("a JSON shell result");
    assert_eq!(value["exit_code"], 0, "{value}");
    assert!(value["stderr"].is_string(), "{value}");
    value["stdout"]
        .as_str()
        .unwrap_or_else(|| panic!("no stdout: {value}"))
        .to_string()
}

fn write(name: &str, parent: &str, child: Option<&str>) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!("noetl-shell-command-{}-{}", name, std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    if let Some(child) = child {
        std::fs::write(dir.join("child.yaml"), child).unwrap();
    }
    let path = dir.join("p.yaml");
    std::fs::write(&path, parent).unwrap();
    (dir, path)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shell_command_alias_prints_hi() {
    let (dir, path) = write(
        "alias",
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: shell_command_alias }
workflow:
  - step: start
    tool: { kind: shell, command: "echo hi" }
"#,
        None,
    );
    let scrub_lock = noetl_executor::secret_scrubber::test_lock();
    let outcome = PlaybookRunner::new(path).with_quiet(true).run().unwrap();
    drop(scrub_lock);
    assert_eq!(outcome.status, "ok");
    let out = outcome.step_results.get("start").expect("start step has a result");
    assert_eq!(shell_stdout(out), "hi\n", "command: must run: {out:?}");
    let value: serde_json::Value = serde_json::from_str(out).unwrap();
    assert_eq!(value["stderr"], "", "{value}");
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shell_command_alias_in_sub_playbook() {
    let (dir, path) = write(
        "sub",
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: parent }
workflow:
  - step: start
    tool: { kind: playbook, path: child.yaml, return_result: true }
"#,
        Some(
            r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: child }
workflow:
  - step: start
    tool: { kind: shell, command: "echo hi-from-child" }
"#,
        ),
    );
    let scrub_lock = noetl_executor::secret_scrubber::test_lock();
    let outcome = PlaybookRunner::new(path).with_quiet(true).run().unwrap();
    drop(scrub_lock);
    let out = outcome.step_results.get("start").cloned().unwrap_or_default();
    assert!(out.contains("hi-from-child"), "{out:?}");
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shell_command_and_cmds_together_is_refused() {
    let (dir, path) = write(
        "both",
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: both }
workflow:
  - step: start
    tool: { kind: shell, command: "echo a", cmds: ["echo b"] }
"#,
        None,
    );
    let scrub_lock = noetl_executor::secret_scrubber::test_lock();
    let err = PlaybookRunner::new(path).with_quiet(true).run().unwrap_err();
    drop(scrub_lock);
    let msg = format!("{err:#}");
    assert!(msg.contains("step 'start'") && msg.contains("not both"), "{msg}");
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shell_command_multiline_is_one_process() {
    // A variable set on the first line is visible on the second: one script,
    // not one process per line.
    let (dir, path) = write(
        "multiline",
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: multiline }
workflow:
  - step: start
    tool:
      kind: shell
      command: |
        X=one-process
        echo "$X"
"#,
        None,
    );
    let scrub_lock = noetl_executor::secret_scrubber::test_lock();
    let outcome = PlaybookRunner::new(path).with_quiet(true).run().unwrap();
    drop(scrub_lock);
    let out = outcome.step_results.get("start").cloned().unwrap_or_default();
    assert_eq!(shell_stdout(&out), "one-process\n", "{out:?}");
    std::fs::remove_dir_all(&dir).ok();
}
