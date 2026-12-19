//! The local runtime refuses a playbook whose steps use a tool kind it cannot
//! run, before any step runs. Before this, such steps were skipped with a
//! stderr note and the run ended `ok` (noetl/ai-meta#539 build plan item 2).

use noetl::PlaybookRunner;

fn write(name: &str, body: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("noetl-unsupported-{}-{}", name, std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("p.yaml");
    std::fs::write(&path, body).unwrap();
    (dir, path)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_step_fails_before_anything_runs() {
    let (dir, path) = write(
        "mcp",
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: calls_mcp }
workflow:
  - step: start
    next: [ { step: touch } ]
  - step: touch
    tool: { kind: shell, cmds: [ "touch {{ workload.marker }}" ] }
    next: [ { step: read } ]
  - step: read
    tool: { kind: mcp, server: mcp/noetl-cluster, tool: graph.node }
    next: [ { step: also } ]
  - step: also
    tool: { kind: container, image: busybox }
"#,
    );
    let marker = dir.join("ran");
    let vars = [("marker".to_string(), marker.display().to_string())]
        .into_iter()
        .collect();
    let scrub_lock = noetl_executor::secret_scrubber::test_lock();
    let err = PlaybookRunner::new(path)
        .with_variables(vars)
        .with_quiet(true)
        .run()
        .unwrap_err();
    drop(scrub_lock);
    let msg = format!("{err:#}");
    assert!(
        msg.contains("step `read`: kind `mcp` with catalog server `mcp/noetl-cluster`"),
        "a catalog MCP reference is cluster-only: {msg}"
    );
    assert!(
        msg.contains("step `also`: kind `container`"),
        "every offending step is listed: {msg}"
    );
    assert!(msg.contains("--runtime distributed"), "{msg}");
    assert!(
        !marker.exists(),
        "refused at load: the shell step before it must not have run"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_miscased_kind_is_unsupported_not_skipped() {
    let (dir, path) = write(
        "case",
        "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: { name: c }\nworkflow:\n  - step: s\n    tool: { kind: Shell, cmds: [ 'true' ] }\n",
    );
    let scrub_lock = noetl_executor::secret_scrubber::test_lock();
    let msg = format!("{:#}", PlaybookRunner::new(path).with_quiet(true).run().unwrap_err());
    drop(scrub_lock);
    assert!(msg.contains("kind `Shell`"), "{msg}");
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn noop_runs_with_the_worker_semantics() {
    // Review r12 #2: like noetl-tools `NoopTool`, the result is the rendered
    // `result`, else `{status: "ok", message: <rendered message or "noop">}`.
    let (dir, path) = write(
        "noop",
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: with_noop }
workload: { who: world, n: "3" }
workflow:
  - step: start
    tool: { kind: noop }
    next: [ { step: greet } ]
  - step: greet
    tool: { kind: noop, message: "hello {{ workload.who }}" }
    next: [ { step: explicit } ]
  - step: explicit
    tool: { kind: noop, message: ignored, result: { ready: true, n: "{{ workload.n }}" } }
    next: [ { step: say } ]
  - step: say
    tool: { kind: shell, cmds: [ "echo {{ greet.message }} {{ explicit.ready }} {{ start.status }}" ] }
    next: [ { step: end } ]
  - step: end
    tool: { kind: noop }
"#,
    );
    let scrub_lock = noetl_executor::secret_scrubber::test_lock();
    let outcome = PlaybookRunner::new(path)
        .with_quiet(true)
        .run()
        .expect("noop steps run");
    drop(scrub_lock);
    assert_eq!(outcome.status, "ok");
    let json = |s: &str| serde_json::from_str::<serde_json::Value>(&outcome.step_results[s]).unwrap();
    assert_eq!(json("start"), serde_json::json!({"status": "ok", "message": "noop"}));
    assert_eq!(
        json("greet"),
        serde_json::json!({"status": "ok", "message": "hello world"})
    );
    assert_eq!(json("explicit"), serde_json::json!({"ready": true, "n": 3}));
    // A shell step's result is the worker's `{exit_code, stdout, stderr}`,
    // stdout untrimmed (noetl/cli#133).
    // A boolean prints like the server's minijinja renderer (noetl/cli#130).
    assert_eq!(json("say")["stdout"], "hello world True ok\n");
    assert_eq!(outcome.executed_steps, ["start", "greet", "explicit", "say", "end"]);
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unsupported_kind_in_a_sub_playbook_fails_the_parent() {
    let dir = std::env::temp_dir().join(format!("noetl-unsupported-sub-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("child.yaml"),
        "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: { name: child }\nworkflow:\n  - step: s\n    tool: { kind: snowflake, command: 'select 1' }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("parent.yaml"),
        "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: { name: parent }\nworkflow:\n  - step: call\n    tool: { kind: playbook, path: child.yaml }\n",
    )
    .unwrap();
    let scrub_lock = noetl_executor::secret_scrubber::test_lock();
    let msg = format!(
        "{:#}",
        PlaybookRunner::new(dir.join("parent.yaml"))
            .with_quiet(true)
            .run()
            .unwrap_err()
    );
    drop(scrub_lock);
    assert!(msg.contains("kind `snowflake`"), "{msg}");
    std::fs::remove_dir_all(&dir).ok();
}

/// `kind: workbook` is resolved like the core does (review r7 #1): a reference
/// to an action that does not exist is the core's own error, not "a kind the
/// local runtime cannot run", also from a sub-playbook.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_workbook_action_in_a_sub_playbook_is_the_core_error() {
    let dir = std::env::temp_dir().join(format!("noetl-unsupported-wb-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("child.yaml"),
        "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: { name: child }\nworkflow:\n  - step: s\n    tool: { kind: workbook, name: t }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("parent.yaml"),
        "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: { name: parent }\nworkflow:\n  - step: call\n    tool: { kind: playbook, path: child.yaml }\n",
    )
    .unwrap();
    let scrub_lock = noetl_executor::secret_scrubber::test_lock();
    let msg = format!(
        "{:#}",
        PlaybookRunner::new(dir.join("parent.yaml"))
            .with_quiet(true)
            .run()
            .unwrap_err()
    );
    drop(scrub_lock);
    assert!(
        msg.contains("Step 's': workbook action 't' not found in playbook.workbook[]"),
        "{msg}"
    );
    assert!(!msg.contains("kind `workbook`"), "{msg}");
    std::fs::remove_dir_all(&dir).ok();
}
