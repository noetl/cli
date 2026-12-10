//! `kind: postgres` over TLS against a real server (libpq `sslmode`).
//!
//! Ignored by default.  Needs a server that only accepts `hostssl` and whose
//! certificate is issued for `NOETL_PG_TLS_TEST_HOST` (e.g. `localhost`) by the
//! CA in `NOETL_PG_TLS_TEST_CA`:
//!
//! ```text
//! NOETL_PG_TLS_TEST_HOST / _PORT / _USER / _PASSWORD / _DB / _CA
//! NOETL_PG_TLS_TEST_WRONG_HOST   another name for the same server that the
//!                                certificate does NOT cover (e.g. 127.0.0.1)
//! ```
//!
//! `tests/fixtures/pg-tls/run-live.sh` sets all of this up with docker (or
//! podman) and runs `cargo test -p noetl --test postgres_tls_live --
//! --include-ignored`.  Without the variables every test prints a note and
//! passes.
//!
//! The connection reaches each playbook the way a user's would: as a local
//! credential (`NOETL_CREDENTIAL_<ALIAS>`), one alias per test so the tests
//! can run in parallel.

use noetl::PlaybookRunner;
use std::collections::HashMap;

struct Env {
    host: String,
    port: String,
    user: String,
    password: String,
    db: String,
    ca: String,
    wrong_host: String,
}

fn env() -> Option<Env> {
    let get = |k: &str| {
        std::env::var(format!("NOETL_PG_TLS_TEST_{k}"))
            .ok()
            .filter(|v| !v.is_empty())
    };
    Some(Env {
        host: get("HOST")?,
        port: get("PORT").unwrap_or_else(|| "5432".into()),
        user: get("USER")?,
        password: get("PASSWORD").unwrap_or_default(),
        db: get("DB")?,
        ca: get("CA")?,
        wrong_host: get("WRONG_HOST")?,
    })
}

macro_rules! env_or_skip {
    () => {
        match env() {
            Some(e) => e,
            None => {
                eprintln!("skipping: NOETL_PG_TLS_TEST_* is not set (see tests/fixtures/pg-tls/run-live.sh)");
                return;
            }
        }
    };
}

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

impl Env {
    /// URL form with the given query string (TLS parameters).
    fn url(&self, host: &str, query: &str) -> String {
        format!(
            "postgresql://{}:{}@{host}:{}/{}?{query}",
            enc(&self.user),
            enc(&self.password),
            self.port,
            enc(&self.db)
        )
    }

    fn ca_param(&self) -> String {
        format!("sslrootcert={}", enc(&self.ca))
    }
}

/// Sets a credential variable for one test and removes it (and the temp dir)
/// on drop, even when an assertion fails.
struct Credential {
    var: String,
    dir: std::path::PathBuf,
}

impl Credential {
    fn new(alias: &str, value: &str) -> Self {
        let var = format!("NOETL_CREDENTIAL_{}", alias.to_ascii_uppercase());
        std::env::set_var(&var, value);
        let dir = std::env::temp_dir().join(format!("noetl-pg-tls-live-{alias}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Credential { var, dir }
    }
}

impl Drop for Credential {
    fn drop(&mut self) {
        std::env::remove_var(&self.var);
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

/// Run a one-step playbook asking the server whether this session uses TLS.
fn run_ssl_probe(cred: &Credential, alias: &str) -> anyhow::Result<noetl::playbook_runner::RunOutcome> {
    let path = cred.dir.join("probe.yaml");
    std::fs::write(
        &path,
        format!(
            r#"apiVersion: noetl.io/v2
kind: Playbook
metadata: {{ name: pg_tls_probe }}
workflow:
  - step: start
    tool:
      kind: postgres
      auth: {alias}
      query: "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()"
"#
        ),
    )
    .unwrap();
    let _scrub = noetl_executor::secret_scrubber::test_lock();
    PlaybookRunner::new(path)
        .with_variables(HashMap::new())
        .with_quiet(true)
        .run()
}

fn assert_ssl(outcome: &noetl::playbook_runner::RunOutcome) {
    assert_eq!(outcome.status, "ok");
    let result: serde_json::Value = serde_json::from_str(&outcome.step_results["start"]).unwrap();
    assert_eq!(result["rows"][0]["ssl"], serde_json::json!(true), "{result}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a TLS postgres: see tests/fixtures/pg-tls/run-live.sh"]
async fn verify_full_with_the_ca_connects() {
    let e = env_or_skip!();
    // URL credential.
    let alias = "pg_tls_vf_url";
    let cred = Credential::new(alias, &e.url(&e.host, &format!("sslmode=verify-full&{}", e.ca_param())));
    assert_ssl(&run_ssl_probe(&cred, alias).expect("verify-full over a URL credential"));
    drop(cred);

    // JSON credential fields (the server keychain shape).
    let alias = "pg_tls_vf_json";
    let json = serde_json::json!({"type": "postgres", "data": {
        "db_host": e.host, "db_port": e.port, "db_user": e.user, "db_password": e.password,
        "db_name": e.db, "sslmode": "verify-full", "sslrootcert": e.ca,
    }});
    let cred = Credential::new(alias, &json.to_string());
    assert_ssl(&run_ssl_probe(&cred, alias).expect("verify-full over JSON credential fields"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a TLS postgres: see tests/fixtures/pg-tls/run-live.sh"]
async fn verify_full_with_a_wrong_host_fails_readably() {
    let e = env_or_skip!();
    let alias = "pg_tls_wrong_host";
    let dsn = e.url(&e.wrong_host, &format!("sslmode=verify-full&{}", e.ca_param()));
    let cred = Credential::new(alias, &dsn);
    let err = format!("{:#}", run_ssl_probe(&cred, alias).unwrap_err());
    assert!(err.to_lowercase().contains("certificate"), "{err}");
    assert!(!err.contains(&dsn), "the DSN leaked into the error: {err}");
    if !e.password.is_empty() {
        assert!(!err.contains(&e.password), "the password leaked into the error: {err}");
        assert!(
            !err.contains(&enc(&e.password)),
            "the password leaked into the error: {err}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a TLS postgres: see tests/fixtures/pg-tls/run-live.sh"]
async fn require_connects_without_verification() {
    let e = env_or_skip!();
    // key=value credential, against the name the certificate does not cover:
    // `require` encrypts but checks nothing.
    let alias = "pg_tls_require";
    let quote = |s: &str| format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"));
    let dsn = format!(
        "host={} port={} user={} password={} dbname={} sslmode=require",
        e.wrong_host,
        e.port,
        quote(&e.user),
        quote(&e.password),
        quote(&e.db)
    );
    let cred = Credential::new(alias, &dsn);
    assert_ssl(&run_ssl_probe(&cred, alias).expect("sslmode=require"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a TLS postgres: see tests/fixtures/pg-tls/run-live.sh"]
async fn no_sslmode_stays_plaintext_and_a_hostssl_server_refuses_it() {
    let e = env_or_skip!();
    let alias = "pg_tls_plain";
    let dsn = format!(
        "postgresql://{}:{}@{}:{}/{}",
        enc(&e.user),
        enc(&e.password),
        e.host,
        e.port,
        enc(&e.db)
    );
    let cred = Credential::new(alias, &dsn);
    let err = format!("{:#}", run_ssl_probe(&cred, alias).unwrap_err());
    assert!(!err.contains(&dsn), "the DSN leaked into the error: {err}");
    if !e.password.is_empty() {
        assert!(!err.contains(&e.password), "the password leaked into the error: {err}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a TLS postgres: see tests/fixtures/pg-tls/run-live.sh"]
async fn consecutive_steps_reuse_one_pooled_connection() {
    let e = env_or_skip!();
    let alias = "pg_tls_reuse";
    let cred = Credential::new(alias, &e.url(&e.host, &format!("sslmode=verify-full&{}", e.ca_param())));
    let path = cred.dir.join("reuse.yaml");
    let step = |name: &str, next: &str| {
        format!(
            "  - step: {name}\n    tool:\n      kind: postgres\n      auth: {alias}\n      \
             query: \"SELECT pg_backend_pid() AS pid\"\n{next}"
        )
    };
    std::fs::write(
        &path,
        format!(
            "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: {{ name: pg_tls_reuse }}\nworkflow:\n{}{}",
            step("start", "    next: [ { step: second } ]\n"),
            step("second", "")
        ),
    )
    .unwrap();
    let outcome = {
        let _scrub = noetl_executor::secret_scrubber::test_lock();
        PlaybookRunner::new(path)
            .with_variables(HashMap::new())
            .with_quiet(true)
            .run()
            .expect("two postgres steps")
    };
    let pid = |step: &str| -> serde_json::Value {
        serde_json::from_str::<serde_json::Value>(&outcome.step_results[step]).unwrap()["rows"][0]["pid"].clone()
    };
    assert!(pid("start").is_number(), "{}", outcome.step_results["start"]);
    assert_eq!(pid("start"), pid("second"), "the second step opened a new connection");
}
