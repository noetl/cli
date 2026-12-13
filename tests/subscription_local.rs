//! `kind: subscription` runs on the local runtime through noetl-tools'
//! `SubscriptionTool` (the worker's code): one bounded operation, not a
//! listener. A `timer` source needs no broker.

use noetl::PlaybookRunner;
use std::path::PathBuf;

fn write(name: &str, body: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!("noetl-subtool-{}-{}", name, std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("p.yaml");
    std::fs::write(&path, body).unwrap();
    (dir, path)
}

fn run(path: PathBuf) -> anyhow::Result<noetl::RunOutcome> {
    let _scrub = noetl_executor::secret_scrubber::test_lock();
    PlaybookRunner::new(path).with_quiet(true).run()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_timer_poll_returns_one_tick_and_later_steps_read_it() {
    let (dir, path) = write(
        "timer",
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: poll_timer }
workload:
  site: ranch
workflow:
  - step: start
    next: [ { step: poll } ]
  - step: poll
    tool:
      kind: subscription
      source: timer
      every: 60s
      immediate: true
      payload: { site: "{{ workload.site }}" }
      batch: 10
      timeout_ms: 500
    next: [ { step: use } ]
  - step: use
    tool: { kind: shell, cmds: [ "echo count={{ poll.count }}" ] }
"#,
    );
    let outcome = run(path).expect("a timer poll runs locally");
    assert_eq!(outcome.status, "ok");
    let poll: serde_json::Value = serde_json::from_str(&outcome.step_results["poll"]).unwrap();
    assert_eq!(poll["count"], 1, "{poll:#}");
    assert_eq!(poll["source"], "timer");
    assert_eq!(poll["messages"][0]["data"]["site"], "ranch", "{poll:#}");
    assert_eq!(poll["messages"][0]["data"]["tick"], 1, "{poll:#}");
    let used: serde_json::Value = serde_json::from_str(&outcome.step_results["use"]).unwrap();
    assert_eq!(used["stdout"], "count=1\n", "{used}");
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_source_and_a_missing_credential_fail_the_step() {
    let (dir, path) = write(
        "bad",
        "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: { name: b }\nworkflow:\n  - step: start\n    tool: { kind: subscription, source: carrier_pigeon }\n",
    );
    let msg = format!("{:#}", run(path).unwrap_err());
    // noetl-tools 6.4.0 names no value in this error, so the source is not echoed.
    assert!(msg.contains("Unknown or unavailable subscription source"), "{msg}");
    std::fs::remove_dir_all(&dir).ok();

    let (dir, path) = write(
        "noauth",
        "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: { name: n }\nworkflow:\n  - step: start\n    tool: { kind: subscription, source: nats, auth: subtool_missing_alias, stream: S, consumer: C }\n",
    );
    let msg = format!("{:#}", run(path).unwrap_err());
    assert!(msg.contains("subtool_missing_alias"), "{msg}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn the_local_runtime_lists_the_subscription_kind() {
    let caps = noetl_executor::playbook::RuntimeCapabilities::local();
    assert!(caps.tools.iter().any(|t| t == "subscription"), "{:?}", caps.tools);
}
