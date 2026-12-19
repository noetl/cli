//! Local-runtime parity of `kind: shell` and `kind: http` with the worker's
//! noetl-tools configs: shell `cwd` / `env` / `timeout_seconds` / `shell` /
//! `capture`; http `json` / `form` / `timeout_seconds` / `follow_redirects` /
//! `response_type` / `expose_response_headers`; http `type: basic` auth and
//! the bare `auth: <alias>`.  Secrets reach the server, never the output.
//!
//! Step results are the worker's shapes (noetl/cli#133): shell
//! `{exit_code, stdout, stderr}` (untrimmed), http `{status_code, headers,
//! data, body}` plus the local `status` alias; a non-2xx response fails the
//! step.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use wiremock::matchers::{body_json, body_string, body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const HEADER: &str = "apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: parity }
workload: { greeting: hello-from-workload, env: prod }
";

fn noetl_bin(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_noetl"));
    cmd.args(args)
        .current_dir(dir)
        .env("HOME", dir)
        .env("NOETL_LOCAL_DIR", dir.join("local"))
        .env("NOETL_CREDENTIALS_DIR", dir.join("creds"))
        .env_remove("NOETL_LOCAL_STRICT")
        .env_remove("RUST_LOG");
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().expect("noetl binary runs")
}

/// One playbook run through the binary.
struct Run {
    ok: bool,
    stdout: String,
    stderr: String,
    elapsed: Duration,
}

impl Run {
    fn all(&self) -> String {
        format!("{}\n{}", self.stdout, self.stderr)
    }

    /// The `--json` envelope.
    fn envelope(&self) -> serde_json::Value {
        serde_json::from_str(&self.stdout).unwrap_or_else(|e| panic!("not one JSON envelope ({e}):\n{}", self.all()))
    }

    /// A step's result string ("" when the step stored none).
    fn step(&self, name: &str) -> String {
        let v = self.envelope();
        v["step_results"][name].as_str().unwrap_or_default().to_string()
    }

    /// A step's result, parsed (a shell or http step stores a JSON object).
    fn result(&self, name: &str) -> serde_json::Value {
        let text = self.step(name);
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("step {name} is not JSON ({e}): {text}"))
    }

    /// A successful shell step's stdout, as captured (not trimmed).
    fn stdout_of(&self, name: &str) -> String {
        let result = self.result(name);
        assert_eq!(result["exit_code"], 0, "{result}");
        result["stdout"]
            .as_str()
            .unwrap_or_else(|| panic!("step {name} has no stdout: {result}"))
            .to_string()
    }

    fn assert_ok(&self) {
        assert!(self.ok, "run failed:\n{}", self.all());
    }

    fn assert_clean(&self, secret: &str) {
        assert!(!self.stdout.contains(secret), "stdout leaks:\n{}", self.stdout);
        assert!(!self.stderr.contains(secret), "stderr leaks:\n{}", self.stderr);
    }
}

/// A fresh scratch directory owned by one test: the tests run in parallel in
/// one process, so the name carries the pid, the caller's label and a
/// process-wide sequence number, and no two tests ever share (or delete) a
/// directory, credential store or working directory.
fn scratch(name: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("noetl-parity-{}-{}-{}", name, std::process::id(), seq));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("pb")).unwrap();
    dir.canonicalize().unwrap()
}

/// Writes `HEADER` + `body` to `<scratch>/pb/p.yaml` and runs it from
/// `<scratch>` (so the CLI's working directory is not the playbook's).
fn run_in(dir: &Path, body: &str, flags: &[&str], env: &[(&str, &str)]) -> Run {
    let file = dir.join("pb").join("p.yaml");
    std::fs::write(&file, format!("{HEADER}{body}")).unwrap();
    let mut args = vec!["run", "-r", "local"];
    args.extend_from_slice(flags);
    let file = file.to_string_lossy().into_owned();
    args.push(&file);
    let started = Instant::now();
    let out = noetl_bin(dir, &args, env);
    Run {
        ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        elapsed: started.elapsed(),
    }
}

fn run(name: &str, body: &str, env: &[(&str, &str)]) -> Run {
    let dir = scratch(name);
    let run = run_in(&dir, body, &["--json"], env);
    std::fs::remove_dir_all(&dir).ok();
    run
}

/// [`run`] with workload overrides (`--set key=value`).
fn run_set(name: &str, body: &str, sets: &[&str]) -> Run {
    let dir = scratch(name);
    let mut flags = vec!["--json"];
    for set in sets {
        flags.extend(["--set", *set]);
    }
    let run = run_in(&dir, body, &flags, &[]);
    std::fs::remove_dir_all(&dir).ok();
    run
}

/// `yaml` with every `BASE` replaced by the mock server's URL.
fn with_base(server: &MockServer, yaml: &str) -> String {
    yaml.replace("BASE", &server.uri())
}

/// A successful http step result: the worker's `status_code` and the local
/// `status` alias, the parsed response in both `data` and `body`, and the
/// response headers (always present, noetl/cli#133).
fn assert_http(result: &serde_json::Value, status: u16, body: serde_json::Value) {
    assert_eq!(result["status_code"], status, "{result}");
    assert_eq!(result["status"], status, "the status alias: {result}");
    assert_eq!(result["data"], body, "{result}");
    assert_eq!(result["body"], body, "{result}");
    assert!(result["headers"].is_object(), "headers are always present: {result}");
}

fn basic(user: &str, password: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"))
}

// ---- kind: shell ---------------------------------------------------------

#[test]
fn shell_cwd_relative_to_the_playbook_and_absolute() {
    let dir = scratch("cwd");
    std::fs::create_dir_all(dir.join("pb").join("work")).unwrap();
    let abs = dir.join("abs");
    std::fs::create_dir_all(&abs).unwrap();
    let body = format!(
        r#"workflow:
  - step: start
    tool: {{ kind: shell, command: "pwd -P", cwd: work }}
    next: [ {{ step: absolute }} ]
  - step: absolute
    tool: {{ kind: shell, command: "pwd -P", cwd: "{}" }}
"#,
        abs.display()
    );
    let run = run_in(&dir, &body, &["--json"], &[]);
    run.assert_ok();
    assert_eq!(
        run.stdout_of("start"),
        format!("{}\n", dir.join("pb").join("work").display())
    );
    assert_eq!(run.stdout_of("absolute"), format!("{}\n", abs.display()));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn shell_env_renders_templates_and_scalars() {
    let run = run(
        "env",
        r#"workflow:
  - step: start
    tool:
      kind: shell
      command: 'echo "$GREETING $N $FLAG [$NIL]"'
      env:
        GREETING: "{{ workload.greeting }}"
        N: 7
        FLAG: true
        NIL: null
"#,
        &[],
    );
    run.assert_ok();
    assert_eq!(
        run.result("start"),
        serde_json::json!({"exit_code": 0, "stdout": "hello-from-workload 7 true []\n", "stderr": ""})
    );
}

/// An env value resolved from the credential store reaches the process and is
/// masked in everything the run prints.
#[test]
fn shell_env_secret_is_scrubbed() {
    let secret = "shell-env-secret-4a9c71";
    let run = run(
        "envsecret",
        r#"workflow:
  - step: start
    tool:
      kind: shell
      command: 'echo "tok=$TOKEN"; test "$TOKEN" = "$EXPECT" && echo matched'
      env:
        TOKEN: "{{ keychain.shellenv }}"
        EXPECT: "{{ keychain.shellenv }}"
"#,
        &[("NOETL_CREDENTIAL_SHELLENV", secret)],
    );
    run.assert_ok();
    let out = run.stdout_of("start");
    assert!(out.contains("tok=[REDACTED]") && out.ends_with("matched\n"), "{out}");
    run.assert_clean(secret);
}

#[test]
fn shell_timeout_fails_fast_with_the_reason() {
    let run = run(
        "timeout",
        r#"workflow:
  - step: start
    tool: { kind: shell, command: "sleep 5", timeout_seconds: 1 }
"#,
        &[],
    );
    assert!(!run.ok, "the step must fail:\n{}", run.all());
    assert!(run.elapsed < Duration::from_secs(4), "took {:?}", run.elapsed);
    let all = run.all();
    assert!(
        all.contains("Command failed with exit code: unknown (Execution timed out after 1 seconds)"),
        "{all}"
    );
}

#[test]
fn shell_interpreter_defaults_to_bash_and_can_be_sh() {
    let run = run(
        "interp",
        r#"workflow:
  - step: start
    tool: { kind: shell, command: 'echo "$0"' }
    next: [ { step: posix } ]
  - step: posix
    tool: { kind: shell, command: 'echo "$0"', shell: sh }
"#,
        &[],
    );
    run.assert_ok();
    assert_eq!(run.stdout_of("start"), "bash\n");
    assert_eq!(run.stdout_of("posix"), "sh\n");
}

/// `capture: false`: the process writes to the CLI's own streams (stderr
/// here, so the `--json` envelope on stdout stays valid) and the step result
/// carries empty `stdout` / `stderr`.
#[test]
fn shell_capture_false_returns_empty_streams() {
    let run = run(
        "capture",
        r#"workflow:
  - step: start
    tool: { kind: shell, command: "echo uncaptured-marker-58 >&2", capture: false }
"#,
        &[],
    );
    run.assert_ok();
    assert_eq!(
        run.result("start"),
        serde_json::json!({"exit_code": 0, "stdout": "", "stderr": ""})
    );
    assert!(run.stderr.contains("uncaptured-marker-58"), "{}", run.stderr);
}

/// Codex r3 #1: `timeout_seconds:` / `capture:` may be templates, rendered
/// before they are checked (the distributed runtime accepts them too).
#[test]
fn shell_timeout_and_capture_from_templates() {
    let body = r#"workflow:
  - step: start
    tool: { kind: shell, command: "sleep 5", timeout_seconds: "{{ workload.timeout }}" }
"#;
    let run = run_set("tpltimeout", body, &["timeout=1"]);
    assert!(!run.ok, "the step must fail:\n{}", run.all());
    assert!(run.elapsed < Duration::from_secs(4), "took {:?}", run.elapsed);
    let all = run.all();
    assert!(
        all.contains("Command failed with exit code: unknown (Execution timed out after 1 seconds)"),
        "{all}"
    );

    let run = run_set("tplbadtimeout", body, &["timeout=soon"]);
    assert!(!run.ok, "the step must fail:\n{}", run.all());
    assert!(run.all().contains("shell tool: `timeout_seconds:`"), "{}", run.all());

    let body = r#"workflow:
  - step: start
    tool: { kind: shell, command: "echo uncaptured-marker-71 >&2", capture: "{{ workload.capture }}" }
"#;
    let run = run_set("tplcapture", body, &["capture=false"]);
    run.assert_ok();
    assert_eq!(run.stdout_of("start"), "");
    assert_eq!(run.result("start")["stderr"], "", "{}", run.all());
    assert!(run.stderr.contains("uncaptured-marker-71"), "{}", run.stderr);
}

// ---- kind: http: request keys ----------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_json_body_is_rendered_and_sent_as_json() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(header("content-type", "application/json"))
        .and(body_json(serde_json::json!({"name": "hello-from-workload", "n": 3})))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"ok": true})))
        .mount(&server)
        .await;
    let body = with_base(
        &server,
        r#"workflow:
  - step: start
    tool:
      kind: http
      method: POST
      url: "BASE/json"
      json: { name: "{{ workload.greeting }}", n: 3 }
"#,
    );
    let run = run("json", &body, &[]);
    run.assert_ok();
    let result = run.result("start");
    assert_http(&result, 201, serde_json::json!({"ok": true}));
    assert_eq!(result["headers"]["content-type"], "application/json", "{result}");
}

/// A `json:` that renders to null (a quoted `"null"`, a blank string) sends
/// the JSON body `null` as `application/json`, not an empty request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_json_null_sends_a_json_null_body() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/null"))
        .and(header("content-type", "application/json"))
        .and(body_string("null"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"got": "null"})))
        .expect(2)
        .mount(&server)
        .await;
    let body = with_base(
        &server,
        r#"workflow:
  - step: start
    tool:
      kind: http
      method: POST
      url: "BASE/null"
      json: "null"
    next:
      - step: blank
  - step: blank
    tool:
      kind: http
      method: POST
      url: "BASE/null"
      json: ""
"#,
    );
    let run = run("json_null", &body, &[]);
    run.assert_ok();
    let want = serde_json::json!({"got": "null"});
    assert_http(&run.result("start"), 200, want.clone());
    assert_http(&run.result("blank"), 200, want);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_form_body_is_urlencoded() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/form"))
        .and(header("content-type", "application/x-www-form-urlencoded"))
        .and(body_string_contains("user=hello-from-workload"))
        .and(body_string_contains("n=2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .mount(&server)
        .await;
    let body = with_base(
        &server,
        r#"workflow:
  - step: start
    tool:
      kind: http
      method: POST
      url: "BASE/form"
      form: { user: "{{ workload.greeting }}", n: 2 }
"#,
    );
    let run = run("form", &body, &[]);
    run.assert_ok();
    assert_http(&run.result("start"), 200, serde_json::json!({"ok": true}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_two_bodies_fail_before_sending() {
    let server = MockServer::start().await;
    let body = with_base(
        &server,
        r#"workflow:
  - step: start
    tool:
      kind: http
      method: POST
      url: "BASE/x"
      body: { a: 1 }
      json: { b: 2 }
"#,
    );
    let run = run("twobodies", &body, &[]);
    assert!(!run.ok, "{}", run.all());
    assert!(run.all().contains("only one request body"), "{}", run.all());
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_timeout_seconds_fails_fast() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/slow"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(6)))
        .mount(&server)
        .await;
    let body = with_base(
        &server,
        r#"workflow:
  - step: start
    tool: { kind: http, method: GET, url: "BASE/slow", timeout_seconds: 1 }
"#,
    );
    let run = run("httptimeout", &body, &[]);
    assert!(!run.ok, "{}", run.all());
    assert!(run.elapsed < Duration::from_secs(5), "took {:?}", run.elapsed);
    assert!(run.all().contains("http dispatch failed"), "{}", run.all());
}

/// Redirects are followed by default; with `follow_redirects: false` the 3xx
/// is the response, and a non-2xx response fails the step like on the worker
/// (noetl/cli#133).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_follow_redirects_false_fails_on_the_3xx() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/old"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", format!("{}/new", server.uri())))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/new"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"landed": true})))
        .mount(&server)
        .await;
    let body = with_base(
        &server,
        r#"workflow:
  - step: start
    tool: { kind: http, method: GET, url: "BASE/old" }
"#,
    );
    let followed = run("redirect", &body, &[]);
    followed.assert_ok();
    assert_http(&followed.result("start"), 200, serde_json::json!({"landed": true}));

    let body = with_base(
        &server,
        r#"workflow:
  - step: start
    tool: { kind: http, method: GET, url: "BASE/old", follow_redirects: false, response_type: text }
"#,
    );
    let run = run("redirect-stay", &body, &[]);
    assert!(!run.ok, "a 302 must fail the step:\n{}", run.all());
    assert!(run.all().contains("HTTP 302 response"), "{}", run.all());
}

/// Codex r3 #1: `follow_redirects:` / `response_type:` /
/// `timeout_seconds:` from templates.  The redirect is not followed (`/new`
/// is not mounted, so following it would be a 404): the step fails on the
/// 302 itself (noetl/cli#133).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_options_from_templates() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/old"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", format!("{}/new", server.uri())))
        .mount(&server)
        .await;
    let body = with_base(
        &server,
        r#"workflow:
  - step: start
    tool:
      kind: http
      method: GET
      url: "BASE/old"
      follow_redirects: "{{ workload.follow }}"
      response_type: "{{ workload.rtype }}"
      timeout_seconds: "{{ workload.timeout }}"
"#,
    );
    let run = run_set("tplhttp", &body, &["follow=false", "rtype=text", "timeout=10"]);
    assert!(!run.ok, "a 302 must fail the step:\n{}", run.all());
    assert!(run.all().contains("HTTP 302 response"), "{}", run.all());
    assert!(!run.all().contains("HTTP 404 response"), "{}", run.all());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_response_type_text_keeps_the_body_a_string() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/doc"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"a": 1})))
        .mount(&server)
        .await;
    let body = with_base(
        &server,
        r#"workflow:
  - step: start
    tool: { kind: http, method: GET, url: "BASE/doc" }
    next: [ { step: text } ]
  - step: text
    tool: { kind: http, method: GET, url: "BASE/doc", response_type: text }
"#,
    );
    let run = run("restype", &body, &[]);
    run.assert_ok();
    assert_http(&run.result("start"), 200, serde_json::json!({"a": 1}));
    let text = run.result("text");
    let raw = text["body"].as_str().expect("a text body is a string");
    assert_eq!(text["data"], raw, "{text}");
    let parsed: serde_json::Value = serde_json::from_str(raw).unwrap();
    assert_eq!(parsed, serde_json::json!({"a": 1}));
}

/// The response headers are always in the result, redacted (noetl/cli#133);
/// `expose_response_headers: true` is a deprecated no-op giving the same
/// shape.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_response_headers_are_always_present_and_redacted() {
    let cookie = "session=cookie-secret-6b1d";
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/h"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("set-cookie", cookie)
                .insert_header("x-auth-token", "hdr-token-8e2f")
                .insert_header("x-trace", "trace-abc")
                .set_body_json(serde_json::json!({"ok": true})),
        )
        .mount(&server)
        .await;
    let body = with_base(
        &server,
        r#"workflow:
  - step: start
    tool: { kind: http, method: GET, url: "BASE/h" }
    next: [ { step: exposed } ]
  - step: exposed
    tool: { kind: http, method: GET, url: "BASE/h", expose_response_headers: true }
"#,
    );
    let run = run("headers", &body, &[]);
    run.assert_ok();
    for step in ["start", "exposed"] {
        let result = run.result(step);
        assert_http(&result, 200, serde_json::json!({"ok": true}));
        let headers = &result["headers"];
        assert_eq!(headers["set-cookie"], "[REDACTED]", "{result}");
        assert_eq!(headers["x-auth-token"], "[REDACTED]", "{result}");
        assert_eq!(headers["x-trace"], "trace-abc", "{result}");
        assert_eq!(headers["content-type"], "application/json", "{result}");
    }
    run.assert_clean("cookie-secret-6b1d");
    run.assert_clean("hdr-token-8e2f");
}

/// Response header names the audit F17 policy redacts (noetl-tools 6.4.1+,
/// plus the CLI's `token` / `secret` substring rule): every exact name,
/// `_` spellings and the suffix rule.
const F17_SENSITIVE: &[&str] = &[
    "set-cookie",
    "set-cookie2",
    "cookie",
    "authorization",
    "proxy-authorization",
    "www-authenticate",
    "proxy-authenticate",
    "authentication-info",
    "proxy-authentication-info",
    "x-auth-token",
    "x-access-token",
    "x-refresh-token",
    "x-session-token",
    "x-csrf-token",
    "x-xsrf-token",
    "x-api-key",
    "apikey",
    "x-apikey",
    "x-amz-security-token",
    "x-goog-upload-url",
    "mcp-session-id",
    "session-id",
    "sessionid",
    "x-session-id",
    "x-sessionid",
    "set_cookie",
    "x_auth_token",
    "foo_session_id",
    "x_db_password",
    "x-custom-token",
    "x-client-secret",
    "x-db-password",
    "x-partner-api-key",
    "x-upstream-session-id",
    "x-amzn-remapped-authorization",
    "x-forwarded-authorization",
    "tokens-x",
];

/// Near misses and ordinary / URL-bearing headers: shown as received.
const F17_VISIBLE: &[&str] = &[
    "set-cookies",
    "x-session-idle",
    "apikeys",
    "x-apikey-id",
    "authorization-hint",
    "x-trace",
    "location",
    "content-location",
    "link",
];

/// The value a test response gives header `name`.
fn f17_value(name: &str) -> String {
    format!("f17val-{}-c4d1", name.replace('_', "u"))
}

fn f17_response(status: u16) -> ResponseTemplate {
    let mut response = ResponseTemplate::new(status).set_body_json(serde_json::json!({"ok": status == 200}));
    for name in F17_SENSITIVE.iter().chain(F17_VISIBLE) {
        response = response.insert_header(*name, f17_value(name).as_str());
    }
    response
}

/// Audit F17: every sensitive response header is `[REDACTED]` in the step
/// result, in `<step>.headers` and in the `steps.<name>` envelope; near
/// misses and URL-bearing headers stay visible; a non-2xx error shows none
/// of them; no sensitive value reaches stdout or stderr.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_f17_sensitive_response_headers_are_redacted_everywhere() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/ok"))
        .respond_with(f17_response(200))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/denied"))
        .respond_with(f17_response(401))
        .mount(&server)
        .await;
    let body = with_base(
        &server,
        r#"workflow:
  - step: req
    tool: { kind: http, method: GET, url: "BASE/ok" }
    next: [ { step: check } ]
  - step: check
    tool:
      kind: noop
      result:
        alias_cookie: "{{ req.headers['set-cookie'] }}"
        alias_password: "{{ req.headers['x-db-password'] }}"
        alias_trace: "{{ req.headers['x-trace'] }}"
        env_cookie: "{{ steps.req.context.result.context.data.headers['set-cookie'] }}"
        env_session: "{{ steps.req.context.result.context.data.headers['x-upstream-session-id'] }}"
        env_link: "{{ steps.req.context.result.context.data.headers.link }}"
"#,
    );
    let ok = run("f17-headers", &body, &[]);
    ok.assert_ok();
    let req = ok.result("req");
    assert_http(&req, 200, serde_json::json!({"ok": true}));
    let headers = req["headers"].as_object().unwrap();
    for name in F17_SENSITIVE {
        assert_eq!(headers[*name], "[REDACTED]", "{name}: {req}");
    }
    for name in F17_VISIBLE {
        assert_eq!(headers[*name], f17_value(name), "{name}: {req}");
    }
    let link = f17_value("link");
    let trace = f17_value("x-trace");
    assert_eq!(
        ok.result("check"),
        serde_json::json!({
            "alias_cookie": "[REDACTED]",
            "alias_password": "[REDACTED]",
            "alias_trace": trace,
            "env_cookie": "[REDACTED]",
            "env_session": "[REDACTED]",
            "env_link": link,
        }),
        "{}",
        ok.all()
    );
    for name in F17_SENSITIVE {
        ok.assert_clean(&f17_value(name));
    }

    let body = with_base(
        &server,
        r#"workflow:
  - step: req
    tool: { kind: http, method: GET, url: "BASE/denied" }
"#,
    );
    let denied = run("f17-denied", &body, &[]);
    assert!(!denied.ok, "a 401 must fail the step:\n{}", denied.all());
    assert!(denied.all().contains("HTTP 401 response"), "{}", denied.all());
    for name in F17_SENSITIVE.iter().chain(F17_VISIBLE) {
        denied.assert_clean(&f17_value(name));
    }
}

// ---- kind: http: auth ------------------------------------------------------

/// Answers with the request's `Authorization` header in the body, so a run
/// that does not scrub it would print it.
struct EchoAuth;

impl wiremock::Respond for EchoAuth {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let auth = req
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        ResponseTemplate::new(200).set_body_json(serde_json::json!({"echo": auth}))
    }
}

/// A server whose `/auth` route answers only `expected` (anything else is a
/// 404) and echoes it back.
async fn auth_server(expected: &str) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/auth"))
        .and(header("authorization", expected))
        .respond_with(EchoAuth)
        .mount(&server)
        .await;
    server
}

fn auth_body(server: &MockServer, root: &str, auth: &str) -> String {
    format!(
        "{root}workflow:\n  - step: start\n    tool:\n      kind: http\n      method: GET\n      \
         url: \"{}/auth\"\n      auth: {auth}\n",
        server.uri()
    )
}

/// The request was authorized (the route only answers the expected header),
/// the echoed header is masked, and neither the secret nor its base64 form is
/// in any output, `--json` or verbose.
async fn assert_authorized(label: &str, server: &MockServer, body: &str, env: &[(&str, &str)], secrets: &[&str]) {
    let dir = scratch(label);
    let run = run_in(&dir, body, &["--json"], env);
    run.assert_ok();
    let result = run.result("start");
    assert_eq!(
        result["status_code"],
        200,
        "the server refused the header: {}",
        run.all()
    );
    assert_eq!(result["status"], 200, "the status alias: {result}");
    assert_eq!(result["data"]["echo"], "[REDACTED]", "{result}");
    assert_eq!(result["body"]["echo"], "[REDACTED]", "{result}");
    let verbose = run_in(&dir, body, &["--verbose"], env);
    verbose.assert_ok();
    for secret in secrets {
        run.assert_clean(secret);
        verbose.assert_clean(secret);
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_basic_auth_from_the_credential_store() {
    let password = "basic-store-secret-71c3";
    let token = basic("svc-user", password);
    let server = auth_server(&format!("Basic {token}")).await;
    let body = auth_body(&server, "", "{ type: basic, credential: basic_api }");
    let pair = format!("svc-user:{password}");
    let env = [("NOETL_CREDENTIAL_BASIC_API", pair.as_str())];
    assert_authorized("auth-store", &server, &body, &env, &[password, token.as_str()]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_basic_auth_falls_back_to_the_root_keychain() {
    let password = "basic-kc-secret-9d2e";
    let token = basic("kc-user", password);
    let server = auth_server(&format!("Basic {token}")).await;
    let root = "keychain:\n  - name: basic_kc\n    credential: \"basic_{{ workload.env }}\"\n";
    let body = auth_body(&server, root, "{ type: basic, credential: basic_kc }");
    let stored = format!(r#"{{"username":"kc-user","password":"{password}"}}"#);
    let env = [("NOETL_CREDENTIAL_BASIC_PROD", stored.as_str())];
    assert_authorized("auth-kc", &server, &body, &env, &[password, token.as_str()]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_basic_auth_inline_username_and_templated_password() {
    let password = "basic-inline-secret-5b8a";
    let token = basic("svc", password);
    let server = auth_server(&format!("Basic {token}")).await;
    let auth = "{ type: basic, username: svc, password: \"{{ keychain.inl.password }}\" }";
    let body = auth_body(&server, "", auth);
    let stored = format!(r#"{{"password":"{password}"}}"#);
    let env = [("NOETL_CREDENTIAL_INL", stored.as_str())];
    assert_authorized("auth-inline", &server, &body, &env, &[password, token.as_str()]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_bare_auth_alias_is_a_bearer_token() {
    let secret = "bare-bearer-secret-3f7a";
    let server = auth_server(&format!("Bearer {secret}")).await;
    let body = auth_body(&server, "", "bare_tok");
    let env = [("NOETL_CREDENTIAL_BARE_TOK", secret)];
    assert_authorized("auth-bare-tok", &server, &body, &env, &[secret]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_bare_auth_alias_with_a_basic_document() {
    let password = "bare-basic-secret-0c4d";
    let token = basic("doc-user", password);
    let server = auth_server(&format!("Basic {token}")).await;
    let body = auth_body(&server, "", "bare_basic");
    let stored = format!(r#"{{"type":"basic","username":"doc-user","password":"{password}"}}"#);
    let env = [("NOETL_CREDENTIAL_BARE_BASIC", stored.as_str())];
    assert_authorized("auth-bare-basic", &server, &body, &env, &[password, token.as_str()]).await;
}

/// A basic credential with neither `user:password` nor `username:` fails with
/// an error that never shows it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_basic_auth_error_never_shows_the_secret() {
    let secret = "lonely-basic-secret-2e6b";
    let server = MockServer::start().await;
    let body = auth_body(&server, "", "{ type: basic, credential: basic_lonely }");
    let run = run("basicerr", &body, &[("NOETL_CREDENTIAL_BASIC_LONELY", secret)]);
    assert!(!run.ok, "{}", run.all());
    assert!(run.all().contains("username:"), "{}", run.all());
    run.assert_clean(secret);
    assert!(server.received_requests().await.unwrap().is_empty());
}
