//! `examples/webhook/` against the real binary: every playbook loads, and the
//! order-status route answers a signed-in request with its result.

#![cfg(unix)]

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Kills the server when the test ends, also when an assert fails first.
struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn examples() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples/webhook")
}

#[test]
fn the_examples_load_as_webhook_routes() {
    let cat = noetl::serve::scan(&examples());
    assert!(cat.problems.is_empty(), "{:?}", cat.problems);
    let mut routes: Vec<String> = cat
        .playbooks
        .iter()
        .filter_map(|p| p.webhook.as_ref().map(|w| w.route.clone()))
        .collect();
    routes.sort();
    assert_eq!(
        routes,
        ["orders/events", "orders/record", "orders/status", "records/lookup"]
    );
}

#[test]
fn the_examples_validate() {
    for name in [
        "order_events_hmac.yaml",
        "order_event_postgres.yaml",
        "order_status.yaml",
        "record_lookup_postgres.yaml",
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_noetl"))
            .args(["dsl", "validate", "--runtime", "local"])
            .arg(examples().join(name))
            .output()
            .expect("run noetl validate");
        assert!(
            out.status.success(),
            "{name}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn serve_check_passes_on_the_examples_offline() {
    let out = Command::new(env!("CARGO_BIN_EXE_noetl"))
        .args([
            "serve",
            "--check",
            "--offline",
            "--webhooks",
            "--no-mcp",
            "--no-agents",
            "--playbooks",
        ])
        .arg(examples())
        .env_remove("PORT")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("POST /hooks/orders/events") && stdout.contains("serve --check: ok"),
        "{stdout}"
    );
    // Online, without the credentials: a problem per route, exit code 1.
    let out = Command::new(env!("CARGO_BIN_EXE_noetl"))
        .args([
            "serve",
            "--check",
            "--webhooks",
            "--no-mcp",
            "--no-agents",
            "--playbooks",
        ])
        .arg(examples())
        .env_remove("PORT")
        .env_remove("NOETL_CREDENTIAL_ORDER_STATUS_HOOK")
        .env("NOETL_CREDENTIALS_DIR", "/nonexistent-noetl-creds")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("problem: /hooks/orders/status"));
    // --offline needs --check.
    let out = Command::new(env!("CARGO_BIN_EXE_noetl"))
        .args(["serve", "--offline"])
        .output()
        .unwrap();
    assert!(!out.status.success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_order_status_example_answers() {
    let secret = "example-hook-secret-0123456789";
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let _child = KillOnDrop(
        Command::new(env!("CARGO_BIN_EXE_noetl"))
            .args(["serve", "--webhooks", "--no-mcp", "--no-agents", "--playbooks"])
            .arg(examples())
            .args(["--listen", &format!("127.0.0.1:{port}")])
            .env("NOETL_CREDENTIAL_ORDER_STATUS_HOOK", secret)
            .env_remove("NOETL_CREDENTIAL_RECORD_LOOKUP_HOOK")
            .env("NOETL_CREDENTIALS_DIR", "/nonexistent-noetl-creds")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn noetl serve"),
    );
    let base = format!("http://127.0.0.1:{port}");
    let started = Instant::now();
    while reqwest::get(format!("{base}/readyz")).await.is_err() {
        assert!(started.elapsed() < Duration::from_secs(30), "noetl serve did not start");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let http = reqwest::Client::new();
    let r = http
        .post(format!("{base}/hooks/orders/status"))
        .bearer_auth(secret)
        .json(&serde_json::json!({"order": {"id": "AB-1042", "qty": 2}, "channel": "partner"}))
        .send()
        .await
        .unwrap();
    let status = r.status();
    let body: serde_json::Value = r.json().await.unwrap();
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body,
        serde_json::json!({"order_id": "AB-1042", "qty": 2, "channel": "partner", "status": "received"})
    );
    // The route whose credential is not set answers 503, not 401.
    let r = http
        .post(format!("{base}/hooks/records/lookup"))
        .bearer_auth(secret)
        .json(&serde_json::json!({"record_id": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 503);
}
