//! `noetl serve` service-mode flags against the real binary: `PORT` binds all
//! interfaces and so still demands a bearer token for `/mcp`.

#![cfg(unix)]

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const ECHO: &str = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: echo
  expose:
    mcp:
      tool: echo
      description: Echo.
      input_schema: { type: object, properties: {} }
workflow:
  - step: start
    tool: { kind: shell, cmds: [ "echo hi" ] }
"#;

/// Kills the server when the test ends, also when an assert fails first.
struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[test]
fn port_without_a_token_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("echo.yaml"), ECHO).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_noetl"))
        .args(["serve", "--playbooks"])
        .arg(dir.path())
        .env("PORT", free_port().to_string())
        .stdin(Stdio::null())
        .output()
        .expect("run noetl serve");
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("refusing to listen on 0.0.0.0:"), "{err}");
    assert!(
        err.contains("PORT environment variable"),
        "the error names where the address came from: {err}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn port_binds_all_interfaces_and_mcp_still_needs_the_token() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("echo.yaml"), ECHO).unwrap();
    let token = dir.path().join("token");
    std::fs::write(&token, "service-mode-token-0123456789").unwrap();
    let port = free_port();
    let _child = KillOnDrop(
        Command::new(env!("CARGO_BIN_EXE_noetl"))
            .args(["serve", "--strict", "--no-rescan", "--playbooks"])
            .arg(dir.path())
            .arg("--token-file")
            .arg(&token)
            .env("PORT", port.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn noetl serve"),
    );
    let base = format!("http://127.0.0.1:{port}");
    let started = Instant::now();
    let ready = loop {
        if let Ok(r) = reqwest::get(format!("{base}/readyz")).await {
            break r;
        }
        assert!(started.elapsed() < Duration::from_secs(30), "noetl serve did not start");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(ready.status(), 200);
    let mcp = reqwest::Client::new()
        .post(format!("{base}/mcp"))
        .json(&serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
        .send()
        .await
        .unwrap();
    assert_eq!(mcp.status(), 401);
}

#[test]
fn a_bad_port_is_named_and_ignored_under_listen() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("echo.yaml"), ECHO).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_noetl"))
        .args(["serve", "--playbooks"])
        .arg(dir.path())
        .env("PORT", "abc")
        .stdin(Stdio::null())
        .output()
        .expect("run noetl serve");
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("PORT") && err.contains("abc"), "{err}");
    // An explicit --listen ignores PORT entirely: the bind error, not PORT.
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_noetl"))
        .args(["serve", "--playbooks"])
        .arg(dir.path())
        .args(["--listen", &taken.local_addr().unwrap().to_string()])
        .env("PORT", "abc")
        .stdin(Stdio::null())
        .output()
        .expect("run noetl serve");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && err.contains("bind") && !err.contains("PORT"),
        "{err}"
    );
}
