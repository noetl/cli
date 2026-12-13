//! Local runs render each step's templates exactly once (noetl/ai-meta#477).
//!
//! The runner renders shell / http / rhai config with `render_template`, then
//! the noetl-tools tool used to render it again with minijinja, so a
//! `{{ … }}` that arrived as *data* (here `workload.a`, whose value is the
//! literal text `{{ workload.secret }}`) was evaluated a second time: blank
//! for shell and http, the secret itself for rhai.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use noetl::PlaybookRunner;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const LITERAL: &str = "{{ workload.secret }}";

fn write_playbook(name: &str, steps: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("noetl-single-render-{}-{}", name, std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join(format!("{name}.yaml"));
    std::fs::write(
        &file,
        format!(
            r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: {{ name: {name} }}
workload: {{ secret: S3CRET, a: "{{{{ workload.secret }}}}" }}
workflow:
  - step: start
    next: [ {{ step: show }} ]
{steps}"#
        ),
    )
    .unwrap();
    file
}

fn run(file: &Path, vars: HashMap<String, String>) -> BTreeMap<String, String> {
    let scrub_lock = noetl_executor::secret_scrubber::test_lock();
    let outcome = PlaybookRunner::new(file.to_path_buf())
        .with_variables(vars)
        .with_quiet(true)
        .run()
        .expect("playbook runs");
    drop(scrub_lock);
    assert_eq!(outcome.status, "ok", "{:?}", outcome.error);
    outcome.step_results
}

/// A shell step's stdout from its result (noetl/cli#133: the worker's
/// `{"exit_code", "stdout", "stderr"}` object, stdout untrimmed).
fn stdout(result: &str) -> String {
    let value: serde_json::Value = serde_json::from_str(result).expect("a shell result is JSON");
    assert_eq!(value["exit_code"], 0, "{result}");
    value["stdout"].as_str().expect("stdout is a string").to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shell_probe_prints_data_markers_literally_every_time() {
    let file = write_playbook(
        "reexpand_probe",
        r#"  - step: show
    tool: { kind: shell, cmds: [ 'echo "x {{ workload.a }}"' ] }
"#,
    );
    for i in 0..30 {
        let results = run(&file, HashMap::new());
        assert_eq!(stdout(&results["show"]), format!("x {LITERAL}\n"), "run {i}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shell_still_renders_templates() {
    let file = write_playbook(
        "shell_renders",
        r#"  - step: show
    tool: { kind: shell, cmds: [ 'echo "x {{ workload.secret }}"' ] }
    next: [ { step: again } ]
  - step: again
    tool: { kind: shell, cmds: [ 'echo "got {{ show.stdout | trim }}"' ] }
"#,
    );
    let results = run(&file, HashMap::new());
    assert_eq!(stdout(&results["show"]), "x S3CRET\n");
    assert_eq!(stdout(&results["again"]), "got x S3CRET\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rhai_does_not_expand_data_markers() {
    let file = write_playbook(
        "rhai_probe",
        r#"  - step: show
    tool: { kind: rhai, code: 'let v = "x {{ workload.a }}"; v' }
    next: [ { step: plain } ]
  - step: plain
    tool: { kind: rhai, code: 'let v = "y {{ workload.secret }}"; v' }
"#,
    );
    let results = run(&file, HashMap::new());
    assert_eq!(results["show"], format!("x {LITERAL}"));
    assert_eq!(results["plain"], "y S3CRET");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_sends_data_markers_literally() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/echo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .mount(&server)
        .await;

    let file = write_playbook(
        "http_probe",
        r#"  - step: show
    tool:
      kind: http
      method: POST
      url: "{{ workload.endpoint }}/echo"
      headers: { X-Data: "{{ workload.a }}", X-Plain: "{{ workload.secret }}" }
      body: '{"data": "{{ workload.a }}", "plain": "{{ workload.secret }}"}'
"#,
    );
    let vars = [("endpoint".to_string(), server.uri())].into_iter().collect();
    run(&file, vars);

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let req = &requests[0];
    assert_eq!(req.headers.get("x-data").unwrap().to_str().unwrap(), LITERAL);
    assert_eq!(req.headers.get("x-plain").unwrap().to_str().unwrap(), "S3CRET");
    let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
    assert_eq!(body["data"], LITERAL);
    assert_eq!(body["plain"], "S3CRET");
}

/// Review r9 #3: a structured `body:` (object, array, scalar), as the server
/// and worker accept it, is sent as JSON with each string leaf rendered once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_sends_structured_bodies_as_json() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .mount(&server)
        .await;

    let file = write_playbook(
        "http_structured",
        r#"  - step: show
    tool:
      kind: http
      method: POST
      url: "{{ workload.endpoint }}/object"
      body: { data: "{{ workload.a }}", plain: "{{ workload.secret }}", n: 3, nested: { list: ["{{ workload.secret }}", true] } }
    next: [ { step: arr } ]
  - step: arr
    tool:
      kind: http
      method: POST
      url: "{{ workload.endpoint }}/array"
      body: ["{{ workload.secret }}", 1, null]
    next: [ { step: scalar } ]
  - step: scalar
    tool:
      kind: http
      method: POST
      url: "{{ workload.endpoint }}/scalar"
      body: 42
"#,
    );
    let vars = [("endpoint".to_string(), server.uri())].into_iter().collect();
    run(&file, vars);

    let requests = server.received_requests().await.unwrap();
    let body_of = |p: &str| -> serde_json::Value {
        let req = requests
            .iter()
            .find(|r| r.url.path() == p)
            .unwrap_or_else(|| panic!("no request to {p}"));
        serde_json::from_slice(&req.body).unwrap()
    };
    assert_eq!(
        body_of("/object"),
        serde_json::json!({ "data": LITERAL, "plain": "S3CRET", "n": 3, "nested": { "list": ["S3CRET", true] } })
    );
    assert_eq!(body_of("/array"), serde_json::json!(["S3CRET", 1, null]));
    assert_eq!(body_of("/scalar"), serde_json::json!(42));
}

/// Review r10 #3: a structured body renders like the server's command builder
/// (core `TemplateRenderer::render_value`): object keys are rendered, and a
/// string leaf is typed after rendering (number, boolean, null, a JSON
/// container), so `{"{{ field }}": "{{ count }}"}` is `{"total": 3}`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_structured_body_renders_keys_and_typed_leaves_like_the_server() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .mount(&server)
        .await;
    let dir = std::env::temp_dir().join(format!("noetl-single-render-typed-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("typed.yaml");
    std::fs::write(
        &file,
        r#"apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: typed }
workload: { field: total, count: 3, flag: "true", off: "False", none: "null", ratio: "2.5", obj: '{"k": [1, 2]}', list: '[1, "x"]' }
workflow:
  - step: start
    tool:
      kind: http
      method: POST
      url: "{{ workload.endpoint }}/typed"
      headers: { "X-{{ field }}": "{{ count }}" }
      body:
        "{{ field }}": "{{ count }}"
        ok: "{{ workload.flag }}"
        off: "{{ workload.off }}"
        nothing: "{{ workload.none }}"
        ratio: "{{ workload.ratio }}"
        obj: "{{ workload.obj }}"
        nested: { list: ["{{ workload.count }}", "{{ workload.list }}", false, null], "{{ workload.field }}_n": 1 }
        text: "n={{ workload.count }}"
"#,
    )
    .unwrap();
    let vars = [("endpoint".to_string(), server.uri())].into_iter().collect();
    run(&file, vars);

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let req = &requests[0];
    assert_eq!(req.headers.get("x-total").unwrap().to_str().unwrap(), "3");
    let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
    assert_eq!(
        body,
        serde_json::json!({
            "total": 3,
            "ok": true,
            "off": false,
            "nothing": null,
            "ratio": 2.5,
            "obj": {"k": [1, 2]},
            "nested": {"list": [3, [1, "x"], false, null], "total_n": 1},
            "text": "n=3",
        })
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// A structured body adds no dialect finding: `run --strict` still accepts it.
#[test]
fn a_structured_body_passes_strict() {
    let file = write_playbook(
        "http_structured_strict",
        r#"  - step: show
    tool: { kind: http, method: POST, url: "http://127.0.0.1:9/x", body: { k: [1, "v"] } }
"#,
    );
    let pb =
        noetl::dsl::load_local(&std::fs::read_to_string(&file).unwrap()).unwrap_or_else(|r| panic!("{:?}", r.errors));
    // The harness's `start` step has no `tool:` (its own finding); nothing on `show`.
    let show: Vec<_> = pb
        .warnings
        .iter()
        .filter(|w| w.path.starts_with("workflow[1]"))
        .collect();
    assert!(show.is_empty(), "{show:?}");
}
