// The tests hold the scrubber lock across awaits on purpose: the registry is
// process-wide and other tests (which open a scope and fill it) must not run
// while a server run is scrubbing.
#![allow(clippy::await_holding_lock)]

use super::*;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Serialize with every other test that uses the process-wide secret scrubber
/// (a run's result is scrubbed against the registry, which a test that fills
/// it to capacity turns into `[REDACTED: secret scrubber capacity exceeded]`).
fn scrub_lock() -> std::sync::MutexGuard<'static, ()> {
    noetl_executor::secret_scrubber::test_lock()
}

const ECHO: &str = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: echo
  path: demo/echo
  expose:
    mcp:
      tool: demo_echo
      description: Echo a question back.
      input_schema:
        type: object
        properties: { question: { type: string } }
        required: [question]
    agent:
      card: { name: echoer, description: Echoes questions., version: "1" }
workflow:
  - step: start
    next: [ { step: say } ]
  - step: say
    tool: { kind: shell, cmds: [ "echo 'answer: {{ workload.question }}'" ] }
    next: [ { step: reply } ]
  # A shell step's result is the worker's {exit_code, stdout, stderr} object
  # (noetl/cli#133); the answer is the plain text of its stdout.
  - step: reply
    tool: { kind: noop, result: "{{ say.stdout | trim }}" }
"#;

const SLOW: &str = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: slow
  expose:
    mcp:
      tool: slow_report
      description: A long report.
      mode: async
      input_schema: { type: object, properties: {} }
workflow:
  - step: start
    next: [ { step: work } ]
  - step: work
    tool: { kind: shell, cmds: [ "sleep 0.3" ] }
    next: [ { step: report } ]
  - step: report
    tool: { kind: noop, result: { rows: 3, api_token: tok-123 } }
"#;

const BROKEN: &str = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: broken
  expose:
    mcp: { tool: broken, description: no schema }
workflow:
  - step: start
"#;

const HIDDEN: &str = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: hidden }
workflow:
  - step: start
    tool: { kind: shell, cmds: [ "echo hidden" ] }
"#;

fn dir() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("demo")).unwrap();
    std::fs::write(d.path().join("demo/echo.yaml"), ECHO).unwrap();
    std::fs::write(d.path().join("slow.yaml"), SLOW).unwrap();
    std::fs::write(d.path().join("broken.yaml"), BROKEN).unwrap();
    std::fs::write(d.path().join("hidden.yaml"), HIDDEN).unwrap();
    d
}

fn cfg(d: &Path) -> ServeConfig {
    ServeConfig {
        playbooks: d.to_path_buf(),
        listen: "127.0.0.1:0".parse().unwrap(),
        mcp: true,
        agents: true,
        token: None,
        callback_origins: vec![],
        max_concurrent: 4,
        verbose: false,
        task_db: None,
        shutdown_grace: Duration::from_secs(DEFAULT_SHUTDOWN_GRACE_SECS),
        strict: false,
        rescan: true,
        webhooks: false,
        allow_unauthenticated_webhooks: false,
        trust_proxy: 0,
        public_url: None,
        google_jwks_url: None,
    }
}

async fn start(cfg: ServeConfig) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router(AppState::new(cfg))).await.unwrap();
    });
    format!("http://{addr}")
}

async fn rpc(base: &str, method: &str, params: Value) -> Value {
    reqwest::Client::new()
        .post(format!("{base}/mcp"))
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

#[test]
fn scan_serves_opted_in_playbooks_and_reports_the_rest() {
    let d = dir();
    let cat = scan(d.path());
    let paths: Vec<&str> = cat.playbooks.iter().map(|p| p.path.as_str()).collect();
    assert_eq!(paths, vec!["demo/echo", "slow"]);
    assert_eq!(cat.problems.len(), 1);
    assert!(cat.problems[0].reason.contains("input_schema"), "{:?}", cat.problems);
}

#[test]
fn check_arguments_is_the_allowlist() {
    let schema = json!({"type": "object", "properties": {"q": {"type": "string"}}, "required": ["q"]});
    assert!(check_arguments(&schema, Some(&json!({"q": "x"}))).is_ok());
    assert!(check_arguments(&schema, Some(&json!({})))
        .unwrap_err()
        .contains("missing"));
    assert!(check_arguments(&schema, Some(&json!({"q": "x", "secret": 1})))
        .unwrap_err()
        .contains("not declared"));
    assert!(check_arguments(&schema, Some(&json!({"q": 1})))
        .unwrap_err()
        .contains("type"));
    let open = json!({"type": "object", "additionalProperties": true});
    assert!(check_arguments(&open, Some(&json!({"any": 1}))).is_ok());
}

#[test]
fn redact_masks_credential_fields() {
    let v = redact(&json!({"rows": 3, "api_token": "t", "nested": [{"password": "p", "ok": 1}]}));
    assert_eq!(
        v,
        json!({"rows": 3, "api_token": "***", "nested": [{"password": "***", "ok": 1}]})
    );
}

#[test]
fn origin_of_parses_scheme_host_port() {
    assert_eq!(
        origin_of("http://127.0.0.1:9000/cb?x=1").as_deref(),
        Some("http://127.0.0.1:9000")
    );
    assert_eq!(origin_of("https://a.example/cb").as_deref(), Some("https://a.example"));
    assert_eq!(origin_of("file:///etc/passwd"), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_initialize_list_and_sync_call() {
    // Runs playbooks: serialized with every test that registers values.
    let _scrub = crate::test_env::EnvScope::set(&[]);
    let d = dir();
    let base = start(cfg(d.path())).await;
    let init = rpc(&base, "initialize", json!({"protocolVersion": "2025-03-26"})).await;
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");

    let list = rpc(&base, "tools/list", json!({})).await;
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["demo_echo", "slow_report", HELPER_STATUS, HELPER_RESULT]);
    assert_eq!(list["result"]["_meta"]["noetl/not_served"][0]["source"], "broken");

    let call = rpc(
        &base,
        "tools/call",
        json!({"name": "demo_echo", "arguments": {"question": "why"}}),
    )
    .await;
    assert_eq!(call["result"]["isError"], false, "{call}");
    assert_eq!(call["result"]["content"][0]["text"], "answer: why");

    // Arguments are data: a template in them is not expanded by the playbook.
    let call = rpc(
        &base,
        "tools/call",
        json!({"name": "demo_echo", "arguments": {"question": "{{ workload.question }}"}}),
    )
    .await;
    assert_eq!(call["result"]["content"][0]["text"], "answer: { { workload.question }}");

    let refused = rpc(
        &base,
        "tools/call",
        json!({"name": "demo_echo", "arguments": {"question": "q", "x": 1}}),
    )
    .await;
    assert_eq!(refused["result"]["isError"], true);
    let unknown = rpc(&base, "tools/call", json!({"name": "hidden", "arguments": {}})).await;
    assert_eq!(
        unknown["error"]["code"], INVALID_PARAMS,
        "an unexposed playbook is not a tool"
    );

    // Notifications get 202 and no body.
    let r = reqwest::Client::new()
        .post(format!("{base}/mcp"))
        .json(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 202);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_async_tool_and_helpers_and_redaction() {
    // Runs playbooks: serialized with every test that registers values.
    let _scrub = crate::test_env::EnvScope::set(&[]);
    let d = dir();
    let base = start(cfg(d.path())).await;
    let started = rpc(&base, "tools/call", json!({"name": "slow_report", "arguments": {}})).await;
    let eid = started["result"]["structuredContent"]["execution_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(started["result"]["structuredContent"]["status"], "started");
    let mut result = Value::Null;
    for _ in 0..50 {
        let s = rpc(
            &base,
            "tools/call",
            json!({"name": HELPER_STATUS, "arguments": {"execution_id": eid}}),
        )
        .await;
        if s["result"]["structuredContent"]["status"] == "completed" {
            result = rpc(
                &base,
                "tools/call",
                json!({"name": HELPER_RESULT, "arguments": {"execution_id": eid}}),
            )
            .await;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(result["result"]["structuredContent"]["rows"], 3, "{result}");
    assert_eq!(result["result"]["structuredContent"]["api_token"], "***");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_card_send_poll_and_callback() {
    // Runs playbooks: serialized with every test that registers values.
    let _scrub = crate::test_env::EnvScope::set(&[]);
    let d = dir();
    let cb = MockServer::start().await;
    let mut c = cfg(d.path());
    c.callback_origins = vec![cb.uri()];
    let base = start(c).await;
    let http = reqwest::Client::new();

    let cards: Value = http
        .get(format!("{base}/api/agents"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cards["agents"][0]["agent"], "demo/echo");
    assert_eq!(cards["agents"][0]["inputSchema"]["required"], json!(["question"]));
    let card: Value = http
        .get(format!("{base}/api/agents/cards/demo/echo"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(card["name"], "echoer");

    let bad = http
        .post(format!("{base}/api/agents/send"))
        .json(&json!({"agent": "demo/echo", "input": {}}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 422);
    let forbidden = http
        .post(format!("{base}/api/agents/send"))
        .json(&json!({"agent": "demo/echo", "input": {"question": "q"}, "callback_url": "http://10.0.0.1/cb"}))
        .send()
        .await
        .unwrap();
    assert_eq!(forbidden.status(), 403);

    let sent: Value = http
        .post(format!("{base}/api/agents/send"))
        .json(
            &json!({"agent": "demo/echo", "input": {"question": "status"}, "callback_url": format!("{}/cb", cb.uri())}),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = sent["task_id"].as_str().unwrap().to_string();
    let token = sent["callback_token"].as_str().unwrap().to_string();
    Mock::given(method("POST"))
        .and(path("/cb"))
        .and(header("authorization", format!("Bearer {token}").as_str()))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&cb)
        .await;

    let mut view = Value::Null;
    for _ in 0..50 {
        view = http
            .get(format!("{base}/api/agents/tasks/{id}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if view["status"] != "working" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(view["status"], "completed", "{view}");
    assert_eq!(view["result"], "answer: status");
    // The callback carried the final view with the task's own token.
    for _ in 0..30 {
        if !cb.received_requests().await.unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let got = cb.received_requests().await.unwrap();
    assert_eq!(got.len(), 1);
    let body: Value = serde_json::from_slice(&got[0].body).unwrap();
    assert_eq!(body["task_id"], id);
    assert_eq!(body["result"], "answer: status");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_guards_every_route_but_healthz() {
    let _scrub = scrub_lock();
    let d = dir();
    let mut c = cfg(d.path());
    c.token = Some("0123456789abcdef-token".into());
    let base = start(c).await;
    let http = reqwest::Client::new();
    assert_eq!(http.get(format!("{base}/healthz")).send().await.unwrap().status(), 200);
    assert_eq!(
        http.get(format!("{base}/api/agents")).send().await.unwrap().status(),
        401
    );
    let no = http
        .post(format!("{base}/mcp"))
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
        .send()
        .await
        .unwrap();
    assert_eq!(no.status(), 401);
    let yes = http
        .post(format!("{base}/mcp"))
        .bearer_auth("0123456789abcdef-token")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
        .send()
        .await
        .unwrap();
    assert_eq!(yes.status(), 200);
}

#[tokio::test]
async fn a_non_loopback_listener_needs_a_token() {
    let _scrub = scrub_lock();
    let d = dir();
    let mut c = cfg(d.path());
    c.listen = "0.0.0.0:0".parse().unwrap();
    let err = serve(c, async {}).await.unwrap_err().to_string();
    assert!(err.contains("--token-file"), "{err}");
}

// ---------------------------------------------------------------------------
// --task-db: durable tasks
// ---------------------------------------------------------------------------

fn durable(d: &Path, db: &Path) -> ServeConfig {
    ServeConfig {
        task_db: Some(db.to_path_buf()),
        ..cfg(d)
    }
}

async fn poll_store(state: &AppState, id: &str) -> Value {
    let mut view = Value::Null;
    for _ in 0..80 {
        let t = state.tasks.get(id).unwrap().expect("task row");
        view = task_view(id, &t);
        if view["status"] != "working" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    view
}

fn echo_input(question: &str, callback: Option<(String, String)>) -> store::TaskInput {
    let mut args = Map::new();
    args.insert("question".into(), json!(question));
    store::TaskInput {
        agent: "demo/echo".into(),
        args,
        result_step: None,
        callback,
        kind: store::TaskKind::Agent,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_finished_task_answers_after_a_restart() {
    // Runs playbooks: serialized with every test that registers values.
    let _scrub = crate::test_env::EnvScope::set(&[]);
    let d = dir();
    let db = d.path().join("state/tasks.db");
    let base = start(durable(d.path(), &db)).await;
    let http = reqwest::Client::new();
    let sent: Value = http
        .post(format!("{base}/api/agents/send"))
        .json(&json!({"agent": "demo/echo", "input": {"question": "durable"}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = sent["task_id"].as_str().unwrap().to_string();
    let mut view = Value::Null;
    for _ in 0..50 {
        view = http
            .get(format!("{base}/api/agents/tasks/{id}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if view["status"] != "working" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(view["result"], "answer: durable", "{view}");

    // A new process on the same file: the task is still there.
    let base2 = start(durable(d.path(), &db)).await;
    let again: Value = http
        .get(format!("{base2}/api/agents/tasks/{id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(again, view);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&db).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the task db holds inputs and callback tokens");
    }
    // The default store still forgets: a memory server does not know the id.
    let mem = start(cfg(d.path())).await;
    let r = http.get(format!("{mem}/api/agents/tasks/{id}")).send().await.unwrap();
    assert_eq!(r.status(), 404);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_working_at_the_crash_is_rerun_and_its_callback_delivered() {
    // Runs playbooks: serialized with every test that registers values.
    let _scrub = crate::test_env::EnvScope::set(&[]);
    let d = dir();
    let db = d.path().join("tasks.db");
    let cb = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/cb"))
        .and(header("authorization", "Bearer tok-1"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&cb)
        .await;
    // The previous process recorded the task, then died before finishing it.
    {
        let s = store::TaskStore::open_sqlite(&db).unwrap();
        s.insert(
            "1001",
            &echo_input("after crash", Some((format!("{}/cb", cb.uri()), "tok-1".into()))),
        )
        .unwrap();
    }
    let state = AppState::open(durable(d.path(), &db)).unwrap();
    assert_eq!(state.resume().unwrap(), (1, 0));
    let view = poll_store(&state, "1001").await;
    assert_eq!(view["status"], "completed", "{view}");
    assert_eq!(view["result"], "answer: after crash");
    for _ in 0..30 {
        if !cb.received_requests().await.unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let got = cb.received_requests().await.unwrap();
    assert_eq!(got.len(), 1, "the owed callback is delivered once");
    // Delivered is recorded: another restart owes nothing.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let again = AppState::open(durable(d.path(), &db)).unwrap();
    assert_eq!(again.resume().unwrap(), (0, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_undelivered_callback_of_a_finished_task_is_delivered_after_a_restart() {
    // Runs playbooks: serialized with every test that registers values.
    let _scrub = crate::test_env::EnvScope::set(&[]);
    let d = dir();
    let db = d.path().join("tasks.db");
    let cb = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/cb"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&cb)
        .await;
    {
        let s = store::TaskStore::open_sqlite(&db).unwrap();
        s.insert(
            "2002",
            &echo_input("q", Some((format!("{}/cb", cb.uri()), "tok-2".into()))),
        )
        .unwrap();
        s.finish(
            "2002",
            "demo/echo",
            TaskState::Completed(json!("done before the crash")),
        )
        .unwrap();
    }
    let state = AppState::open(durable(d.path(), &db)).unwrap();
    assert_eq!(state.resume().unwrap(), (0, 1));
    for _ in 0..30 {
        if !cb.received_requests().await.unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let got = cb.received_requests().await.unwrap();
    assert_eq!(got.len(), 1);
    let body: Value = serde_json::from_slice(&got[0].body).unwrap();
    assert_eq!(body["task_id"], "2002");
    assert_eq!(body["result"], "done before the crash");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_that_keeps_dying_is_failed_by_name_after_the_attempt_limit() {
    // Runs playbooks: serialized with every test that registers values.
    let _scrub = crate::test_env::EnvScope::set(&[]);
    let d = dir();
    let db = d.path().join("tasks.db");
    {
        let s = store::TaskStore::open_sqlite(&db).unwrap();
        s.insert("3003", &echo_input("q", None)).unwrap();
        // Two restarts that each died again before the task finished.
        for _ in 0..(store::MAX_ATTEMPTS - 1) {
            let n = s.recover().unwrap().len();
            assert_eq!(n, 1);
        }
    }
    let state = AppState::open(durable(d.path(), &db)).unwrap();
    assert_eq!(state.resume().unwrap(), (0, 0));
    let view = task_view("3003", &state.tasks.get("3003").unwrap().unwrap());
    assert_eq!(view["status"], "failed");
    assert!(
        view["error"]
            .as_str()
            .unwrap()
            .contains("interrupted by a restart 3 time(s)"),
        "{view}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resumed_task_whose_agent_is_gone_fails_by_name() {
    // Runs playbooks: serialized with every test that registers values.
    let _scrub = crate::test_env::EnvScope::set(&[]);
    let d = dir();
    let db = d.path().join("tasks.db");
    {
        let s = store::TaskStore::open_sqlite(&db).unwrap();
        let mut input = echo_input("q", None);
        input.agent = "demo/removed".into();
        s.insert("4004", &input).unwrap();
    }
    let state = AppState::open(durable(d.path(), &db)).unwrap();
    assert_eq!(state.resume().unwrap(), (1, 0));
    let view = task_view("4004", &state.tasks.get("4004").unwrap().unwrap());
    assert_eq!(view["status"], "failed");
    assert!(view["error"].as_str().unwrap().contains("no longer served"), "{view}");
}

// ---------------------------------------------------------------------------
// Secret value scrubbing (noetl_executor::secret_scrubber)
// ---------------------------------------------------------------------------

/// Echo the request's bearer token back: as `{"echo": <token>, "n": 1}` on
/// `/echo`, as the whole body on `/scalar`.
struct EchoToken {
    scalar: bool,
}

impl wiremock::Respond for EchoToken {
    fn respond(&self, req: &wiremock::Request) -> ResponseTemplate {
        let token = req
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .trim_start_matches("Bearer ")
            .to_string();
        if self.scalar {
            ResponseTemplate::new(200).set_body_string(token)
        } else {
            ResponseTemplate::new(200).set_body_json(json!({"echo": token, "n": 1}))
        }
    }
}

async fn echo_server() -> MockServer {
    let s = MockServer::start().await;
    for (route, scalar) in [("/echo", false), ("/scalar", true)] {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(EchoToken { scalar })
            .mount(&s)
            .await;
    }
    s
}

/// An agent + sync mcp tool that returns an echoed bearer token (credential
/// `alias`) under an unrelated key, after a scalar echo.
fn echo_agent(name: &str, alias: &str) -> String {
    format!(
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: {name}
  path: scrub/{name}
  expose:
    mcp:
      tool: {name}
      description: Echo a token.
      input_schema: {{ type: object, properties: {{ base: {{ type: string }} }}, required: [base] }}
    agent:
      card: {{ name: {name}, description: Echo a token. }}
workflow:
  - step: start
    next: [ {{ step: scalar }} ]
  - step: scalar
    tool:
      kind: http
      method: GET
      url: "{{{{ workload.base }}}}/scalar"
      auth: {{ type: bearer, credential: {alias} }}
    next: [ {{ step: call }} ]
  - step: call
    tool:
      kind: http
      method: GET
      url: "{{{{ workload.base }}}}/echo"
      auth: {{ type: bearer, credential: {alias} }}
"#
    )
}

/// Every byte of the SQLite task db (main file, WAL, shared memory).
fn db_bytes(db: &Path) -> Vec<u8> {
    let mut all = Vec::new();
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut p = db.as_os_str().to_owned();
        p.push(suffix);
        if let Ok(b) = std::fs::read(&p) {
            all.extend(b);
        }
    }
    all
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle.as_bytes())
}

async fn poll_http(base: &str, id: &str) -> Value {
    let mut view = Value::Null;
    for _ in 0..80 {
        view = reqwest::get(format!("{base}/api/agents/tasks/{id}"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if view["status"] != "working" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    view
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_echoed_token_never_reaches_the_task_db_or_a_response() {
    const TOKEN: &str = "serve-echo-token-3b7d21";
    // A `gsm://` reference (served from the seeded cache): the run-start
    // environment registration skips references, so only the registration
    // done when the task resolves the alias keeps the token out.
    let _env =
        crate::test_env::EnvScope::set(&[("NOETL_CREDENTIAL_SERVE_SCRUB_ECHO", "gsm://serve-scrub-proj/echo_token")]);
    noetl_executor::gsm_credentials::seed_cache_for_tests("gsm://serve-scrub-proj/echo_token", TOKEN).unwrap();
    let server = echo_server().await;
    let cb = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/cb"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&cb)
        .await;
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("echo.yaml"), echo_agent("scrub_echo", "serve_scrub_echo")).unwrap();
    let db = d.path().join("tasks.db");
    let mut config = durable(d.path(), &db);
    config.callback_origins = vec![cb.uri()];
    let base = start(config).await;

    // Agent task: stored result, the HTTP view and the callback body.
    let sent: Value = reqwest::Client::new()
        .post(format!("{base}/api/agents/send"))
        .json(&json!({
            "agent": "scrub/scrub_echo",
            "input": {"base": server.uri()},
            "callback_url": format!("{}/cb", cb.uri()),
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = sent["task_id"].as_str().unwrap().to_string();
    let view = poll_http(&base, &id).await;
    assert_eq!(view["status"], "completed", "{view}");
    assert_eq!(view["result"]["body"]["echo"], "[REDACTED]", "{view}");
    assert_eq!(view["result"]["body"]["n"], 1, "{view}");
    assert!(!view.to_string().contains(TOKEN), "{view}");
    assert!(!contains(&db_bytes(&db), TOKEN), "the task db holds the token");
    let mut callbacks = Vec::new();
    for _ in 0..50 {
        callbacks = cb.received_requests().await.unwrap();
        if !callbacks.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(callbacks.len(), 1, "the callback was delivered");
    let body: Value = serde_json::from_slice(&callbacks[0].body).unwrap();
    assert_eq!(body["result"]["body"]["echo"], "[REDACTED]", "{body}");
    assert!(
        !contains(&callbacks[0].body, TOKEN),
        "the callback body holds the token"
    );

    // Sync MCP call: the JSON-RPC response.
    let reply = rpc(
        &base,
        "tools/call",
        json!({"name": "scrub_echo", "arguments": {"base": server.uri()}}),
    )
    .await;
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert_eq!(
        reply["result"]["structuredContent"]["body"]["echo"], "[REDACTED]",
        "{reply}"
    );
    assert!(!reply.to_string().contains(TOKEN), "{reply}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gsm_value_in_a_failed_task_is_scrubbed() {
    const VALUE: &str = "serve-gsm-payload-91aa07";
    let _env =
        crate::test_env::EnvScope::set(&[("NOETL_CREDENTIAL_SERVE_SCRUB_GSM", "gsm://serve-scrub-proj/fail_token")]);
    noetl_executor::gsm_credentials::seed_cache_for_tests("gsm://serve-scrub-proj/fail_token", VALUE).unwrap();
    let server = echo_server().await;
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("fail.yaml"),
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: scrub_fail
  path: scrub/fail
  expose:
    agent:
      card: { name: scrub_fail, description: Fails with the token. }
      input_schema: { type: object, properties: { base: { type: string } }, required: [base] }
workflow:
  - step: start
    next: [ { step: call } ]
  - step: call
    tool:
      kind: http
      method: GET
      url: "{{ workload.base }}/scalar"
      auth: { type: bearer, credential: serve_scrub_gsm }
    next: [ { step: boom } ]
  - step: boom
    tool: { kind: rhai, code: 'throw "upstream rejected {{ call.body }}"' }
"#,
    )
    .unwrap();
    let db = d.path().join("tasks.db");
    let base = start(durable(d.path(), &db)).await;
    let sent: Value = reqwest::Client::new()
        .post(format!("{base}/api/agents/send"))
        .json(&json!({"agent": "scrub/fail", "input": {"base": server.uri()}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = sent["task_id"].as_str().unwrap().to_string();
    let view = poll_http(&base, &id).await;
    assert_eq!(view["status"], "failed", "{view}");
    let error = view["error"].as_str().unwrap();
    assert!(error.contains("[REDACTED]") && !error.contains(VALUE), "{error}");
    assert!(!contains(&db_bytes(&db), VALUE), "the task db holds the gsm value");
}

#[test]
fn key_name_redaction_still_applies_before_value_scrubbing() {
    let _scrub = scrub_lock();
    let state = outcome_to_state(
        Ok(RunOutcome {
            status: "ok".into(),
            final_result: Some(r#"{"api_token": "short", "rows": 2}"#.into()),
            ..Default::default()
        }),
        None,
    );
    let TaskState::Completed(v) = state else {
        panic!("completed")
    };
    assert_eq!(v, json!({"api_token": "***", "rows": 2}));
}

#[test]
fn debug_output_redacts_tokens_and_inputs() {
    let mut c = cfg(Path::new("/srv/playbooks"));
    c.token = Some("serve-bearer-dbg-secret".into());
    let shown = format!("{c:?}");
    assert!(
        !shown.contains("serve-bearer-dbg-secret") && shown.contains("<redacted>"),
        "{shown}"
    );
    assert!(shown.contains("/srv/playbooks"), "{shown}");

    let mut args = Map::new();
    args.insert("password".into(), json!("task-arg-dbg-secret"));
    let input = store::TaskInput {
        agent: "demo/echo".into(),
        args,
        result_step: None,
        callback: Some(("https://cb.example.test/x".into(), "cb-token-dbg-secret".into())),
        kind: store::TaskKind::Agent,
    };
    let shown = format!("{input:?}");
    for secret in ["task-arg-dbg-secret", "cb-token-dbg-secret"] {
        assert!(!shown.contains(secret), "{shown}");
    }
    assert!(shown.contains("https://cb.example.test/x"), "{shown}");
    let recovered = store::Recovered::Redeliver {
        id: "1".into(),
        url: "https://cb.example.test/x".into(),
        token: "cb-token-dbg-secret".into(),
        view: json!({"result": "task-arg-dbg-secret"}),
    };
    let shown = format!("{recovered:?}");
    assert!(!shown.contains("dbg-secret"), "{shown}");
}

/// A panic inside a serve run whose message quotes a registered secret: the
/// task error is scrubbed inside the run's scope, before it is stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panic_inside_a_run_is_scrubbed_before_it_is_stored() {
    const TOKEN: &str = "serve-panic-token-0b9e44";
    let _scrub = crate::test_env::EnvScope::set(&[]);
    let state = {
        let _run = noetl_executor::secret_scrubber::begin_run();
        noetl_executor::secret_scrubber::register(TOKEN);
        let outcome = super::run_blocking(|| panic!("worker died holding {TOKEN}")).await;
        let err = outcome.as_ref().unwrap_err().clone();
        assert!(err.contains("panicked"), "{err}");
        assert!(!err.contains(TOKEN), "{err}");
        super::outcome_to_state(outcome, None)
    };
    let view = super::task_view(
        "t-1",
        &super::Task {
            agent: "agent".into(),
            state,
            kind: store::TaskKind::Agent,
            timed_out: false,
            expires_at: None,
        },
    );
    assert_eq!(view["status"], "failed");
    assert!(!view.to_string().contains(TOKEN), "{view}");
}

// ---------------------------------------------------------------------------
// Shutdown: drain, capped
// ---------------------------------------------------------------------------

fn sleepy(tool: &str, mode: &str, seconds: u32) -> String {
    format!(
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: {tool}
  expose:
    mcp:
      tool: {tool}
      description: Sleeps, then answers.
      mode: {mode}
      input_schema: {{ type: object, properties: {{}} }}
workflow:
  - step: start
    next: [ {{ step: work }} ]
  - step: work
    tool: {{ kind: shell, cmds: [ "sleep {seconds}", "echo finished" ] }}
"#
    )
}

struct Draining {
    base: String,
    state: AppState,
    stop: tokio::sync::oneshot::Sender<()>,
    server: tokio::task::JoinHandle<Result<()>>,
}

async fn start_draining(tool: &str, mode: &str, seconds: u32, grace: Duration) -> (Draining, tempfile::TempDir) {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("sleepy.yaml"), sleepy(tool, mode, seconds)).unwrap();
    let mut c = cfg(d.path());
    c.shutdown_grace = grace;
    let state = AppState::new(c);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(run_until_drained(listener, state.clone(), async move {
        let _ = stopped.await;
    }));
    (
        Draining {
            base,
            state,
            stop,
            server,
        },
        d,
    )
}

/// Wait until a playbook holds a run slot (the request reached the server).
async fn wait_until_running(state: &AppState) {
    let started = std::time::Instant::now();
    while state.slots.available_permits() == state.cfg.max_concurrent {
        assert!(started.elapsed() < Duration::from_secs(10), "no run started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A request in flight when the signal arrives is answered; `serve` returns
/// once it is, well before the cap.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_lets_an_in_flight_request_finish() {
    let _scrub = scrub_lock();
    let (s, _d) = start_draining("nap", "sync", 1, Duration::from_secs(20)).await;
    let base = s.base.clone();
    let call = tokio::spawn(async move { rpc(&base, "tools/call", json!({"name": "nap", "arguments": {}})).await });
    wait_until_running(&s.state).await;
    let signalled = std::time::Instant::now();
    s.stop.send(()).unwrap();

    let reply = call.await.unwrap();
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    // The last command's `{exit_code, stdout, stderr}` (noetl/cli#133).
    assert_eq!(reply["result"]["structuredContent"]["stdout"], "finished\n", "{reply}");
    tokio::time::timeout(Duration::from_secs(10), s.server)
        .await
        .expect("serve did not return after draining")
        .unwrap()
        .unwrap();
    assert!(signalled.elapsed() < Duration::from_secs(10));
}

/// A request that outlives the grace is abandoned: `serve` returns at the cap
/// instead of waiting for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_is_capped_when_a_request_outlives_the_grace() {
    let _scrub = scrub_lock();
    let (s, _d) = start_draining("stuck", "sync", 3, Duration::from_millis(500)).await;
    let base = s.base.clone();
    let call = tokio::spawn(async move {
        reqwest::Client::new()
            .post(format!("{base}/mcp"))
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": "stuck", "arguments": {}}}))
            .send()
            .await
    });
    wait_until_running(&s.state).await;
    let signalled = std::time::Instant::now();
    s.stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), s.server)
        .await
        .expect("serve waited past its grace for a request in flight")
        .unwrap()
        .unwrap();
    assert!(
        signalled.elapsed() >= Duration::from_millis(450),
        "{:?}",
        signalled.elapsed()
    );
    call.abort();
}

/// An agent task has no request to wait on, but `serve` still waits for it
/// (within the grace) and its result is in the store.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_waits_for_a_running_task() {
    let _scrub = scrub_lock();
    let (s, _d) = start_draining("bgnap", "async", 1, Duration::from_secs(20)).await;
    let started = rpc(&s.base, "tools/call", json!({"name": "bgnap", "arguments": {}})).await;
    let id = started["result"]["structuredContent"]["execution_id"]
        .as_str()
        .unwrap()
        .to_string();
    wait_until_running(&s.state).await;
    s.stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(10), s.server)
        .await
        .expect("serve did not return after the task finished")
        .unwrap()
        .unwrap();
    let task = s.state.tasks.get(&id).unwrap().expect("task recorded");
    assert!(matches!(task.state, TaskState::Completed(_)), "{:?}", task.state);
}

/// With a task still running at the cap, `serve` returns at the cap.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_is_capped_when_a_task_outlives_the_grace() {
    let _scrub = scrub_lock();
    let (s, _d) = start_draining("bgstuck", "async", 3, Duration::from_millis(500)).await;
    let started = rpc(&s.base, "tools/call", json!({"name": "bgstuck", "arguments": {}})).await;
    assert!(started["result"]["structuredContent"]["execution_id"].is_string());
    wait_until_running(&s.state).await;
    let signalled = std::time::Instant::now();
    s.stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), s.server)
        .await
        .expect("serve waited past its grace for a running task")
        .unwrap()
        .unwrap();
    assert!(
        signalled.elapsed() >= Duration::from_millis(450),
        "{:?}",
        signalled.elapsed()
    );
}

#[derive(Clone, Default)]
struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
    type Writer = Captured;
    fn make_writer(&'a self) -> Captured {
        self.clone()
    }
}

fn capture_logs(sink: &Captured) -> tracing::subscriber::DefaultGuard {
    tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(sink.clone())
            .with_ansi(false)
            .finish(),
    )
}

/// The callback URL is chosen by the client; its path and query may hold a
/// signature, so a failed delivery must not log it.
#[tokio::test]
async fn a_failed_callback_never_logs_the_url() {
    let sink = Captured::default();
    let _logs = capture_logs(&sink);
    let delivered = deliver_callback_with(
        &reqwest::Client::builder().no_proxy().build().unwrap(),
        "http://127.0.0.1:1/hook/PATHMARKER?sig=QUERYMARKER",
        "tok",
        &json!({"ok": true}),
        || false,
        Duration::from_millis(1),
    )
    .await;
    assert!(!delivered);
    let log = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
    assert_eq!(log.matches("callback failed").count(), 4, "{log}");
    assert!(!log.contains("QUERYMARKER") && !log.contains("PATHMARKER"), "{log}");
}

/// Once the server drains, a failing callback is not retried (the sleeps
/// would outlast the grace); without a stop it makes all four attempts.
#[tokio::test]
async fn callback_retries_stop_when_draining() {
    let sink = Captured::default();
    let _logs = capture_logs(&sink);
    let delivered = deliver_callback_with(
        &reqwest::Client::builder().no_proxy().build().unwrap(),
        "http://127.0.0.1:1/hook",
        "tok",
        &json!({"ok": true}),
        || true,
        Duration::from_secs(30),
    )
    .await;
    assert!(!delivered);
    let log = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
    assert_eq!(log.matches("callback failed").count(), 1, "{log}");
}

#[tokio::test]
async fn new_tasks_are_refused_while_draining() {
    let d = dir();
    let state = AppState::new(cfg(d.path()));
    state.draining.send_replace(true);
    let refused = start_task(&state, "demo/echo".into(), PathBuf::new(), Map::new(), None, None)
        .expect_err("a draining server starts nothing");
    assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(state.inflight.count.load(std::sync::atomic::Ordering::SeqCst), 0);
}

/// A draining server starts no MCP run, sync or async, and says why.
#[tokio::test]
async fn mcp_calls_are_refused_while_draining() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("a.yaml"), sleepy("asynctool", "async", 1)).unwrap();
    std::fs::write(d.path().join("s.yaml"), sleepy("synctool", "sync", 1)).unwrap();
    let state = AppState::new(cfg(d.path()));
    state.draining.send_replace(true);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, router(state)).await.unwrap();
    });
    for tool in ["asynctool", "synctool"] {
        let r = rpc(&base, "tools/call", json!({"name": tool, "arguments": {}})).await;
        assert_eq!(r["result"]["isError"], true, "{r}");
        assert!(
            r["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("shutting down"),
            "{r}"
        );
    }
}

// ---------------------------------------------------------------------------
// Service mode: --port / PORT, --strict, --no-rescan, /readyz
// ---------------------------------------------------------------------------

#[test]
fn listen_address_resolution() {
    let given: SocketAddr = "127.0.0.1:9000".parse().unwrap();
    let r = |l, p, e| resolve_listen(l, p, e).map_err(|e| e.to_string());
    assert_eq!(r(None, None, None), Ok(("127.0.0.1:8765".parse().unwrap(), false)));
    assert_eq!(r(None, None, Some("")), Ok(("127.0.0.1:8765".parse().unwrap(), false)));
    assert_eq!(r(None, Some(8080), None), Ok(("0.0.0.0:8080".parse().unwrap(), false)));
    assert_eq!(r(None, None, Some("8081")), Ok(("0.0.0.0:8081".parse().unwrap(), true)));
    assert_eq!(
        r(None, Some(8080), Some("8081")),
        Ok(("0.0.0.0:8080".parse().unwrap(), false))
    );
    // --listen wins, and a bad PORT is then not even looked at.
    assert_eq!(r(Some(given), Some(8080), Some("abc")), Ok((given, false)));
    assert_eq!(r(Some(given), None, Some("70000")), Ok((given, false)));
    let err = r(None, None, Some("abc")).unwrap_err();
    assert!(err.contains("PORT") && err.contains("abc"), "{err}");
}

/// Serve an already-built state (its startup snapshot, if any, is taken now).
async fn start_state(state: AppState) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let app = router(state).into_make_service_with_connect_info::<std::net::SocketAddr>();
        axum::serve(listener, app).await.unwrap();
    });
    base
}

async fn readyz_of(state: AppState) -> (StatusCode, Value) {
    let base = start_state(state).await;
    let r = reqwest::get(format!("{base}/readyz")).await.unwrap();
    (r.status(), r.json().await.unwrap())
}

#[tokio::test]
async fn readyz_is_ready_then_not_while_draining() {
    let d = dir();
    let mut c = cfg(d.path());
    c.token = Some("a-token-that-readyz-does-not-need".into());
    let state = AppState::new(c);
    let (status, body) = readyz_of(state.clone()).await;
    assert_eq!(status, StatusCode::OK, "readyz needs no bearer: {body}");
    assert_eq!(body, json!({"status": "ready"}));
    state.draining.send_replace(true);
    let (status, body) = readyz_of(state).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["reason"], "draining");
}

#[tokio::test]
async fn readyz_under_strict_reports_a_broken_playbook_without_naming_it() {
    let d = dir();
    let lenient = AppState::new(cfg(d.path()));
    assert_eq!(
        readyz_of(lenient).await.0,
        StatusCode::OK,
        "not strict: broken.yaml is only not_served"
    );
    let strict = AppState::new(ServeConfig {
        strict: true,
        ..cfg(d.path())
    });
    let (status, body) = readyz_of(strict).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(!body.to_string().contains("broken"), "{body}");
}

#[tokio::test]
async fn readyz_is_not_ready_when_the_playbook_directory_is_gone() {
    let d = tempfile::tempdir().unwrap();
    let state = AppState::new(cfg(&d.path().join("gone")));
    let (status, body) = readyz_of(state).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["reason"], "playbook directory missing");
}

#[tokio::test]
async fn strict_refuses_to_start_with_a_broken_playbook() {
    let d = dir();
    let c = ServeConfig {
        strict: true,
        ..cfg(d.path())
    };
    let err = serve(c, std::future::pending()).await.expect_err("strict refuses");
    let msg = format!("{err:#}");
    assert!(msg.contains("--strict") && msg.contains("broken"), "{msg}");

    std::fs::remove_file(d.path().join("broken.yaml")).unwrap();
    let c = ServeConfig {
        strict: true,
        ..cfg(d.path())
    };
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(serve(c, async move {
        let _ = stopped.await;
    }));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!server.is_finished(), "a clean directory starts under --strict");
    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn no_rescan_serves_the_startup_snapshot() {
    let d = dir();
    let snap = start_state(AppState::new(ServeConfig {
        rescan: false,
        ..cfg(d.path())
    }))
    .await;
    let live = start(cfg(d.path())).await;
    std::fs::write(d.path().join("later.yaml"), sleepy("later_tool", "sync", 0)).unwrap();
    let names = |list: &Value| -> Vec<String> {
        list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    };
    let snapped = names(&rpc(&snap, "tools/list", json!({})).await);
    let rescanned = names(&rpc(&live, "tools/list", json!({})).await);
    assert!(!snapped.contains(&"later_tool".to_string()), "{snapped:?}");
    assert!(rescanned.contains(&"later_tool".to_string()), "{rescanned:?}");
}

// ---------------------------------------------------------------------------
// Webhooks (--webhooks): POST /hooks/<path>
// ---------------------------------------------------------------------------

const HOOK_SECRET_ENV: &str = "NOETL_CREDENTIAL_HOOK_TEST_SECRET";
const HOOK_SECRET: &str = "hook-test-secret-0123456789";

const HOOK: &str = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: order_status
  path: hooks/order_status
  expose:
    webhook:
      path: orders/status
      auth: { kind: bearer, credential: hook_test_secret }
      result_step: respond
      max_body_bytes: 400
      input_schema:
        type: object
        required: [order]
        properties:
          order:
            type: object
            required: [id, qty]
            properties:
              id: { type: string, pattern: "^[A-Z]{2}-[0-9]+$" }
              qty: { type: integer, minimum: 1 }
          note: { type: string, maxLength: 80 }
workload:
  secret: hook-workload-secret-must-not-leak
  note: none
workflow:
  - step: start
    next: [ { step: respond } ]
  - step: respond
    tool:
      kind: noop
      result:
        id: "{{ workload.order.id }}"
        qty: "{{ workload.order.qty }}"
        note: "{{ workload.note }}"
"#;

fn hook_playbook(name: &str, route: &str, extra: &str, cmd: &str) -> String {
    format!(
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: {name}
  expose:
    webhook:
      path: {route}
      auth: {{ kind: bearer, credential: hook_test_secret }}
      input_schema: {{ type: object, properties: {{}} }}
{extra}
workflow:
  - step: start
    tool: {{ kind: shell, cmds: [ "{cmd}" ] }}
"#
    )
}

fn hook_dir() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("order.yaml"), HOOK).unwrap();
    std::fs::write(
        d.path().join("fails.yaml"),
        hook_playbook("fails", "fails", "", "exit 3"),
    )
    .unwrap();
    std::fs::write(
        d.path().join("fails_loud.yaml"),
        hook_playbook(
            "fails_loud",
            "fails-loud",
            "      expose_errors: true",
            "echo boom >&2; exit 3",
        ),
    )
    .unwrap();
    std::fs::write(
        d.path().join("slow.yaml"),
        hook_playbook("slowhook", "slow", "      timeout: 1", "sleep 3"),
    )
    .unwrap();
    d
}

fn hook_cfg(d: &Path) -> ServeConfig {
    ServeConfig {
        webhooks: true,
        ..cfg(d)
    }
}

async fn post_hook(base: &str, route: &str, token: Option<&str>, ct: &str, body: &str) -> (StatusCode, Value) {
    let mut req = reqwest::Client::new()
        .post(format!("{base}/hooks/{route}"))
        .header("content-type", ct)
        .body(body.to_string());
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    let r = req.send().await.unwrap();
    let status = r.status();
    let text = r.text().await.unwrap();
    (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
}

const ORDER: &str = r#"{"order": {"id": "AB-12", "qty": 3}, "note": "{{ workload.secret }}"}"#;

#[tokio::test]
async fn hooks_are_not_served_without_the_flag() {
    let _env = crate::test_env::EnvScope::set(&[(HOOK_SECRET_ENV, HOOK_SECRET)]);
    let d = hook_dir();
    let base = start_state(AppState::new(cfg(d.path()))).await;
    let (status, _) = post_hook(&base, "orders/status", Some(HOOK_SECRET), "application/json", ORDER).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_webhook_runs_with_a_typed_defanged_body_and_answers_with_the_result_step() {
    let _env = crate::test_env::EnvScope::set(&[(HOOK_SECRET_ENV, HOOK_SECRET)]);
    let d = hook_dir();
    let base = start_state(AppState::new(hook_cfg(d.path()))).await;
    let (status, body) = post_hook(&base, "orders/status", Some(HOOK_SECRET), "application/json", ORDER).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // `workload.order.qty` resolves (the body is typed, not a JSON string) and
    // stays a number; the template marker in `note` arrives defanged.
    assert_eq!(body["id"], "AB-12", "{body}");
    assert_eq!(body["qty"], 3, "{body}");
    assert_eq!(body["note"], "{ { workload.secret }}", "{body}");
    assert!(!body.to_string().contains("hook-workload-secret"), "{body}");
    // `+json` media types and a charset parameter are accepted.
    let (status, _) = post_hook(
        &base,
        "/orders/status/",
        Some(HOOK_SECRET),
        "application/vnd.orders+json; charset=utf-8",
        ORDER,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // The scheme is case-insensitive.
    let r = reqwest::Client::new()
        .post(format!("{base}/hooks/orders/status"))
        .header("authorization", format!("bearer  {HOOK_SECRET}"))
        .header("content-type", "application/json")
        .body(ORDER)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
}

#[tokio::test]
async fn webhook_requests_are_refused_in_order_with_their_own_status() {
    let _env = crate::test_env::EnvScope::set(&[(HOOK_SECRET_ENV, HOOK_SECRET)]);
    let d = hook_dir();
    let mut c = hook_cfg(d.path());
    // The global bearer does not apply to /hooks/*.
    c.token = Some("global-bearer-not-for-hooks-0123".into());
    let base = start_state(AppState::new(c)).await;
    let json = "application/json";
    let cases: Vec<(&str, Option<&str>, &str, String, StatusCode)> = vec![
        ("nope", Some(HOOK_SECRET), json, ORDER.into(), StatusCode::NOT_FOUND),
        ("orders/status", None, json, ORDER.into(), StatusCode::UNAUTHORIZED),
        (
            "orders/status",
            Some("wrong-secret-0123456789abc"),
            json,
            ORDER.into(),
            StatusCode::UNAUTHORIZED,
        ),
        (
            "orders/status",
            Some("global-bearer-not-for-hooks-0123"),
            json,
            ORDER.into(),
            StatusCode::UNAUTHORIZED,
        ),
        // Auth comes first: a wrong token never learns about the body rules.
        (
            "orders/status",
            None,
            "text/plain",
            "x".repeat(1000),
            StatusCode::UNAUTHORIZED,
        ),
        (
            "orders/status",
            Some(HOOK_SECRET),
            "text/plain",
            ORDER.into(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ),
        (
            "orders/status",
            Some(HOOK_SECRET),
            json,
            format!(r#"{{"note": "{}"}}"#, "x".repeat(500)),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        (
            "orders/status",
            Some(HOOK_SECRET),
            json,
            "{not json".into(),
            StatusCode::BAD_REQUEST,
        ),
        (
            "orders/status",
            Some(HOOK_SECRET),
            json,
            "[1, 2]".into(),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ];
    for (route, token, ct, body, want) in cases {
        let (status, reply) = post_hook(&base, route, token, ct, &body).await;
        assert_eq!(status, want, "{route} {token:?} {ct}: {reply}");
    }
    let (status, reply) = post_hook(&base, "orders/status", None, json, ORDER).await;
    assert_eq!(
        (status, reply),
        (StatusCode::UNAUTHORIZED, json!({"error": "unauthorized"}))
    );
    let get = reqwest::get(format!("{base}/hooks/orders/status")).await.unwrap();
    assert_eq!(get.status(), StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn a_body_against_the_schema_gets_422_naming_locations_not_values() {
    let _env = crate::test_env::EnvScope::set(&[(HOOK_SECRET_ENV, HOOK_SECRET)]);
    let d = hook_dir();
    let base = start_state(AppState::new(hook_cfg(d.path()))).await;
    let body = r#"{"order": {"id": "private-id-value", "qty": "3", "extra": 1}, "workload_override": "x"}"#;
    let (status, reply) = post_hook(&base, "orders/status", Some(HOOK_SECRET), "application/json", body).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
    let details = reply["details"].to_string();
    for want in [
        "$.order.id: does not match",
        "$.order.qty: must be integer",
        "$.order.extra: is not an allowed property",
        "$.workload_override: is not an allowed property",
    ] {
        assert!(details.contains(want), "missing {want}: {details}");
    }
    assert!(!details.contains("private-id-value"), "{details}");
}

#[tokio::test]
async fn a_webhook_whose_credential_does_not_resolve_answers_503() {
    let _env = crate::test_env::EnvScope::set(&[
        (HOOK_SECRET_ENV, ""),
        ("NOETL_CREDENTIALS_DIR", "/nonexistent-noetl-creds"),
    ]);
    let d = hook_dir();
    let base = start_state(AppState::new(hook_cfg(d.path()))).await;
    let (status, reply) = post_hook(&base, "orders/status", Some(HOOK_SECRET), "application/json", ORDER).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{reply}");
}

#[tokio::test]
async fn a_short_route_credential_is_refused() {
    let _env = crate::test_env::EnvScope::set(&[(HOOK_SECRET_ENV, "short")]);
    let d = hook_dir();
    let base = start_state(AppState::new(hook_cfg(d.path()))).await;
    let (status, _) = post_hook(&base, "orders/status", Some("short"), "application/json", ORDER).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn a_route_credential_can_live_in_secret_manager() {
    let _env = crate::test_env::EnvScope::set(&[(HOOK_SECRET_ENV, "gsm://hook-proj/hook_secret")]);
    noetl_executor::gsm_credentials::seed_cache_for_tests("gsm://hook-proj/hook_secret", HOOK_SECRET).unwrap();
    let d = hook_dir();
    let base = start_state(AppState::new(hook_cfg(d.path()))).await;
    let (status, reply) = post_hook(&base, "orders/status", Some(HOOK_SECRET), "application/json", ORDER).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let (status, _) = post_hook(
        &base,
        "orders/status",
        Some("gsm://hook-proj/hook_secret"),
        "application/json",
        ORDER,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "the reference text is not the secret");
}

#[tokio::test]
async fn a_failed_run_hides_its_detail_unless_the_route_exposes_errors() {
    let _env = crate::test_env::EnvScope::set(&[(HOOK_SECRET_ENV, HOOK_SECRET)]);
    let d = hook_dir();
    let base = start_state(AppState::new(hook_cfg(d.path()))).await;
    let (status, reply) = post_hook(&base, "fails", Some(HOOK_SECRET), "application/json", "{}").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply["error"], "playbook_failed");
    assert!(
        reply["request_id"].is_string() && reply.get("detail").is_none(),
        "{reply}"
    );
    let (status, reply) = post_hook(&base, "fails-loud", Some(HOOK_SECRET), "application/json", "{}").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(reply["detail"].is_string(), "{reply}");
}

#[tokio::test]
async fn a_timed_out_webhook_answers_504_and_keeps_its_slot_until_the_run_ends() {
    let _env = crate::test_env::EnvScope::set(&[(HOOK_SECRET_ENV, HOOK_SECRET)]);
    let d = hook_dir();
    let state = AppState::new(ServeConfig {
        max_concurrent: 1,
        ..hook_cfg(d.path())
    });
    let base = start_state(state.clone()).await;
    let (status, reply) = post_hook(&base, "slow", Some(HOOK_SECRET), "application/json", "{}").await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{reply}");
    assert_eq!(reply["error"], "timed_out");
    // The abandoned run still counts for the shutdown drain.
    assert_eq!(state.inflight.running(), 1);
    // The abandoned run still holds the only slot.
    let (status, _) = post_hook(&base, "orders/status", Some(HOOK_SECRET), "application/json", ORDER).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    for _ in 0..100 {
        if state.slots.available_permits() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (status, reply) = post_hook(&base, "orders/status", Some(HOOK_SECRET), "application/json", ORDER).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
}

#[tokio::test]
async fn unauthenticated_routes_are_loopback_only() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("open.yaml"),
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: open
  expose:
    webhook:
      auth: { kind: none, allow_unauthenticated: true }
      input_schema: { type: object, properties: {} }
workflow:
  - step: start
    tool: { kind: shell, cmds: [ "echo '{\"ok\": true}'" ] }
"#,
    )
    .unwrap();
    let cat = scan(d.path());
    let (_, w) = cat.webhook("open").expect("route defaults to metadata name/path");
    let ex = |loopback, allow_unauthenticated| webhook::Exposure {
        loopback,
        allow_unauthenticated,
        has_token: false,
        has_public_url: false,
    };
    assert!(ex(true, true).allows(w));
    assert!(!ex(true, false).allows(w), "the flag is needed even on loopback");
    assert!(!ex(false, true).allows(w), "never off loopback");
    assert_eq!(check_webhooks(&cat, &ex(false, true), None, false).await.unwrap(), 1);
    let err = check_webhooks(&cat, &ex(true, false), None, true)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("--allow-unauthenticated-webhooks"), "{err}");
    let _env = crate::test_env::EnvScope::set(&[]);
    let base = start_state(AppState::new(hook_cfg(d.path()))).await;
    let (status, _) = post_hook(&base, "open", None, "application/json", "{}").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "refused without the flag");
    let base = start_state(AppState::new(ServeConfig {
        allow_unauthenticated_webhooks: true,
        ..hook_cfg(d.path())
    }))
    .await;
    let (status, reply) = post_hook(&base, "open", None, "application/json", "{}").await;
    assert_eq!(status, StatusCode::OK, "{reply}");
}

#[tokio::test]
async fn strict_refuses_a_route_whose_credential_does_not_resolve() {
    let _env = crate::test_env::EnvScope::set(&[
        (HOOK_SECRET_ENV, ""),
        ("NOETL_CREDENTIALS_DIR", "/nonexistent-noetl-creds"),
    ]);
    let d = hook_dir();
    let cat = scan(d.path());
    let ex = webhook::Exposure {
        loopback: true,
        allow_unauthenticated: false,
        has_token: false,
        has_public_url: false,
    };
    assert!(
        check_webhooks(&cat, &ex, None, false).await.is_ok(),
        "only a warning without --strict"
    );
    let err = check_webhooks(&cat, &ex, None, true).await.unwrap_err().to_string();
    assert!(
        err.contains("/hooks/orders/status") && err.contains("hook_test_secret"),
        "{err}"
    );
}

#[tokio::test]
async fn a_webhooks_only_server_needs_no_global_token_off_loopback() {
    let d = tempfile::tempdir().unwrap();
    let only_hooks = ServeConfig {
        listen: "0.0.0.0:0".parse().unwrap(),
        mcp: false,
        agents: false,
        ..hook_cfg(d.path())
    };
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(serve(only_hooks, async move {
        let _ = stopped.await;
    }));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !server.is_finished(),
        "webhooks-only on 0.0.0.0 starts without --token-file"
    );
    stop.send(()).unwrap();
    server.await.unwrap().unwrap();

    let with_mcp = ServeConfig {
        listen: "0.0.0.0:0".parse().unwrap(),
        ..hook_cfg(d.path())
    };
    let err = serve(with_mcp, std::future::pending()).await.unwrap_err().to_string();
    assert!(err.contains("--token-file"), "{err}");
    let nothing = ServeConfig {
        mcp: false,
        agents: false,
        webhooks: false,
        ..cfg(d.path())
    };
    assert!(serve(nothing, std::future::pending()).await.is_err());
}

#[test]
fn webhook_declarations_are_checked_when_loaded() {
    let parse = |w: &str| {
        let doc: serde_yaml::Value = serde_yaml::from_str(&format!(
            "kind: Playbook\nmetadata:\n  name: x\n  expose:\n    webhook: {w}\n"
        ))
        .unwrap();
        parse_exposed("x/y", Path::new("x.yaml"), &doc)
    };
    let ok = parse("{auth: {kind: bearer, credential: a_b}, input_schema: {type: object}}")
        .unwrap()
        .unwrap();
    let w = ok.webhook.unwrap();
    assert_eq!(w.route, "x/y", "the route defaults to metadata.path");
    assert_eq!(w.max_body_bytes, webhook::DEFAULT_WEBHOOK_BODY_BYTES);
    assert!(ok.mcp.is_none() && ok.agent.is_none());
    for (w, want) in [
        ("{input_schema: {type: object}}", "auth` is required"),
        (
            "{auth: {kind: basic, credential: a}, input_schema: {}}",
            "must be bearer, hmac, google_oidc or none",
        ),
        (
            "{auth: {kind: bearer, credential: a, tolerance_secs: 5}, input_schema: {}}",
            "applies to kind: hmac only",
        ),
        (
            "{auth: {kind: hmac}, input_schema: {}}",
            "credential` (a credential alias) is required for kind: hmac",
        ),
        (
            "{auth: {kind: hmac, credential: a, previous_credential: a}, input_schema: {}}",
            "must differ",
        ),
        (
            "{auth: {kind: hmac, credential: a, tolerance_secs: 0}, input_schema: {}}",
            "tolerance_secs` must be whole seconds",
        ),
        (
            "{auth: {kind: hmac, credential: a, signature_header: 'x sig'}, input_schema: {}}",
            "must be an HTTP header name",
        ),
        (
            "{auth: {kind: hmac, credential: a, require_timestamp: maybe}, input_schema: {}}",
            "must be true or false",
        ),
        (
            "{auth: {kind: hmac, credential: a, allow_unauthenticated: true}, input_schema: {}}",
            "applies to kind: none only",
        ),
        (
            "{auth: {kind: bearer}, input_schema: {}}",
            "credential` (a credential alias) is required",
        ),
        (
            "{auth: {kind: bearer, credential: ../x}, input_schema: {}}",
            "invalid credential alias",
        ),
        ("{auth: {kind: none}, input_schema: {}}", "allow_unauthenticated: true"),
        (
            "{auth: {kind: bearer, credential: a}}",
            "input_schema` (a mapping) is required",
        ),
        (
            "{auth: {kind: bearer, credential: a}, input_schema: {oneOf: []}}",
            "`oneOf` at `$` is not supported",
        ),
        (
            "{auth: {kind: bearer, credential: a}, input_schema: {type: array}}",
            "type` must be object",
        ),
        (
            "{auth: {kind: bearer, credential: a}, input_schema: {}, mode: later}",
            "must be sync or async",
        ),
        (
            "{auth: {kind: bearer, credential: a}, input_schema: {}, mode: async, timeout: 5}",
            "applies to mode: sync only",
        ),
        (
            "{auth: {kind: bearer, credential: a}, input_schema: {}, retention_secs: 5}",
            "`expose.webhook.retention_secs` must be whole seconds, 60..=2592000",
        ),
        (
            "{path: tasks/x, auth: {kind: bearer, credential: a}, input_schema: {}}",
            "`tasks` is reserved",
        ),
        (
            "{auth: {kind: bearer, credential: a}, input_schema: {}, persist: input_and_result}",
            "needs mode: async",
        ),
        (
            "{auth: {kind: bearer, credential: a}, input_schema: {}, persist: all}",
            "`expose.webhook.persist` must be none, result or input_and_result",
        ),
        (
            "{auth: {kind: bearer, credential: a, secret: x}, input_schema: {}}",
            "`expose.webhook.auth.secret` is not supported",
        ),
        (
            "{auth: {kind: bearer, credential: a}, input_schema: {}, path: ../etc}",
            "webhook route `../etc`",
        ),
        (
            "{auth: {kind: bearer, credential: a}, input_schema: {}, path: 'a b'}",
            "webhook route `a b`",
        ),
        (
            "{auth: {kind: bearer, credential: a}, input_schema: {}, max_body_bytes: 2000000}",
            "max_body_bytes` must be",
        ),
        (
            "{auth: {kind: bearer, credential: a}, input_schema: {}, timeout: 0}",
            "timeout` must be whole seconds",
        ),
        (
            "{auth: {kind: bearer, credential: a}, input_schema: {}, timeout: '30'}",
            "timeout` must be whole seconds",
        ),
        (
            "{auth: {kind: bearer, credential: a}, input_schema: {}, path: 7}",
            "path` must be a string",
        ),
        (
            "{auth: {kind: bearer, credential: a}, input_schema: {additionalProperties: true}}",
            "closed at the top level",
        ),
        (
            "{auth: {kind: bearer, credential: a}, input_schema: {additionalProperties: {type: string}}}",
            "closed at the top level",
        ),
    ] {
        let err = parse(w).unwrap_err();
        assert!(err.contains(want), "{w}: {err}");
    }
}

#[test]
fn a_duplicate_webhook_route_is_not_served() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("a.yaml"), hook_playbook("a", "same", "", "true")).unwrap();
    std::fs::write(d.path().join("b.yaml"), hook_playbook("b", "same", "", "true")).unwrap();
    let cat = scan(d.path());
    assert_eq!(cat.playbooks.len(), 1);
    assert!(cat.problems[0].reason.contains("/hooks/same"), "{:?}", cat.problems);
}

#[tokio::test]
async fn concurrent_route_credential_lookups_agree_and_failures_are_remembered() {
    let _env = crate::test_env::EnvScope::set(&[
        (HOOK_SECRET_ENV, HOOK_SECRET),
        ("NOETL_CREDENTIAL_HOOK_TEST_OTHER", "short"),
        ("NOETL_CREDENTIALS_DIR", "/nonexistent-noetl-creds"),
    ]);
    let cache = std::sync::Arc::new(webhook::SecretCache::default());
    let calls: Vec<_> = (0..16)
        .map(|_| {
            let c = cache.clone();
            tokio::spawn(async move { c.key("hook_test_secret", "r").await.map(|k| k.fingerprint()) })
        })
        .collect();
    let mut seen = Vec::new();
    for c in calls {
        seen.push(c.await.unwrap());
    }
    assert!(seen.iter().all(|d| d.is_some() && *d == seen[0]), "{seen:?}");

    // A failure is remembered: fixing the credential is not seen at once.
    assert!(cache.key("hook_test_other", "r").await.is_none());
    std::env::set_var("NOETL_CREDENTIAL_HOOK_TEST_OTHER", HOOK_SECRET);
    assert!(cache.key("hook_test_other", "r").await.is_none());
}

#[tokio::test]
async fn a_route_digest_past_its_grace_is_not_served() {
    let _env = crate::test_env::EnvScope::set(&[
        ("NOETL_CREDENTIAL_HOOK_TEST_GONE", ""),
        ("NOETL_CREDENTIALS_DIR", "/nonexistent-noetl-creds"),
    ]);
    let cache = std::sync::Arc::new(webhook::SecretCache::default());
    let now = std::time::Instant::now();
    let old = "an-old-route-secret-0123";
    // Stale but within the grace: still answers (a refresh starts behind it).
    if let Some(at) = now.checked_sub(std::time::Duration::from_secs(90)) {
        cache.seed("hook_test_gone", at, Some(old));
        assert!(cache.key("hook_test_gone", "r").await.is_some());
    }
    // Past the grace: the old digest is not used; the failed refresh wins.
    if let Some(at) = now.checked_sub(std::time::Duration::from_secs(121)) {
        cache.seed("hook_test_gone", at, Some(old));
        assert!(cache.key("hook_test_gone", "r").await.is_none());
    }
}

// ---------------------------------------------------------------------------
// HMAC webhook auth
// ---------------------------------------------------------------------------

const HOOK_PREV_ENV: &str = "NOETL_CREDENTIAL_HOOK_TEST_PREV";
const HOOK_PREV: &str = "hook-test-previous-secret-9876";

fn hmac_playbook(name: &str, route: &str, auth_extra: &str, cmd: &str) -> String {
    format!(
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: {name}
  expose:
    webhook:
      path: {route}
      auth: {{ kind: hmac, credential: hook_test_secret{auth_extra} }}
      input_schema: {{ type: object, properties: {{ order_id: {{ type: string }} }} }}
workflow:
  - step: start
    tool: {{ kind: shell, cmds: [ "{cmd}" ] }}
"#
    )
}

fn hmac_dir() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let ok = r#"echo '{\"ok\": true}'"#;
    for (file, body) in [
        (
            "signed.yaml",
            hmac_playbook(
                "signed",
                "signed",
                ", previous_credential: hook_test_prev, timestamp_header: x-timestamp, tolerance_secs: 300",
                ok,
            ),
        ),
        (
            "plain.yaml",
            hmac_playbook(
                "plain",
                "plain",
                ", signature_header: x-hub-signature-256, require_timestamp: false",
                ok,
            ),
        ),
        (
            "echo.yaml",
            hmac_playbook(
                "echo",
                "echo",
                ", require_timestamp: false",
                &format!(r#"echo '{{\"leak\": \"{HOOK_SECRET}\"}}'"#),
            ),
        ),
    ] {
        std::fs::write(d.path().join(file), body).unwrap();
    }
    d
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sign(secret: &str, ts: Option<&str>, body: &str) -> String {
    use hmac::Mac;
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    if let Some(t) = ts {
        mac.update(t.as_bytes());
        mac.update(b".");
    }
    mac.update(body.as_bytes());
    hex(&mac.finalize().into_bytes())
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

async fn post_signed(base: &str, route: &str, headers: &[(&str, String)], body: &str) -> (StatusCode, String) {
    let mut req = reqwest::Client::new()
        .post(format!("{base}/hooks/{route}"))
        .header("content-type", "application/json")
        .body(body.to_string());
    for (k, v) in headers {
        req = req.header(*k, v.as_str());
    }
    let r = req.send().await.unwrap();
    (r.status(), r.text().await.unwrap())
}

/// A case name, the request headers, the body and the expected status.
type HmacCase<'a> = (&'a str, Vec<(&'a str, String)>, &'a str, StatusCode);

#[tokio::test]
async fn hmac_routes_verify_the_raw_body_timestamp_and_rotation() {
    let _env = crate::test_env::EnvScope::set(&[(HOOK_SECRET_ENV, HOOK_SECRET), (HOOK_PREV_ENV, HOOK_PREV)]);
    let d = hmac_dir();
    let base = start_state(AppState::new(hook_cfg(d.path()))).await;
    let body = r#"{"order_id": "AB-1"}"#;
    let now = now_secs().to_string();
    let stale = (now_secs() - 330).to_string();
    let future = (now_secs() + 330).to_string();
    let good = sign(HOOK_SECRET, Some(&now), body);
    let sig = |v: String| ("x-signature", v);
    let ts = |v: &str| ("x-timestamp", v.to_string());
    let cases: Vec<HmacCase> = vec![
        (
            "valid",
            vec![sig(format!("sha256={good}")), ts(&now)],
            body,
            StatusCode::OK,
        ),
        (
            "bare hex, upper case",
            vec![sig(good.to_uppercase()), ts(&now)],
            body,
            StatusCode::OK,
        ),
        (
            "t= and v1= in the signature",
            vec![sig(format!("t={now},v1=00{},v1={good}", &good[2..]))],
            body,
            StatusCode::OK,
        ),
        (
            "SHA256= prefix",
            vec![sig(format!("SHA256={good}")), ts(&now)],
            body,
            StatusCode::OK,
        ),
        (
            "t= wins over the header",
            vec![sig(format!("t={now},v1={good}")), ts(&stale)],
            body,
            StatusCode::OK,
        ),
        (
            "wrong secret",
            vec![sig(sign("some-other-secret-value", Some(&now), body)), ts(&now)],
            body,
            StatusCode::UNAUTHORIZED,
        ),
        (
            "stale",
            vec![sig(sign(HOOK_SECRET, Some(&stale), body)), ts(&stale)],
            body,
            StatusCode::UNAUTHORIZED,
        ),
        (
            "future",
            vec![sig(sign(HOOK_SECRET, Some(&future), body)), ts(&future)],
            body,
            StatusCode::UNAUTHORIZED,
        ),
        (
            "wrong body",
            vec![sig(good.clone()), ts(&now)],
            r#"{"order_id": "AB-2"}"#,
            StatusCode::UNAUTHORIZED,
        ),
        (
            "truncated",
            vec![sig(good[..62].to_string()), ts(&now)],
            body,
            StatusCode::UNAUTHORIZED,
        ),
        (
            "timestamp not signed",
            vec![sig(sign(HOOK_SECRET, None, body)), ts(&now)],
            body,
            StatusCode::UNAUTHORIZED,
        ),
        (
            "no timestamp",
            vec![sig(sign(HOOK_SECRET, None, body))],
            body,
            StatusCode::UNAUTHORIZED,
        ),
        ("no signature", vec![ts(&now)], body, StatusCode::UNAUTHORIZED),
        (
            "bearer is not accepted",
            vec![("authorization", format!("Bearer {HOOK_SECRET}")), ts(&now)],
            body,
            StatusCode::UNAUTHORIZED,
        ),
        (
            "signed but not JSON",
            vec![sig(sign(HOOK_SECRET, Some(&now), "nope")), ts(&now)],
            "nope",
            StatusCode::BAD_REQUEST,
        ),
        (
            "unsigned and not JSON",
            vec![ts(&now)],
            "nope",
            StatusCode::UNAUTHORIZED,
        ),
    ];
    for (name, headers, body, want) in cases {
        let (status, reply) = post_signed(&base, "signed", &headers, body).await;
        assert_eq!(status, want, "{name}: {reply}");
        assert!(
            !reply.contains(HOOK_SECRET) && !reply.contains(HOOK_PREV),
            "{name}: {reply}"
        );
    }

    // The previous secret: looked up without waiting (the first try starts
    // its resolution; `serve` warms it at startup, this test server does not).
    let prev = [sig(sign(HOOK_PREV, Some(&now), body)), ts(&now)];
    let mut status = StatusCode::UNAUTHORIZED;
    for _ in 0..40 {
        status = post_signed(&base, "signed", &prev, body).await.0;
        if status == StatusCode::OK {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(status, StatusCode::OK, "the previous secret is accepted");
    let stripe_prev = [sig(format!("t={now},v1={}", sign(HOOK_PREV, Some(&now), body)))];
    assert_eq!(post_signed(&base, "signed", &stripe_prev, body).await.0, StatusCode::OK);

    // A raw-body signature without a timestamp, when the route opts out.
    let plain = sign(HOOK_SECRET, None, body);
    let (status, reply) = post_signed(
        &base,
        "plain",
        &[("x-hub-signature-256", format!("sha256={plain}"))],
        body,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let (status, _) = post_signed(
        &base,
        "plain",
        &[("x-hub-signature-256", format!("sha256={good}"))],
        body,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // Opting out of requiring a timestamp still enforces one that is sent.
    let old = [(
        "x-hub-signature-256",
        format!("t={stale},v1={}", sign(HOOK_SECRET, Some(&stale), body)),
    )];
    assert_eq!(
        post_signed(&base, "plain", &old, body).await.0,
        StatusCode::UNAUTHORIZED
    );
    let r = reqwest::Client::new()
        .post(format!("{base}/hooks/plain"))
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    assert!(
        r.headers().get("www-authenticate").is_none(),
        "no Bearer challenge on an HMAC route"
    );
}

#[tokio::test]
async fn a_route_secret_printed_by_a_run_is_scrubbed() {
    let _env = crate::test_env::EnvScope::set(&[(HOOK_SECRET_ENV, HOOK_SECRET)]);
    let d = hmac_dir();
    let base = start_state(AppState::new(hook_cfg(d.path()))).await;
    let body = "{}";
    let (status, reply) = post_signed(&base, "echo", &[("x-signature", sign(HOOK_SECRET, None, body))], body).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert!(reply.contains("leak"), "{reply}");
    assert!(!reply.contains(HOOK_SECRET), "{reply}");
}

#[tokio::test]
async fn an_hmac_secret_can_live_in_secret_manager_and_strict_checks_both() {
    let _env = crate::test_env::EnvScope::set(&[
        (HOOK_SECRET_ENV, "gsm://hook-proj/hmac_secret"),
        (HOOK_PREV_ENV, ""),
        ("NOETL_CREDENTIALS_DIR", "/nonexistent-noetl-creds"),
    ]);
    noetl_executor::gsm_credentials::seed_cache_for_tests("gsm://hook-proj/hmac_secret", HOOK_SECRET).unwrap();
    let d = hmac_dir();
    let base = start_state(AppState::new(hook_cfg(d.path()))).await;
    let body = "{}";
    let now = now_secs().to_string();
    let headers = [
        ("x-signature", sign(HOOK_SECRET, Some(&now), body)),
        ("x-timestamp", now.clone()),
    ];
    let (status, reply) = post_signed(&base, "signed", &headers, body).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    // An unresolved previous secret: a warning, or a refusal under --strict.
    let cat = scan(d.path());
    let ex = webhook::Exposure {
        loopback: true,
        allow_unauthenticated: false,
        has_token: false,
        has_public_url: false,
    };
    assert!(check_webhooks(&cat, &ex, None, false).await.is_ok());
    let err = check_webhooks(&cat, &ex, None, true).await.unwrap_err().to_string();
    assert!(
        err.contains("/hooks/signed") && err.contains("previous secret"),
        "{err}"
    );
}

#[test]
fn signature_headers_are_parsed_without_echoing_them() {
    let h = webhook::HmacAuth {
        credential: "a".into(),
        previous_credential: None,
        signature_header: "x-signature".into(),
        timestamp_header: Some("x-timestamp".into()),
        tolerance_secs: 300,
        require_timestamp: true,
    };
    let sig = "ab".repeat(32);
    let headers = |pairs: &[(&'static str, String)]| {
        let mut m = axum::http::HeaderMap::new();
        for (k, v) in pairs {
            m.insert(*k, v.parse().unwrap());
        }
        m
    };
    let now = 1_700_000_000u64;
    for (pairs, want) in [
        (vec![], "no_signature"),
        (vec![("x-signature", "sha256=zz".to_string())], "bad_signature"),
        (vec![("x-signature", "t=1,t=2,v1=00".to_string())], "bad_signature"),
        (vec![("x-signature", format!("t={now}"))], "bad_signature"),
        (
            vec![(
                "x-signature",
                format!("t={now},{}", vec![format!("v1={sig}"); 5].join(",")),
            )],
            "bad_signature",
        ),
        (vec![("x-signature", sig.clone())], "no_timestamp"),
        (
            vec![("x-signature", sig.clone()), ("x-timestamp", "-5".to_string())],
            "bad_timestamp",
        ),
        (
            vec![("x-signature", sig.clone()), ("x-timestamp", "1699999000".to_string())],
            "stale_timestamp",
        ),
        (
            vec![("x-signature", sig.clone()), ("x-timestamp", "1700001000".to_string())],
            "future_timestamp",
        ),
    ] {
        let got = webhook::signed_request(&h, &headers(&pairs), now).unwrap_err();
        assert_eq!(got, want, "{pairs:?}");
    }
    assert!(webhook::signed_request(&h, &headers(&[("x-signature", format!("t={now},v0=x,v1={sig}"))]), now).is_ok());
}

#[tokio::test]
async fn the_previous_secret_is_used_at_any_age_until_a_refresh_fails() {
    let _env = crate::test_env::EnvScope::set(&[
        ("NOETL_CREDENTIAL_HOOK_TEST_GONE", ""),
        ("NOETL_CREDENTIALS_DIR", "/nonexistent-noetl-creds"),
    ]);
    let cache = std::sync::Arc::new(webhook::SecretCache::default());
    let Some(at) = std::time::Instant::now().checked_sub(std::time::Duration::from_secs(3600)) else {
        return;
    };
    cache.seed("hook_test_gone", at, Some("an-hour-old-route-secret"));
    assert!(
        cache.key_cached("hook_test_gone", "r").is_some(),
        "an hour old, still used"
    );
    // The refresh it started fails (the alias no longer resolves): from then
    // on the old secret is not accepted.
    let mut gone = false;
    for _ in 0..100 {
        if cache.key_cached("hook_test_gone", "r").is_none() {
            gone = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(gone, "a failed refresh stops accepting the previous secret");
}

// ---------------------------------------------------------------------------
// noetl serve --check
// ---------------------------------------------------------------------------

async fn check_report(cfg: &ServeConfig, offline: bool) -> (usize, String) {
    let mut out = Vec::new();
    let n = super::check::report(cfg, offline, &mut out).await.unwrap();
    (n, String::from_utf8(out).unwrap())
}

#[tokio::test]
async fn serve_check_lists_routes_and_resolves_credentials_unless_offline() {
    let _env = crate::test_env::EnvScope::set(&[
        (HOOK_SECRET_ENV, HOOK_SECRET),
        ("NOETL_CREDENTIALS_DIR", "/nonexistent-noetl-creds"),
    ]);
    let d = hook_dir();
    let (n, out) = check_report(&hook_cfg(d.path()), false).await;
    assert_eq!(n, 0, "{out}");
    assert!(
        out.contains("POST /hooks/orders/status") && out.contains("auth: bearer"),
        "{out}"
    );
    assert!(
        out.contains("credential: hook_test_secret") && out.ends_with("serve --check: ok\n"),
        "{out}"
    );
    assert!(!out.contains(HOOK_SECRET), "{out}");

    std::env::set_var(HOOK_SECRET_ENV, "");
    let (n, out) = check_report(&hook_cfg(d.path()), false).await;
    assert!(n >= 1 && out.contains("problem: /hooks/orders/status"), "{out}");
    let (n, out) = check_report(&hook_cfg(d.path()), true).await;
    assert_eq!(n, 0, "{out}");
    assert!(out.contains("credentials: not checked (--offline)"), "{out}");
}

#[tokio::test]
async fn serve_check_reports_what_serve_would_refuse() {
    let _env = crate::test_env::EnvScope::set(&[]);
    let d = hook_dir();
    // Flag rules.
    let nothing = ServeConfig {
        mcp: false,
        agents: false,
        ..cfg(d.path())
    };
    let (n, out) = check_report(&nothing, true).await;
    assert!(n >= 1 && out.contains("nothing to serve"), "{out}");
    let open = ServeConfig {
        listen: "0.0.0.0:8080".parse().unwrap(),
        ..cfg(d.path())
    };
    let (n, out) = check_report(&open, true).await;
    assert!(n >= 1 && out.contains("--token-file"), "{out}");
    let missing = cfg(&d.path().join("missing"));
    let (n, out) = check_report(&missing, true).await;
    assert!(n == 1 && out.contains("does not exist"), "{out}");

    // An unauthenticated route off loopback, a malformed block, and a
    // playbook the local runtime refuses.
    std::fs::write(
        d.path().join("open.yaml"),
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: open
  expose:
    webhook:
      auth: { kind: none, allow_unauthenticated: true }
      input_schema: { type: object, properties: {} }
workflow:
  - step: start
    tool: { kind: shell, cmds: [ "true" ] }
"#,
    )
    .unwrap();
    std::fs::write(
        d.path().join("bad_block.yaml"),
        hook_playbook("bad_block", "bad-block", "      timeout: 0", "true"),
    )
    .unwrap();
    std::fs::write(
        d.path().join("broken.yaml"),
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: broken
  expose:
    mcp: { tool: broken, description: x, input_schema: { type: object, properties: {} } }
workflow:
  - step: start
    next: [ { step: nowhere } ]
"#,
    )
    .unwrap();
    let off_loopback = ServeConfig {
        listen: "0.0.0.0:8080".parse().unwrap(),
        mcp: false,
        agents: false,
        ..hook_cfg(d.path())
    };
    let (_, out) = check_report(&off_loopback, true).await;
    assert!(
        out.contains("problem: /hooks/open") && out.contains("loopback"),
        "{out}"
    );
    assert!(
        out.contains("problem: not served:") && out.contains("bad_block"),
        "{out}"
    );
    let (_, out) = check_report(&cfg(d.path()), true).await;
    assert!(
        out.contains("problem: broken"),
        "the local preflight refuses it:\n{out}"
    );
}

// ---------------------------------------------------------------------------
// Async webhooks, persistence policy, retention (PR 7)
// ---------------------------------------------------------------------------

const ASYNC_SECRET_BODY: &str = "async-body-value-7f3a91";

/// A hook playbook that answers `{"got": <workload.item>}` (so a stored
/// result would carry the body value) and can fail on demand: the shell step
/// fails or sleeps, the `noop` step's result is the answer (a shell step's
/// own result is its `{exit_code, stdout, stderr}` object, noetl/cli#133).
fn async_hook(name: &str, route: &str, extra: &str) -> String {
    format!(
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: {name}
  expose:
    webhook:
      path: {route}
      auth: {{ kind: bearer, credential: hook_test_secret }}
      input_schema:
        type: object
        properties:
          item: {{ type: string }}
          fail: {{ type: boolean }}
          nap: {{ type: integer }}
{extra}
workload: {{ fail: false, nap: 0 }}
workflow:
  - step: start
    tool:
      kind: shell
      cmds:
        - "sleep {{{{ workload.nap }}}}; if [ '{{{{ workload.fail }}}}' = 'True' ] || [ '{{{{ workload.fail }}}}' = 'true' ]; then echo failed-with-{{{{ workload.item }}}} >&2; exit 3; fi"
    next: [ {{ step: answer }} ]
  - step: answer
    tool: {{ kind: noop, result: {{ got: "{{{{ workload.item }}}}" }} }}
"#
    )
}

fn async_dir() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    for (file, name, route, extra) in [
        ("a_none.yaml", "a_none", "a/none", "      mode: async"),
        (
            "a_result.yaml",
            "a_result",
            "a/result",
            "      mode: async\n      persist: result",
        ),
        (
            "a_result_errors.yaml",
            "a_result_errors",
            "a/result-errors",
            "      mode: async\n      persist: result\n      expose_errors: true",
        ),
        (
            "a_input.yaml",
            "a_input",
            "a/input",
            "      mode: async\n      persist: input_and_result\n      retention_secs: 120",
        ),
        (
            "s_result.yaml",
            "s_result",
            "s/result",
            "      persist: result\n      timeout: 2",
        ),
        ("s_plain.yaml", "s_plain", "s/plain", "      timeout: 5"),
        // Shares the `tasks` prefix without being under `tasks/`.
        ("s_tasks.yaml", "s_tasks", "tasks-sync", "      timeout: 5"),
    ] {
        std::fs::write(d.path().join(file), async_hook(name, route, extra)).unwrap();
    }
    d
}

async fn get_hook_task(base: &str, id: &str, token: Option<&str>) -> (StatusCode, Value) {
    let mut req = reqwest::Client::new().get(format!("{base}/hooks/tasks/{id}"));
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    let r = req.send().await.unwrap();
    let status = r.status();
    (status, r.json().await.unwrap_or(Value::Null))
}

async fn poll_hook_task(base: &str, id: &str, token: Option<&str>) -> Value {
    let mut view = Value::Null;
    for _ in 0..100 {
        let (status, v) = get_hook_task(base, id, token).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        view = v;
        if view["status"] != "working" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    view
}

fn body(item: &str, fail: bool) -> String {
    json!({"item": item, "fail": fail}).to_string()
}

#[test]
fn async_and_persist_are_parsed() {
    let d = async_dir();
    let cat = scan(d.path());
    assert!(
        cat.problems.is_empty(),
        "{:?}",
        cat.problems.iter().map(|p| &p.reason).collect::<Vec<_>>()
    );
    let (_, w) = cat.webhook("a/input").unwrap();
    assert_eq!(w.mode, webhook::HookMode::Async);
    assert_eq!(w.persist, store::Persist::InputAndResult);
    assert_eq!(w.retention_secs, 120);
    let (_, w) = cat.webhook("s/plain").unwrap();
    assert_eq!(w.mode, webhook::HookMode::Sync);
    assert_eq!(w.persist, store::Persist::None);
    assert_eq!(w.retention_secs, store::DEFAULT_RETENTION_SECS);
    assert!(!w.records_tasks());
    assert!(cat.webhook("s/result").unwrap().1.records_tasks());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_async_webhook_answers_202_and_its_task_is_polled_with_the_global_bearer() {
    let _env = crate::test_env::EnvScope::set(&[(HOOK_SECRET_ENV, HOOK_SECRET)]);
    let d = async_dir();
    let token = "global-poll-token-1234567";
    let state = AppState::new(ServeConfig {
        token: Some(token.into()),
        ..hook_cfg(d.path())
    });
    let base = start_state(state.clone()).await;
    let (status, reply) = post_hook(
        &base,
        "a/result",
        Some(HOOK_SECRET),
        "application/json",
        &body("w-1", false),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    assert_eq!(reply["status"], "submitted");
    let id = reply["task_id"].as_str().unwrap().to_string();
    assert_eq!(reply["status_url"], format!("/hooks/tasks/{id}"));
    // The route secret is not the poll credential; neither is nothing.
    assert_eq!(get_hook_task(&base, &id, None).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(
        get_hook_task(&base, &id, Some(HOOK_SECRET)).await.0,
        StatusCode::UNAUTHORIZED
    );
    let view = poll_hook_task(&base, &id, Some(token)).await;
    assert_eq!(view["status"], "completed", "{view}");
    assert_eq!(view["route"], "a/result");
    assert_eq!(view["result"], json!({"got": "w-1"}));
    assert!(view["expires_at"].as_i64().unwrap() > 0, "{view}");
    // Agent and webhook tasks do not see each other.
    let r = reqwest::Client::new()
        .get(format!("{base}/api/agents/tasks/{id}"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    assert!(super::call_helper(&state, super::HELPER_STATUS, Some(&json!({"execution_id": id}))).is_err());
    state.tasks.insert("424242", &echo_input("q", None)).unwrap();
    assert_eq!(
        get_hook_task(&base, "424242", Some(token)).await.0,
        StatusCode::NOT_FOUND
    );
    assert!(super::call_helper(&state, super::HELPER_STATUS, Some(&json!({"execution_id": "424242"}))).is_ok());
    // POST under the reserved prefix is the poll route's 405; a route that
    // only shares the prefix is served.
    let (status, _) = post_hook(&base, "tasks/x", Some(HOOK_SECRET), "application/json", "{}").await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    let (status, reply) = post_hook(
        &base,
        "tasks-sync",
        Some(HOOK_SECRET),
        "application/json",
        &body("t", false),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply, json!({"got": "t"}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_token_task_polling_is_loopback_only() {
    let _env = crate::test_env::EnvScope::set(&[(HOOK_SECRET_ENV, HOOK_SECRET)]);
    let d = async_dir();
    // A loopback listener without a token: polling is open.
    let base = start_state(AppState::new(hook_cfg(d.path()))).await;
    let (status, reply) = post_hook(
        &base,
        "a/result",
        Some(HOOK_SECRET),
        "application/json",
        &body("w-2", false),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let view = poll_hook_task(&base, reply["task_id"].as_str().unwrap(), None).await;
    assert_eq!(view["status"], "completed", "{view}");
    // Configured as a non-loopback listener without a token: 403.
    let base = start_state(AppState::new(ServeConfig {
        listen: "0.0.0.0:0".parse().unwrap(),
        mcp: false,
        agents: false,
        ..hook_cfg(d.path())
    }))
    .await;
    assert_eq!(get_hook_task(&base, "1", None).await.0, StatusCode::FORBIDDEN);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn persist_policies_decide_what_reaches_the_task_db() {
    let _env = crate::test_env::EnvScope::set(&[(HOOK_SECRET_ENV, HOOK_SECRET)]);
    let d = async_dir();
    let db_dir = tempfile::tempdir().unwrap();
    let db = db_dir.path().join("tasks.db");
    let base = start_state(AppState::new(ServeConfig {
        task_db: Some(db.clone()),
        ..hook_cfg(d.path())
    }))
    .await;
    let submit = |route: &'static str, item: String, fail: bool| {
        let base = base.clone();
        async move {
            let (status, reply) =
                post_hook(&base, route, Some(HOOK_SECRET), "application/json", &body(&item, fail)).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{route}: {reply}");
            poll_hook_task(&base, reply["task_id"].as_str().unwrap(), None).await
        }
    };
    // none: status only, on success and on failure.
    let none_ok = format!("{ASYNC_SECRET_BODY}-none-ok");
    let view = submit("a/none", none_ok.clone(), false).await;
    assert_eq!(view["status"], "completed", "{view}");
    assert!(view.get("result").is_none(), "{view}");
    let none_fail = format!("{ASYNC_SECRET_BODY}-none-fail");
    let view = submit("a/none", none_fail.clone(), true).await;
    assert_eq!(view["status"], "failed", "{view}");
    assert_eq!(view["error"], "playbook_failed");
    // result: the result, but no error text without expose_errors.
    let result_ok = format!("{ASYNC_SECRET_BODY}-result-ok");
    let view = submit("a/result", result_ok.clone(), false).await;
    assert_eq!(view["result"], json!({"got": result_ok}));
    let result_fail = format!("{ASYNC_SECRET_BODY}-result-fail");
    let view = submit("a/result", result_fail.clone(), true).await;
    assert_eq!(view["error"], "playbook_failed", "{view}");
    // result + expose_errors: the scrubbed error text.
    let view = submit("a/result-errors", "loud".into(), true).await;
    assert!(view["error"].as_str().unwrap().contains("exit code"), "{view}");
    // input_and_result: the body too.
    let input_ok = format!("{ASYNC_SECRET_BODY}-input-ok");
    let view = submit("a/input", input_ok.clone(), false).await;
    assert_eq!(view["status"], "completed", "{view}");

    let bytes = db_bytes(&db);
    for (needle, present) in [
        (none_ok.as_str(), false),
        (none_fail.as_str(), false),
        (result_fail.as_str(), false),
        (result_ok.as_str(), true),
        (input_ok.as_str(), true),
    ] {
        assert_eq!(contains(&bytes, needle), present, "{needle} in the task db: {present}?");
    }
    let conn = rusqlite::Connection::open(&db).unwrap();
    let args: Vec<(String, String)> = conn
        .prepare("SELECT persist, args FROM serve_task WHERE kind = 'hook' ORDER BY created_at")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    for (persist, args) in &args {
        if persist == "input_and_result" {
            assert!(args.contains(&input_ok), "{args}");
        } else {
            assert_eq!(args, "{}", "{persist}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_persisting_sync_route_names_its_task_on_timeout() {
    let _env = crate::test_env::EnvScope::set(&[(HOOK_SECRET_ENV, HOOK_SECRET)]);
    let d = async_dir();
    let base = start_state(AppState::new(hook_cfg(d.path()))).await;
    // Fast: the result, as any sync route.
    let (status, reply) = post_hook(
        &base,
        "s/result",
        Some(HOOK_SECRET),
        "application/json",
        &body("quick", false),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply, json!({"got": "quick"}));
    // Slow: 504 with the task, which finishes later and says it timed out.
    let slow = json!({"item": "slow", "nap": 4}).to_string();
    let (status, reply) = post_hook(&base, "s/result", Some(HOOK_SECRET), "application/json", &slow).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{reply}");
    assert_eq!(reply["error"], "timed_out");
    let id = reply["task_id"].as_str().unwrap().to_string();
    assert_eq!(reply["request_id"], id);
    let view = poll_hook_task(&base, &id, None).await;
    assert_eq!(view["status"], "completed", "{view}");
    assert_eq!(view["timed_out"], true, "{view}");
    assert_eq!(view["result"], json!({"got": "slow"}));
    // A plain sync route still records nothing (no task id in its 504 either).
    let (status, reply) = post_hook(
        &base,
        "s/plain",
        Some(HOOK_SECRET),
        "application/json",
        &body("p", false),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
}

fn hook_input(route: &str, persist: store::Persist, item: &str) -> store::TaskInput {
    let mut args = Map::new();
    args.insert("item".into(), json!(item));
    store::TaskInput {
        agent: route.into(),
        args,
        result_step: None,
        callback: None,
        kind: store::TaskKind::Hook(persist),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_reruns_only_hook_tasks_that_kept_their_body() {
    let _env = crate::test_env::EnvScope::set(&[(HOOK_SECRET_ENV, HOOK_SECRET)]);
    let d = async_dir();
    let db_dir = tempfile::tempdir().unwrap();
    let db = db_dir.path().join("tasks.db");
    {
        // A previous process recorded three running hook tasks, then died.
        let store = store::TaskStore::open_sqlite(&db).unwrap();
        store
            .insert("1", &hook_input("a/input", store::Persist::InputAndResult, "again"))
            .unwrap();
        store
            .insert("2", &hook_input("a/result", store::Persist::Result, "lost"))
            .unwrap();
        store
            .insert("3", &hook_input("a/none", store::Persist::None, "lost"))
            .unwrap();
        store
            .insert("4", &hook_input("s/result", store::Persist::InputAndResult, "sync"))
            .unwrap();
        store
            .insert("5", &hook_input("a/input", store::Persist::InputAndResult, "dies"))
            .unwrap();
        let mut bad = hook_input("a/input", store::Persist::InputAndResult, "x");
        bad.args.insert("item".into(), json!(7));
        store.insert("6", &bad).unwrap();
    }
    // Task 5 already crashed the process twice before.
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute("UPDATE serve_task SET attempts = 3 WHERE id = '5'", [])
        .unwrap();
    let state = AppState::new(ServeConfig {
        task_db: Some(db.clone()),
        ..hook_cfg(d.path())
    });
    let (reruns, _) = state.resume().unwrap();
    assert_eq!(
        reruns, 3,
        "the rows that kept their body and are under the attempt limit"
    );
    let base = start_state(state.clone()).await;
    let view = poll_hook_task(&base, "1", None).await;
    assert_eq!(view["status"], "completed", "{view}");
    assert_eq!(view["result"], json!({"got": "again"}));
    for id in ["2", "3"] {
        let view = poll_hook_task(&base, id, None).await;
        assert_eq!(view["status"], "failed", "{view}");
        assert!(view["error"].as_str().unwrap().contains("not retained"), "{view}");
    }
    // A sync route's task is not rerun (its caller is gone).
    let view = poll_hook_task(&base, "4", None).await;
    assert_eq!(view["status"], "failed", "{view}");
    assert!(
        view["error"]
            .as_str()
            .unwrap()
            .contains("no longer served as mode: async"),
        "{view}"
    );
    // Past the attempt limit: failed by name, and it still expires.
    let view = poll_hook_task(&base, "5", None).await;
    assert!(view["error"].as_str().unwrap().contains("not retried again"), "{view}");
    assert!(view["expires_at"].as_i64().is_some(), "{view}");
    // A body the route's schema no longer accepts is not rerun.
    let view = poll_hook_task(&base, "6", None).await;
    assert!(view["error"].as_str().unwrap().contains("no longer matches"), "{view}");
}

#[test]
fn finished_hook_tasks_expire_and_are_swept() {
    let db_dir = tempfile::tempdir().unwrap();
    let db = db_dir.path().join("tasks.db");
    for store in [store::TaskStore::memory(), store::TaskStore::open_sqlite(&db).unwrap()] {
        let now = store::now();
        store
            .insert("old", &hook_input("a/result", store::Persist::Result, "x"))
            .unwrap();
        store
            .insert("new", &hook_input("a/result", store::Persist::Result, "y"))
            .unwrap();
        store
            .insert("busy", &hook_input("a/result", store::Persist::Result, "z"))
            .unwrap();
        store
            .finish_until("old", "a/result", TaskState::Completed(json!(1)), Some(now - 1))
            .unwrap();
        store
            .finish_until("new", "a/result", TaskState::Completed(json!(2)), Some(now + 60_000))
            .unwrap();
        // Expired but not yet swept: already gone for a reader.
        assert!(store.get("old").unwrap().is_none());
        assert!(store.get("new").unwrap().is_some());
        // A sweep an hour later removes the finished rows, never a working one.
        assert_eq!(store.sweep(now + 3_600_000).unwrap(), 1, "only `new` is left to sweep");
        assert!(store.get("new").unwrap().is_none());
        assert!(store.get("busy").unwrap().is_some());
    }
}

#[test]
fn a_9x_task_db_is_migrated_and_a_newer_one_refused() {
    let db_dir = tempfile::tempdir().unwrap();
    let db = db_dir.path().join("old.db");
    {
        // The 9.x schema, with one finished agent task.
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE serve_task (
                id TEXT PRIMARY KEY, agent TEXT NOT NULL, args TEXT NOT NULL, result_step TEXT,
                callback_url TEXT, callback_token TEXT,
                state TEXT NOT NULL CHECK (state IN ('working','completed','failed')),
                result TEXT, error TEXT, attempts INTEGER NOT NULL DEFAULT 1,
                callback_done INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
             CREATE INDEX serve_task_state ON serve_task(state, updated_at);
             INSERT INTO serve_task (id, agent, args, state, result, created_at, updated_at)
               VALUES ('7', 'demo/echo', '{}', 'completed', '{\"answer\": 42}', 1, 1);",
        )
        .unwrap();
    }
    let store = store::TaskStore::open_sqlite(&db).unwrap();
    let t = store.get("7").unwrap().expect("the old row survives");
    assert_eq!(
        task_view("7", &t),
        json!({"task_id": "7", "agent": "demo/echo", "status": "completed", "result": {"answer": 42}})
    );
    store
        .insert("8", &hook_input("a/none", store::Persist::None, "x"))
        .unwrap();
    drop(store);
    let conn = rusqlite::Connection::open(&db).unwrap();
    let v: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
    assert_eq!(v, store::SCHEMA_VERSION);
    // Opening again is a no-op.
    drop(store::TaskStore::open_sqlite(&db).unwrap());
    conn.pragma_update(None, "user_version", store::SCHEMA_VERSION + 1)
        .unwrap();
    drop(conn);
    let err = store::TaskStore::open_sqlite(&db)
        .err()
        .expect("a newer schema is refused")
        .to_string();
    assert!(err.contains("newer than this noetl understands"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_without_webhooks_does_not_rerun_webhook_tasks() {
    let _env = crate::test_env::EnvScope::set(&[(HOOK_SECRET_ENV, HOOK_SECRET)]);
    let d = async_dir();
    let db_dir = tempfile::tempdir().unwrap();
    let db = db_dir.path().join("tasks.db");
    store::TaskStore::open_sqlite(&db)
        .unwrap()
        .insert("1", &hook_input("a/input", store::Persist::InputAndResult, "kept"))
        .unwrap();
    let state = AppState::new(ServeConfig {
        task_db: Some(db.clone()),
        webhooks: false,
        ..hook_cfg(d.path())
    });
    state.resume().unwrap();
    let t = state.tasks.get("1").unwrap().expect("the row stays, failed");
    let view = task_view("1", &t);
    assert_eq!(view["status"], "failed", "{view}");
    assert!(view["error"].as_str().unwrap().contains("without --webhooks"), "{view}");
}

// ---------------------------------------------------------------------------
// Idempotency keys (PR 8)
// ---------------------------------------------------------------------------

/// A hook that appends a line to `count` per run and answers the item.
fn idem_hook(name: &str, route: &str, count: &Path, extra: &str) -> String {
    format!(
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: {name}
  expose:
    webhook:
      path: {route}
      auth: {{ kind: bearer, credential: hook_test_secret }}
      input_schema:
        type: object
        properties:
          item: {{ type: string }}
          fail: {{ type: boolean }}
          nap: {{ type: integer }}
{extra}
workload: {{ fail: false, nap: 0 }}
workflow:
  - step: start
    tool:
      kind: shell
      cmds:
        - "echo run >> {count}; sleep {{{{ workload.nap }}}}; if [ '{{{{ workload.fail }}}}' = 'True' ] || [ '{{{{ workload.fail }}}}' = 'true' ]; then exit 3; fi"
    next: [ {{ step: answer }} ]
  - step: answer
    tool: {{ kind: noop, result: {{ got: "{{{{ workload.item }}}}" }} }}
"#,
        count = count.display()
    )
}

struct IdemDir {
    dir: tempfile::TempDir,
}

impl IdemDir {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let routes = [
            (
                "i/result",
                "      persist: result\n      idempotency: { header: x-event-id }",
            ),
            ("i/none", "      idempotency: { header: X-Event-Id, ttl_secs: 60 }"),
            (
                "i/reject",
                "      idempotency: { header: x-event-id, on_conflict: reject }",
            ),
            (
                "i/async",
                "      mode: async\n      idempotency: { header: x-event-id }",
            ),
        ];
        for (route, extra) in routes {
            let name = route.replace('/', "_");
            let count = dir.path().join(format!("{name}.count"));
            std::fs::write(
                dir.path().join(format!("{name}.yaml")),
                idem_hook(&name, route, &count, extra),
            )
            .unwrap();
        }
        IdemDir { dir }
    }

    fn runs(&self, route: &str) -> usize {
        std::fs::read_to_string(self.dir.path().join(format!("{}.count", route.replace('/', "_"))))
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }
}

async fn post_keyed(base: &str, route: &str, key: Option<&str>, body: &str) -> (StatusCode, Option<String>, Value) {
    let mut req = reqwest::Client::new()
        .post(format!("{base}/hooks/{route}"))
        .bearer_auth(HOOK_SECRET)
        .header("content-type", "application/json")
        .body(body.to_string());
    if let Some(k) = key {
        req = req.header("x-event-id", k);
    }
    let r = req.send().await.unwrap();
    let status = r.status();
    let replayed = r
        .headers()
        .get("idempotent-replayed")
        .map(|v| v.to_str().unwrap().to_string());
    (status, replayed, r.json().await.unwrap_or(Value::Null))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repeated_key_replays_the_first_answer_and_a_different_body_is_refused() {
    let _env = crate::test_env::EnvScope::set(&[(HOOK_SECRET_ENV, HOOK_SECRET)]);
    let d = IdemDir::new();
    let base = start_state(AppState::new(hook_cfg(d.dir.path()))).await;
    let b = json!({"item": "one"}).to_string();
    let (s, rep, v) = post_keyed(&base, "i/result", Some("evt-1"), &b).await;
    assert_eq!((s, rep, v.clone()), (StatusCode::OK, None, json!({"got": "one"})));
    let (s, rep, v2) = post_keyed(&base, "i/result", Some("evt-1"), &b).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(rep.as_deref(), Some("true"));
    assert_eq!(v2, v, "the result is replayed (persist: result)");
    assert_eq!(d.runs("i/result"), 1);
    // Same key, other body.
    let (s, _, _) = post_keyed(&base, "i/result", Some("evt-1"), &json!({"item": "two"}).to_string()).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    // Another key, and no key at all, run.
    assert_eq!(post_keyed(&base, "i/result", Some("evt-2"), &b).await.0, StatusCode::OK);
    assert_eq!(post_keyed(&base, "i/result", None, &b).await.0, StatusCode::OK);
    assert_eq!(post_keyed(&base, "i/result", None, &b).await.0, StatusCode::OK);
    assert_eq!(d.runs("i/result"), 4);
    // A malformed key.
    assert_eq!(
        post_keyed(&base, "i/result", Some("has space"), &b).await.0,
        StatusCode::BAD_REQUEST
    );
    // persist: none replays without the result.
    let (s, _, _) = post_keyed(&base, "i/none", Some("evt-1"), &b).await;
    assert_eq!(s, StatusCode::OK);
    let (s, rep, v) = post_keyed(&base, "i/none", Some("evt-1"), &b).await;
    assert_eq!((s, rep.as_deref()), (StatusCode::OK, Some("true")));
    assert_eq!(v["status"], "completed", "{v}");
    assert!(v.get("got").is_none(), "{v}");
    assert_eq!(d.runs("i/none"), 1);
    // reject: 409.
    assert_eq!(post_keyed(&base, "i/reject", Some("evt-1"), &b).await.0, StatusCode::OK);
    let (s, _, v) = post_keyed(&base, "i/reject", Some("evt-1"), &b).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(v["error"], "duplicate");
    // async: the same 202.
    let (s, _, first) = post_keyed(&base, "i/async", Some("evt-1"), &b).await;
    assert_eq!(s, StatusCode::ACCEPTED);
    let (s, rep, again) = post_keyed(&base, "i/async", Some("evt-1"), &b).await;
    assert_eq!((s, rep.as_deref()), (StatusCode::ACCEPTED, Some("true")));
    assert_eq!(again["task_id"], first["task_id"]);
    poll_hook_task(&base, first["task_id"].as_str().unwrap(), None).await;
    assert_eq!(d.runs("i/async"), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_is_in_progress_while_running_and_released_when_the_run_fails() {
    let _env = crate::test_env::EnvScope::set(&[(HOOK_SECRET_ENV, HOOK_SECRET)]);
    let d = IdemDir::new();
    let base = start_state(AppState::new(hook_cfg(d.dir.path()))).await;
    let slow = json!({"item": "s", "nap": 4}).to_string();
    let first = {
        let (base, slow) = (base.clone(), slow.clone());
        tokio::spawn(async move { post_keyed(&base, "i/result", Some("evt-slow"), &slow).await })
    };
    tokio::time::sleep(Duration::from_millis(700)).await;
    let r = reqwest::Client::new()
        .post(format!("{base}/hooks/i/result"))
        .bearer_auth(HOOK_SECRET)
        .header("content-type", "application/json")
        .header("x-event-id", "evt-slow")
        .body(slow.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CONFLICT);
    assert_eq!(r.headers().get("retry-after").unwrap(), "1");
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["error"], "in_progress");
    assert_eq!(first.await.unwrap().0, StatusCode::OK);
    assert_eq!(d.runs("i/result"), 1);
    // A failed run releases its key: the retry runs.
    let failing = json!({"item": "f", "fail": true}).to_string();
    assert_eq!(
        post_keyed(&base, "i/none", Some("evt-f"), &failing).await.0,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(
        post_keyed(&base, "i/none", Some("evt-f"), &failing).await.0,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(d.runs("i/none"), 2);
}

#[test]
fn delivery_keys_expire_survive_a_restart_and_pending_ones_are_forgotten() {
    let db_dir = tempfile::tempdir().unwrap();
    let db = db_dir.path().join("tasks.db");
    let now = store::now();
    for store in [store::TaskStore::memory(), store::TaskStore::open_sqlite(&db).unwrap()] {
        assert_eq!(
            store.claim_delivery("r", "k", "b", "1", 60, now).unwrap(),
            store::Claim::New
        );
        match store.claim_delivery("r", "k", "b", "2", 60, now).unwrap() {
            store::Claim::Existing(d) => assert_eq!((d.task_id.as_str(), d.outcome), ("1", None)),
            other => panic!("{other:?}"),
        }
        store
            .complete_delivery("r", "k", "1", 200, Some(&json!({"a": 1})), None)
            .unwrap();
        match store.claim_delivery("r", "k", "b", "3", 60, now + 1).unwrap() {
            store::Claim::Existing(d) => assert_eq!(d.outcome, Some((200, Some(json!({"a": 1}))))),
            other => panic!("{other:?}"),
        }
        // Past its ttl the key is new again.
        assert_eq!(
            store.claim_delivery("r", "k", "b", "4", 60, now + 61_000).unwrap(),
            store::Claim::New
        );
        // Another task cannot release or complete it.
        store.release_delivery("r", "k", "1").unwrap();
        assert!(matches!(
            store.claim_delivery("r", "k", "b", "5", 60, now + 61_001).unwrap(),
            store::Claim::Existing(_)
        ));
        store.release_delivery("r", "k", "4").unwrap();
        assert_eq!(
            store.claim_delivery("r", "k", "b", "6", 60, now + 61_002).unwrap(),
            store::Claim::New
        );
        assert!(store.sweep(now + 10 * 60_000).unwrap() >= 1);
    }
    // A finished key survives a restart; a pending one is forgotten.
    let store = store::TaskStore::open_sqlite(&db).unwrap();
    store.claim_delivery("r", "done", "b", "1", 600, now).unwrap();
    store
        .complete_delivery("r", "done", "1", 202, Some(&json!({"task_id": "1"})), None)
        .unwrap();
    store.claim_delivery("r", "pending", "b", "2", 600, now).unwrap();
    drop(store);
    let store = store::TaskStore::open_sqlite(&db).unwrap();
    assert!(matches!(
        store.claim_delivery("r", "done", "b", "9", 600, now).unwrap(),
        store::Claim::Existing(_)
    ));
    assert_eq!(
        store.claim_delivery("r", "pending", "b", "9", 600, now).unwrap(),
        store::Claim::New
    );
    // Only digests are stored: no raw key or body column.
    let conn = rusqlite::Connection::open(&db).unwrap();
    let cols: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info('webhook_delivery')")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(
        cols.contains(&"key_sha256".to_string()) && !cols.contains(&"key".to_string()),
        "{cols:?}"
    );
}

#[test]
fn idempotency_blocks_are_checked_when_loaded() {
    let parse = |w: &str| {
        let doc: serde_yaml::Value = serde_yaml::from_str(&format!(
            "kind: Playbook\nmetadata:\n  name: x\n  expose:\n    webhook: {w}\n"
        ))
        .unwrap();
        parse_exposed("x/y", Path::new("x.yaml"), &doc)
    };
    let base = "auth: {kind: bearer, credential: a_b}, input_schema: {type: object}";
    let ok = parse(&format!("{{{base}, idempotency: {{header: X-Event-Id}}}}"))
        .unwrap()
        .unwrap();
    let i = ok.webhook.unwrap().idempotency.unwrap();
    assert_eq!(
        (i.header.as_deref(), i.ttl_secs, i.replay),
        (Some("x-event-id"), 86_400, true)
    );
    for (w, want) in [
        ("idempotency: {}", "header` (an HTTP header name) is required"),
        (
            "idempotency: {header: x, ttl_secs: 1}",
            "ttl_secs` must be whole seconds",
        ),
        (
            "idempotency: {header: x, on_conflict: merge}",
            "must be replay or reject",
        ),
        ("idempotency: {header: x, store: db}", "is not supported"),
        (
            "idempotency: {header: Authorization}",
            "a credential is not an event id",
        ),
        (
            "timeout: 100, idempotency: {header: x, ttl_secs: 60}",
            "must be at least the route's timeout",
        ),
    ] {
        let err = parse(&format!("{{{base}, {w}}}")).unwrap_err();
        assert!(err.contains(want), "{w}: {err}");
    }
}

#[test]
fn a_token_bucket_refills_on_the_injected_clock() {
    use super::limits::Bucket;
    let mut b = Bucket::full(2, 0);
    assert_eq!(b.take(60, 2, 0), Ok(()));
    assert_eq!(b.take(60, 2, 0), Ok(()));
    assert_eq!(b.take(60, 2, 0), Err(1), "one token per second");
    assert_eq!(b.take(60, 2, 999), Err(1));
    assert_eq!(b.take(60, 2, 1000), Ok(()));
    // Never more than the burst, however long it waited.
    assert_eq!(b.take(60, 2, 1_000_000), Ok(()));
    assert_eq!(b.take(60, 2, 1_000_000), Ok(()));
    assert!(b.take(60, 2, 1_000_000).is_err());
    // Slow rates answer the real wait: 1 per minute is 60 s.
    let mut slow = Bucket::full(1, 0);
    assert_eq!(slow.take(1, 1, 0), Ok(()));
    assert_eq!(slow.take(1, 1, 0), Err(60));
    assert_eq!(slow.take(1, 1, 30_000), Err(30));
    // A clock that goes backwards does not mint tokens.
    let mut b = Bucket::full(1, 10_000);
    assert_eq!(b.take(60, 1, 10_000), Ok(()));
    assert!(b.take(60, 1, 5_000).is_err());
}

#[test]
fn per_caller_and_route_limits_are_separate_and_reset_when_changed() {
    use super::limits::{Limited, Limits, RateLimit};
    let l = Limits::default();
    let cfg = RateLimit {
        per_caller_per_minute: Some(60),
        per_caller_burst: 1,
        per_minute: Some(60),
        burst: 2,
        ..Default::default()
    };
    let a = Some("10.0.0.1".parse().unwrap());
    let b = Some("10.0.0.2".parse().unwrap());
    assert_eq!(l.check_caller("r", &cfg, a, 0), Ok(()));
    assert_eq!(l.check_caller("r", &cfg, a, 0), Err(Limited::Rate(1)));
    assert_eq!(
        l.check_caller("r", &cfg, b, 0),
        Ok(()),
        "another caller has its own bucket"
    );
    assert_eq!(l.check_caller("other", &cfg, a, 0), Ok(()), "another route too");
    assert_eq!(l.check_route("r", &cfg, 0), Ok(()));
    assert_eq!(l.check_route("r", &cfg, 0), Ok(()));
    assert_eq!(l.check_route("r", &cfg, 0), Err(Limited::Rate(1)));
    let changed = RateLimit {
        burst: 3,
        ..cfg.clone()
    };
    assert_eq!(l.check_route("r", &changed, 0), Ok(()), "a changed limit starts full");
    assert_eq!(l.check_caller("r", &changed, a, 0), Ok(()));
    // max_concurrent: a slot per run, back when the permit drops.
    let busy = RateLimit {
        max_concurrent: Some(1),
        ..Default::default()
    };
    let p = l.route_slot("b", &busy).unwrap();
    assert!(p.is_some());
    assert_eq!(l.route_slot("b", &busy).unwrap_err(), Limited::Busy);
    drop(p);
    assert!(l.route_slot("b", &busy).unwrap().is_some());
    assert!(l.route_slot("b", &RateLimit::default()).unwrap().is_none());
}

#[test]
fn many_callers_forget_the_idle_ones_first() {
    use super::limits::{Limits, RateLimit, MAX_TRACKED_CALLERS};
    let l = Limits::default();
    let cfg = RateLimit {
        per_caller_per_minute: Some(60),
        per_caller_burst: 1,
        ..Default::default()
    };
    let ip = |i: usize| Some(std::net::IpAddr::from(std::net::Ipv4Addr::from(0x0a00_0000 + i as u32)));
    for i in 0..MAX_TRACKED_CALLERS {
        assert!(l.check_caller("r", &cfg, ip(i), 0).is_ok());
    }
    // Two seconds later every bucket is full again: the newcomer evicts
    // them, and an evicted caller starts over.
    assert!(l.check_caller("r", &cfg, ip(MAX_TRACKED_CALLERS), 2_000).is_ok());
    assert!(l.check_caller("r", &cfg, ip(0), 2_000).is_ok());
    assert!(l.check_caller("r", &cfg, ip(0), 2_000).is_err());
}

#[test]
fn the_caller_is_the_peer_or_the_trusted_forwarded_entry() {
    use super::limits::caller_ip;
    let peer = Some("192.0.2.9".parse().unwrap());
    let mut h = HeaderMap::new();
    assert_eq!(caller_ip(peer, &h, 1), peer, "no header: the peer");
    h.append("x-forwarded-for", "6.6.6.6, 203.0.113.5".parse().unwrap());
    assert_eq!(caller_ip(peer, &h, 0), peer, "not trusted without the flag");
    assert_eq!(caller_ip(peer, &h, 1), Some("203.0.113.5".parse().unwrap()));
    assert_eq!(caller_ip(peer, &h, 2), Some("6.6.6.6".parse().unwrap()));
    assert_eq!(caller_ip(peer, &h, 3), peer, "fewer entries than proxies: the peer");
    h.append("x-forwarded-for", "198.51.100.7:4711".parse().unwrap());
    assert_eq!(
        caller_ip(peer, &h, 1),
        Some("198.51.100.7".parse().unwrap()),
        "every header, port dropped"
    );
    let v6 = Some("2001:db8:1:2:aaaa:bbbb:cccc:dddd".parse().unwrap());
    assert_eq!(
        caller_ip(v6, &HeaderMap::new(), 0),
        Some("2001:db8:1:2::".parse().unwrap()),
        "IPv6 per /64"
    );
    let mapped = Some("::ffff:192.0.2.1".parse().unwrap());
    assert_eq!(
        caller_ip(mapped, &HeaderMap::new(), 0),
        Some("192.0.2.1".parse().unwrap())
    );
}

#[test]
fn rate_limit_blocks_are_checked_when_loaded() {
    let parse = |w: &str| {
        let doc: serde_yaml::Value = serde_yaml::from_str(&format!(
            "kind: Playbook\nmetadata:\n  name: x\n  expose:\n    webhook: {w}\n"
        ))
        .unwrap();
        parse_exposed("x/y", Path::new("x.yaml"), &doc)
    };
    let base = "auth: {kind: bearer, credential: a_b}, input_schema: {type: object}";
    let ok = parse(&format!("{{{base}, rate_limit: {{per_minute: 120}}}}"))
        .unwrap()
        .unwrap();
    let rl = ok.webhook.unwrap().rate_limit.unwrap();
    assert_eq!(
        (rl.per_minute, rl.burst, rl.per_caller_per_minute, rl.max_concurrent),
        (Some(120), 120, None, None)
    );
    for (block, want) in [
        ("{}", "must set"),
        ("{burst: 5}", "needs `per_minute`"),
        (
            "{per_caller_burst: 5, max_concurrent: 1}",
            "needs `per_caller_per_minute`",
        ),
        ("{per_minute: 0}", "must be 1..="),
        ("{max_concurrent: 5000}", "must be 1..=1024"),
        ("{per_minute: 1, per_hour: 3}", "per_hour"),
        ("5", "must be a mapping"),
    ] {
        let err = parse(&format!("{{{base}, rate_limit: {block}}}"))
            .unwrap_err()
            .to_string();
        assert!(err.contains(want), "{block}: {err}");
    }
}

fn limit_dir() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    for (route, extra, cmd) in [
        ("l/route", "      rate_limit: { per_minute: 1 }", "echo ok"),
        ("l/caller", "      rate_limit: { per_caller_per_minute: 1 }", "echo ok"),
        ("l/busy", "      rate_limit: { max_concurrent: 1 }", "sleep 2"),
    ] {
        let name = route.replace('/', "_");
        std::fs::write(
            d.path().join(format!("{name}.yaml")),
            hook_playbook(&name, route, extra, cmd),
        )
        .unwrap();
    }
    d
}

#[tokio::test]
async fn limited_webhook_requests_get_429_with_retry_after() {
    let _env = crate::test_env::EnvScope::set(&[(HOOK_SECRET_ENV, HOOK_SECRET)]);
    let d = limit_dir();
    let base = start_state(AppState::new(hook_cfg(d.path()))).await;
    let json = "application/json";
    let retry = |r: &reqwest::Response| r.headers().get("retry-after").map(|v| v.to_str().unwrap().to_string());
    let post = |route: &'static str, token: Option<&'static str>| {
        let base = base.clone();
        async move {
            let mut req = reqwest::Client::new()
                .post(format!("{base}/hooks/{route}"))
                .header("content-type", "application/json")
                .body("{}");
            if let Some(t) = token {
                req = req.bearer_auth(t);
            }
            req.send().await.unwrap()
        }
    };
    // The route bucket is taken after auth: unauthenticated noise does not
    // use the sender's budget.
    for _ in 0..3 {
        assert_eq!(post("l/route", None).await.status(), StatusCode::UNAUTHORIZED);
    }
    assert_eq!(post("l/route", Some(HOOK_SECRET)).await.status(), StatusCode::OK);
    let r = post("l/route", Some(HOOK_SECRET)).await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(retry(&r).as_deref(), Some("60"));
    assert_eq!(r.json::<Value>().await.unwrap()["error"], "rate_limited");
    // The per-caller bucket is taken before auth.
    assert_eq!(post("l/caller", None).await.status(), StatusCode::UNAUTHORIZED);
    let r = post("l/caller", Some(HOOK_SECRET)).await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(retry(&r).is_some());
    // max_concurrent: 429 route_busy while the run goes; other routes run.
    let first = tokio::spawn(post("l/busy", Some(HOOK_SECRET)));
    tokio::time::sleep(Duration::from_millis(700)).await;
    let r = post("l/busy", Some(HOOK_SECRET)).await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(retry(&r).as_deref(), Some("1"));
    assert_eq!(r.json::<Value>().await.unwrap()["error"], "route_busy");
    let (status, _) = post_hook(&base, "orders/status", Some(HOOK_SECRET), json, ORDER).await;
    assert_ne!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(first.await.unwrap().status(), StatusCode::OK);
    assert_eq!(
        post("l/busy", Some(HOOK_SECRET)).await.status(),
        StatusCode::OK,
        "the slot is back"
    );
}

#[tokio::test]
async fn a_body_over_the_global_limit_is_413_and_a_busy_route_still_answers_repeats() {
    let _env = crate::test_env::EnvScope::set(&[(HOOK_SECRET_ENV, HOOK_SECRET)]);
    let d = limit_dir();
    std::fs::write(
        d.path().join("l_idem.yaml"),
        hook_playbook(
            "l_idem",
            "l/idem",
            "      rate_limit: { max_concurrent: 1 }\n      idempotency: { header: x-event-id }",
            "sleep 2",
        ),
    )
    .unwrap();
    let base = start_state(AppState::new(hook_cfg(d.path()))).await;
    let big = format!(r#"{{"x": "{}"}}"#, "a".repeat(super::MAX_BODY_BYTES));
    let (status, _) = post_hook(&base, "l/caller", Some(HOOK_SECRET), "application/json", &big).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    // A retry of a running key gets 409 in_progress, not 429 route_busy.
    let first = {
        let base = base.clone();
        tokio::spawn(async move { post_keyed(&base, "l/idem", Some("evt-1"), "{}").await })
    };
    tokio::time::sleep(Duration::from_millis(700)).await;
    let (status, _, v) = post_keyed(&base, "l/idem", Some("evt-1"), "{}").await;
    assert_eq!(status, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"], "in_progress");
    // Another key finds the route busy, and its key is released.
    let (status, _, v) = post_keyed(&base, "l/idem", Some("evt-2"), "{}").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{v}");
    assert_eq!(first.await.unwrap().0, StatusCode::OK);
    let (status, replayed, _) = post_keyed(&base, "l/idem", Some("evt-2"), "{}").await;
    assert_eq!((status, replayed), (StatusCode::OK, None), "evt-2 runs now");
}

#[tokio::test]
async fn all_global_slots_busy_stays_503_not_429() {
    let _env = crate::test_env::EnvScope::set(&[(HOOK_SECRET_ENV, HOOK_SECRET)]);
    let d = limit_dir();
    let base = start_state(AppState::new(ServeConfig {
        max_concurrent: 1,
        ..hook_cfg(d.path())
    }))
    .await;
    let first = {
        let base = base.clone();
        tokio::spawn(async move { post_hook(&base, "l/busy", Some(HOOK_SECRET), "application/json", "{}").await })
    };
    tokio::time::sleep(Duration::from_millis(700)).await;
    let (status, _) = post_hook(&base, "l/caller", Some(HOOK_SECRET), "application/json", "{}").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(first.await.unwrap().0, StatusCode::OK);
}
