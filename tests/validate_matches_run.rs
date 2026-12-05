//! `noetl dsl validate --runtime local` gives the verdict `noetl run
//! --runtime local` gives (Codex cli-core r4 finding 3): both call the same
//! preflight, so a playbook run refuses before its first step is invalid for
//! validate too, with the same message, and one run accepts is valid.

use std::path::Path;
use std::process::{Command, Output};

const HEAD: &str = "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: {name: validate_matches_run}\n";

fn noetl(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_noetl"))
        .args(args)
        .env("HOME", home)
        .env("NOETL_LOCAL_DIR", home.join("local"))
        .env_remove("NOETL_LOCAL_STRICT")
        .output()
        .expect("noetl binary runs")
}

/// A step that leaves a marker file, so "no step ran" is checkable.
fn touch(dir: &Path) -> String {
    format!(
        "    tool: {{kind: shell, command: \"touch '{}'\"}}\n",
        dir.join("RAN").display()
    )
}

#[test]
fn validate_refuses_what_run_refuses_before_the_first_step() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    for (name, pre, case, needle) in [
        (
            "case-route-unknown-step",
            "",
            "    case:\n      - when: '{{ true }}'\n        then: [{step: nope}]\n",
            "references unknown step 'nope'",
        ),
        (
            "executor-distributed",
            "executor: {profile: distributed}\n",
            "",
            "requires distributed runtime (executor.profile: distributed)",
        ),
        (
            "executor-missing-tool",
            "executor: {profile: local, requires: {tools: [snowflake]}}\n",
            "",
            "requires tool 'snowflake' which is not supported by local runtime",
        ),
    ] {
        let pb = d.join(format!("{name}.yaml"));
        std::fs::write(
            &pb,
            format!("{HEAD}{pre}workflow:\n  - step: start\n{}{case}", touch(d)),
        )
        .unwrap();
        let pb_s = pb.display().to_string();

        let run = noetl(d, &["run", "-r", "local", &pb_s]);
        let run_err = String::from_utf8_lossy(&run.stderr);
        assert!(!run.status.success(), "{name}: run accepted it:\n{run_err}");
        assert!(run_err.contains(needle), "{name}: run:\n{run_err}");
        assert!(!d.join("RAN").exists(), "{name}: a step ran");

        let val = noetl(d, &["dsl", "validate", "--runtime", "local", &pb_s]);
        let val_out = String::from_utf8_lossy(&val.stdout);
        assert!(!val.status.success(), "{name}: validate accepted it:\n{val_out}");
        assert!(
            val_out.contains("FAIL") && val_out.contains(needle),
            "{name}: validate:\n{val_out}"
        );
        // The executor messages name the file as run names it.
        if name.starts_with("executor") {
            assert!(val_out.contains(&pb_s), "{name}: validate:\n{val_out}");
        }
    }
}

/// Rulings D2: a fan-in join on a loop cycle (`a -> [b, c]`, `b -> c`,
/// `c -> check`, `check -> a`) is refused by run before any step, and by
/// validate, naming the join and the cycle.
#[test]
fn a_fan_in_join_inside_a_loop_is_refused_by_run_and_validate() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let pb = d.join("loop-join.yaml");
    let noop = "    tool: {kind: noop}\n";
    std::fs::write(
        &pb,
        format!(
            "{HEAD}workflow:\n  - step: start\n{}    next: a\n  - step: a\n{noop}    next: [b, c]\n  \
             - step: b\n{noop}    next: c\n  - step: c\n{noop}    next: check\n  - step: check\n{noop}    \
             next:\n      spec: {{mode: exclusive}}\n      arcs:\n        - step: a\n          when: \"{{{{ false }}}}\"\n        \
             - step: done\n  - step: done\n{noop}",
            touch(d)
        ),
    )
    .unwrap();
    let pb_s = pb.display().to_string();
    let needles = [
        "step 'c' is a fan-in join inside a loop",
        "the fan-out of step 'a' reaches it through both 'b' and 'c'",
        "on the cycle a -> c -> check -> a",
        "timing-dependent",
    ];

    let run = noetl(d, &["run", "-r", "local", &pb_s]);
    let run_err = String::from_utf8_lossy(&run.stderr);
    assert!(!run.status.success(), "run accepted it:\n{run_err}");
    for n in needles {
        assert!(run_err.contains(n), "run is missing `{n}`:\n{run_err}");
    }
    assert!(
        !run_err.contains("step 'check' is a fan-in join"),
        "one error per join:\n{run_err}"
    );
    assert!(!d.join("RAN").exists(), "a step ran before the refusal");

    let val = noetl(d, &["dsl", "validate", "--runtime", "local", &pb_s]);
    let val_out = String::from_utf8_lossy(&val.stdout);
    assert!(!val.status.success(), "validate accepted it:\n{val_out}");
    assert!(val_out.contains("FAIL"), "{val_out}");
    for n in needles {
        assert!(val_out.contains(n), "validate is missing `{n}`:\n{val_out}");
    }
}

#[test]
fn validate_accepts_what_run_accepts_with_the_same_executor_note() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let pb = d.join("ok.yaml");
    std::fs::write(
        &pb,
        format!(
            "{HEAD}executor: {{profile: warp}}\nworkflow:\n  - step: start\n{}",
            touch(d)
        ),
    )
    .unwrap();
    let pb_s = pb.display().to_string();

    let run = noetl(d, &["run", "-r", "local", "--strict", &pb_s]);
    let run_err = String::from_utf8_lossy(&run.stderr);
    assert!(run.status.success(), "run --strict refused it:\n{run_err}");
    assert!(run_err.contains("Unknown executor profile 'warp'"), "{run_err}");

    let val = noetl(d, &["dsl", "validate", "--runtime", "local", "--strict", &pb_s]);
    let val_out = String::from_utf8_lossy(&val.stdout);
    assert!(val.status.success(), "validate --strict refused it:\n{val_out}");
    assert!(val_out.contains("Unknown executor profile 'warp'"), "{val_out}");
}
