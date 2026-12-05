//! Local runtime vs the shared core, review r6 of noetl/cli#127: tagged
//! canonical keys, `next` shapes, executor step references and unimplemented
//! executor controls. `noetl run --runtime local` and `noetl dsl validate
//! --runtime local` must agree with each other and with the core.

use std::path::Path;
use std::process::{Command, Output};

const HEAD: &str = "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: {name: core_parity_r6}\n";

fn noetl(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_noetl"))
        .args(args)
        .env("HOME", home)
        .env("NOETL_LOCAL_DIR", home.join("local"))
        .env_remove("NOETL_LOCAL_STRICT")
        .output()
        .expect("noetl binary runs")
}

/// A shell tool that leaves `<dir>/<marker>`.
fn touch(dir: &Path, marker: &str) -> String {
    format!(
        "    tool: {{kind: shell, command: \"touch '{}'\"}}\n",
        dir.join(marker).display()
    )
}

fn write(dir: &Path, name: &str, body: &str) -> String {
    let pb = dir.join(format!("{name}.yaml"));
    std::fs::write(&pb, format!("{HEAD}{body}")).unwrap();
    pb.display().to_string()
}

fn run(d: &Path, pb: &str, extra: &[&str]) -> (bool, String) {
    let mut args = vec!["run", "-r", "local"];
    args.extend_from_slice(extra);
    args.push(pb);
    let o = noetl(d, &args);
    (o.status.success(), String::from_utf8_lossy(&o.stderr).into_owned())
}

fn validate(d: &Path, pb: &str, extra: &[&str]) -> (bool, String) {
    let mut args = vec!["dsl", "validate", "--runtime", "local"];
    args.extend_from_slice(extra);
    args.push(pb);
    let o = noetl(d, &args);
    (o.status.success(), String::from_utf8_lossy(&o.stdout).into_owned())
}

/// r6 #1: the core reads a custom-tagged `workflow` / `step` key as the field,
/// so the local runtime must run that step's tool (before, it ran nothing and
/// reported success).
#[test]
fn custom_tagged_workflow_and_step_keys_run_their_tools() {
    for (name, wf, step) in [
        ("tagged-workflow", "!custom workflow", "step"),
        ("tagged-step", "workflow", "!custom step"),
        ("tagged-both", "!custom workflow", "!custom step"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let body = format!(
            "{wf}:\n  - {step}: start\n{}    next: end\n  - {step}: end\n{}",
            touch(d, "START"),
            touch(d, "END")
        );
        let pb = write(d, name, &body);

        let core = noetl_orchestrate_core::parse::parse_playbook(&format!("{HEAD}{body}")).expect("core accepts it");
        assert_eq!(core.workflow[0].step, "start", "{name}");

        let (ok, err) = run(d, &pb, &[]);
        assert!(ok, "{name}: run failed:\n{err}");
        assert!(d.join("START").exists(), "{name}: start's tool did not run:\n{err}");
        assert!(d.join("END").exists(), "{name}: end's tool did not run:\n{err}");

        let (ok, out) = validate(d, &pb, &[]);
        assert!(ok, "{name}: validate refused it:\n{out}");

        let local = noetl::dsl::load_local(&format!("{HEAD}{body}")).expect("loads");
        assert!(
            local.tools.contains_key("start") && local.tools.contains_key("end"),
            "{name}"
        );
    }
}
