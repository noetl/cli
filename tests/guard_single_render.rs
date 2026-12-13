//! Step `when:` and transition guards are rendered exactly once, as on the
//! server (review r9 #1).  `workload: {a: b, b: false}` with `when: "{{ a }}"`
//! renders to the string `b`, which is truthy; it must not be substituted a
//! second time to `false`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use noetl::PlaybookRunner;

fn run(name: &str, body: &str) -> BTreeMap<String, String> {
    let dir = std::env::temp_dir().join(format!("noetl-guard-once-{}-{}", name, std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file: PathBuf = dir.join(format!("{name}.yaml"));
    std::fs::write(
        &file,
        format!(
            r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: {{ name: {name} }}
workload: {{ a: b, b: false, c: gated }}
workflow:
{body}"#
        ),
    )
    .unwrap();
    let scrub_lock = noetl_executor::secret_scrubber::test_lock();
    let outcome = PlaybookRunner::new(file).with_quiet(true).run().expect("playbook runs");
    drop(scrub_lock);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(outcome.status, "ok", "{:?}", outcome.error);
    outcome.step_results
}

/// A shell step's stdout from its result (noetl/cli#133: the worker's
/// `{"exit_code", "stdout", "stderr"}` object, stdout untrimmed).
fn stdout(results: &BTreeMap<String, String>, step: &str) -> Option<String> {
    let result: serde_json::Value = serde_json::from_str(results.get(step)?).expect("a JSON result");
    assert_eq!(result["exit_code"], 0, "{step}: {result}");
    Some(result["stdout"].as_str().expect("stdout is a string").to_string())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_when_renders_once() {
    let results = run(
        "step_when",
        r#"  - step: start
    next: [ { step: gated } ]
  - step: gated
    when: "{{ a }}"
    tool: { kind: shell, cmds: [ 'echo false' ] }
"#,
    );
    assert_eq!(stdout(&results, "gated").as_deref(), Some("false\n"), "{results:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transition_when_renders_once() {
    let results = run(
        "arc_when",
        r#"  - step: start
    next: [ { step: routed, when: "{{ a }}" } ]
  - step: routed
    tool: { kind: shell, cmds: [ 'echo ran' ] }
"#,
    );
    assert_eq!(stdout(&results, "routed").as_deref(), Some("ran\n"), "{results:?}");
}

/// `c` is `gated`, the name of a step and of a `set` variable whose value is
/// `false`: the guard value is the string `gated` (truthy), not that variable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_value_naming_a_step_is_data() {
    let results = run(
        "names_step",
        r#"  - step: start
    next: [ { step: gated } ]
  - step: gated
    tool: { kind: shell, cmds: [ 'echo false' ] }
    set: { gated: "false" }
    next: [ { step: after, when: "{{ c }}" } ]
  - step: after
    when: "{{ c }}"
    tool: { kind: shell, cmds: [ 'echo ran' ] }
"#,
    );
    assert_eq!(stdout(&results, "after").as_deref(), Some("ran\n"), "{results:?}");
}

/// Control: a false value still skips.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_false_value_still_skips() {
    let results = run(
        "false_skips",
        r#"  - step: start
    next: [ { step: routed, when: "{{ b }}" } ]
  - step: routed
    tool: { kind: shell, cmds: [ 'echo ran' ] }
"#,
    );
    assert!(!results.contains_key("routed"), "{results:?}");
}
