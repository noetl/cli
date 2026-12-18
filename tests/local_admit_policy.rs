//! noetl/cli#113: a workflow step's `spec.policy` (step admission policy,
//! `spec.policy.admit`) on the local runtime.
//!
//! The playbook grammar's step `spec` has only `next_mode`, `timeout` and
//! `on_error` (orchestrate-core drops `spec.policy` with an `unknown_key`
//! finding) and the server evaluates no admission policy either (noetl/docs
//! `step_spec.md`: "step.spec.policy.admit is not implemented; use
//! step.when"). Before this fix `noetl run --runtime local` ran an
//! admit-gated step and exited 0. Now the local runtime fails closed: a
//! step-level `spec.policy` that is not `null` is refused at load time,
//! before any step runs, by `noetl run --runtime local` (with and without
//! `--strict`), by `noetl dsl validate --runtime local` (same preflight), and
//! when a `kind: playbook` child is loaded.
//!
//! Real playbooks through the binary; the gated step is a shell step that
//! leaves a marker file, so "the step did not run" is checkable.

use std::path::{Path, PathBuf};
use std::process::Command;

const HEADER: &str = "apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: local_admit_policy }
";

/// The three spellings reported in noetl/cli#113.
const ADMIT_SPELLINGS: [(&str, &str); 3] = [
    ("when", r#"{ admit: { when: '{{ "a" == "b" }}' } }"#),
    ("allow-false", "{ admit: { allow: false, reason: denied } }"),
    ("rules", "{ admit: { rules: [ { allow: false, reason: denied } ] } }"),
];

fn noetl(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_noetl"))
        .args(args)
        .current_dir(dir)
        .env("HOME", dir)
        .env("NOETL_LOCAL_DIR", dir.join("local"))
        .env("NOETL_CREDENTIALS_DIR", dir.join("creds"))
        .env_remove("NOETL_LOCAL_STRICT")
        .env_remove("RUST_LOG")
        .output()
        .expect("noetl binary runs")
}

/// A shell tool that leaves the marker file `name` in `dir`.
fn touch(dir: &Path, name: &str) -> String {
    format!("{{ kind: shell, command: \"touch '{}'\" }}", dir.join(name).display())
}

/// The issue's repro: `start -> gated`, `gated` a shell step touching
/// `GATED` under `spec: { policy: <policy> }`. `policy` `None` leaves
/// `spec.policy` out.
fn gated_playbook(dir: &Path, policy: Option<&str>) -> String {
    let spec = policy.map_or_else(String::new, |p| format!("    spec: {{ policy: {p} }}\n"));
    format!(
        "{HEADER}workflow:
  - step: start
    tool: {{ kind: noop }}
    next: gated
  - step: gated
{spec}    tool: {}
",
        touch(dir, "GATED")
    )
}

fn write(dir: &Path, file: &str, content: &str) -> PathBuf {
    let path = dir.join(file);
    std::fs::write(&path, content).unwrap();
    path
}

struct Out {
    ok: bool,
    stdout: String,
    stderr: String,
}

impl Out {
    fn all(&self) -> String {
        format!("{}\n{}", self.stdout, self.stderr)
    }
}

fn exec(dir: &Path, args: &[&str]) -> Out {
    let out = noetl(dir, args);
    Out {
        ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// `noetl run -r local [--strict] <pb>`.
fn run(dir: &Path, pb: &Path, strict: bool) -> Out {
    let pb = pb.to_string_lossy().into_owned();
    let mut args = vec!["run", "-r", "local"];
    if strict {
        args.push("--strict");
    }
    args.push(&pb);
    exec(dir, &args)
}

/// `noetl dsl validate --runtime local [--strict] <pb>`.
fn validate(dir: &Path, pb: &Path, strict: bool) -> Out {
    let pb = pb.to_string_lossy().into_owned();
    let mut args = vec!["dsl", "validate", "--runtime", "local"];
    if strict {
        args.push("--strict");
    }
    args.push(&pb);
    exec(dir, &args)
}

/// The refusal names the step, the path and `spec.policy.admit`.
fn assert_admit_refusal(text: &str, step: &str, index: usize, ctx: &str) {
    let path = format!("step '{step}': workflow[{index}].spec.policy");
    assert!(text.contains(&path), "{ctx}: missing `{path}`:\n{text}");
    assert!(text.contains("spec.policy.admit"), "{ctx}: missing `admit`:\n{text}");
    assert!(
        text.contains("not implemented by the local runtime"),
        "{ctx}: missing the reason:\n{text}"
    );
    assert!(text.contains("refusing to run it"), "{ctx}:\n{text}");
}

#[test]
fn run_refuses_every_admit_spelling_before_any_step() {
    for (name, policy) in ADMIT_SPELLINGS {
        for strict in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let d = dir.path();
            let pb = write(d, "gated.yaml", &gated_playbook(d, Some(policy)));
            let out = run(d, &pb, strict);
            let ctx = format!("{name} (strict: {strict})");
            assert!(!out.ok, "{ctx}: run accepted an admit-gated step:\n{}", out.all());
            assert!(!d.join("GATED").exists(), "{ctx}: the gated step ran:\n{}", out.all());
            assert_admit_refusal(&out.stderr, "gated", 1, &ctx);
        }
    }
}

#[test]
fn validate_reports_every_admit_spelling_as_an_error() {
    for (name, policy) in ADMIT_SPELLINGS {
        for strict in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let d = dir.path();
            let pb = write(d, "gated.yaml", &gated_playbook(d, Some(policy)));
            let out = validate(d, &pb, strict);
            let ctx = format!("{name} (strict: {strict})");
            assert!(!out.ok, "{ctx}: validate accepted it:\n{}", out.all());
            assert!(out.stdout.contains("FAIL"), "{ctx}:\n{}", out.all());
            assert!(out.stdout.contains("error: "), "{ctx}: not an error:\n{}", out.all());
            assert_admit_refusal(&out.stdout, "gated", 1, &ctx);
            assert!(!d.join("GATED").exists(), "{ctx}: validate ran a step");
        }
    }
}

/// Any other non-null `spec.policy` is refused too, naming `spec.policy`
/// (the local runtime cannot apply a step-level policy it does not know).
#[test]
fn other_step_policy_shapes_are_refused() {
    for policy in ["{ rules: [ { allow: false } ] }", "deny"] {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let pb = write(d, "gated.yaml", &gated_playbook(d, Some(policy)));
        let out = run(d, &pb, false);
        assert!(!out.ok, "{policy}: run accepted it:\n{}", out.all());
        assert!(!d.join("GATED").exists(), "{policy}: the step ran");
        assert!(
            out.stderr.contains("step 'gated': workflow[1].spec.policy"),
            "{policy}:\n{}",
            out.all()
        );
        assert!(
            out.stderr.contains("step-level `spec.policy`"),
            "{policy}:\n{}",
            out.all()
        );

        let out = validate(d, &pb, false);
        assert!(!out.ok, "{policy}: validate accepted it:\n{}", out.all());
        assert!(
            out.stdout.contains("workflow[1].spec.policy"),
            "{policy}:\n{}",
            out.all()
        );
    }
}

/// Every offending step is named, in one refusal.
#[test]
fn every_gated_step_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let pb = write(
        d,
        "two.yaml",
        &format!(
            "{HEADER}workflow:
  - step: start
    spec: {{ policy: {{ admit: {{ allow: false }} }} }}
    tool: {start}
    next: gated
  - step: gated
    spec: {{ next_mode: exclusive, policy: {{ admit: {{ allow: false }} }} }}
    tool: {gated}
",
            start = touch(d, "START"),
            gated = touch(d, "GATED"),
        ),
    );
    let out = run(d, &pb, false);
    assert!(!out.ok, "{}", out.all());
    assert_admit_refusal(&out.stderr, "start", 0, "start");
    assert_admit_refusal(&out.stderr, "gated", 1, "gated");
    assert!(!d.join("START").exists(), "no step may run");
    assert!(!d.join("GATED").exists(), "no step may run");
}

/// Without `spec.policy` the same playbook runs, with no finding under
/// `--strict`; validate accepts it.
#[test]
fn playbook_without_step_policy_runs() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let pb = write(d, "plain.yaml", &gated_playbook(d, None));
    let out = run(d, &pb, true);
    assert!(out.ok, "run --strict refused it:\n{}", out.all());
    assert!(d.join("GATED").exists(), "the step did not run:\n{}", out.all());
    assert!(!out.stderr.contains("spec.policy"), "{}", out.all());

    let out = validate(d, &pb, true);
    assert!(out.ok, "validate --strict refused it:\n{}", out.all());
}

/// `spec: { policy: null }` sets no policy: not refused (the core's
/// unknown-key finding for the key remains a warning).
#[test]
fn null_step_policy_is_not_refused() {
    for policy in ["null", "~"] {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let pb = write(d, "null.yaml", &gated_playbook(d, Some(policy)));
        let out = run(d, &pb, false);
        assert!(out.ok, "{policy}: run refused it:\n{}", out.all());
        assert!(
            d.join("GATED").exists(),
            "{policy}: the step did not run:\n{}",
            out.all()
        );
        assert!(!out.stderr.contains("refusing to run it"), "{policy}:\n{}", out.all());

        let out = validate(d, &pb, false);
        assert!(out.ok, "{policy}: validate refused it:\n{}", out.all());
        assert!(!out.stdout.contains("refusing to run it"), "{policy}:\n{}", out.all());
    }
}

/// A `kind: playbook` child is loaded through the same local preflight when
/// the parent's step calls it, so its admit-gated step is refused before any
/// child step runs, and the parent run fails.
#[test]
fn child_playbook_step_policy_is_refused() {
    for return_result in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        write(
            d,
            "child.yaml",
            &format!(
                "apiVersion: noetl.io/v2
kind: Playbook
metadata: {{ name: child }}
workflow:
  - step: start
    tool: {child_start}
    next: gated
  - step: gated
    spec: {{ policy: {{ admit: {{ allow: false, reason: denied }} }} }}
    tool: {gated}
",
                child_start = touch(d, "CHILD_START"),
                gated = touch(d, "GATED"),
            ),
        );
        let parent = write(
            d,
            "parent.yaml",
            &format!(
                "{HEADER}workflow:
  - step: start
    tool: {{ kind: playbook, path: child.yaml, return_result: {return_result} }}
    next: after
  - step: after
    tool: {after}
",
                after = touch(d, "AFTER"),
            ),
        );
        let ctx = format!("return_result: {return_result}");
        let out = run(d, &parent, false);
        assert!(!out.ok, "{ctx}: the parent run succeeded:\n{}", out.all());
        assert!(
            !d.join("CHILD_START").exists(),
            "{ctx}: a child step ran:\n{}",
            out.all()
        );
        assert!(
            !d.join("GATED").exists(),
            "{ctx}: the gated child step ran:\n{}",
            out.all()
        );
        assert!(!d.join("AFTER").exists(), "{ctx}: the parent went on:\n{}", out.all());
        assert!(
            out.stderr.contains("workflow[1].spec.policy"),
            "{ctx}: the child refusal is not reported:\n{}",
            out.all()
        );

        // The child on its own: validate refuses it.
        let out = validate(d, &d.join("child.yaml"), false);
        assert!(!out.ok, "{ctx}: validate accepted the child:\n{}", out.all());
        assert_admit_refusal(&out.stdout, "gated", 1, &ctx);
    }
}
