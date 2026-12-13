//! Bundles served by `noetl serve --bundle` / `--plugins-dir`: the catalog
//! lists their exposed playbooks at their virtual paths, a runner made for
//! such a path reads from the mounted bundle, and the real server answers
//! an MCP call from a bundle it loaded at startup.

#![cfg(unix)]

use noetl::bundle::{self, compile::compile, compile::CompileOptions};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const TOOL: &str = r#"apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: greet
  expose:
    mcp:
      tool: greet
      description: Greets.
      input_schema: { type: object, properties: {} }
workflow:
  - step: start
    tool:
      kind: playbook
      path: lib/word.yaml
      return_result: true
"#;

const CHILD: &str = r#"apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: word
workflow:
  - step: start
    tool: { kind: shell, cmds: [ "echo from-the-bundle" ] }
"#;

fn bundle_at(out: &Path) {
    let src = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(src.path().join("lib")).unwrap();
    std::fs::write(src.path().join("greet.yaml"), TOOL).unwrap();
    std::fs::write(src.path().join("lib/word.yaml"), CHILD).unwrap();
    let c = compile(&CompileOptions {
        input: src.path().join("greet.yaml"),
        ..Default::default()
    })
    .unwrap();
    std::fs::write(out, c.bytes).unwrap();
    // The sources are gone: everything below runs from the bundle.
}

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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugins_dir_bundles_are_cataloged_and_run_from_memory() {
    let plugins = tempfile::tempdir().unwrap();
    bundle_at(&plugins.path().join("greet.noetl"));
    std::fs::write(plugins.path().join("notes.txt"), "ignored").unwrap();
    let empty = tempfile::tempdir().unwrap();

    let mounted = bundle::mount_all(&[], Some(plugins.path())).unwrap();
    assert_eq!(mounted.len(), 1);
    // Mounting the same file again returns the registered bundle.
    let again = bundle::mount(&plugins.path().join("greet.noetl"), true).unwrap();
    assert!(std::sync::Arc::ptr_eq(&mounted[0], &again));

    let cat = noetl::serve::scan(empty.path());
    assert!(cat.problems.is_empty(), "{:?}", cat.problems);
    let e = cat
        .playbooks
        .iter()
        .find(|p| p.mcp.as_ref().is_some_and(|m| m.tool == "greet"))
        .expect("bundled tool is served");
    assert_eq!(e.path, "greet");
    assert!(e.file.ends_with("greet.noetl/greet.yaml"), "{}", e.file.display());
    assert!(bundle::mounted_for(&e.file).is_some());
    // Whole components only: a sibling name is not under the bundle.
    let sibling = plugins.path().join("greet.noetl2/greet.yaml");
    assert!(bundle::mounted_for(&sibling).is_none());
    // A symlink to a registered bundle is the same bundle, not a second read.
    let link = empty.path().join("link.noetl");
    std::os::unix::fs::symlink(plugins.path().join("greet.noetl"), &link).unwrap();
    assert!(std::sync::Arc::ptr_eq(
        &mounted[0],
        &bundle::mount(&link, false).unwrap()
    ));

    let _scrub = noetl_executor::secret_scrubber::test_lock();
    let out = noetl::PlaybookRunner::new(e.file.clone())
        .with_quiet(true)
        .run()
        .expect("runs");
    let text = format!("{:?}", out);
    assert!(text.contains("from-the-bundle"), "{text}");
}

#[test]
fn an_invalid_bundle_fails_startup() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("bad.noetl"), b"not a bundle").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_noetl"))
        .args(["serve", "--check", "--offline", "--playbooks"])
        .arg(dir.path())
        .arg("--plugins-dir")
        .arg(dir.path())
        .stdin(Stdio::null())
        .output()
        .expect("run noetl serve");
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("bad.noetl"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serve_bundle_answers_mcp_from_the_bundle() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("greet.noetl");
    bundle_at(&file);
    let empty = tempfile::tempdir().unwrap();
    let port = free_port();
    let _child = KillOnDrop(
        Command::new(env!("CARGO_BIN_EXE_noetl"))
            .args(["serve", "--strict", "--no-rescan", "--playbooks"])
            .arg(empty.path())
            .arg("--bundle")
            .arg(&file)
            .args(["--listen", &format!("127.0.0.1:{port}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn noetl serve"),
    );
    let base = format!("http://127.0.0.1:{port}");
    let started = Instant::now();
    loop {
        if let Ok(r) = reqwest::get(format!("{base}/readyz")).await {
            assert_eq!(r.status(), 200);
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(30), "noetl serve did not start");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let reply: serde_json::Value = reqwest::Client::new()
        .post(format!("{base}/mcp"))
        .json(&serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                                  "params": {"name": "greet", "arguments": {}}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    // The tool's result is the shell step's `{exit_code, stdout, stderr}`
    // object, as on the worker (noetl/cli#133).
    let shell = &reply["result"]["structuredContent"];
    assert_eq!(shell["exit_code"], 0, "{reply}");
    assert_eq!(shell["stdout"], "from-the-bundle\n", "{reply}");
}

/// `--check` preflights a bundle member from the copy the bundle carries
/// (its sources are gone) and names the bundle when a loose playbook already
/// serves the same tool.
#[test]
fn check_validates_bundle_members_and_names_the_bundle_in_problems() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("greet.noetl");
    bundle_at(&file);
    let empty = tempfile::tempdir().unwrap();
    let check = |playbooks: &Path| {
        Command::new(env!("CARGO_BIN_EXE_noetl"))
            .args(["serve", "--check", "--offline", "--playbooks"])
            .arg(playbooks)
            .arg("--bundle")
            .arg(&file)
            .stdin(Stdio::null())
            .output()
            .expect("run noetl serve --check")
    };
    let out = check(empty.path());
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{all}");
    assert!(all.contains("greet"), "{all}");

    let loose = tempfile::tempdir().unwrap();
    std::fs::write(
        loose.path().join("greet.yaml"),
        TOOL.replace("lib/word.yaml", "word.yaml"),
    )
    .unwrap();
    std::fs::write(loose.path().join("word.yaml"), CHILD).unwrap();
    let out = check(loose.path());
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!out.status.success(), "{all}");
    assert!(all.contains("greet.noetl#src/greet.yaml"), "{all}");
}

/// Two versions of one bundle in `--plugins-dir`: only the newer is served,
/// and a `plugin://` reference resolves to the served copy even when the
/// plugin home holds a newer matching version.
#[test]
fn plugins_dir_serves_one_version_and_plugin_refs_follow_it() {
    let dir = tempfile::tempdir().unwrap();
    let src = tempfile::tempdir().unwrap();
    let make = |version: &str, out: &Path| {
        std::fs::write(
            src.path().join("g.yaml"),
            format!(
                "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: gv\n  version: {version}\n  expose:\n    mcp:\n      tool: gv\n      description: v\n      input_schema: {{ type: object, properties: {{}} }}\nworkflow:\n  - step: start\n    tool: {{ kind: shell, cmds: [ \"echo gv-{version}\" ] }}\n"
            ),
        )
        .unwrap();
        let c = compile(&CompileOptions {
            input: src.path().join("g.yaml"),
            ..Default::default()
        })
        .unwrap();
        std::fs::write(out, c.bytes).unwrap();
    };
    make("1.1.0", &dir.path().join("a.noetl"));
    make("1.0.0", &dir.path().join("b.noetl"));
    // As `noetl serve --plugins-dir` does.
    bundle::plugin::add_search_dir(dir.path());
    let served = bundle::mount_all(&[], Some(dir.path())).unwrap();
    assert_eq!(served.len(), 1);
    assert_eq!(served[0].bundle.manifest.version, "1.1.0");
    let empty = tempfile::tempdir().unwrap();
    let cat = noetl::serve::scan(empty.path());
    let gv = |p: &&noetl::serve::Exposed| p.mcp.as_ref().is_some_and(|m| m.tool == "gv");
    assert_eq!(cat.playbooks.iter().filter(gv).count(), 1, "{:?}", cat.problems);
    assert!(
        !cat.problems.iter().any(|p| p.source.contains("gv")),
        "{:?}",
        cat.problems
    );
    let home = tempfile::tempdir().unwrap();
    make("1.5.0", &home.path().join("newer.noetl"));
    std::env::set_var("NOETL_PLUGIN_PATH", home.path());
    // A narrower range the served copy does not match pins 1.0.0 first...
    let narrow = bundle::plugin::parse("plugin://gv@~1.0").unwrap().unwrap();
    assert_eq!(
        bundle::plugin::resolve(&narrow).unwrap().bundle.manifest.version,
        "1.0.0"
    );
    // ...and `^1` still follows the served 1.1.0.
    let r = bundle::plugin::parse("plugin://gv@^1").unwrap().unwrap();
    let m = bundle::plugin::resolve(&r).unwrap();
    std::env::remove_var("NOETL_PLUGIN_PATH");
    assert!(std::sync::Arc::ptr_eq(&m, &served[0]));
}
