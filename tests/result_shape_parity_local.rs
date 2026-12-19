//! noetl/cli#133: local tool results carry the worker's canonical shape.
//!
//! Real playbooks through the binary (`noetl run -r local`), checking that
//! what a playbook reads on the server reads the same locally:
//!
//! - shell: `{exit_code, stdout, stderr}` (stdout / stderr as captured);
//! - http: `{status_code, headers, data, body}` plus the local `status`
//!   alias; a non-2xx response fails the step, as on the worker;
//! - duckdb: `{columns, rows, row_count}` / `{affected_rows}`;
//!
//! and that `noetl dsl validate` reports references to the former local
//! shapes (and nothing for the canonical ones).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const HEADER: &str = "apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: result_shapes }
";

fn noetl(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> std::process::Output {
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

/// A fresh scratch directory per test (tests run in parallel in one process).
fn scratch(name: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("noetl-shapes-{}-{}-{}", name, std::process::id(), seq));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

/// One playbook run through the binary.
struct Run {
    ok: bool,
    stdout: String,
    stderr: String,
}

impl Run {
    fn all(&self) -> String {
        format!("{}\n{}", self.stdout, self.stderr)
    }

    /// The `--json` envelope.
    fn envelope(&self) -> serde_json::Value {
        serde_json::from_str(&self.stdout).unwrap_or_else(|e| panic!("not one JSON envelope ({e}):\n{}", self.all()))
    }

    /// A step's result, parsed.
    fn result(&self, name: &str) -> serde_json::Value {
        let envelope = self.envelope();
        let text = envelope["step_results"][name]
            .as_str()
            .unwrap_or_else(|| panic!("step {name} has no result:\n{}", self.all()));
        serde_json::from_str(text).unwrap_or_else(|e| panic!("step {name} is not JSON ({e}): {text}"))
    }

    fn assert_ok(&self) {
        assert!(self.ok, "run failed:\n{}", self.all());
    }
}

/// Writes `HEADER` + `body` to `<dir>/p.yaml` and runs it with `flags`.
fn run_in(dir: &Path, body: &str, flags: &[&str], env: &[(&str, &str)]) -> Run {
    let file = dir.join("p.yaml");
    std::fs::write(&file, format!("{HEADER}{body}")).unwrap();
    let file = file.to_string_lossy().into_owned();
    let mut args = vec!["run", "-r", "local"];
    args.extend_from_slice(flags);
    args.push(&file);
    let out = noetl(dir, &args, env);
    Run {
        ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn run(name: &str, body: &str, flags: &[&str], env: &[(&str, &str)]) -> Run {
    let dir = scratch(name);
    let run = run_in(&dir, body, flags, env);
    std::fs::remove_dir_all(&dir).ok();
    run
}

// ---- kind: shell -------------------------------------------------------------

/// The shell step's result is the worker's object; `stdout` / `stderr` /
/// `exit_code` / `data.*` resolve, a guard on `exit_code` routes, and none
/// of it is a finding (`--strict` runs it).
#[test]
fn shell_result_is_exit_code_stdout_stderr() {
    let run = run(
        "shell",
        r#"workflow:
  - step: start
    tool: { kind: shell, command: "echo out-61; echo err-62 >&2" }
    next:
      - step: check
        when: "{{ start.exit_code == 0 }}"
  - step: check
    tool:
      kind: noop
      result:
        stdout: "{{ start.stdout }}"
        stderr: "{{ start.stderr }}"
        exit_code: "{{ start.exit_code }}"
        data_stdout: "{{ start.data.stdout }}"
"#,
        &["--json", "--strict"],
        &[],
    );
    run.assert_ok();
    assert_eq!(
        run.result("start"),
        serde_json::json!({"exit_code": 0, "stdout": "out-61\n", "stderr": "err-62\n"}),
        "{}",
        run.all()
    );
    // A template renders trimmed as a whole, as before; the values are the
    // step's fields, typed.
    assert_eq!(
        run.result("check"),
        serde_json::json!({"stdout": "out-61", "stderr": "err-62", "exit_code": 0, "data_stdout": "out-61"}),
        "{}",
        run.all()
    );
    assert_eq!(run.envelope()["executed_steps"], serde_json::json!(["start", "check"]));
}

/// A `cmds:` list is the last process's object.
#[test]
fn shell_cmds_list_is_the_last_process_object() {
    let run = run(
        "shell-cmds",
        r#"workflow:
  - step: start
    tool: { kind: shell, cmds: ["echo first", "echo last >&2"] }
"#,
        &["--json"],
        &[],
    );
    run.assert_ok();
    assert_eq!(
        run.result("start"),
        serde_json::json!({"exit_code": 0, "stdout": "", "stderr": "last\n"}),
        "{}",
        run.all()
    );
}

// ---- kind: http --------------------------------------------------------------

fn with_base(server: &MockServer, body: &str) -> String {
    body.replace("BASE", &server.uri())
}

/// A 2xx result is `{status_code, headers, data, body}` plus the `status`
/// alias; hyphenated header names resolve; a guard on `status_code` routes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_200_result_is_the_worker_envelope_with_the_status_alias() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/item"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-request-id", "rid-133")
                .set_body_json(serde_json::json!({"id": 7, "name": "widget"})),
        )
        .mount(&server)
        .await;
    let body = with_base(
        &server,
        r#"workflow:
  - step: req
    tool: { kind: http, method: GET, url: "BASE/item" }
    next:
      - step: check
        when: "{{ req.status_code == 200 }}"
  - step: check
    tool:
      kind: noop
      result:
        status_code: "{{ req.status_code }}"
        content_type: "{{ req.headers['content-type'] }}"
        request_id: "{{ req.headers['x-request-id'] }}"
        data_name: "{{ req.data.name }}"
        body_id: "{{ req.body.id }}"
        status_alias: "{{ req.status }}"
"#,
    );
    let run = run("http-200", &body, &["--json"], &[]);
    run.assert_ok();
    let req = run.result("req");
    assert_eq!(req["status_code"], 200, "{req}");
    assert_eq!(req["status"], 200, "the local alias: {req}");
    assert_eq!(req["data"], serde_json::json!({"id": 7, "name": "widget"}), "{req}");
    assert_eq!(req["body"], req["data"], "{req}");
    assert_eq!(req["headers"]["x-request-id"], "rid-133", "{req}");
    assert_eq!(req["headers"]["content-type"], "application/json", "{req}");
    assert_eq!(
        run.result("check"),
        serde_json::json!({
            "status_code": 200,
            "content_type": "application/json",
            "request_id": "rid-133",
            "data_name": "widget",
            "body_id": 7,
            "status_alias": 200,
        }),
        "{}",
        run.all()
    );
}

/// A 404 fails the step through the error path, like the worker: the next
/// step does not run, the error names the status and shows the body's tail
/// with registered secrets scrubbed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_404_fails_the_step_like_the_worker() {
    const SECRET: &str = "resp-secret-4471";
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/missing"))
        .respond_with(
            ResponseTemplate::new(404)
                .insert_header("set-cookie", "sid=never-shown-91")
                .set_body_json(serde_json::json!({"error": "no such item", "echo": SECRET})),
        )
        .mount(&server)
        .await;
    let body = with_base(
        &server,
        r#"workflow:
  - step: req
    tool: { kind: http, method: GET, url: "BASE/missing" }
    next:
      - step: after
  - step: after
    tool: { kind: noop, result: { reached: true } }
"#,
    );
    let run = run(
        "http-404",
        &body,
        &["--json"],
        &[("NOETL_CREDENTIAL_RESP_SECRET", SECRET)],
    );
    assert!(!run.ok, "a 404 must fail the run:\n{}", run.all());
    let all = run.all();
    assert!(all.contains("HTTP 404 response"), "{all}");
    assert!(all.contains("no such item"), "the body's tail is shown: {all}");
    assert!(all.contains("[REDACTED]"), "{all}");
    assert!(!all.contains(SECRET), "the secret leaks: {all}");
    assert!(!all.contains("never-shown-91"), "headers are never in the error: {all}");
    assert!(!all.contains("\"reached\""), "the next step must not run: {all}");
}

// ---- kind: duckdb ------------------------------------------------------------

/// SELECT is `{columns, rows, row_count}`, anything else `{affected_rows}`.
#[test]
fn duckdb_results_are_the_tool_data() {
    let run = run(
        "duckdb",
        r#"workflow:
  - step: start
    tool:
      kind: duckdb
      db_path: shapes.duckdb
      command: "CREATE TABLE t (n INTEGER, s VARCHAR); INSERT INTO t VALUES (1, 'a'), (2, 'b')"
    next: [ { step: q } ]
  - step: q
    tool: { kind: duckdb, db_path: shapes.duckdb, command: "SELECT n, s FROM t ORDER BY n" }
    next:
      - step: check
        when: "{{ q.row_count == 2 }}"
  - step: check
    tool:
      kind: noop
      result:
        row_count: "{{ q.row_count }}"
        columns: "{{ q.columns }}"
        rows: "{{ q.rows }}"
        inserted: "{{ start.affected_rows }}"
"#,
        &["--json", "--strict"],
        &[],
    );
    if !cfg!(feature = "duckdb-integration") {
        assert!(!run.ok, "{}", run.all());
        assert!(run.all().contains("duckdb-integration"), "{}", run.all());
        return;
    }
    run.assert_ok();
    assert_eq!(
        run.result("start"),
        serde_json::json!({"affected_rows": 2}),
        "{}",
        run.all()
    );
    let rows = serde_json::json!([{"n": 1, "s": "a"}, {"n": 2, "s": "b"}]);
    assert_eq!(
        run.result("q"),
        serde_json::json!({"columns": ["n", "s"], "rows": rows.clone(), "row_count": 2}),
        "{}",
        run.all()
    );
    assert_eq!(
        run.result("check"),
        serde_json::json!({"row_count": 2, "columns": ["n", "s"], "rows": rows, "inserted": 2}),
        "{}",
        run.all()
    );
}

// ---- noetl dsl validate: findings for the former shapes ----------------------

const OLD_FORMS: &str = r#"workflow:
  - step: cmd
    tool: { kind: shell, command: echo hi }
    next: [ { step: q } ]
  - step: q
    tool: { kind: duckdb, db_path: shapes.duckdb, command: SELECT 1 AS n }
    next: [ { step: ddl } ]
  - step: ddl
    tool: { kind: duckdb, db_path: shapes.duckdb, command: CREATE TABLE IF NOT EXISTS x (n INTEGER) }
    next: [ { step: req } ]
  - step: req
    tool: { kind: http, method: GET, url: "http://127.0.0.1:9/x" }
    next:
      - step: use
        when: "{{ req.status == 200 }}"
  - step: use
    tool:
      kind: noop
      message: "{{ cmd.result }} {{ q[0].n }} {{ q.result }} {{ ddl.status }}"
"#;

const CANONICAL_FORMS: &str = r#"workflow:
  - step: cmd
    tool: { kind: shell, command: echo hi }
    next: [ { step: q } ]
  - step: q
    tool: { kind: duckdb, db_path: shapes.duckdb, command: SELECT 1 AS n }
    next: [ { step: ddl } ]
  - step: ddl
    tool: { kind: duckdb, db_path: shapes.duckdb, command: CREATE TABLE IF NOT EXISTS x (n INTEGER) }
    next: [ { step: req } ]
  - step: req
    tool: { kind: http, method: GET, url: "http://127.0.0.1:9/x" }
    next:
      - step: use
        when: "{{ req.status_code == 200 }}"
  - step: use
    tool:
      kind: noop
      message: "{{ cmd.stdout }} {{ cmd.exit_code }} {{ q.rows }} {{ q.row_count }} {{ ddl.affected_rows }}"
"#;

/// The noetl/cli#133 findings of `noetl dsl validate --runtime local --json`:
/// `(step, path, quoted reference, message)`.
fn shape_findings(name: &str, body: &str) -> Vec<(String, String, String, String)> {
    let dir = scratch(name);
    let file = dir.join("p.yaml");
    std::fs::write(&file, format!("{HEADER}{body}")).unwrap();
    let out = noetl(
        &dir,
        &[
            "dsl",
            "validate",
            "--runtime",
            "local",
            "--json",
            file.to_str().unwrap(),
        ],
        &[],
    );
    std::fs::remove_dir_all(&dir).ok();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    v[0]["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|w| w["rule"] == "local_runtime")
        .filter(|w| w["message"].as_str().unwrap_or_default().contains("noetl/cli#133"))
        .map(|w| {
            let message = w["message"].as_str().unwrap().to_string();
            (
                w["step"].as_str().unwrap_or_default().to_string(),
                w["path"].as_str().unwrap().to_string(),
                message.split('`').nth(1).unwrap_or_default().to_string(),
                message,
            )
        })
        .collect()
}

#[test]
fn validate_reports_references_to_the_former_shapes() {
    let got = shape_findings("validate-old", OLD_FORMS);
    let at: Vec<(&str, &str, &str)> = got
        .iter()
        .map(|(step, path, reference, _)| (step.as_str(), path.as_str(), reference.as_str()))
        .collect();
    assert_eq!(
        at,
        vec![
            ("req", "workflow[3].next[0].when", "req.status"),
            ("use", "workflow[4].tool.message", "cmd.result"),
            ("use", "workflow[4].tool.message", "q[0]"),
            ("use", "workflow[4].tool.message", "q.result"),
            ("use", "workflow[4].tool.message", "ddl.status"),
        ],
        "{got:#?}"
    );
    assert!(got[0].3.contains("Use `req.status_code`"), "{got:#?}");
    assert!(
        got[1].3.contains("(kind: shell)") && got[1].3.contains("`cmd.stdout`"),
        "{got:#?}"
    );
    assert!(got[2].3.contains("Read `q.rows`"), "{got:#?}");
    assert!(got[4].3.contains("`ddl.affected_rows`"), "{got:#?}");
}

#[test]
fn validate_is_quiet_for_the_canonical_shapes() {
    let got = shape_findings("validate-canonical", CANONICAL_FORMS);
    assert!(got.is_empty(), "{got:#?}");
}

/// `--strict` refuses a playbook that reads a former shape, before any step
/// runs.
#[test]
fn strict_refuses_the_former_shapes() {
    let run = run("strict", OLD_FORMS, &["--strict"], &[]);
    assert!(!run.ok, "{}", run.all());
    assert!(run.all().contains("cmd.result"), "{}", run.all());
}
