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
    assert_eq!(results.get("gated").map(String::as_str), Some("false"), "{results:?}");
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
    assert_eq!(results.get("routed").map(String::as_str), Some("ran"), "{results:?}");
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
    assert_eq!(results.get("after").map(String::as_str), Some("ran"), "{results:?}");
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
