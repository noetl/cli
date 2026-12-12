//! `kind: subscription` Pub/Sub `publish` / `poll` / `extend` / `ack` through
//! the real `noetl run` binary against a real Pub/Sub emulator.
//!
//! Skipped (and says so) unless `PUBSUB_EMULATOR_HOST` is set, so a plain
//! `cargo test` never needs a container. To run it:
//!
//! ```sh
//! podman run -d --rm --name noetl-pubsub-emu -p 127.0.0.1:8681:8085 \
//!   gcr.io/google.com/cloudsdktool/google-cloud-cli:emulators \
//!   gcloud beta emulators pubsub start --host-port=0.0.0.0:8085 --project=noetl-cli-test
//! PUBSUB_EMULATOR_HOST=127.0.0.1:8681 cargo test --test pubsub_emulator_local -- --nocapture
//! podman stop noetl-pubsub-emu
//! ```
//!
//! The playbooks name no `endpoint`: the tool takes the host from
//! `PUBSUB_EMULATOR_HOST`, as a user running against an emulator would, and
//! sends no credentials. Each run creates its own topic and subscription
//! (`noetl-cli-<pid>`); a guard deletes them even when an assertion fails.

use base64::Engine;
use std::process::Command;

const PROJECT: &str = "noetl-cli-test";

/// One request to the emulator's REST API; returns (status, body). The test
/// is synchronous (it runs the `noetl` binary), so each call gets its own
/// small runtime. An error is a value, so cleanup can ignore it.
fn try_emulator(host: &str, verb: &str, path: &str, body: &str) -> Result<(u16, String), String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    rt.block_on(async {
        let method = reqwest::Method::from_bytes(verb.as_bytes()).map_err(|e| e.to_string())?;
        let resp = reqwest::Client::new()
            .request(method, format!("http://{host}{path}"))
            .header("content-type", "application/json")
            .body(body.to_string())
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| format!("emulator at {host}: {e}"))?;
        Ok((resp.status().as_u16(), resp.text().await.unwrap_or_default()))
    })
}

fn emulator(host: &str, verb: &str, path: &str, body: &str) -> (u16, String) {
    try_emulator(host, verb, path, body).unwrap_or_else(|e| panic!("{e}"))
}

/// A topic and a subscription on the emulator, removed on drop. The guard
/// exists before the first resource does, so a failed setup still cleans up,
/// and its cleanup never panics (it may run while another panic unwinds).
struct Fixture {
    host: String,
    topic: String,
    sub: String,
}

impl Fixture {
    fn create(host: &str) -> Self {
        let id = format!("noetl-cli-{}", std::process::id());
        let f = Fixture {
            host: host.to_string(),
            topic: format!("{id}-t"),
            sub: format!("{id}-s"),
        };
        let (st, body) = emulator(host, "PUT", &format!("/v1/projects/{PROJECT}/topics/{}", f.topic), "{}");
        assert_eq!(st, 200, "create topic: {body}");
        let sub = serde_json::json!({
            "topic": format!("projects/{PROJECT}/topics/{}", f.topic),
            "ackDeadlineSeconds": 60
        });
        let (st, body) = emulator(
            host,
            "PUT",
            &format!("/v1/projects/{PROJECT}/subscriptions/{}", f.sub),
            &sub.to_string(),
        );
        assert_eq!(st, 200, "create subscription: {body}");
        f.warm_up();
        f
    }

    /// A cold emulator can answer the first pull late and empty, which would
    /// make the playbook's poll (one bounded call) see nothing right after its
    /// publish. Push one message through publish -> pull -> ack first.
    fn warm_up(&self) {
        let publish = serde_json::json!({"messages": [{"data": "d2FybQ=="}]}); // "warm"
        let (st, body) = emulator(
            &self.host,
            "POST",
            &format!("/v1/projects/{PROJECT}/topics/{}:publish", self.topic),
            &publish.to_string(),
        );
        assert_eq!(st, 200, "warm-up publish: {body}");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let (st, body) = emulator(
                &self.host,
                "POST",
                &format!("/v1/projects/{PROJECT}/subscriptions/{}:pull", self.sub),
                r#"{"maxMessages": 10, "returnImmediately": true}"#,
            );
            assert_eq!(st, 200, "warm-up pull: {body}");
            let pulled: serde_json::Value = serde_json::from_str(&body).unwrap();
            let ack_ids: Vec<&str> = pulled["receivedMessages"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| m["ackId"].as_str())
                .collect();
            if !ack_ids.is_empty() {
                let ack = serde_json::json!({ "ackIds": ack_ids });
                let (st, body) = emulator(
                    &self.host,
                    "POST",
                    &format!("/v1/projects/{PROJECT}/subscriptions/{}:acknowledge", self.sub),
                    &ack.to_string(),
                );
                assert_eq!(st, 200, "warm-up ack: {body}");
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the emulator never delivered the warm-up message"
            );
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = try_emulator(
            &self.host,
            "DELETE",
            &format!("/v1/projects/{PROJECT}/subscriptions/{}", self.sub),
            "",
        );
        let _ = try_emulator(
            &self.host,
            "DELETE",
            &format!("/v1/projects/{PROJECT}/topics/{}", self.topic),
            "",
        );
    }
}

fn noetl_run(playbook: &std::path::Path, host: &str, topic: &str, sub: &str) -> serde_json::Value {
    let home = tempfile::tempdir().unwrap();
    let o = Command::new(env!("CARGO_BIN_EXE_noetl"))
        .args(["run"])
        .arg(playbook)
        .args(["--runtime", "local", "--json"])
        .args(["--set", &format!("project={PROJECT}")])
        .args(["--set", &format!("topic={topic}")])
        .args(["--set", &format!("sub={sub}")])
        .env("HOME", home.path())
        .env("PUBSUB_EMULATOR_HOST", host)
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "noetl run failed:\n{}\n{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&o.stdout)))
}

fn step(v: &serde_json::Value, name: &str) -> serde_json::Value {
    let raw = v["step_results"][name]
        .as_str()
        .unwrap_or_else(|| panic!("no result for {name}: {v:#}"));
    serde_json::from_str(raw).unwrap_or_else(|e| panic!("{name}: {e}: {raw}"))
}

const PLAYBOOK: &str = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: pubsub_emulator_cli }
workflow:
  - step: emit
    tool:
      kind: subscription
      source: pubsub
      operation: publish
      project: "{{ workload.project }}"
      topic: "{{ workload.topic }}"
      data: { order_id: 7, note: "from noetl run" }
      attributes: { kind: order.created }
    next: [ { step: drain } ]
  - step: drain
    tool:
      kind: subscription
      source: pubsub
      operation: poll
      project: "{{ workload.project }}"
      subscription: "{{ workload.sub }}"
      ack: defer
      batch: 5
      timeout_ms: 5000
    next: [ { step: keep } ]
  - step: keep
    tool:
      kind: subscription
      source: pubsub
      operation: extend
      project: "{{ workload.project }}"
      subscription: "{{ workload.sub }}"
      ack_ids: "{{ drain.ack_ids }}"
      ack_deadline_seconds: 120
    next: [ { step: done } ]
  - step: done
    tool:
      kind: subscription
      source: pubsub
      operation: ack
      project: "{{ workload.project }}"
      subscription: "{{ workload.sub }}"
      ack_ids: "{{ drain.ack_ids }}"
    next: [ { step: again } ]
  - step: again
    tool:
      kind: subscription
      source: pubsub
      operation: poll
      project: "{{ workload.project }}"
      subscription: "{{ workload.sub }}"
      ack: defer
      timeout_ms: 1000
"#;

/// `extend` with `0` (alias `modify_ack_deadline`, one `ack_id`) releases a
/// message for immediate redelivery.
const RELEASE: &str = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: pubsub_emulator_release }
workflow:
  - step: emit
    tool:
      kind: subscription
      source: pubsub
      operation: publish
      project: "{{ workload.project }}"
      topic: "{{ workload.topic }}"
      messages: [ { data: one }, { data: two, attributes: { kind: second } } ]
    next: [ { step: drain } ]
  - step: drain
    tool:
      kind: subscription
      source: pubsub
      operation: poll
      project: "{{ workload.project }}"
      subscription: "{{ workload.sub }}"
      ack: defer
      batch: 1
      timeout_ms: 5000
    next: [ { step: release } ]
  - step: release
    tool:
      kind: subscription
      source: pubsub
      operation: modify_ack_deadline
      project: "{{ workload.project }}"
      subscription: "{{ workload.sub }}"
      ack_ids: "{{ drain.ack_ids }}"
      ack_deadline_seconds: 0
"#;

#[test]
fn publish_poll_extend_ack_through_noetl_run_against_a_real_emulator() {
    let Some(host) = std::env::var("PUBSUB_EMULATOR_HOST")
        .ok()
        .filter(|h| !h.trim().is_empty())
    else {
        eprintln!("SKIPPED: PUBSUB_EMULATOR_HOST is not set (see the module docs for how to start an emulator)");
        return;
    };
    let fx = Fixture::create(&host);
    let dir = tempfile::tempdir().unwrap();

    let file = dir.path().join("flow.yaml");
    std::fs::write(&file, PLAYBOOK).unwrap();
    let v = noetl_run(&file, &host, &fx.topic, &fx.sub);
    assert_eq!(v["status"], "ok", "{v:#}");

    let emit = step(&v, "emit");
    assert_eq!(emit["operation"], "publish", "{emit:#}");
    assert_eq!(emit["published_count"], 1);
    assert!(emit["message_id"].as_str().is_some_and(|s| !s.is_empty()), "{emit:#}");

    let drain = step(&v, "drain");
    assert_eq!(drain["count"], 1, "{drain:#}");
    assert_eq!(drain["acked"], false);
    assert_eq!(drain["messages"][0]["data"]["order_id"], 7, "{drain:#}");
    assert_eq!(drain["messages"][0]["attributes"]["kind"], "order.created", "{drain:#}");
    assert_eq!(drain["messages"][0]["id"], emit["message_id"], "{drain:#}");
    let ack_ids = drain["ack_ids"].as_array().expect("ack_ids");
    assert_eq!(ack_ids.len(), 1);

    let keep = step(&v, "keep");
    assert_eq!(keep["operation"], "extend", "{keep:#}");
    assert_eq!(
        (keep["requested"].clone(), keep["extended"].clone()),
        (1.into(), 1.into())
    );
    assert_eq!(keep["ack_deadline_seconds"], 120);

    let done = step(&v, "done");
    assert_eq!(done["operation"], "ack", "{done:#}");
    assert_eq!(
        (done["requested"].clone(), done["disposed"].clone()),
        (1.into(), 1.into()),
        "{done:#}"
    );
    assert_eq!(step(&v, "again")["count"], 0, "an acked message is not redelivered");

    // Release for redelivery: extend by 0 puts the first message back.
    let file = dir.path().join("release.yaml");
    std::fs::write(&file, RELEASE).unwrap();
    let v = noetl_run(&file, &host, &fx.topic, &fx.sub);
    assert_eq!(v["status"], "ok", "{v:#}");
    let released = step(&v, "release");
    assert_eq!(released["operation"], "extend", "{released:#}");
    assert_eq!(released["ack_deadline_seconds"], 0);
    // The message the release run drained is available again well inside the
    // 60 s lease, so only `extend` by 0 can have put it back. A pull can return
    // early or empty, so ask until it shows up (the emulator may hold the other
    // message under its own lease).
    let drained = step(&v, "drain");
    let drained_data = drained["messages"][0]["data"]
        .as_str()
        .expect("a text payload")
        .to_string();
    let wanted = base64::engine::general_purpose::STANDARD.encode(&drained_data);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let (released_again, last) = loop {
        let (st, body) = emulator(
            &host,
            "POST",
            &format!("/v1/projects/{PROJECT}/subscriptions/{}:pull", fx.sub),
            r#"{"maxMessages": 10, "returnImmediately": true}"#,
        );
        assert_eq!(st, 200, "{body}");
        let pulled: serde_json::Value = serde_json::from_str(&body).unwrap();
        let seen = pulled["receivedMessages"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|m| m["message"]["data"] == wanted.as_str());
        if seen || std::time::Instant::now() > deadline {
            break (seen, body);
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
    };
    assert!(
        released_again,
        "extend by 0 released {drained_data:?} for redelivery: {last}"
    );
    eprintln!("pubsub emulator e2e ran against {host}: publish -> poll -> extend -> ack OK");
}
