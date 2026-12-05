//! Local runtime vs the shared core, review r7 of noetl/cli#127: workbook
//! references, custom-tagged tool keys, duplicate transitions and unknown keys
//! in nested local configs. `noetl run --runtime local` and `noetl dsl
//! validate --runtime local` must agree with each other and with the core.

use std::path::Path;
use std::process::{Command, Output};

use noetl::dsl::LocalStepTool;
use noetl_executor::playbook::Tool;

const HEAD: &str = "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: {name: core_parity_r7}\n";

fn noetl(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_noetl"))
        .args(args)
        .env("HOME", home)
        .env("NOETL_LOCAL_DIR", home.join("local"))
        .env_remove("NOETL_LOCAL_STRICT")
        .output()
        .expect("noetl binary runs")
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
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    (o.status.success(), text)
}

/// r7 #1: a step `tool: {kind: workbook, name: <action>}` runs the action's
/// tool locally, as on the server (the core resolves it before validation).
#[test]
fn a_workbook_reference_runs_the_actions_shell_tool() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let body = format!(
        "workbook:\n  - name: touch_it\n    tool: {{kind: shell, command: \"touch '{}'\"}}\n\
         workflow:\n  - step: start\n    tool: {{kind: workbook, name: touch_it}}\n    next: end\n  \
         - step: end\n    tool: {{kind: noop}}\n",
        d.join("WB").display()
    );
    noetl_orchestrate_core::parse::parse_playbook(&format!("{HEAD}{body}")).expect("core accepts it");
    let pb = write(d, "workbook", &body);

    let (ok, out) = validate(d, &pb, &["--strict"]);
    assert!(ok, "validate refused a server-valid workbook reference:\n{out}");
    let (ok, err) = run(d, &pb, &[]);
    assert!(ok, "run failed:\n{err}");
    assert!(d.join("WB").exists(), "the workbook action's tool did not run:\n{err}");
}

/// r7 #1: the reference's `args` are merged over the action's own exactly as
/// the core merges them (reference wins key by key).
#[test]
fn workbook_reference_args_merge_like_the_core() {
    let yaml = format!(
        "{HEAD}workbook:\n  - name: calc\n    tool: {{kind: rhai, code: 'a + b', args: {{a: base_a, b: base_b}}}}\n\
         workflow:\n  - step: start\n    tool: {{kind: workbook, name: calc, args: {{b: over_b, c: over_c}}}}\n"
    );
    let core = noetl_orchestrate_core::parse::parse_playbook(&yaml).expect("core accepts it");
    let noetl_orchestrate_core::playbook::ToolDefinition::Single(spec) = &core.workflow[0].tool else {
        panic!("single tool")
    };
    let core_args = spec.args.clone().expect("merged args");

    let local = noetl::dsl::load_local(&yaml).expect("loads");
    let Some(LocalStepTool::Single {
        tool: Tool::Rhai { args, .. },
        ..
    }) = local.tools.get("start")
    else {
        panic!("start runs the action's rhai tool: {:?}", local.tools.get("start"))
    };
    let local_args = serde_json::to_value(args).unwrap();
    assert_eq!(local_args, core_args);
    assert_eq!(local_args["b"], "over_b");
    assert_eq!(local_args["a"], "base_a");
}

/// r7 #1: an unknown action (or no `name`) is the core's own error, from both
/// `run` and `dsl validate`, not "a kind the local runtime cannot run".
#[test]
fn a_missing_workbook_action_is_the_core_error() {
    for (name, reference) in [
        ("missing-action", "{kind: workbook, name: nope}"),
        ("missing-name", "{kind: workbook}"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let body = format!(
            "workbook:\n  - name: other\n    tool: {{kind: noop}}\nworkflow:\n  - step: start\n    tool: {reference}\n"
        );
        let core = noetl_orchestrate_core::parse::parse_playbook(&format!("{HEAD}{body}"))
            .expect_err("core refuses it")
            .to_string();
        let pb = write(d, name, &body);
        let (ok, err) = run(d, &pb, &[]);
        assert!(!ok, "{name}");
        assert!(err.contains(&core), "{name}: run does not give the core error {core:?}:\n{err}");
        assert!(!err.contains("kind `workbook`"), "{name}:\n{err}");
        let (ok, out) = validate(d, &pb, &[]);
        assert!(!ok, "{name}");
        assert!(out.contains(&core), "{name}: validate does not give the core error {core:?}:\n{out}");
    }
}
