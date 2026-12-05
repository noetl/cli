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

/// r6 #2: the CLI accepts exactly the `next` values the core accepts,
/// including custom-tagged strings for a target `step`, `when` and router
/// `mode`, and refuses what the core refuses.
#[test]
fn next_shapes_match_the_core_including_tagged_strings() {
    let noop = "    tool: {kind: noop}\n";
    for (next, core_ok) in [
        ("[{step: !custom end}]", true),
        ("[{step: end, when: !custom \"{{ true }}\"}]", true),
        ("{spec: {mode: !custom inclusive}, arcs: [{step: end}]}", true),
        ("{arcs: [{step: !custom end, when: !custom \"{{ true }}\"}]}", true),
        ("[{step: end}]", true),
        ("end", true),
        ("42", false),
        ("[{step: !custom [end]}]", false),
        ("{spec: {mode: !custom 1}, arcs: [{step: end}]}", false),
        ("{arcs: [{when: x}]}", false),
        ("{step: end}", false),
    ] {
        let yaml = format!("{HEAD}workflow:\n  - step: start\n{noop}    next: {next}\n  - step: end\n{noop}");
        let core = noetl_orchestrate_core::parse::parse_playbook_with(&yaml, &noetl::dsl::local_parse_options());
        assert_eq!(core.is_ok(), core_ok, "core on `next: {next}`: {:?}", core.err());
        let local = noetl::dsl::load_local(&yaml);
        assert_eq!(
            local.is_ok(),
            core_ok,
            "CLI and core disagree on `next: {next}`: {:?}",
            local.err().map(|r| r.to_string())
        );
        if let Err(r) = local {
            assert!(r.to_string().contains("step 'start'"), "{next}: {r}");
        }
    }

    // And it runs: the tagged target routes to `end`.
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let pb = write(
        d,
        "tagged-next",
        &format!(
            "workflow:\n  - step: start\n{noop}    next:\n      spec: {{mode: !custom inclusive}}\n      arcs: [{{step: !custom end}}]\n  - step: end\n{}",
            touch(d, "END")
        ),
    );
    let (ok, err) = run(d, &pb, &[]);
    assert!(ok, "run failed:\n{err}");
    assert!(d.join("END").exists(), "the tagged arc did not route:\n{err}");
    let (ok, out) = validate(d, &pb, &[]);
    assert!(ok, "validate refused it:\n{out}");
}

/// r6 #3: `executor.spec.final_step` and an effective `entry_step` must name
/// steps of the workflow; run refuses before any step, validate reports the
/// same error.
#[test]
fn executor_step_references_are_checked_before_any_step() {
    for (name, spec, wf_first, needle) in [
        (
            "bad-final",
            "{final_step: nope}",
            "start",
            "executor.spec.final_step 'nope' is not a step of this workflow",
        ),
        (
            "bad-entry-no-start",
            "{entry_step: nope}",
            "first",
            "executor.spec.entry_step 'nope' is not a step of this workflow",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let pb = write(
            d,
            name,
            &format!(
                "executor: {{profile: local, spec: {spec}}}\nworkflow:\n  - step: {wf_first}\n{}",
                touch(d, "RAN")
            ),
        );
        let (ok, err) = run(d, &pb, &[]);
        assert!(!ok, "{name}: run accepted it:\n{err}");
        assert!(err.contains(needle), "{name}: run:\n{err}");
        assert!(!d.join("RAN").exists(), "{name}: a step ran before the refusal");

        let (ok, out) = validate(d, &pb, &[]);
        assert!(!ok, "{name}: validate accepted it:\n{out}");
        assert!(out.contains("FAIL") && out.contains(needle), "{name}: validate:\n{out}");
    }

    // With a `start` step, `entry_step` is not effective: a finding, not an
    // error, and the run starts at `start`.
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let pb = write(
        d,
        "entry-ignored",
        &format!(
            "executor: {{profile: local, spec: {{entry_step: nope}}}}\nworkflow:\n  - step: start\n{}",
            touch(d, "RAN")
        ),
    );
    let (ok, err) = run(d, &pb, &[]);
    assert!(ok, "run refused it:\n{err}");
    assert!(err.contains("executor.spec.entry_step 'nope' is ignored"), "{err}");
    assert!(d.join("RAN").exists());

    // A valid final_step and entry_step still run.
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let pb = write(
        d,
        "good-refs",
        &format!(
            "executor: {{profile: local, spec: {{entry_step: a, final_step: fin}}}}\nworkflow:\n  - step: a\n{}  - step: fin\n{}",
            touch(d, "A"),
            touch(d, "FIN")
        ),
    );
    let (ok, err) = run(d, &pb, &[]);
    assert!(ok, "run refused it:\n{err}");
    assert!(d.join("A").exists() && d.join("FIN").exists(), "{err}");
    let (ok, out) = validate(d, &pb, &[]);
    assert!(ok, "validate refused it:\n{out}");
}

/// r6 #4: `executor.spec.no_next_is_error: true` and `executor.spec.policy`
/// are not implemented locally: one `local_runtime` finding each, which
/// `--strict` refuses before any step.
#[test]
fn unimplemented_executor_controls_are_findings_strict_refuses() {
    for (name, spec, needle) in [
        (
            "no-next-is-error",
            "{no_next_is_error: true}",
            "`executor.spec.no_next_is_error` is not implemented by the local runtime",
        ),
        (
            "policy",
            "{policy: {limits: {max_steps: 3}}}",
            "`executor.spec.policy` is not implemented by the local runtime",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let pb = write(
            d,
            name,
            &format!(
                "executor: {{profile: local, spec: {spec}}}\nworkflow:\n  - step: start\n{}",
                touch(d, "RAN")
            ),
        );

        let (ok, err) = run(d, &pb, &[]);
        assert!(ok, "{name}: default mode refused it:\n{err}");
        assert_eq!(err.matches(needle).count(), 1, "{name}: one finding:\n{err}");
        assert!(d.join("RAN").exists(), "{name}");
        std::fs::remove_file(d.join("RAN")).unwrap();

        let (ok, err) = run(d, &pb, &["--strict"]);
        assert!(!ok, "{name}: --strict accepted it:\n{err}");
        assert!(err.contains(needle), "{name}:\n{err}");
        assert!(!d.join("RAN").exists(), "{name}: a step ran under --strict");

        let (ok, out) = validate(d, &pb, &["--strict"]);
        assert!(!ok, "{name}: validate --strict accepted it:\n{out}");
        assert!(out.contains(needle), "{name}:\n{out}");
    }

    // `no_next_is_error: false` is what the runner does: no finding.
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let pb = write(
        d,
        "no-next-false",
        &format!(
            "executor: {{profile: local, spec: {{no_next_is_error: false}}}}\nworkflow:\n  - step: start\n{}",
            touch(d, "RAN")
        ),
    );
    let (ok, err) = run(d, &pb, &["--strict"]);
    assert!(ok, "--strict refused `no_next_is_error: false`:\n{err}");
}
