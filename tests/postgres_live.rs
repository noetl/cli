//! `kind: postgres` against a real database (noetl/cli#145).
//!
//! Ignored by default.  Selected with `--ignored`, it needs `NOETL_TEST_PG_DSN`
//! and fails (with these instructions) when it is missing.  Run:
//!
//! ```sh
//! NOETL_TEST_PG_DSN='postgresql://postgres:postgres@localhost:5432/postgres' \
//!   cargo test -p noetl --test postgres_live -- --ignored --nocapture
//! ```
//!
//! The DSN reaches the playbooks the way a user's would: as the local
//! credential `pg_live_145` (`NOETL_CREDENTIAL_PG_LIVE_145`).  It may ask for
//! TLS (`sslmode=...`); `tests/postgres_tls_live.rs` covers TLS itself.  Each
//! run creates and drops
//! its own table, `noetl_pg145_<pid>`; a guard drops it, unsets the credential
//! variable and removes the temp dir even when an assertion fails.

use noetl::PlaybookRunner;
use std::collections::HashMap;

const ALIAS: &str = "pg_live_145";
const ALIAS_VAR: &str = "NOETL_CREDENTIAL_PG_LIVE_145";

/// Text with every character the two render passes and the SQL layer could
/// mangle: quotes, backslashes, template markers and a `\u0000` escape (the
/// six characters, not a NUL, which postgres text cannot hold).
const NOTE: &str = "it's \"quoted\" \\ back\\\\slash {{ x }} }} {% raw %} {# c #} \\u0000 caf\u{e9}";

/// A JSON payload with the same hazards inside its strings, plus a JSON
/// unicode escape.
const PAYLOAD: &str = r#"{"data": [{"subjectId": 7, "note": "it's \"q\" \\ {{ hi }} }}", "esc": "é\\u0000"}]}"#;

/// Values the duckdb / server command builder would retype, trim or
/// re-serialize; as postgres params they must arrive byte for byte.
const EXACT: [&str; 9] = [
    "007",
    "",
    "null",
    "None",
    "True",
    "1.50",
    "123456789012345678901234567890",
    "  padded  ",
    "{ \"b\" : 1,\n  \"a\":\"caf\\u00e9 {{ x }} }} it's \\\"q\\\" \\\\ \\\\u0000\",  \"n\": 123456789012345678901234567890.10 }",
];

/// The test database.  Only reached when the test was selected with
/// `--ignored`, so a missing DSN is a setup mistake, not a skip.
fn dsn() -> String {
    std::env::var("NOETL_TEST_PG_DSN")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| {
            panic!(
                "postgres_live was selected (--ignored) but NOETL_TEST_PG_DSN is not set. Point it at a \
                 disposable database, e.g.\n  NOETL_TEST_PG_DSN='postgresql://postgres:postgres@\
                 localhost:5432/postgres?sslmode=disable' cargo test -p noetl --test postgres_live -- --ignored\n\
                 or skip this test by not passing --ignored"
            )
        })
}

/// Undoes the test's side effects on drop, so a failed assertion still
/// leaves no table, no credential variable and no temp dir behind.
struct Cleanup {
    dir: std::path::PathBuf,
    table: String,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        // Needs the credential variable, so it runs before that is removed.
        let body = format!(
            "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: {{ name: pg_live_cleanup }}\nworkflow:\n  \
             - step: start\n    tool:\n      kind: postgres\n      auth: {ALIAS}\n      \
             command: \"DROP TABLE IF EXISTS {}\"\n",
            self.table
        );
        let path = self.dir.join("cleanup.yaml");
        if std::fs::write(&path, body).is_ok() {
            if let Err(e) = run(path, &HashMap::new()) {
                eprintln!("postgres_live cleanup: could not drop {}: {e:#}", self.table);
            }
        }
        std::env::remove_var(ALIAS_VAR);
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

fn write(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    path
}

fn run(path: std::path::PathBuf, vars: &HashMap<String, String>) -> anyhow::Result<noetl::playbook_runner::RunOutcome> {
    let _scrub = noetl_executor::secret_scrubber::test_lock();
    PlaybookRunner::new(path)
        .with_variables(vars.clone())
        .with_quiet(true)
        .run()
}

fn json(outcome: &noetl::playbook_runner::RunOutcome, step: &str) -> serde_json::Value {
    serde_json::from_str(&outcome.step_results[step])
        .unwrap_or_else(|e| panic!("step `{step}` result is not JSON ({e}): {}", outcome.step_results[step]))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a database: set NOETL_TEST_PG_DSN and pass --ignored"]
async fn postgres_steps_run_against_a_real_database() {
    let dsn = dsn();
    std::env::set_var(ALIAS_VAR, &dsn);
    let dir = std::env::temp_dir().join(format!("noetl-pg-live-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let table = format!("noetl_pg145_{}", std::process::id());
    let _cleanup = Cleanup {
        dir: dir.clone(),
        table: table.clone(),
    };
    let vars: HashMap<String, String> = [
        ("tbl".to_string(), table.clone()),
        ("note".to_string(), NOTE.to_string()),
        ("payload".to_string(), PAYLOAD.to_string()),
        ("objects".to_string(), "false".to_string()),
    ]
    .into_iter()
    .collect();

    let main = write(
        &dir,
        "main.yaml",
        &format!(
            r#"apiVersion: noetl.io/v2
kind: Playbook
metadata: {{ name: pg_live }}
workflow:
  - step: start
    tool: {{ kind: noop }}
    next: [ {{ step: setup }} ]
  # Multi-statement command (no params): leading statements via batch_execute,
  # the last one returns rows (noetl-tools asks the server whether the last
  # statement returns rows).
  - step: setup
    tool:
      kind: postgres
      auth: {ALIAS}
      command: |
        DROP TABLE IF EXISTS {{{{ tbl }}}};
        -- a comment with an apostrophe: it's fine
        CREATE TABLE {{{{ tbl }}}} (id serial PRIMARY KEY, doc jsonb NOT NULL, note text NOT NULL);
        SELECT 'ready'::text AS state
    next: [ {{ step: insert }} ]
  - step: insert
    tool:
      kind: postgres
      auth: {ALIAS}
      command: "INSERT INTO {{{{ tbl }}}} (doc, note) VALUES ($1::text::jsonb, $2), ($1::text::jsonb, $2)"
      params: ["{{{{ payload }}}}", "{{{{ note }}}}"]
    next: [ {{ step: returning }} ]
  # UPDATE ... RETURNING returns its rows (noetl-tools >= 6.2.2), plus
  # affected_rows; it changes nothing, so the counts below stay 2.
  - step: returning
    tool:
      kind: postgres
      auth: {ALIAS}
      query: "UPDATE {{{{ tbl }}}} SET note = note WHERE id = (SELECT min(id) FROM {{{{ tbl }}}}) RETURNING note = $1 AS same"
      params: ["{{{{ note }}}}"]
    next: [ {{ step: read }} ]
  - step: read
    tool:
      kind: postgres
      auth: {ALIAS}
      query: "SELECT id, doc::text AS doc, note, note = $1 AS same FROM {{{{ tbl }}}} ORDER BY id"
      params: ["{{{{ note }}}}"]
    next: [ {{ step: as_arrays }} ]
  - step: as_arrays
    tool:
      kind: postgres
      auth: {ALIAS}
      query: "SELECT count(*) AS n FROM {{{{ tbl }}}}"
      # A template, as the server accepts; renders to `false`.
      as_objects: "{{{{ objects }}}}"
    next: [ {{ step: cleanup }} ]
  - step: cleanup
    tool:
      kind: postgres
      auth: {ALIAS}
      command: "DROP TABLE {{{{ tbl }}}}"
"#
        ),
    );
    let outcome = run(main, &vars).expect("the postgres playbook runs");
    assert_eq!(outcome.status, "ok");

    assert_eq!(
        json(&outcome, "setup"),
        serde_json::json!({"columns": ["state"], "rows": [{"state": "ready"}], "row_count": 1})
    );
    assert_eq!(json(&outcome, "insert"), serde_json::json!({"affected_rows": 2}));
    assert_eq!(
        json(&outcome, "returning"),
        serde_json::json!({"columns": ["same"], "rows": [{"same": true}], "row_count": 1, "affected_rows": 1})
    );

    let read = json(&outcome, "read");
    assert_eq!(read["columns"], serde_json::json!(["id", "doc", "note", "same"]));
    assert_eq!(read["row_count"], 2);
    for row in read["rows"].as_array().unwrap() {
        // Byte-equal text, and the server agrees ($1 compared in SQL).
        assert_eq!(row["note"].as_str().unwrap(), NOTE);
        assert_eq!(row["same"], true);
        // jsonb normalizes whitespace / key order, so compare as JSON.
        let stored: serde_json::Value = serde_json::from_str(row["doc"].as_str().unwrap()).unwrap();
        let sent: serde_json::Value = serde_json::from_str(PAYLOAD).unwrap();
        assert_eq!(stored, sent);
        assert_eq!(stored["data"][0]["note"], "it's \"q\" \\ {{ hi }} }}");
        assert_eq!(stored["data"][0]["esc"], "\u{e9}\\u0000");
    }
    assert_eq!(
        json(&outcome, "as_arrays"),
        serde_json::json!({"columns": ["n"], "rows": [[2]], "row_count": 1})
    );

    // Review P1-a: string params are never retyped.  Each value goes in twice,
    // as a literal YAML string and through a variable, comes back through a
    // `$n::text` round-trip and must be byte-equal (not parsed-JSON equal).
    let exact_values: Vec<&str> = EXACT.to_vec();
    let mut exact_vars = vars.clone();
    let mut params = Vec::new();
    let mut cols = Vec::new();
    for (i, v) in exact_values.iter().enumerate() {
        exact_vars.insert(format!("x{i}"), v.to_string());
        // A JSON string literal is a valid YAML double-quoted scalar.
        params.push(serde_json::to_string(v).unwrap());
        params.push(format!("\"{{{{ x{i} }}}}\""));
        cols.push(format!("${}::text AS lit{i}", 2 * i + 1));
        cols.push(format!("${}::text AS var{i}", 2 * i + 2));
    }
    let exact = write(
        &dir,
        "exact.yaml",
        &format!(
            r#"apiVersion: noetl.io/v2
kind: Playbook
metadata: {{ name: pg_live_exact }}
workflow:
  - step: start
    tool:
      kind: postgres
      auth: {ALIAS}
      query: "SELECT {cols}"
      params: [{params}]
"#,
            cols = cols.join(", "),
            params = params.join(", "),
        ),
    );
    let outcome = run(exact, &exact_vars).expect("the byte-exact playbook runs");
    let row = &json(&outcome, "start")["rows"][0];
    for (i, v) in exact_values.iter().enumerate() {
        // A literal param is a template like any other (noetl/cli#130): its
        // unbound `{{ x }}` renders empty; a lone bound `{{ xN }}` is exact.
        let literal = v.replace("{{ x }}", "");
        for (col, want) in [(format!("lit{i}"), literal.as_str()), (format!("var{i}"), *v)] {
            assert_eq!(
                row[&col].as_str(),
                Some(want),
                "`{col}` came back changed: sent {v:?}, got {}",
                row[&col]
            );
        }
    }

    // An SQL error fails the step with the server's message and SQLSTATE.
    let missing = format!("{table}_missing");
    let bad = write(
        &dir,
        "bad.yaml",
        &format!(
            r#"apiVersion: noetl.io/v2
kind: Playbook
metadata: {{ name: pg_live_bad }}
workflow:
  - step: start
    tool:
      kind: postgres
      auth: {ALIAS}
      command: "INSERT INTO {missing} (a) VALUES ($1)"
      params: [1]
"#
        ),
    );
    let msg = format!("{:#}", run(bad, &vars).unwrap_err());
    assert!(msg.contains("42P01") && msg.contains("does not exist"), "{msg}");
    assert!(!msg.contains(&dsn), "the DSN leaked into the error: {msg}");

    // The binding hypothesis behind the `$n::text::jsonb` advice: noetl-tools
    // binds a string param as a Rust String, so a parameter the server types
    // as jsonb is refused before the statement runs.
    let uncast = write(
        &dir,
        "uncast.yaml",
        &format!(
            r#"apiVersion: noetl.io/v2
kind: Playbook
metadata: {{ name: pg_live_uncast }}
workflow:
  - step: start
    tool:
      kind: postgres
      auth: {ALIAS}
      query: "SELECT $1::jsonb AS doc"
      params: ['{{"a": 1}}']
"#
        ),
    );
    let msg = format!("{:#}", run(uncast, &vars).unwrap_err());
    assert!(msg.contains("jsonb"), "expected a String-vs-jsonb binding error: {msg}");
}
