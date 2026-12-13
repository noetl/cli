//! `noetl run x.noetl`: a bundle runs like its YAML, sub-playbooks come from
//! the bundle, and a playbook it does not carry is refused.

use noetl::bundle::{compile::compile, compile::CompileOptions, Mounted};
use noetl::PlaybookRunner;
use std::collections::BTreeMap;
use std::path::Path;

const PARENT: &str = r#"apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: parent
workflow:
  - step: start
    next:
      - step: call
  - step: call
    tool:
      kind: playbook
      path: lib/child.yaml
      input:
        word: hi
      return_result: true
    vars:
      n: "{{ result.n }}"
    next:
      - step: use
  - step: use
    tool:
      kind: shell
      cmds:
        - echo "n={{ vars.n }}"
"#;

const CHILD: &str = r#"apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: child
workflow:
  - step: start
    tool:
      kind: noop
      result:
        word: "{{ workload.word }}"
        n: 3
"#;

/// The `use` step's stdout: a shell step's result is the worker's
/// `{"exit_code", "stdout", "stderr"}` object, stdout untrimmed (noetl/cli#133).
fn stdout_of(result: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(result).expect("a shell result is JSON");
    assert_eq!(v["exit_code"], 0, "{result}");
    v["stdout"].as_str().expect("stdout is a string").to_string()
}

fn tree() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("lib")).unwrap();
    std::fs::write(dir.path().join("main.yaml"), PARENT).unwrap();
    std::fs::write(dir.path().join("lib/child.yaml"), CHILD).unwrap();
    dir
}

fn compile_to(src: &Path, out: &Path) {
    let c = compile(&CompileOptions {
        input: src.join("main.yaml"),
        ..Default::default()
    })
    .unwrap();
    std::fs::write(out, c.bytes).unwrap();
}

fn run(path: std::path::PathBuf, bundle: Option<std::sync::Arc<Mounted>>) -> noetl::RunOutcome {
    let _scrub = noetl_executor::secret_scrubber::test_lock();
    PlaybookRunner::new(path)
        .with_bundle(bundle)
        .with_quiet(true)
        .run()
        .expect("runs")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bundle_runs_like_its_yaml_from_memory() {
    let src = tree();
    let out = tempfile::tempdir().unwrap();
    let file = out.path().join("app.noetl");
    compile_to(src.path(), &file);

    let yaml = run(src.path().join("main.yaml"), None);
    let mounted = Mounted::open(&file).unwrap();
    let entry = mounted.select(None).unwrap();
    assert_eq!(entry, "src/main.yaml");
    let path = mounted.path_of(&entry);
    // Nothing is extracted: the virtual paths do not exist on disk.
    assert!(!path.exists());
    assert!(!out.path().join("lib").exists());
    let bundled = run(path, Some(mounted));

    assert_eq!(yaml.status, "ok");
    assert_eq!(bundled.status, yaml.status);
    assert_eq!(bundled.executed_steps, yaml.executed_steps);
    assert_eq!(bundled.step_results, yaml.step_results);
    assert_eq!(stdout_of(&bundled.step_results["use"]), "n=3\n");
    // Compiled into the source tree itself, then the sources are broken on
    // disk: the bundle still runs what was compiled.
    let inside = src.path().join("app.noetl");
    compile_to(src.path(), &inside);
    std::fs::write(src.path().join("lib/child.yaml"), "not: a playbook\n").unwrap();
    std::fs::write(src.path().join("main.yaml"), "not: a playbook\n").unwrap();
    let m = Mounted::open(&inside).unwrap();
    let again = run(m.path_of("src/main.yaml"), Some(m));
    assert_eq!(again.step_results, yaml.step_results);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_selector_picks_a_member_by_path_or_name() {
    let src = tree();
    let out = tempfile::tempdir().unwrap();
    let file = out.path().join("app.noetl");
    compile_to(src.path(), &file);
    let m = Mounted::open(&file).unwrap();
    assert_eq!(m.select(Some("child")).unwrap(), "src/lib/child.yaml");
    assert_eq!(m.select(Some("lib/child.yaml")).unwrap(), "src/lib/child.yaml");
    assert_eq!(m.select(Some("src/lib/child.yaml")).unwrap(), "src/lib/child.yaml");
    assert!(m.select(Some("nope")).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_playbook_outside_the_bundle_is_refused() {
    let src = tree();
    let out = tempfile::tempdir().unwrap();
    let file = out.path().join("app.noetl");
    compile_to(src.path(), &file);
    // A real playbook next to the bundle, at a path the bundle does not carry.
    std::fs::write(out.path().join("other.yaml"), PARENT).unwrap();
    let m = Mounted::open(&file).unwrap();
    let _scrub = noetl_executor::secret_scrubber::test_lock();
    let err = PlaybookRunner::new(out.path().join("other.yaml"))
        .with_bundle(Some(m))
        .with_quiet(true)
        .run()
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("a bundle runs only the playbooks it carries"),
        "{err:#}"
    );
}

#[cfg(unix)]
#[test]
fn noetl_run_takes_a_bundle_and_a_selector() {
    let src = tree();
    let out = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let file = out.path().join("app.noetl");
    compile_to(src.path(), &file);
    let run = |reference: &str| {
        std::process::Command::new(env!("CARGO_BIN_EXE_noetl"))
            .args(["run", reference, "--runtime", "local", "--json"])
            .current_dir(out.path())
            .env("HOME", home.path())
            .output()
            .unwrap()
    };
    let o = run("app.noetl");
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["status"], "ok");
    assert_eq!(stdout_of(v["step_results"]["use"].as_str().unwrap()), "n=3\n");

    let o = run("app.noetl#child");
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["status"], "ok");

    let o = run("app.noetl#missing");
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("has no playbook `missing`"));

    // A tampered bundle never runs.
    let mut bytes = std::fs::read(&file).unwrap();
    let at = bytes.windows(4).position(|w| w == b"echo").unwrap();
    bytes[at] = b'E';
    std::fs::write(&file, bytes).unwrap();
    let o = run("app.noetl");
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("does not match"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_the_bundle_does_not_carry_is_refused() {
    // Built by hand: compile would refuse it. The parent calls a child that
    // is not in the bundle; the real file next to the bundle is never read.
    let parent = PARENT.to_string();
    let mut files = BTreeMap::new();
    files.insert("src/main.yaml".to_string(), parent.clone().into_bytes());
    let manifest = noetl::bundle::Manifest {
        format: noetl::bundle::FORMAT.into(),
        name: "hand".into(),
        version: "0.1.0".into(),
        entry: "src/main.yaml".into(),
        noetl: noetl::bundle::NoetlVersions {
            min: "9.0.0".into(),
            built_with: "9.0.0".into(),
        },
        playbooks: vec![noetl::bundle::PlaybookEntry {
            path: "src/main.yaml".into(),
            name: "parent".into(),
            digest: format!("sha256:{}", noetl::bundle::sha256_hex(parent.as_bytes())),
            children: vec![],
        }],
        capabilities: Default::default(),
        files: vec![noetl::bundle::FileEntry {
            path: "src/main.yaml".into(),
            sha256: noetl::bundle::sha256_hex(parent.as_bytes()),
            size: parent.len() as u64,
        }],
    };
    let bytes = noetl::bundle::write(&serde_json::to_vec(&manifest).unwrap(), &files).unwrap();
    let out = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(out.path().join("lib")).unwrap();
    std::fs::write(out.path().join("lib/child.yaml"), CHILD).unwrap();
    let file = out.path().join("hand.noetl");
    std::fs::write(&file, bytes).unwrap();
    let m = Mounted::open(&file).unwrap();
    let _scrub = noetl_executor::secret_scrubber::test_lock();
    let outcome = PlaybookRunner::new(m.path_of("src/main.yaml"))
        .with_bundle(Some(m))
        .with_quiet(true)
        .run();
    let text = match outcome {
        Ok(o) => format!("{:?}", o.step_results),
        Err(e) => format!("{e:#}"),
    };
    assert!(
        text.contains("`src/lib/child.yaml` is not a playbook in the bundle"),
        "{text}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dot_dot_inside_the_root_resolves_the_same() {
    let src = tree();
    std::fs::write(
        src.path().join("main.yaml"),
        PARENT.replace("path: lib/child.yaml", "path: lib/../lib/child.yaml"),
    )
    .unwrap();
    let out = tempfile::tempdir().unwrap();
    let file = out.path().join("app.noetl");
    compile_to(src.path(), &file);
    let m = Mounted::open(&file).unwrap();
    let o = run(m.path_of("src/main.yaml"), Some(m));
    assert_eq!(stdout_of(&o.step_results["use"]), "n=3\n");
}

#[cfg(unix)]
#[test]
fn a_relative_bundle_path_and_the_distributed_runtime() {
    let src = tree();
    let out = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(out.path().join("dist")).unwrap();
    std::fs::create_dir_all(out.path().join("work")).unwrap();
    compile_to(src.path(), &out.path().join("dist/app.noetl"));
    let run = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_noetl"))
            .args(args)
            .current_dir(out.path().join("work"))
            .env("HOME", home.path())
            .output()
            .unwrap()
    };
    let o = run(&["run", "../dist/app.noetl", "--runtime", "local", "--json"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(stdout_of(v["step_results"]["use"].as_str().unwrap()), "n=3\n");
    let o = run(&["run", "../dist/app.noetl", "--runtime", "distributed"]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("--runtime local"));
}

#[test]
fn references_split_on_the_last_hash_only_after_noetl() {
    use noetl::bundle::split_reference;
    assert_eq!(split_reference("a.noetl"), Some(("a.noetl".into(), None)));
    assert_eq!(split_reference("a.noetl#x"), Some(("a.noetl".into(), Some("x".into()))));
    assert_eq!(split_reference("rel#2/a.noetl"), Some(("rel#2/a.noetl".into(), None)));
    assert_eq!(
        split_reference("rel#2/a.noetl#x"),
        Some(("rel#2/a.noetl".into(), Some("x".into())))
    );
    assert_eq!(split_reference("flow.yaml"), None);
}
