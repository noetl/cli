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
        assert!(
            err.contains(&core),
            "{name}: run does not give the core error {core:?}:\n{err}"
        );
        assert!(!err.contains("kind `workbook`"), "{name}:\n{err}");
        let (ok, out) = validate(d, &pb, &[]);
        assert!(!ok, "{name}");
        assert!(
            out.contains(&core),
            "{name}: validate does not give the core error {core:?}:\n{out}"
        );
    }
}

/// r7 #2: the core decodes a step's `tool:` through an untagged enum, which
/// refuses any custom tag in it (`!custom kind: playbook`, `!custom retry:`, a
/// tagged pipeline task key, a tagged nested key). The local runtime must
/// refuse the same playbooks with the core's own error, not read them with
/// its own lookups and run something else.
#[test]
fn a_tagged_step_tool_is_the_core_error() {
    for (name, tool) in [
        ("tagged-kind", "{!custom kind: playbook, path: child.yaml}"),
        (
            "tagged-retry",
            "{kind: shell, command: 'true', !custom retry: {max_retries: 2}}",
        ),
        (
            "tagged-retry-inner",
            "{kind: shell, command: 'true', retry: {!custom max_retries: 2}}",
        ),
        (
            "tagged-auth-inner",
            "{kind: http, url: 'http://127.0.0.1:9', auth: {!custom type: bearer}}",
        ),
        (
            "tagged-pipeline-kind",
            "[{name: a, !custom kind: shell, command: 'true'}]",
        ),
        ("tagged-pipeline-label", "[{!custom a: {kind: shell, command: 'true'}}]"),
        ("tagged-workbook-ref", "{kind: workbook, !custom name: w}"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let marker = d.join("RAN");
        let body = format!(
            "workbook:\n  - {{name: w, tool: {{kind: shell, command: \"touch '{m}'\"}}}}\nworkflow:\n  - step: start\n    args: {{marker: \"{m}\"}}\n    tool: {tool}\n",
            m = marker.display()
        );
        let core = noetl_orchestrate_core::parse::parse_playbook(&format!("{HEAD}{body}"))
            .expect_err("core refuses it")
            .to_string();
        assert!(core.contains("workflow[0].tool"), "{name}: {core}");
        let pb = write(d, name, &body);
        let (ok, err) = run(d, &pb, &[]);
        assert!(!ok, "{name}: run accepted it:\n{err}");
        assert!(
            err.contains(&core),
            "{name}: run does not give the core error {core:?}:\n{err}"
        );
        assert!(!marker.exists(), "{name}");
        let (ok, out) = validate(d, &pb, &[]);
        assert!(!ok, "{name}: validate accepted it:\n{out}");
        assert!(
            out.contains(&core),
            "{name}: validate does not give the core error {core:?}:\n{out}"
        );
    }
}

/// r7 #2: in a `workbook:` action the core's derived decoders read a tagged
/// key as the field (`!custom name`, `!custom kind`, `!custom retry`, a tagged
/// tool map), so the reference resolves to that tool locally too, with its
/// retry block.
#[test]
fn tagged_keys_in_a_workbook_action_are_the_fields() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let marker = d.join("WB");
    let body = format!(
        "workbook:\n  - !custom name: w\n    tool: !custom {{!custom kind: shell, command: \"touch '{}'\", !custom retry: {{max_retries: 2}}}}\nworkflow:\n  - step: start\n    tool: {{kind: workbook, name: w}}\n",
        marker.display()
    );
    let yaml = format!("{HEAD}{body}");
    let core = noetl_orchestrate_core::parse::parse_playbook(&yaml).expect("core accepts it");
    let noetl_orchestrate_core::playbook::ToolDefinition::Single(spec) = &core.workflow[0].tool else {
        panic!("single tool")
    };
    assert_eq!(spec.kind.to_string(), "shell");
    assert!(spec.extra.contains_key("retry"), "{spec:?}");
    let local = noetl::dsl::load_local(&yaml).expect("loads");
    assert!(
        matches!(
            local.tools.get("start"),
            Some(LocalStepTool::Single {
                tool: Tool::Shell { .. },
                retry: Some(_)
            })
        ),
        "{:?}",
        local.tools.get("start")
    );
    let pb = write(d, "tagged-workbook", &body);
    let (ok, out) = validate(d, &pb, &["--strict"]);
    assert!(ok, "validate:\n{out}");
    let (ok, err) = run(d, &pb, &[]);
    assert!(ok, "run failed:\n{err}");
    assert!(marker.exists(), "{err}");
}

/// r7 #2: a tagged key nested in a workbook action: where the core reads it
/// as a plain key (`auth`, a JSON map) the playbook loads; where the core
/// refuses it (`retry`, flattened into the tool's extra fields), the local
/// runtime gives the core's error. The workbook reference makes the shim
/// re-emit the document, which serde_yaml cannot do with a tagged key.
#[test]
fn nested_tagged_keys_in_a_workbook_action_follow_the_core() {
    let wb = |tool: &str| {
        format!(
            "{HEAD}workbook:\n  - name: w\n    tool: {tool}\nworkflow:\n  - step: start\n    tool: {{kind: workbook, name: w}}\n"
        )
    };
    let ok = wb("{kind: http, url: 'http://127.0.0.1:9', auth: {!custom type: bearer, token: t}}");
    noetl_orchestrate_core::parse::parse_playbook(&ok).expect("core accepts it");
    let local = noetl::dsl::load_local(&ok).map_err(|r| r.to_string()).expect("loads");
    assert!(
        matches!(
            local.tools.get("start"),
            Some(LocalStepTool::Single {
                tool: Tool::Http { .. },
                ..
            })
        ),
        "{:?}",
        local.tools.get("start")
    );

    let bad = wb("{kind: shell, command: 'true', retry: {!custom max_retries: 1}}");
    let core = noetl_orchestrate_core::parse::parse_playbook(&bad)
        .expect_err("core refuses it")
        .to_string();
    let local = noetl::dsl::load_local(&bad).expect_err("refused").to_string();
    assert!(local.contains(&core), "{core:?} vs {local}");

    // A tagged step tool in a document the shim re-emits (no `start` step):
    // still refused, never run.
    let yaml = format!("{HEAD}workflow:\n  - step: only\n    tool: {{!custom kind: shell, command: 'true'}}\n");
    let local = noetl::dsl::load_local(&yaml).expect_err("refused").to_string();
    assert!(local.contains("enum input"), "{local}");
}

/// r7 #3: duplicate transitions to one target enter it once, as on the server
/// (its orchestrator skips a step already dispatched in the same pass); the
/// first transition's `args` / `set` win.
#[test]
fn duplicate_transitions_run_the_target_once() {
    for (name, next, start_spec, expect) in [
        ("list", "[t, t]", "", "-"),
        ("targets", "[{step: t, args: {v: one}}, {step: t, args: {v: two}}]", "    spec: {next_mode: inclusive}\n", "one"),
        (
            "router",
            "{spec: {mode: inclusive}, arcs: [{step: t, set: {ctx.v: one}}, {step: t, when: '{{ true }}', set: {ctx.v: two}}]}",
            "",
            "one",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let log = d.join("t.log");
        let body = format!(
            "workload: {{v: '-'}}\nworkflow:\n  - step: start\n    tool: {{kind: noop}}\n{start_spec}    next: {next}\n  - step: t\n    tool: {{kind: shell, command: \"echo '{{{{ v }}}}' >> '{}'\"}}\n",
            log.display()
        );
        noetl_orchestrate_core::parse::parse_playbook(&format!("{HEAD}{body}")).expect("core accepts it");
        let pb = write(d, name, &body);
        let (ok, err) = run(d, &pb, &[]);
        assert!(ok, "{name}: run failed:\n{err}");
        let lines: Vec<String> = std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(lines, vec![expect.to_string()], "{name}: target runs:\n{err}");
    }
}

/// r7 #4: an unknown key in a tool's fixed-shape `auth:` map (`haeder:` under
/// `http.auth`, a typo under `mcp.auth`, in a pipeline task too) is a
/// warning the local runtime prints, and `--strict` refuses it; it is never
/// a hard error otherwise.
#[test]
fn unknown_keys_in_a_nested_auth_block_warn_and_strict_refuses() {
    for (name, tool, at) in [
        (
            "http-auth",
            "{kind: http, url: 'http://127.0.0.1:9', auth: {type: api_key, credential: k, haeder: X-Key}}",
            "workflow[0].tool.auth.haeder",
        ),
        (
            "mcp-auth",
            "{kind: mcp, endpoint: 'http://127.0.0.1:9/mcp', tool: t, auth: {type: bearer, credentail: k}}",
            "workflow[0].tool.auth.credentail",
        ),
        (
            "pipeline-http-auth",
            "[{name: a, kind: http, url: 'http://127.0.0.1:9', auth: {provider: bearer, credential: k, scope: x}}]",
            "workflow[0].tool[0].auth.scope",
        ),
    ] {
        let yaml = format!("{HEAD}workflow:\n  - step: start\n    tool: {tool}\n");
        noetl_orchestrate_core::parse::parse_playbook_with(&yaml, &noetl::dsl::local_parse_options())
            .expect("core accepts it");
        let local = noetl::dsl::load_local(&yaml)
            .map_err(|r| r.to_string())
            .expect("a warning, not an error");
        assert!(
            local
                .warnings
                .iter()
                .any(|w| w.path == at && w.rule == noetl::dsl::RULE_LOCAL_RUNTIME),
            "{name}: {:?}",
            local.warnings
        );

        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let pb = write(d, name, &format!("workflow:\n  - step: start\n    tool: {tool}\n"));
        let (ok, out) = validate(d, &pb, &[]);
        assert!(ok && out.contains(at), "{name}: plain validate warns:\n{out}");
        let (ok, out) = validate(d, &pb, &["--strict"]);
        assert!(!ok && out.contains(at), "{name}: --strict refuses:\n{out}");
        let (ok, err) = run(d, &pb, &["--strict"]);
        assert!(
            !ok && err.contains(at),
            "{name}: run --strict refuses before running:\n{err}"
        );
    }
}

/// r7 #2: directory validation finds a playbook whose root `kind` key is
/// custom-tagged (the core reads it as `kind`); before, it was skipped.
#[test]
fn directory_validation_finds_a_tagged_root_kind() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let text = "apiVersion: noetl.io/v2\n!custom kind: Playbook\nmetadata: {name: tagged}\nworkflow:\n  - step: start\n    tool: {kind: workbook, name: nope}\n";
    let core = noetl_orchestrate_core::parse::parse_playbook(text)
        .expect_err("core reads it as a playbook and refuses the reference")
        .to_string();
    std::fs::write(d.join("tagged.yaml"), text).unwrap();
    let dir_arg = d.display().to_string();
    let (ok, out) = validate(d, &dir_arg, &[]);
    assert!(!ok, "the tagged-kind playbook was not validated:\n{out}");
    assert!(out.contains("tagged.yaml") && out.contains(&core), "{out}");
}
