//! `noetl serve` as a container service: SIGTERM drains, within a cap.
//!
//! Spawns the real binary (its own process, so the signal reaches nothing
//! else), sends SIGTERM and checks the exit.  Cloud Run / Kubernetes send
//! SIGTERM and kill the process a few seconds later.

#![cfg(unix)]

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::json;

fn playbook(seconds: u32, marker: &std::path::Path) -> String {
    let marker = marker.display();
    format!(
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: nap
  expose:
    mcp:
      tool: nap
      description: Sleeps, then answers.
      input_schema: {{ type: object, properties: {{}} }}
workflow:
  - step: start
    next: [ {{ step: work }} ]
  - step: work
    tool: {{ kind: shell, cmds: [ "touch '{marker}'", "sleep {seconds}", "echo finished" ] }}
"#
    )
}

struct Serve {
    child: Child,
    base: String,
    stderr: std::thread::JoinHandle<String>,
    marker: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

async fn start(sleep_secs: u32, grace_secs: u32) -> Serve {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("started");
    std::fs::write(dir.path().join("nap.yaml"), playbook(sleep_secs, &marker)).unwrap();
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let mut child = Command::new(env!("CARGO_BIN_EXE_noetl"))
        .args(["serve", "--playbooks"])
        .arg(dir.path())
        .args(["--listen", &format!("127.0.0.1:{port}")])
        .args(["--shutdown-grace", &grace_secs.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn noetl serve");
    let mut pipe = child.stderr.take().unwrap();
    let stderr = std::thread::spawn(move || {
        let mut out = String::new();
        let _ = pipe.read_to_string(&mut out);
        out
    });
    let base = format!("http://127.0.0.1:{port}");
    let started = Instant::now();
    loop {
        if reqwest::get(format!("{base}/healthz")).await.is_ok() {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(30), "noetl serve did not start");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Serve {
        child,
        base,
        stderr,
        marker,
        _dir: dir,
    }
}

fn sigterm(child: &Child) {
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(child.id() as i32),
        nix::sys::signal::Signal::SIGTERM,
    )
    .expect("send SIGTERM");
}

/// Wait until the playbook's first command ran, i.e. the request is in flight.
async fn wait_running(s: &Serve) {
    let started = Instant::now();
    while !s.marker.exists() {
        assert!(started.elapsed() < Duration::from_secs(30), "the run never started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_exit(child: &mut Child, within: Duration) -> std::process::ExitStatus {
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if started.elapsed() > within {
            let _ = child.kill();
            panic!("noetl serve still running {within:?} after SIGTERM");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn call(base: &str) -> reqwest::Result<serde_json::Value> {
    reqwest::Client::new()
        .post(format!("{base}/mcp"))
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"name": "nap", "arguments": {}}}))
        .send()
        .await?
        .json()
        .await
}

/// SIGTERM with a request in flight: the request is answered, the process
/// exits 0 once it is, and the shutdown is logged (the subscriber is
/// installed).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigterm_lets_an_in_flight_request_finish_then_exits() {
    let mut s = start(2, 20).await;
    let base = s.base.clone();
    let request = tokio::spawn(async move { call(&base).await });
    wait_running(&s).await;
    let signalled = Instant::now();
    sigterm(&s.child);

    let reply = request.await.unwrap().expect("the in-flight request is answered");
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    // The shell step's result: the last command's `{exit_code, stdout,
    // stderr}` object (noetl/cli#133).
    assert_eq!(reply["result"]["structuredContent"]["stdout"], "finished\n", "{reply}");
    let status = wait_exit(&mut s.child, Duration::from_secs(10)).await;
    assert!(status.success(), "{status:?}");
    assert!(signalled.elapsed() < Duration::from_secs(10));
    let log = s.stderr.join().unwrap();
    assert!(
        log.contains("shutdown requested"),
        "no shutdown log line in stderr:\n{log}"
    );
}

/// SIGTERM with a request that outlives the grace: the process exits at the
/// cap (grace + a moment), not when the request would have finished.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigterm_exits_at_the_cap_when_a_request_outlives_the_grace() {
    let mut s = start(15, 1).await;
    let base = s.base.clone();
    let request = tokio::spawn(async move { call(&base).await });
    wait_running(&s).await;
    let signalled = Instant::now();
    sigterm(&s.child);
    let status = wait_exit(&mut s.child, Duration::from_secs(8)).await;
    assert!(status.success(), "{status:?}");
    assert!(
        signalled.elapsed() < Duration::from_secs(6),
        "{:?}",
        signalled.elapsed()
    );
    let log = s.stderr.join().unwrap();
    assert!(log.contains("shutdown grace elapsed"), "{log}");
    request.abort();
}
