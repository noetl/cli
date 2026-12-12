//! Integration tests for `noetl subscribe` local mode (RFC #90 Phase 6).
//!
//! These drive the **real** engine surface — the `noetl_tools` spool engine,
//! circuit breaker, local_disk backend, ordering, idempotency, dead-letter —
//! through the local runtime, with a fake in-memory source + a recording
//! dispatcher so the proofs are deterministic and run in CI (no broker / no
//! cluster).  The live NATS proof is documented separately in the PR.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use noetl_events::{EventSink, ExecutorEvent};
use noetl_tools::spool::SpoolSpec;
use noetl_tools::tools::source::{
    AckDisposition, AckReport, DispatchPlan, PollOptions, PollOutcome, PolledMessage, SourceClient,
};
use noetl_tools::ToolError;

use super::dispatch::{DispatchResult, Dispatcher};
use super::sink::{FileEventSink, LocalIdGen};
use super::spec::parse_spec;
use super::spool::{LocalSpoolRuntime, Routing};

// ---------------------------------------------------------------------------
// Test doubles
// ---------------------------------------------------------------------------

/// A source that yields one fixed batch, then is empty forever.
struct VecSource {
    batches: Mutex<VecDeque<Vec<PolledMessage>>>,
    /// The redacted reason an in-drain ack failed (noetl-tools 6.4.0), if any.
    ack_error: Option<String>,
    /// The ack handles the loop disposed out of band, in order.
    acks: Arc<Mutex<Vec<Vec<String>>>>,
    /// Whether the out-of-band ack fails.
    ack_fails: bool,
}

impl VecSource {
    fn new(batch: Vec<PolledMessage>) -> Self {
        let mut q = VecDeque::new();
        q.push_back(batch);
        Self {
            batches: Mutex::new(q),
            ack_error: None,
            acks: Arc::default(),
            ack_fails: false,
        }
    }

    /// Every poll reports a failed in-drain acknowledge; the out-of-band
    /// retry then succeeds, or fails when `ack_fails`.
    fn with_ack_error(mut self, reason: &str, ack_fails: bool) -> Self {
        self.ack_error = Some(reason.to_string());
        self.ack_fails = ack_fails;
        self
    }
}

#[async_trait]
impl SourceClient for VecSource {
    fn source_name(&self) -> &'static str {
        "nats"
    }
    async fn poll(&self, _opts: &PollOptions) -> Result<PollOutcome, ToolError> {
        let batch = self.batches.lock().unwrap().pop_front().unwrap_or_default();
        let failed = self.ack_error.is_some();
        Ok(PollOutcome {
            messages: batch,
            acked: !failed,
            ack_ids: if failed { vec!["ack-1".into()] } else { Vec::new() },
            ack_error: self.ack_error.clone(),
        })
    }
    async fn ack(&self, ack_ids: &[String], _disposition: AckDisposition) -> Result<AckReport, ToolError> {
        self.acks.lock().unwrap().push(ack_ids.to_vec());
        if self.ack_fails {
            return Err(ToolError::Http("acknowledge HTTP 503 Service Unavailable".into()));
        }
        Ok(AckReport {
            disposed: ack_ids.len(),
            errors: Vec::new(),
        })
    }
}

/// A dispatcher that records every dispatch and can be toggled to fail
/// (simulating a downstream outage on the in-process run).
#[derive(Clone, Default)]
struct RecordingDispatcher {
    dispatched: Arc<Mutex<Vec<String>>>,
    fail: Arc<Mutex<bool>>,
    ids: Arc<Mutex<i64>>,
}

impl RecordingDispatcher {
    fn set_fail(&self, fail: bool) {
        *self.fail.lock().unwrap() = fail;
    }
    fn dispatched(&self) -> Vec<String> {
        self.dispatched.lock().unwrap().clone()
    }
}

#[async_trait]
impl Dispatcher for RecordingDispatcher {
    async fn dispatch(
        &self,
        _playbook: &str,
        _pool: Option<&str>,
        msg: &PolledMessage,
        _plan: &DispatchPlan,
        _payload_from: &str,
        _subscription: &str,
        _source: &str,
    ) -> anyhow::Result<DispatchResult> {
        let id = {
            let mut g = self.ids.lock().unwrap();
            *g += 1;
            *g
        };
        if *self.fail.lock().unwrap() {
            return Ok(DispatchResult {
                execution_id: id,
                status: "FAILED".into(),
                error: Some("downstream outage".into()),
            });
        }
        self.dispatched.lock().unwrap().push(msg.id.clone());
        Ok(DispatchResult {
            execution_id: id,
            status: "COMPLETED".into(),
            error: None,
        })
    }
    fn label(&self) -> String {
        "recording".into()
    }
}

fn msg(id: &str, data: serde_json::Value) -> PolledMessage {
    PolledMessage {
        id: id.to_string(),
        data,
        headers: serde_json::Map::new(),
        attributes: serde_json::json!({}),
        metadata: serde_json::json!({}),
        ack_id: None,
    }
}

fn read_events(path: &std::path::Path) -> Vec<ExecutorEvent> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| serde_json::from_str(l).expect("event line round-trips"))
        .collect()
}

fn tmp(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("noetl-sub-{}-{}", name, std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

// ---------------------------------------------------------------------------
// Full-loop event-sourcing proof (no broker)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn full_loop_emits_event_sourced_trail_to_filesink() {
    // Opens run scopes: serialized with every test that registers values.
    let _scrub = crate::test_env::EnvScope::set(&[]);
    let dir = tmp("loop");
    let events = dir.join("trail.jsonl");
    let sink: Arc<dyn EventSink> = Arc::new(FileEventSink::create(&events, false).unwrap());
    let dispatcher = Arc::new(RecordingDispatcher::default());
    let ids = Arc::new(LocalIdGen::new());

    let yaml: serde_yaml::Value = serde_yaml::from_str(
        "kind: Subscription\nspec:\n  source: nats\n  url: nats://x\n  stream: S\n  consumer: C\n  dispatch: { playbook: ./p.yaml }\n",
    )
    .unwrap();
    let spec = parse_spec(&yaml, "subs/orders", None).unwrap();

    let rt = super::runtime::LocalRuntime::new(
        spec,
        sink,
        dispatcher.clone(),
        ids,
        None,
        super::runtime::StopWhen::OneDrain,
    );
    let source = Box::new(VecSource::new(vec![
        msg("m1", serde_json::json!({"order_id": 1})),
        msg("m2", serde_json::json!({"order_id": 2})),
    ]));

    let summary = rt.run_with_source(source, futures_pending()).await.unwrap();
    assert_eq!(summary.received, 2);
    assert_eq!(summary.dispatched, 2);
    assert_eq!(dispatcher.dispatched(), vec!["m1", "m2"]);

    let evs = read_events(&events);
    let types: Vec<&str> = evs.iter().map(|e| e.event_type.as_str()).collect();
    // Lifecycle brackets + per-message ingress + playbook.started/completed.
    assert!(types.contains(&"subscription.lifecycle"));
    assert!(types.contains(&"subscription.message.received"));
    assert!(types.contains(&"playbook.started"));
    assert!(types.contains(&"playbook.completed"));
    // Two messages → two playbook.completed.
    assert_eq!(types.iter().filter(|t| **t == "playbook.completed").count(), 2);
    std::fs::remove_dir_all(&dir).ok();
}

/// noetl-tools 6.4.0: a failed in-drain acknowledge no longer fails the poll;
/// the batch comes back un-acked with its `ack_ids` and an `ack_error`. The
/// loop acknowledges it once more and still processes every message. The
/// warning says which way it went (and never fails the loop).
async fn run_with_ack_error(ack_fails: bool) -> (String, Vec<Vec<String>>, super::runtime::RunSummary, Vec<String>) {
    let _scrub = crate::test_env::EnvScope::set(&[]);
    let capture = Capture::default();
    let writer = capture.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish();
    let _default = tracing::subscriber::set_default(subscriber);
    let dir = tmp(if ack_fails { "ackerr-fail" } else { "ackerr-ok" });
    let sink: Arc<dyn EventSink> = Arc::new(FileEventSink::create(dir.join("trail.jsonl"), false).unwrap());
    let dispatcher = Arc::new(RecordingDispatcher::default());
    let yaml: serde_yaml::Value = serde_yaml::from_str(
        "kind: Subscription\nspec:\n  source: nats\n  url: nats://x\n  stream: S\n  consumer: C\n  dispatch: { playbook: ./p.yaml }\n",
    )
    .unwrap();
    let spec = parse_spec(&yaml, "subs/orders", None).unwrap();
    let rt = super::runtime::LocalRuntime::new(
        spec,
        sink,
        dispatcher.clone(),
        Arc::new(LocalIdGen::new()),
        None,
        super::runtime::StopWhen::OneDrain,
    );
    let source = VecSource::new(vec![msg("m1", serde_json::json!({"order_id": 1}))])
        .with_ack_error("acknowledge HTTP 503 Service Unavailable", ack_fails);
    let acks = source.acks.clone();
    let summary = rt.run_with_source(Box::new(source), futures_pending()).await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
    let logged = String::from_utf8_lossy(&capture.0.lock().unwrap()).to_string();
    let acks = acks.lock().unwrap().clone();
    (logged, acks, summary, dispatcher.dispatched())
}

#[tokio::test(flavor = "current_thread")]
async fn a_failed_in_drain_ack_is_retried_and_the_batch_still_processed() {
    let (logged, acks, summary, dispatched) = run_with_ack_error(false).await;
    assert_eq!(
        acks,
        vec![vec!["ack-1".to_string()]],
        "the loop acked the handles once more"
    );
    assert_eq!((summary.received, summary.dispatched, summary.failed), (1, 1, 0));
    assert_eq!(dispatched, vec!["m1"]);
    assert!(logged.contains("in-drain ack failed"), "{logged}");
    assert!(logged.contains("acknowledged on the retry"), "{logged}");
    assert!(logged.contains("503"), "the redacted reason is logged: {logged}");
}

#[tokio::test(flavor = "current_thread")]
async fn a_failed_retry_of_the_ack_warns_and_the_batch_is_still_processed() {
    let (logged, acks, summary, dispatched) = run_with_ack_error(true).await;
    assert_eq!(acks.len(), 1, "one retry, no loop: {acks:?}");
    assert_eq!((summary.received, summary.dispatched, summary.failed), (1, 1, 0));
    assert_eq!(dispatched, vec!["m1"]);
    assert!(logged.contains("so did the retry"), "{logged}");
    assert!(logged.contains("will be redelivered"), "{logged}");
}

// ---------------------------------------------------------------------------
// Local outage → local_disk spool → recovery → ordered replay → idempotency
// ---------------------------------------------------------------------------

#[tokio::test]
async fn outage_buffers_to_local_disk_then_replays_in_order_on_recovery() {
    // Opens run scopes: serialized with every test that registers values.
    let _scrub = crate::test_env::EnvScope::set(&[]);
    let dir = tmp("spool");
    let events = dir.join("trail.jsonl");
    let spool_dir = dir.join("spool");
    let sink: Arc<dyn EventSink> = Arc::new(FileEventSink::create(&events, false).unwrap());
    let dispatcher = Arc::new(RecordingDispatcher::default());

    // A TCP downstream the test controls: bind = up, drop = down. Discover a
    // free port, then keep it free (down) to start the outage.
    let probe_port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
        // listener dropped here → port closed (downstream "down")
    };
    let target = format!("127.0.0.1:{probe_port}");

    let spec_yaml = serde_json::json!({
        "mode": "buffer_and_ack",
        "backend": "local_disk",
        "path": spool_dir.to_str().unwrap(),
        "ordering": "global",
        "circuit": {
            "trip_after": 1,
            // The breaker's passive half-open timer runs on wall-clock time:
            // once `probe_after_ms` elapses, `route_message` returns a Probe
            // (→ Dispatch) instead of Spool.  Keep it far beyond any test
            // stall so the outage stays open; recovery below goes through the
            // active `maybe_probe`, which doesn't depend on this timer.
            "probe_after_ms": 3_600_000,
            "probe_interval_ms": 0,
            "downstream": [ { "name": "warehouse", "type": "tcp", "target": target } ]
        },
        "drain": { "max_replay_attempts": 5, "on_recovery": "ordered_then_live" }
    });
    let spool_spec = SpoolSpec::parse(Some(&spec_yaml)).unwrap();
    assert!(spool_spec.buffers());

    let mut spool = LocalSpoolRuntime::build(
        &spool_spec,
        sink.clone(),
        dispatcher.clone(),
        "subs/iot".into(),
        9999,
        "nats".into(),
        "./ingest.yaml".into(),
        Some("warehouse".into()),
        "message.json".into(),
    )
    .await
    .unwrap()
    .expect("spool buffers");

    let plan = DispatchPlan::default();

    // --- Outage: the in-process dispatch fails → circuit opens. ---
    dispatcher.set_fail(true);
    let m0 = msg("m0", serde_json::json!({"v": 0}));
    // First message dispatches (circuit still closed), fails → breaker opens.
    let r0 = spool.route_message(&m0, &plan).await;
    assert_eq!(r0, Routing::Dispatch);
    spool.report_dispatch(&plan, &m0, false).await; // trip_after=1 → opens

    // Next 6 messages are buffered durably to local_disk (no dispatch).
    for i in 1..=6 {
        let m = msg(&format!("m{i}"), serde_json::json!({ "v": i }));
        let routing = spool.route_message(&m, &plan).await;
        assert_eq!(routing, Routing::Spooled, "message {i} spooled while circuit open");
    }
    assert_eq!(spool.pending().await, 6, "6 buffered durably");
    // The spool dir holds the durable items on disk.
    let on_disk = std::fs::read_dir(&spool_dir).unwrap().count();
    assert!(on_disk >= 1, "items written to local_disk");

    // --- Recovery: bring the downstream up, probe closes the circuit. ---
    let _listener = std::net::TcpListener::bind(format!("127.0.0.1:{probe_port}")).unwrap();
    dispatcher.set_fail(false);
    let recovered = spool.maybe_probe().await;
    assert!(
        recovered.contains(&"warehouse".to_string()),
        "circuit recovered: {recovered:?}"
    );

    // --- Drain: ordered replay of the 6 buffered messages. ---
    spool.drain().await.unwrap();
    assert_eq!(spool.pending().await, 0, "spool fully drained");
    assert_eq!(
        dispatcher.dispatched(),
        vec!["m1", "m2", "m3", "m4", "m5", "m6"],
        "replayed in receive order (ordering: global)"
    );

    // --- Idempotency: a second drain replays nothing. ---
    let before = dispatcher.dispatched().len();
    spool.drain().await.unwrap();
    assert_eq!(dispatcher.dispatched().len(), before, "no duplicate replay");

    // The whole outage is reconstructable from the event trail.
    let evs = read_events(&events);
    let types: Vec<&str> = evs.iter().map(|e| e.event_type.as_str()).collect();
    assert!(types.contains(&"subscription.circuit.opened"));
    assert!(types.contains(&"subscription.message.spooled"));
    assert!(types.contains(&"subscription.circuit.closed"));
    assert!(types.contains(&"subscription.spool.draining"));
    assert!(types.contains(&"subscription.message.replayed"));
    assert_eq!(
        types.iter().filter(|t| **t == "subscription.message.spooled").count(),
        6
    );
    assert_eq!(
        types.iter().filter(|t| **t == "subscription.message.replayed").count(),
        6
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// A future that never resolves — the loop is bounded by the stop condition,
/// not the shutdown signal, in these tests.
async fn futures_pending() {
    std::future::pending::<()>().await
}

// ---------------------------------------------------------------------------
// Secret value scrubbing (noetl_executor::secret_scrubber)
// ---------------------------------------------------------------------------

/// A real in-process dispatch whose run fails with a resolved credential in
/// its error: the `DispatchResult` error is scrubbed inside the message's
/// scope, so the event trail written from it never holds the value.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_dispatch_error_and_its_events_are_scrubbed() {
    use super::dispatch::LocalDispatcher;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const TOKEN: &str = "subscribe-bearer-token-6ce0aa";
    // A `gsm://` reference (seeded cache): registered only when the run
    // resolves the alias, never by the run-start environment pass.
    let _env = crate::test_env::EnvScope::set(&[(
        "NOETL_CREDENTIAL_SUBSCRIBE_SCRUB",
        "gsm://subscribe-scrub-proj/subscribe_scrub",
    )]);
    noetl_executor::gsm_credentials::seed_cache_for_tests("gsm://subscribe-scrub-proj/subscribe_scrub", TOKEN).unwrap();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string(TOKEN))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("fail.yaml"),
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: subscribe_scrub }
workflow:
  - step: start
    next: [ { step: call } ]
  - step: call
    tool:
      kind: http
      method: GET
      url: "{{ workload.base }}/token"
      auth: { type: bearer, credential: subscribe_scrub }
    next: [ { step: boom } ]
  - step: boom
    tool: { kind: rhai, code: 'throw "rejected {{ call.body }}"' }
"#,
    )
    .unwrap();
    let dispatcher = LocalDispatcher::new(dir.path().to_path_buf(), false, Arc::new(LocalIdGen::new()));
    let result = dispatcher
        .dispatch(
            "fail.yaml",
            None,
            &msg("m-1", serde_json::json!({ "base": server.uri() })),
            &DispatchPlan::default(),
            "message.json",
            "subs/scrub",
            "nats",
        )
        .await
        .unwrap();
    assert!(!result.ok());
    let error = result.error.clone().unwrap();
    assert!(error.contains("[REDACTED]") && !error.contains(TOKEN), "{error}");

    // The trail records what the runtime emits from that result.
    let trail = dir.path().join("trail.jsonl");
    let sink = FileEventSink::create(&trail, false).unwrap();
    sink.emit(ExecutorEvent {
        execution_id: result.execution_id,
        event_type: "playbook.failed".into(),
        step: "ingress".into(),
        status: "FAILED".into(),
        created_at: chrono::Utc::now(),
        context: serde_json::json!({ "error": result.error }),
        event_id: None,
        worker_id: Some("cli-local".into()),
        meta: None,
    })
    .await
    .unwrap();
    let body = std::fs::read_to_string(&trail).unwrap();
    assert!(body.contains("[REDACTED]") && !body.contains(TOKEN), "{body}");
}

/// A `{{ workload.secret }}` that arrives INSIDE a message reaches the
/// playbook as inert, defanged text: a step that echoes the message's fields
/// prints `{ { workload.secret }}`, never the playbook's own `workload.secret`.
/// (The renderer is single-pass, so the no-leak assertion also holds without
/// the defang; the defanged-text assertions are what pin it.)  Uses a POSIX
/// shell step.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_template_marker_inside_a_message_arrives_defanged() {
    use super::dispatch::LocalDispatcher;

    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.txt");
    std::fs::write(
        dir.path().join("echo.yaml"),
        format!(
            r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: {{ name: echo_message }}
workload: {{ secret: S3CRET-do-not-leak }}
workflow:
  - step: start
    next: [ {{ step: show }} ]
  - step: show
    tool:
      kind: shell
      cmds:
        - |
          printf '%s\n' 'note={{{{ workload.note }}}}' 'nested={{{{ workload.nested }}}}' 'message={{{{ workload.message }}}}' > '{out}'
"#,
            out = out.display()
        ),
    )
    .unwrap();
    let dispatcher = LocalDispatcher::new(dir.path().to_path_buf(), false, Arc::new(LocalIdGen::new()));
    let mut m = msg(
        "m-1",
        serde_json::json!({
            "note": "{{ workload.secret }}",
            "nested": { "k": "{{{{ workload.secret }}" },
        }),
    );
    m.headers
        .insert("x-note".into(), serde_json::json!("{{ workload.secret }}"));
    let result = dispatcher
        .dispatch(
            "echo.yaml",
            None,
            &m,
            &DispatchPlan::default(),
            "message.json",
            "subs/echo",
            "nats",
        )
        .await
        .unwrap();
    assert!(result.ok(), "{:?}", result.error);
    let printed = std::fs::read_to_string(&out).unwrap();
    assert!(
        !printed.contains("S3CRET-do-not-leak"),
        "a message expanded a template: {printed}"
    );
    assert!(
        printed.contains("note={ { workload.secret }}"),
        "the marker arrives as defanged text: {printed}"
    );
    assert!(
        printed.contains(r#"nested={"k":"{ { { { workload.secret }}"}"#),
        "{printed}"
    );
    assert!(printed.contains(r#""x-note":"{ { workload.secret }}""#), "{printed}");
}

/// `--dispatch server` sends the same defanged message content as local
/// dispatch does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_dispatch_sends_the_message_defanged() {
    use super::dispatch::ServerDispatcher;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/execute"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "execution_id": 7 })))
        .mount(&server)
        .await;
    let mut m = msg(
        "m-1",
        serde_json::json!({ "note": "{{ workload.secret }}", "tag": "{% if x %}", "n": 3 }),
    );
    m.headers
        .insert("x-note".into(), serde_json::json!("{{ workload.secret }}"));
    let result = ServerDispatcher::new(server.uri())
        .dispatch(
            "orders/process",
            None,
            &m,
            &DispatchPlan::default(),
            "message.json",
            "subs/orders",
            "nats",
        )
        .await
        .unwrap();
    assert!(result.ok());
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(body["path"], "orders/process");
    assert_eq!(body["workload"]["note"], "{ { workload.secret }}");
    assert_eq!(body["workload"]["tag"], "{ % if x %}");
    assert_eq!(body["workload"]["n"], 3);
    assert_eq!(
        body["workload"]["message"]["headers"]["x-note"],
        "{ { workload.secret }}"
    );
    let text = body["workload"].to_string();
    assert!(!text.contains("{{") && !text.contains("{%"), "{text}");
}

/// Every byte under `dir`, recursively.
fn all_bytes(dir: &std::path::Path) -> Vec<u8> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(all_bytes(&path));
        } else if let Ok(b) = std::fs::read(&path) {
            out.extend(b);
        }
    }
    out
}

/// A spooled message whose replay runs (real in-process dispatcher) and
/// fails quoting a resolved credential is dead-lettered: neither the spool /
/// dead-letter files nor the event trail hold the credential.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dead_lettered_replay_never_writes_a_run_secret() {
    use super::dispatch::LocalDispatcher;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const TOKEN: &str = "dead-letter-bearer-token-5e7d";
    // A `gsm://` reference (seeded cache): registered only when the run
    // resolves the alias, never by the run-start environment pass.
    let _env = crate::test_env::EnvScope::set(&[(
        "NOETL_CREDENTIAL_DEAD_LETTER_SCRUB",
        "gsm://subscribe-scrub-proj/dead_letter_scrub",
    )]);
    noetl_executor::gsm_credentials::seed_cache_for_tests("gsm://subscribe-scrub-proj/dead_letter_scrub", TOKEN)
        .unwrap();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string(TOKEN))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("fail.yaml"),
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: dead_letter_scrub }
workflow:
  - step: start
    next: [ { step: call } ]
  - step: call
    tool:
      kind: http
      method: GET
      url: "{{ workload.base }}/token"
      auth: { type: bearer, credential: dead_letter_scrub }
    next: [ { step: boom } ]
  - step: boom
    tool: { kind: rhai, code: 'throw "rejected {{ call.body }}"' }
"#,
    )
    .unwrap();
    let trail = dir.path().join("trail.jsonl");
    let spool_dir = dir.path().join("spool");
    let sink: Arc<dyn EventSink> = Arc::new(FileEventSink::create(&trail, false).unwrap());
    let dispatcher = Arc::new(LocalDispatcher::new(
        dir.path().to_path_buf(),
        false,
        Arc::new(LocalIdGen::new()),
    ));
    let probe_port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let spec_yaml = serde_json::json!({
        "mode": "buffer_and_ack",
        "backend": "local_disk",
        "path": spool_dir.to_str().unwrap(),
        "ordering": "global",
        "circuit": {
            "trip_after": 1,
            "probe_after_ms": 3_600_000,
            "probe_interval_ms": 0,
            "downstream": [ { "name": "warehouse", "type": "tcp", "target": format!("127.0.0.1:{probe_port}") } ]
        },
        "drain": { "max_replay_attempts": 1, "on_recovery": "ordered_then_live" }
    });
    let spool_spec = SpoolSpec::parse(Some(&spec_yaml)).unwrap();
    let mut spool = LocalSpoolRuntime::build(
        &spool_spec,
        sink.clone(),
        dispatcher,
        "subs/dead".into(),
        4242,
        "nats".into(),
        "fail.yaml".into(),
        Some("warehouse".into()),
        "message.json".into(),
    )
    .await
    .unwrap()
    .expect("spool buffers");
    let plan = DispatchPlan::default();
    let data = serde_json::json!({ "base": server.uri() });
    // Trip the circuit, then spool one message.
    let m0 = msg("m0", data.clone());
    assert_eq!(spool.route_message(&m0, &plan).await, Routing::Dispatch);
    spool.report_dispatch(&plan, &m0, false).await;
    assert_eq!(spool.route_message(&msg("m1", data), &plan).await, Routing::Spooled);
    // Recover the downstream; the replay runs the playbook, which fails.
    let _listener = std::net::TcpListener::bind(format!("127.0.0.1:{probe_port}")).unwrap();
    assert!(spool.maybe_probe().await.contains(&"warehouse".to_string()));
    spool.drain().await.unwrap();
    assert_eq!(spool.pending().await, 0, "the poison message left the live spool");

    let events = read_events(&trail);
    assert!(
        events
            .iter()
            .any(|e| e.event_type == "subscription.message.dead_lettered"),
        "{events:?}"
    );
    let bytes = all_bytes(dir.path());
    assert!(
        !bytes.windows(TOKEN.len()).any(|w| w == TOKEN.as_bytes()),
        "a spool, dead-letter or trail file holds the credential"
    );
}

/// The JSONL sink scrubs the payload of every line it writes while a run's
/// scope is open (`context`, `meta`), and never the identifying fields.
#[tokio::test]
async fn the_file_event_sink_scrubs_registered_values() {
    const TOKEN: &str = "sink-registered-token-11f2";
    // The shared scrubber / environment test lock (no variables to set).
    let _l = crate::test_env::EnvScope::set(&[]);
    let dir = tempfile::tempdir().unwrap();
    let trail = dir.path().join("trail.jsonl");
    let sink = FileEventSink::create(&trail, false).unwrap();
    {
        let _g = noetl_executor::secret_scrubber::begin_run();
        noetl_executor::secret_scrubber::register(TOKEN);
        sink.emit(ExecutorEvent {
            execution_id: 1,
            event_type: "subscription.message.received".into(),
            step: "ingress".into(),
            status: "OK".into(),
            created_at: chrono::Utc::now(),
            context: serde_json::json!({ "echo": TOKEN, TOKEN: [TOKEN], "error": format!("failed: {TOKEN}") }),
            event_id: None,
            worker_id: None,
            meta: Some(serde_json::json!({ "message": format!("retry with {TOKEN}") })),
        })
        .await
        .unwrap();
    }
    let body = std::fs::read_to_string(&trail).unwrap();
    assert!(!body.contains(TOKEN), "{body}");
    let event: ExecutorEvent = serde_json::from_str(body.trim()).expect("still one valid JSON line");
    assert_eq!(event.step, "ingress");
    assert_eq!(event.context["echo"], "[REDACTED]");
    assert_eq!(event.context["error"], "failed: [REDACTED]");
    assert_eq!(event.meta.unwrap()["message"], "retry with [REDACTED]");
}

/// A registered value that is part of a step name, or numerically equal to an
/// execution id, leaves the event's identifiers alone (only the payload is
/// scrubbed), so the trail still deserializes and correlates.
#[tokio::test]
async fn the_file_event_sink_never_rewrites_identifiers() {
    const WORD: &str = "fetch_orders";
    const EXEC: i64 = 918_273_645_501;
    let _l = crate::test_env::EnvScope::set(&[]);
    let dir = tempfile::tempdir().unwrap();
    let trail = dir.path().join("trail.jsonl");
    let sink = FileEventSink::create(&trail, false).unwrap();
    {
        let _g = noetl_executor::secret_scrubber::begin_run();
        noetl_executor::secret_scrubber::register(WORD);
        noetl_executor::secret_scrubber::register(&EXEC.to_string());
        sink.emit(ExecutorEvent {
            execution_id: EXEC,
            event_type: "step.exit".into(),
            step: format!("{WORD}_daily"),
            status: "COMPLETED".into(),
            created_at: chrono::Utc::now(),
            context: serde_json::json!({ "said": WORD, "n": EXEC }),
            event_id: Some(EXEC),
            worker_id: Some("cli-local".into()),
            meta: None,
        })
        .await
        .unwrap();
    }
    let body = std::fs::read_to_string(&trail).unwrap();
    let event: ExecutorEvent = serde_json::from_str(body.trim()).expect("a valid ExecutorEvent line");
    assert_eq!(event.step, format!("{WORD}_daily"));
    assert_eq!(event.execution_id, EXEC);
    assert_eq!(event.event_id, Some(EXEC));
    assert_eq!(event.event_type, "step.exit");
    assert_eq!(event.status, "COMPLETED");
    // The payload is still scrubbed.
    assert_eq!(
        event.context,
        serde_json::json!({ "said": "[REDACTED]", "n": "[REDACTED]" })
    );
}

/// The JSONL trail written by a real `LocalRuntime` (real in-process
/// dispatcher, failing run that quotes a resolved credential) never holds it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_local_runtime_trail_never_holds_a_run_secret() {
    use super::dispatch::LocalDispatcher;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const TOKEN: &str = "runtime-trail-token-48ab";
    // A `gsm://` reference (seeded cache): registered only when the run
    // resolves the alias, never by the run-start environment pass.
    let _env = crate::test_env::EnvScope::set(&[(
        "NOETL_CREDENTIAL_RUNTIME_TRAIL",
        "gsm://subscribe-scrub-proj/runtime_trail",
    )]);
    noetl_executor::gsm_credentials::seed_cache_for_tests("gsm://subscribe-scrub-proj/runtime_trail", TOKEN).unwrap();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"echo": TOKEN})))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("p.yaml"),
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: runtime_trail }
workflow:
  - step: start
    next: [ { step: call } ]
  - step: call
    tool:
      kind: http
      method: GET
      url: "{{ workload.base }}/token"
      auth: { type: bearer, credential: runtime_trail }
    next: [ { step: boom } ]
  - step: boom
    tool: { kind: rhai, code: 'throw "rejected {{ call.body.echo }}"' }
"#,
    )
    .unwrap();
    let trail = dir.path().join("trail.jsonl");
    let sink: Arc<dyn EventSink> = Arc::new(FileEventSink::create(&trail, false).unwrap());
    let ids = Arc::new(LocalIdGen::new());
    let dispatcher = Arc::new(LocalDispatcher::new(dir.path().to_path_buf(), false, ids.clone()));
    let yaml: serde_yaml::Value = serde_yaml::from_str(
        "kind: Subscription\nspec:\n  source: nats\n  url: nats://x\n  stream: S\n  consumer: C\n  dispatch: { playbook: p.yaml }\n",
    )
    .unwrap();
    let spec = parse_spec(&yaml, "subs/trail", None).unwrap();
    let rt = super::runtime::LocalRuntime::new(spec, sink, dispatcher, ids, None, super::runtime::StopWhen::OneDrain);
    let source = Box::new(VecSource::new(vec![msg(
        "m1",
        serde_json::json!({"base": server.uri()}),
    )]));
    let summary = rt.run_with_source(source, futures_pending()).await.unwrap();
    assert_eq!(summary.failed, 1);
    let bytes = std::fs::read(&trail).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(!text.contains(TOKEN), "{text}");
    let events = read_events(&trail);
    let failed = events
        .iter()
        .find(|e| e.status == "FAILED" && e.context.to_string().contains("rejected"))
        .expect("a failed playbook event");
    assert!(
        failed.context.to_string().contains("[REDACTED]"),
        "{:?}",
        failed.context
    );
}

/// A source whose every poll fails, quoting `text`.
struct FailingSource {
    text: String,
}

#[async_trait]
impl SourceClient for FailingSource {
    fn source_name(&self) -> &'static str {
        "nats"
    }
    async fn poll(&self, _opts: &PollOptions) -> Result<PollOutcome, ToolError> {
        Err(ToolError::ExecutionFailed(format!("auth rejected for {}", self.text)))
    }
}

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// `--credential` content is registered for the runtime's lifetime (a
/// pinned guard): a poll error quoting it is scrubbed before it is logged,
/// even through a writer that does not scrub; the registration ends with the
/// runtime.
#[tokio::test(flavor = "current_thread")]
async fn the_subscribe_credential_is_registered_for_the_command_lifetime() {
    const PASSWORD: &str = "sub-cred-password-73e1";
    // The shared scrubber / environment test lock (no variables to set).
    let _l = crate::test_env::EnvScope::set(&[]);
    let capture = Capture::default();
    let writer = capture.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish();
    let _default = tracing::subscriber::set_default(subscriber);

    let dir = tempfile::tempdir().unwrap();
    let sink: Arc<dyn EventSink> = Arc::new(FileEventSink::create(dir.path().join("t.jsonl"), false).unwrap());
    let yaml: serde_yaml::Value = serde_yaml::from_str(
        "kind: Subscription\nspec:\n  source: nats\n  url: nats://x\n  stream: S\n  consumer: C\n  dispatch: { playbook: p.yaml }\n",
    )
    .unwrap();
    let spec = parse_spec(&yaml, "subs/cred", None).unwrap();
    let credential = serde_json::json!({"user": "nats-user-public", "password": PASSWORD}).to_string();
    let rt = super::runtime::LocalRuntime::new(
        spec,
        sink,
        Arc::new(RecordingDispatcher::default()),
        Arc::new(LocalIdGen::new()),
        Some(("nats_cred".into(), credential.clone())),
        super::runtime::StopWhen::Never,
    );
    assert_eq!(noetl_executor::secret_scrubber::scrub_str(PASSWORD), "[REDACTED]");
    assert_eq!(noetl_executor::secret_scrubber::scrub_str(&credential), "[REDACTED]");
    assert_eq!(
        noetl_executor::secret_scrubber::scrub_str("nats-user-public"),
        "nats-user-public"
    );
    let source = Box::new(FailingSource {
        text: format!("password={PASSWORD}"),
    });
    rt.run_with_source(source, tokio::time::sleep(std::time::Duration::from_millis(400)))
        .await
        .unwrap();
    let logged = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert!(logged.contains("source poll failed"), "{logged}");
    assert!(
        logged.contains("password=[REDACTED]") && !logged.contains(PASSWORD),
        "{logged}"
    );
    drop(rt);
    assert_eq!(noetl_executor::secret_scrubber::scrub_str(PASSWORD), PASSWORD);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_that_cannot_start_stops_the_subscription_and_fails_the_command() {
    let d = tempfile::tempdir().unwrap();
    let spec = d.path().join("tick.yaml");
    std::fs::write(
        &spec,
        "apiVersion: noetl.io/v2\nkind: Subscription\nmetadata: { name: tick }\nspec:\n  source: timer\n  every: 60s\n  immediate: false\n  dispatch: { playbook: ./p.yaml }\n",
    )
    .unwrap();
    let serve = crate::serve::ServeConfig {
        playbooks: d.path().join("missing"),
        listen: "127.0.0.1:0".parse().unwrap(),
        mcp: true,
        agents: true,
        token: None,
        callback_origins: vec![],
        max_concurrent: 4,
        verbose: false,
        task_db: None,
        shutdown_grace: std::time::Duration::from_secs(1),
        strict: true,
        rescan: true,
        webhooks: true,
        allow_unauthenticated_webhooks: false,
        trust_proxy: 0,
        public_url: None,
        google_jwks_url: None,
    };
    let args = super::SubscribeArgs {
        reference: spec.display().to_string(),
        dispatch: "local".into(),
        server_url: None,
        events: Some(d.path().join("events.jsonl")),
        spool_dir: None,
        playbook_dir: None,
        credential: None,
        max_messages: 0,
        once: false,
        verbose: false,
        serve: Some(serve),
    };
    let err = tokio::time::timeout(std::time::Duration::from_secs(20), super::run(args.clone()))
        .await
        .expect("the daemon must stop when its server does")
        .expect_err("and the command must fail");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("serve stopped with an error") && msg.contains("does not exist"),
        "{msg}"
    );

    // --serve-strict refuses a playbook before the subscription takes a
    // message: an immediate tick would have run p.yaml.
    let pbs = d.path().join("pbs");
    std::fs::create_dir(&pbs).unwrap();
    std::fs::write(
        pbs.join("bad.yaml"),
        "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: bad\n  expose:\n    webhook: { bogus: 1 }\nworkflow:\n  - step: start\n    tool: { kind: shell, cmds: [ \"true\" ] }\n",
    )
    .unwrap();
    let marker = d.path().join("ran");
    std::fs::write(
        d.path().join("p.yaml"),
        format!(
            "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: {{ name: p }}\nworkflow:\n  - step: start\n    tool: {{ kind: shell, cmds: [ \"touch {}\" ] }}\n",
            marker.display()
        ),
    )
    .unwrap();
    std::fs::write(
        &spec,
        "apiVersion: noetl.io/v2\nkind: Subscription\nmetadata: { name: tick }\nspec:\n  source: timer\n  every: 60s\n  immediate: true\n  dispatch: { playbook: ./p.yaml }\n",
    )
    .unwrap();
    let mut strict = args;
    if let Some(s) = strict.serve.as_mut() {
        s.playbooks = pbs;
    }
    let err = tokio::time::timeout(std::time::Duration::from_secs(20), super::run(strict))
        .await
        .expect("strict refuses at startup")
        .expect_err("and the command must fail");
    let msg = format!("{err:#}");
    assert!(msg.contains("--strict"), "{msg}");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        !marker.exists(),
        "no message may be dispatched before the server is ready"
    );
}

/// `dispatch.playbook: app.noetl#<name>`: the bundle (relative to the
/// playbook dir) is mounted on first use and the member runs from memory; a
/// selector the bundle does not carry fails the dispatch.
///
/// The bundle stays in the process-wide registry for the rest of this test
/// binary. It is mounted not-served, so it never reaches a serve catalog
/// test; keep it that way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_dispatch_runs_a_bundle_member() {
    use super::dispatch::LocalDispatcher;
    let src = tempfile::tempdir().unwrap();
    std::fs::write(
        src.path().join("handle.yaml"),
        "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: { name: handle }\nworkflow:\n  - step: start\n    tool: { kind: shell, cmds: [ \"echo {{ workload.order_id }}\" ] }\n",
    )
    .unwrap();
    let c = crate::bundle::compile::compile(&crate::bundle::compile::CompileOptions {
        input: src.path().join("handle.yaml"),
        ..Default::default()
    })
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("app.noetl"), c.bytes).unwrap();
    drop(src);
    let dispatcher = LocalDispatcher::new(dir.path().to_path_buf(), false, Arc::new(LocalIdGen::new()));
    let m = msg("m-1", serde_json::json!({ "order_id": 42 }));
    let ok = dispatcher
        .dispatch(
            "app.noetl#handle",
            None,
            &m,
            &DispatchPlan::default(),
            "message.json",
            "s",
            "nats",
        )
        .await
        .unwrap();
    assert!(ok.ok(), "{:?}", ok.error);
    let missing = dispatcher
        .dispatch(
            "app.noetl#nope",
            None,
            &m,
            &DispatchPlan::default(),
            "message.json",
            "s",
            "nats",
        )
        .await;
    let err = format!("{:#}", missing.unwrap_err());
    assert!(err.contains("nope"), "{err}");
    // A bundle a subscription names is runnable, not served.
    assert!(crate::bundle::registered()
        .iter()
        .all(|m| !m.root.starts_with(dir.path())));
}
