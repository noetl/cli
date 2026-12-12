//! `kind: subscription` with `source: pubsub` and the `publish` / `extend`
//! operations (noetl-tools 6.4.0) on the local runtime, against an in-process
//! mock of the Pub/Sub REST API (`endpoint: http://127.0.0.1:<port>`, which
//! noetl-tools treats as an emulator: no `Authorization` header is sent).
//!
//! - the new keys are read (not reported as ignored) and reach the tool,
//!   rendered with the worker's typing;
//! - `publish` needs a `topic` and no `subscription`; a short name takes
//!   `project`;
//! - `poll` (`ack: defer`) -> `extend` (`lease_extend`, `modify_ack_deadline`)
//!   -> `ack` carries the ack ids from step to step;
//! - an ambiguous `publish` failure (5xx) is never retried by a step
//!   `retry:` block, so it cannot publish a message twice; other operations
//!   keep their retries;
//! - a compiled bundle records the `subscription` kind.
//!
//! The same flow against a real emulator is `tests/pubsub_emulator_local.rs`.

use base64::Engine;
use noetl::PlaybookRunner;
use std::path::PathBuf;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn write(name: &str, body: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!("noetl-pubsub-{}-{}", name, std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("p.yaml");
    std::fs::write(&file, body).unwrap();
    (dir, file)
}

fn run(file: PathBuf, endpoint: &str, extra: &[(&str, &str)]) -> anyhow::Result<noetl::RunOutcome> {
    let mut vars: std::collections::HashMap<String, String> =
        [("endpoint".to_string(), endpoint.to_string())].into_iter().collect();
    vars.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    let _scrub = noetl_executor::secret_scrubber::test_lock();
    PlaybookRunner::new(file).with_variables(vars).with_quiet(true).run()
}

fn result(outcome: &noetl::RunOutcome, step: &str) -> serde_json::Value {
    serde_json::from_str(&outcome.step_results[step])
        .unwrap_or_else(|e| panic!("{step}: {e}: {:?}", outcome.step_results))
}

const HEAD: &str = "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: { name: pubsub_local }\nworkflow:\n";

/// The request bodies a mock received on `suffix`, as JSON.
async fn bodies(server: &MockServer, suffix: &str) -> Vec<serde_json::Value> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path().ends_with(suffix))
        .map(|r| serde_json::from_slice(&r.body).unwrap_or(serde_json::Value::Null))
        .collect()
}

fn decode(data: &serde_json::Value) -> Vec<u8> {
    base64::engine::general_purpose::STANDARD
        .decode(data.as_str().expect("data is base64 text"))
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publish_renders_the_message_and_needs_no_subscription() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/projects/proj-a/topics/orders:publish"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"messageIds": ["m-1"]})))
        .expect(1)
        .mount(&server)
        .await;
    let (dir, file) = write(
        "publish",
        &format!(
            "{HEAD}  - step: start\n    next: [ {{ step: emit }} ]\n  - step: emit\n    tool:\n      kind: subscription\n      source: pubsub\n      operation: publish\n      endpoint: \"{{{{ workload.endpoint }}}}\"\n      project: proj-a\n      topic: orders\n      data: {{ order_id: \"{{{{ workload.order }}}}\", note: hello }}\n      attributes: {{ kind: order.created, tenant: acme }}\n      ordering_key: \"customer-{{{{ workload.order }}}}\"\n"
        ),
    );
    let outcome = run(file, &server.uri(), &[("order", "42")]).expect("publish runs locally");
    assert_eq!(outcome.status, "ok");
    let r = result(&outcome, "emit");
    assert_eq!(r["operation"], "publish", "{r:#}");
    assert_eq!(r["topic"], "projects/proj-a/topics/orders");
    assert_eq!(r["message_ids"], serde_json::json!(["m-1"]));
    assert_eq!(r["published_count"], 1);

    let sent = bodies(&server, ":publish").await;
    let msg = &sent[0]["messages"][0];
    // Rendered once and typed like the worker: "42" arrives as a number.
    let data: serde_json::Value = serde_json::from_slice(&decode(&msg["data"])).unwrap();
    assert_eq!(data, serde_json::json!({"order_id": 42, "note": "hello"}));
    assert_eq!(
        msg["attributes"],
        serde_json::json!({"kind": "order.created", "tenant": "acme"})
    );
    assert_eq!(msg["orderingKey"], "customer-42");
    // An http endpoint is an emulator: nothing authenticates.
    for req in server.received_requests().await.unwrap() {
        assert!(req.headers.get("authorization").is_none(), "{:?}", req.headers);
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publish_sends_a_batch_with_per_message_encodings() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/projects/proj-a/topics/orders:publish"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"messageIds": ["1", "2", "3"]})))
        .expect(1)
        .mount(&server)
        .await;
    let (dir, file) = write(
        "batch",
        &format!(
            "{HEAD}  - step: emit\n    tool:\n      kind: subscription\n      source: pubsub\n      operation: publish\n      endpoint: \"{{{{ workload.endpoint }}}}\"\n      topic: projects/proj-a/topics/orders\n      messages:\n        - data: plain text\n        - data: {{ a: 1 }}\n          data_encoding: json\n        - data: \"eyJyYXciOiB0cnVlfQ==\"\n          data_encoding: base64\n          attributes: {{ kind: heartbeat }}\n"
        ),
    );
    let outcome = run(file, &server.uri(), &[]).expect("a batch publish runs");
    let r = result(&outcome, "emit");
    assert_eq!(r["published_count"], 3, "{r:#}");
    assert_eq!(r["message_ids"], serde_json::json!(["1", "2", "3"]));
    let sent = bodies(&server, ":publish").await;
    let msgs = sent[0]["messages"].as_array().unwrap();
    assert_eq!(decode(&msgs[0]["data"]), b"plain text");
    assert_eq!(decode(&msgs[1]["data"]), br#"{"a":1}"#);
    assert_eq!(decode(&msgs[2]["data"]), br#"{"raw": true}"#);
    assert_eq!(msgs[2]["attributes"]["kind"], "heartbeat");
    std::fs::remove_dir_all(&dir).ok();
}

/// The values of `data` are rendered once and typed like the worker's command
/// builder, literals included: a numeric-looking string is published as a
/// number, and a string that looks like JSON is re-serialised. `data_encoding:
/// base64` keeps the bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn data_strings_are_typed_like_the_worker_and_base64_keeps_the_bytes() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/projects/proj-a/topics/orders:publish"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"messageIds": ["1", "2", "3"]})))
        .mount(&server)
        .await;
    let (dir, file) = write(
        "typing",
        &format!(
            "{HEAD}  - step: emit\n    tool:\n      kind: subscription\n      source: pubsub\n      operation: publish\n      endpoint: \"{{{{ workload.endpoint }}}}\"\n      topic: projects/proj-a/topics/orders\n      messages:\n        - data: \"007\"\n        - data: \"{{{{ workload.zip }}}}\"\n        - data: \"MDA3\"\n          data_encoding: base64\n"
        ),
    );
    let outcome = run(file, &server.uri(), &[("zip", "02134")]).expect("publish runs");
    assert_eq!(result(&outcome, "emit")["published_count"], 3);
    let sent = bodies(&server, ":publish").await;
    let msgs = sent[0]["messages"].as_array().unwrap();
    assert_eq!(decode(&msgs[0]["data"]), b"7", "\"007\" is typed to the number 7");
    assert_eq!(decode(&msgs[1]["data"]), b"2134", "a templated zip is typed too");
    assert_eq!(decode(&msgs[2]["data"]), b"007", "base64 keeps the bytes");
    std::fs::remove_dir_all(&dir).ok();
}

/// A tracing writer that keeps what it is given.
#[derive(Clone, Default)]
struct CapturedLog(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl CapturedLog {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).to_string()
    }
}

impl std::io::Write for CapturedLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// noetl-tools 6.4.0: a poll whose own acknowledge fails still succeeds, with
/// `acked: false`, the `ack_ids` and an `ack_error` (a step `retry:` does not
/// cover it).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_poll_whose_in_drain_ack_fails_succeeds_with_an_ack_error() {
    let server = MockServer::start().await;
    let sub = "/v1/projects/proj-a/subscriptions/orders-sub";
    Mock::given(method("POST"))
        .and(path(format!("{sub}:pull")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "receivedMessages": [
                {"ackId": "ack-1", "message": {"data": "eyJhIjoxfQ==", "messageId": "11", "attributes": {}}}
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{sub}:acknowledge")))
        .respond_with(ResponseTemplate::new(403))
        .expect(1)
        .mount(&server)
        .await;
    // The runner logs a warning for it (the subscriber is this thread's, which
    // is where the runner executes).
    let captured = CapturedLog::default();
    let writer = captured.clone();
    let _logging = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish(),
    );
    let (dir, file) = write(
        "ackerr",
        &format!(
            "{HEAD}  - step: drain\n    tool:\n      kind: subscription\n      source: pubsub\n      endpoint: \"{{{{ workload.endpoint }}}}\"\n      subscription: projects/proj-a/subscriptions/orders-sub\n      ack: on_success\n      timeout_ms: 500\n{RETRY}"
        ),
    );
    let outcome = run(file, &server.uri(), &[]).expect("the step succeeds");
    let drain = result(&outcome, "drain");
    assert_eq!(drain["count"], 1, "{drain:#}");
    assert_eq!(drain["acked"], false, "{drain:#}");
    assert_eq!(drain["ack_ids"], serde_json::json!(["ack-1"]));
    assert!(
        drain["ack_error"].as_str().is_some_and(|e| e.contains("403")),
        "{drain:#}"
    );
    let logged = captured.text();
    assert!(logged.contains("in-drain ack failed"), "{logged}");
    assert!(logged.contains("will be redelivered"), "{logged}");
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poll_extend_and_ack_carry_the_ack_ids_from_step_to_step() {
    let server = MockServer::start().await;
    let sub = "/v1/projects/proj-a/subscriptions/orders-sub";
    Mock::given(method("POST"))
        .and(path(format!("{sub}:pull")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "receivedMessages": [
                {"ackId": "ack-1", "message": {"data": "eyJhIjoxfQ==", "messageId": "11", "attributes": {}}},
                {"ackId": "ack-2", "message": {"data": "eyJhIjoyfQ==", "messageId": "12", "attributes": {}}}
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{sub}:modifyAckDeadline")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{sub}:acknowledge")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&server)
        .await;
    let tool = |extra: &str| {
        format!(
            "    tool:\n      kind: subscription\n      source: pubsub\n      endpoint: \"{{{{ workload.endpoint }}}}\"\n      project: proj-a\n      subscription: orders-sub\n{extra}"
        )
    };
    let (dir, file) = write(
        "lease",
        &format!(
            "{HEAD}  - step: drain\n{}    next: [ {{ step: keep }} ]\n  - step: keep\n{}    next: [ {{ step: single }} ]\n  - step: single\n{}    next: [ {{ step: done }} ]\n  - step: done\n{}",
            tool("      operation: poll\n      ack: defer\n      batch: 5\n      timeout_ms: 500\n"),
            tool("      operation: lease_extend\n      ack_ids: \"{{ drain.ack_ids }}\"\n      ack_deadline_seconds: 120\n      timeout_ms: 5000\n"),
            tool("      operation: modify_ack_deadline\n      ack_id: ack-2\n      ack_deadline_seconds: 0\n"),
            tool("      operation: ack\n      ack_ids: \"{{ drain.ack_ids }}\"\n"),
        ),
    );
    let outcome = run(file, &server.uri(), &[]).expect("poll -> extend -> ack runs");
    assert_eq!(outcome.status, "ok");
    let drain = result(&outcome, "drain");
    assert_eq!(drain["count"], 2, "{drain:#}");
    assert_eq!(drain["ack_ids"], serde_json::json!(["ack-1", "ack-2"]));
    assert_eq!(drain["acked"], false, "ack: defer leaves the batch un-acked");
    for alias in ["keep", "single"] {
        let r = result(&outcome, alias);
        assert_eq!(
            r["operation"], "extend",
            "the response names the operation, not the alias: {r:#}"
        );
    }
    assert_eq!(result(&outcome, "keep")["extended"], 2);
    assert_eq!(result(&outcome, "single")["ack_deadline_seconds"], 0);

    let ext = bodies(&server, ":modifyAckDeadline").await;
    assert_eq!(ext.len(), 2, "{ext:?}");
    assert_eq!(
        ext[0],
        serde_json::json!({"ackIds": ["ack-1", "ack-2"], "ackDeadlineSeconds": 120})
    );
    assert_eq!(
        ext[1],
        serde_json::json!({"ackIds": ["ack-2"], "ackDeadlineSeconds": 0})
    );
    let acks = bodies(&server, ":acknowledge").await;
    assert_eq!(acks, vec![serde_json::json!({"ackIds": ["ack-1", "ack-2"]})]);
    std::fs::remove_dir_all(&dir).ok();
}

const RETRY: &str = "      retry: { max_retries: 3, initial_delay_ms: 1, max_delay_ms: 1 }\n";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ambiguous_publish_failure_is_never_retried_by_the_step_retry_block() {
    for (status, why) in [(503, "5xx"), (500, "5xx"), (408, "408")] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/projects/proj-a/topics/orders:publish"))
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;
        let (dir, file) = write(
            &format!("amb{status}"),
            &format!(
                "{HEAD}  - step: emit\n    tool:\n      kind: subscription\n      source: pubsub\n      operation: publish\n      endpoint: \"{{{{ workload.endpoint }}}}\"\n      topic: projects/proj-a/topics/orders\n      data: hello\n{RETRY}"
            ),
        );
        let err = format!("{:#}", run(file, &server.uri(), &[]).unwrap_err());
        let n = server.received_requests().await.unwrap().len();
        assert_eq!(n, 1, "HTTP {status} ({why}) was retried {n} times: {err}");
        assert!(
            err.contains("may still have been published"),
            "the error says the message may still have been published: {err}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_definitive_publish_rejection_keeps_its_usual_retry_classification() {
    // A 4xx rejected the request, so nothing was published and a retry is
    // safe: only the ambiguous failures are exempt.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/projects/proj-a/topics/orders:publish"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let (dir, file) = write(
        "reject",
        &format!(
            "{HEAD}  - step: emit\n    tool:\n      kind: subscription\n      source: pubsub\n      operation: publish\n      endpoint: \"{{{{ workload.endpoint }}}}\"\n      topic: projects/proj-a/topics/orders\n      data: hello\n{RETRY}"
        ),
    );
    let err = format!("{:#}", run(file, &server.uri(), &[]).unwrap_err());
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        4,
        "1 try + max_retries 3: {err}"
    );
    assert!(err.contains("404"), "{err}");
    assert!(
        !err.contains("may still have been published"),
        "a definitive rejection is not ambiguous: {err}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retry_still_applies_to_operations_that_do_not_publish() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/projects/proj-a/subscriptions/orders-sub:modifyAckDeadline"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let (dir, file) = write(
        "extend-retry",
        &format!(
            "{HEAD}  - step: keep\n    tool:\n      kind: subscription\n      source: pubsub\n      operation: extend\n      endpoint: \"{{{{ workload.endpoint }}}}\"\n      subscription: projects/proj-a/subscriptions/orders-sub\n      ack_ids: [a1]\n      ack_deadline_seconds: 30\n      retry: {{ max_retries: 2, initial_delay_ms: 1, max_delay_ms: 1 }}\n"
        ),
    );
    let err = format!("{:#}", run(file, &server.uri(), &[]).unwrap_err());
    let n = server.received_requests().await.unwrap().len();
    assert_eq!(n, 3, "an extend is idempotent and keeps its retries: {err}");
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_publish_with_bad_fields_fails_before_any_request_and_never_echoes_the_value() {
    // No endpoint is reachable, so any request would fail differently: the
    // tool refuses these first, and its message names the field, not the value.
    for (extra, expected) in [
        (
            "      data: x\n      attributes: { k: 5 }\n",
            "attribute #0 must be a string",
        ),
        ("      data: x\n      messages: [ { data: y } ]\n", "mutually exclusive"),
        (
            "      data: x\n      ordering_key: customer-secret-7\n      payload: oops\n",
            "are not publish fields",
        ),
    ] {
        let (dir, file) = write(
            "bad-publish",
            &format!(
                "{HEAD}  - step: emit\n    tool:\n      kind: subscription\n      source: pubsub\n      operation: publish\n      endpoint: http://127.0.0.1:9\n      topic: projects/proj-a/topics/orders\n{extra}"
            ),
        );
        let err = format!("{:#}", run(file, "unused", &[]).unwrap_err());
        assert!(
            err.contains("Configuration error") && err.contains(expected),
            "{expected}: {err}"
        );
        assert!(!err.contains("customer-secret-7"), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publish_and_extend_are_refused_for_other_sources() {
    let (dir, file) = write(
        "other-source",
        &format!("{HEAD}  - step: emit\n    tool: {{ kind: subscription, source: timer, operation: publish, topic: t, data: x }}\n"),
    );
    let err = format!("{:#}", run(file, "unused", &[]).unwrap_err());
    assert!(err.contains("only supported for source: pubsub"), "{err}");
    std::fs::remove_dir_all(&dir).ok();
}

const ALL_KEYS: &str = "\
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: pubsub_keys }
workflow:
  - step: start
    tool: { kind: noop }
    next: [ { step: emit } ]
  - step: emit
    tool:
      kind: subscription
      source: pubsub
      operation: publish
      auth: pubsub_token
      endpoint: http://localhost:8085
      project: proj-a
      topic: orders
      data: { id: 1 }
      data_encoding: json
      attributes: { kind: order.created }
      ordering_key: customer-7
      timeout_ms: 5000
      retry: { max_retries: 2 }
    next: [ { step: batch } ]
  - step: batch
    tool:
      kind: subscription
      source: pubsub
      operation: publish
      project: proj-a
      topic: orders
      messages: [ { data: a }, { data: b } ]
    next: [ { step: keep } ]
  - step: keep
    tool:
      kind: subscription
      source: pubsub
      operation: extend
      project: proj-a
      subscription: orders-worker
      ack_ids: [ a1 ]
      ack_id: a2
      ack_deadline_seconds: 60
";

#[test]
fn every_pubsub_publish_and_extend_key_is_read_locally() {
    use noetl::dsl::validate::{validate_str, Runtime};
    let (errors, warnings) = validate_str(ALL_KEYS, Runtime::Local, true);
    assert!(errors.is_empty(), "{errors:?}");
    assert!(warnings.is_empty(), "no key is reported as ignored: {warnings:?}");
    let (errors, warnings) = validate_str(ALL_KEYS, Runtime::Distributed, true);
    assert!(errors.is_empty(), "{errors:?}");
    assert!(warnings.is_empty(), "{warnings:?}");
    for key in [
        "project",
        "data",
        "data_encoding",
        "attributes",
        "ordering_key",
        "messages",
        "ack_id",
        "ack_deadline_seconds",
    ] {
        assert!(
            noetl::dsl::local_tool_keys("subscription").unwrap().contains(&key),
            "{key}"
        );
    }
}

#[test]
fn a_misspelt_publish_key_is_reported_as_ignored_locally() {
    use noetl::dsl::validate::{validate_str, Runtime};
    let doc = ALL_KEYS.replacen("ordering_key:", "ordering_ky:", 1);
    let (errors, warnings) = validate_str(&doc, Runtime::Local, false);
    assert!(errors.is_empty(), "{errors:?}");
    assert!(
        warnings.iter().any(|w| w.path.ends_with("tool.ordering_ky")),
        "{warnings:?}"
    );
    let (errors, _) = validate_str(&doc, Runtime::Local, true);
    assert!(!errors.is_empty(), "--strict refuses it");
}

#[test]
fn the_example_playbook_validates_strictly() {
    use noetl::dsl::validate::{validate_str, Runtime};
    let text = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples/pubsub/publish_extend_ack.yaml"),
    )
    .unwrap();
    let (errors, warnings) = validate_str(&text, Runtime::Local, true);
    assert!(errors.is_empty(), "{errors:?}");
    assert!(warnings.is_empty(), "{warnings:?}");
}

#[test]
fn a_compiled_bundle_records_the_subscription_kind() {
    use noetl::bundle::{self, compile::compile, compile::CompileOptions};
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("flow.yaml");
    std::fs::write(&src, ALL_KEYS).unwrap();
    let c = compile(&CompileOptions {
        input: src,
        ..Default::default()
    })
    .unwrap();
    let b = bundle::read(&c.bytes).unwrap();
    assert!(
        b.manifest.capabilities.tools.iter().any(|t| t == "subscription"),
        "{:?}",
        b.manifest.capabilities
    );
    assert_eq!(
        noetl::bundle::caps::kind_of(
            &serde_yaml::from_str("kind: subscription\nsource: pubsub\noperation: publish\ntopic: t\ndata: x\n")
                .unwrap()
        ),
        "subscription"
    );
}
