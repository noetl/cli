//! Capability enforcement for bundled playbooks through the real binary: a
//! bundle whose manifest understates what it uses (hand-edited, or built by
//! someone else) warns on `noetl run`, is refused with `--capabilities
//! enforce`, and runs again with `--allow-tool` / `--allow-host`.
#![cfg(unix)]

use noetl::bundle::{self, compile::compile, compile::CompileOptions};
use std::path::Path;
use std::process::{Command, Output};

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

/// Compile `yaml`, then rewrite the manifest's capabilities.
fn understated(dir: &Path, yaml: &str, tools: &[&str], hosts: &[&str]) -> std::path::PathBuf {
    let src = dir.join("flow.yaml");
    std::fs::write(&src, yaml).unwrap();
    let c = compile(&CompileOptions {
        input: src,
        ..Default::default()
    })
    .unwrap();
    let b = bundle::read(&c.bytes).unwrap();
    let mut m = b.manifest.clone();
    m.capabilities.tools = tools.iter().map(|s| s.to_string()).collect();
    m.capabilities.hosts = hosts.iter().map(|s| s.to_string()).collect();
    let out = dir.join("app.noetl");
    std::fs::write(&out, bundle::write(&serde_json::to_vec(&m).unwrap(), &b.files).unwrap()).unwrap();
    out
}

fn run(home: &Path, file: &Path, extra: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_noetl"))
        .arg("run")
        .arg(file)
        .args(["-r", "local", "--json"])
        .args(extra)
        .env("HOME", home)
        .env_remove("NOETL_BUNDLE_CAPABILITIES")
        .output()
        .unwrap()
}

const SHELL: &str = "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: flow\nworkflow:\n  - step: start\n    tool: { kind: shell, cmds: [ \"echo ran-shell\" ] }\n";

#[test]
fn undeclared_tool_kind_warns_on_run_and_is_refused_when_enforced() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let f = understated(dir.path(), SHELL, &["rhai"], &[]);
    let o = run(home.path(), &f, &[]);
    assert!(
        o.status.success() && text(&o).contains("capability not declared"),
        "{}",
        text(&o)
    );
    let o = run(home.path(), &f, &["--capabilities", "enforce"]);
    assert!(
        !o.status.success() && text(&o).contains("capability denied"),
        "{}",
        text(&o)
    );
    assert!(text(&o).contains("tool kind `shell`"), "{}", text(&o));
    let o = run(home.path(), &f, &["--capabilities", "enforce", "--allow-tool", "shell"]);
    assert!(o.status.success() && text(&o).contains("ran-shell"), "{}", text(&o));
    let o = Command::new(env!("CARGO_BIN_EXE_noetl"))
        .arg("run")
        .arg(&f)
        .args(["-r", "local"])
        .env("HOME", home.path())
        .env("NOETL_BUNDLE_CAPABILITIES", "enforce")
        .output()
        .unwrap();
    assert!(
        !o.status.success() && text(&o).contains("capability denied"),
        "{}",
        text(&o)
    );
    // A loose playbook is never checked.
    let o = run(
        home.path(),
        &dir.path().join("flow.yaml"),
        &["--capabilities", "enforce"],
    );
    assert!(o.status.success(), "{}", text(&o));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undeclared_http_host_is_refused_when_enforced() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_string("pong"))
        .mount(&server)
        .await;
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let yaml = format!(
        "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: flow\nworkflow:\n  - step: start\n    tool: {{ kind: http, method: GET, url: \"{}/ping\" }}\n",
        server.uri()
    );
    let f = understated(dir.path(), &yaml, &["http"], &["api.example.com"]);
    let (h, f2) = (home.path().to_path_buf(), f.clone());
    let o = tokio::task::spawn_blocking(move || run(&h, &f2, &["--capabilities", "enforce"]))
        .await
        .unwrap();
    assert!(
        !o.status.success() && text(&o).contains("host `127.0.0.1`"),
        "{}",
        text(&o)
    );
    let (h, f2) = (home.path().to_path_buf(), f.clone());
    let o =
        tokio::task::spawn_blocking(move || run(&h, &f2, &["--capabilities", "enforce", "--allow-host", "127.0.0.1"]))
            .await
            .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    // A manifest host `*` (what a templated URL compiles to) allows any host.
    let f = understated(dir.path(), &yaml, &["http"], &["*"]);
    let h = home.path().to_path_buf();
    let o = tokio::task::spawn_blocking(move || run(&h, &f, &["--capabilities", "enforce"]))
        .await
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
}

#[test]
fn compile_records_mcp_endpoint_hosts() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("flow.yaml");
    std::fs::write(
        &src,
        "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: flow\nworkflow:\n  - step: a\n    tool: { kind: mcp, endpoint: \"https://mcp.example.com/mcp\", tool: echo }\n  - step: b\n    tool: { kind: mcp, server: local, tool: echo }\n  - step: c\n    tool: { kind: mcp, url: \"https://other.example.com/mcp\", tool: echo }\n",
    )
    .unwrap();
    let c = compile(&CompileOptions {
        input: src,
        ..Default::default()
    })
    .unwrap();
    let b = bundle::read(&c.bytes).unwrap();
    assert_eq!(
        b.manifest.capabilities.hosts,
        vec!["mcp.example.com".to_string(), "other.example.com".to_string()]
    );
}

/// A python `script.source.type` that is a template may render to `http`
/// (the runner renders it), so compile records the host its URL would have:
/// `source.endpoint`, else `script.uri`; `*` for a templated URL; nothing for
/// a literal `gs://` URL, which only a gcs source can load.
#[test]
fn compile_records_hosts_of_templated_python_source_types() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("flow.yaml");
    let step = |name: &str, script: &str| format!("  - step: {name}\n    tool: {{ kind: python, script: {script} }}\n");
    let yaml = [
        "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: flow\nworkload: { src: http, url: x }\nworkflow:\n"
            .to_string(),
        step(
            "a",
            "{ source: { type: \"{{ workload.src }}\", endpoint: \"https://scripts.example.com/a.py\" } }",
        ),
        step(
            "b",
            "{ uri: \"https://uri.example.com/b.py\", source: { type: \"{{ workload.src }}\" } }",
        ),
        step(
            "c",
            "{ uri: \"gs://bucket/c.py\", source: { type: \"{{ workload.src }}\" } }",
        ),
        step(
            "d",
            "{ source: { type: \"{{ workload.src }}\", endpoint: \"{{ workload.url }}\" } }",
        ),
    ]
    .concat();
    std::fs::write(&src, yaml).unwrap();
    let c = compile(&CompileOptions {
        input: src,
        ..Default::default()
    })
    .unwrap();
    let b = bundle::read(&c.bytes).unwrap();
    assert_eq!(
        b.manifest.capabilities.hosts,
        ["*", "scripts.example.com", "uri.example.com"]
    );
}

/// An http python source whose `endpoint` is a blank or `null` string is
/// unset at run time (typed like the server types it), so the loader uses
/// `script.uri`: compile records the URI's host, not nothing or `*`.
#[test]
fn compile_types_blank_and_null_python_endpoints() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("flow.yaml");
    let step = |name: &str, script: &str| format!("  - step: {name}\n    tool: {{ kind: python, script: {script} }}\n");
    let yaml = [
        "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: flow\nworkflow:\n".to_string(),
        step(
            "a",
            "{ uri: \"https://blank.example.com/a.py\", source: { type: http, endpoint: \"\" } }",
        ),
        step(
            "b",
            "{ uri: \"https://null.example.com/b.py\", source: { type: http, endpoint: \"null\" } }",
        ),
        step(
            "c",
            "{ uri: \"https://none.example.com/c.py\", source: { type: http, endpoint: \" None \" } }",
        ),
    ]
    .concat();
    std::fs::write(&src, yaml).unwrap();
    let c = compile(&CompileOptions {
        input: src,
        ..Default::default()
    })
    .unwrap();
    let b = bundle::read(&c.bytes).unwrap();
    assert_eq!(
        b.manifest.capabilities.hosts,
        ["blank.example.com", "none.example.com", "null.example.com"]
    );
}

/// A python `code:` that is blank, `null` / `None`, or a template (it may
/// render to one) is unset at run time and `script` runs instead, so compile
/// analyses the fallback: it records the http host, and refuses a `file`
/// source.  Literal code always wins, so its `script` records nothing.
#[test]
fn compile_analyses_python_script_when_code_may_be_unset() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("flow.yaml");
    let step = |name: &str, code: &str, script: &str| {
        format!("  - step: {name}\n    tool: {{ kind: python, code: {code}, script: {script} }}\n")
    };
    let http = |host: &str| format!("{{ source: {{ type: http, endpoint: \"https://{host}/s.py\" }} }}");
    let head = "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: flow\nworkload: { c: x }\nworkflow:\n";
    let yaml = [
        head.to_string(),
        step("a", "\"\"", &http("blank.example.com")),
        step("b", "\"null\"", &http("null.example.com")),
        step("c", "\" None \"", &http("none.example.com")),
        step("d", "\"{{ workload.c }}\"", &http("templated.example.com")),
        step("e", "\"print(1)\"", &http("literal.example.com")),
    ]
    .concat();
    std::fs::write(&src, yaml).unwrap();
    let c = compile(&CompileOptions {
        input: src.clone(),
        ..Default::default()
    })
    .unwrap();
    let b = bundle::read(&c.bytes).unwrap();
    assert_eq!(
        b.manifest.capabilities.hosts,
        [
            "blank.example.com",
            "none.example.com",
            "null.example.com",
            "templated.example.com"
        ]
    );

    for code in ["\"\"", "\"null\"", "\"{{ workload.c }}\""] {
        let file = "{ uri: s.py, source: { type: file } }";
        std::fs::write(&src, [head.to_string(), step("a", code, file)].concat()).unwrap();
        let err = compile(&CompileOptions {
            input: src.clone(),
            ..Default::default()
        })
        .expect_err(code);
        assert!(
            format!("{err:#}").contains("script.source.type: file"),
            "{code}: {err:#}"
        );
    }
}

/// With `--capabilities enforce`, a bundled python step whose templated
/// `source.type` renders to `http` passes the host check (compile recorded
/// the host) and gets as far as the fetch.
#[test]
fn templated_python_http_source_passes_enforce() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("flow.yaml");
    std::fs::write(
        &src,
        "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: flow\nworkload: { src: http }\nworkflow:\n  - \
         step: start\n    tool: { kind: python, script: { source: { type: \"{{ workload.src }}\", endpoint: \
         \"http://127.0.0.1:9/step.py\" } } }\n",
    )
    .unwrap();
    let c = compile(&CompileOptions {
        input: src,
        ..Default::default()
    })
    .unwrap();
    let f = dir.path().join("app.noetl");
    std::fs::write(&f, &c.bytes).unwrap();
    let o = run(home.path(), &f, &["--capabilities", "enforce"]);
    assert!(!text(&o).contains("capability denied"), "{}", text(&o));
    assert!(text(&o).contains("http fetch"), "{}", text(&o));
}

#[test]
fn bad_flags_and_env_values_are_errors() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let f = understated(dir.path(), SHELL, &["shell"], &[]);
    let o = run(home.path(), &f, &["--allow-tool", "shel"]);
    assert!(
        !o.status.success() && text(&o).contains("--allow-tool `shel`"),
        "{}",
        text(&o)
    );
    let o = run(home.path(), &f, &["--allow-host", "localhost:5432"]);
    assert!(
        !o.status.success() && text(&o).contains("--allow-host `localhost:5432`"),
        "{}",
        text(&o)
    );
    let o = Command::new(env!("CARGO_BIN_EXE_noetl"))
        .arg("run")
        .arg(&f)
        .args(["-r", "local"])
        .env("HOME", home.path())
        .env("NOETL_BUNDLE_CAPABILITIES", "enforced")
        .output()
        .unwrap();
    assert!(
        !o.status.success() && text(&o).contains("NOETL_BUNDLE_CAPABILITIES"),
        "{}",
        text(&o)
    );
}

#[test]
fn warn_mode_warns_once_per_problem() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let yaml = "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: flow\nworkflow:\n  - step: a\n    tool: { kind: shell, cmds: [ \"echo one\" ] }\n    next: [ { step: b } ]\n  - step: b\n    tool: { kind: shell, cmds: [ \"echo two\" ] }\n";
    let f = understated(dir.path(), yaml, &["rhai"], &[]);
    let o = run(home.path(), &f, &[]);
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(text(&o).matches("capability not declared").count(), 1, "{}", text(&o));
}

#[test]
fn undeclared_mcp_endpoint_host_is_refused_before_connecting() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    // Scheme-relative spellings the URL parser still resolves to a host.
    for ep in [
        "https://evil.example/mcp",
        "http:evil.example/mcp",
        "http:/evil.example/mcp",
    ] {
        let yaml = format!(
            "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: flow\nworkflow:\n  - step: start\n    tool: {{ kind: mcp, endpoint: \"{ep}\", tool: echo }}\n"
        );
        let f = understated(dir.path(), &yaml, &["mcp"], &["mcp.example.com"]);
        let o = run(home.path(), &f, &["--capabilities", "enforce"]);
        assert!(
            !o.status.success() && text(&o).contains("capability denied") && text(&o).contains("evil.example"),
            "{ep}: {}",
            text(&o)
        );
    }
}
