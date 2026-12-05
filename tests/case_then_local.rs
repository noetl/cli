//! Case `then:` blocks in the local runtime (plan issue #5).
//!
//! - `then: [..routes..]` routes. It used to parse as the free-form map
//!   variant, match the case, route nowhere and suppress the step's own
//!   `next:`, ending the branch silently.
//! - `then: {next: ...}` keeps working, with one route or a list.
//! - A scalar, an unknown key (on the case entry too), a missing `next`, an
//!   empty list or `pipe` (`pipe: ~` included) is refused when the playbook
//!   loads, before any step runs, naming the step and the case.  That holds at every depth of `then:` and `else:`: case
//!   blocks are deprecated and local-only, so they are strict (unknown keys
//!   are errors there, unlike the warnings elsewhere).
//!
//! `case:` itself stays deprecated (the dialect warning from the previous
//! change); these tests run quiet unless they assert on stderr.

use noetl::PlaybookRunner;
use std::path::{Path, PathBuf};
use std::process::Command;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "noetl-case-then-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn header(name: &str, out: &Path) -> String {
    format!(
        r#"apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: {name}
  path: tests/{name}
executor:
  profile: local
  version: noetl-runtime/1
workload:
  out: "{out}"
workflow:
"#,
        out = out.display()
    )
}

/// A shell step body that touches `<out>/<marker>`.
fn touch(marker: &str) -> String {
    format!(
        r#"    tool:
      kind: shell
      cmds:
        - |
          set -eu
          touch "{{{{ workload.out }}}}/{marker}"
          echo {marker}
"#
    )
}

/// `start` (touches STARTED) has a matching case whose `then:` is `then_yaml`
/// (indented to sit under `then:`), plus its own `next: other`.  `done` and
/// `other` touch DONE and OTHER.
fn playbook_with_then(dir: &Path, name: &str, then_yaml: &str) -> PathBuf {
    let mut yaml = header(name, dir);
    yaml.push_str("  - step: start\n");
    yaml.push_str(&touch("STARTED"));
    yaml.push_str("    case:\n      - when: \"{{ true }}\"\n        then:\n");
    yaml.push_str(then_yaml);
    yaml.push_str("    next: other\n  - step: done\n");
    yaml.push_str(&touch("DONE"));
    yaml.push_str("  - step: other\n");
    yaml.push_str(&touch("OTHER"));
    let path = dir.join("playbook.yaml");
    std::fs::write(&path, yaml).unwrap();
    path
}

fn run_ok(path: PathBuf) -> noetl::RunOutcome {
    PlaybookRunner::new(path).with_quiet(true).run().expect("playbook runs")
}

fn run_err(path: PathBuf) -> String {
    let err = PlaybookRunner::new(path)
        .with_quiet(true)
        .run()
        .expect_err("playbook must not load");
    format!("{err:#}")
}

fn steps(names: &[&str]) -> Vec<String> {
    names.iter().map(|s| s.to_string()).collect()
}

// --------------------------------------------------------------------------
// Routing
// --------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_then_list_routes_to_its_target() {
    let dir = scratch("list");
    let pb = playbook_with_then(&dir, "case_then_list", "          - step: done\n");
    let outcome = run_ok(pb);
    assert_eq!(outcome.executed_steps, steps(&["start", "done"]));
    assert!(dir.join("DONE").exists(), "the then-list was dropped");
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_then_list_takes_the_first_matching_route() {
    let dir = scratch("list-when");
    let pb = playbook_with_then(
        &dir,
        "case_then_list_when",
        "          - step: other\n            when: \"{{ false }}\"\n          - step: done\n",
    );
    let outcome = run_ok(pb);
    assert_eq!(outcome.executed_steps, steps(&["start", "done"]));
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_next_map_form_still_routes() {
    for (case, then_yaml) in [
        ("next-list", "          next:\n            - step: done\n"),
        ("next-one", "          next:\n            step: done\n"),
    ] {
        let dir = scratch(case);
        let pb = playbook_with_then(&dir, "case_then_map", then_yaml);
        let outcome = run_ok(pb);
        assert_eq!(outcome.executed_steps, steps(&["start", "done"]), "{case}");
        assert!(dir.join("DONE").exists(), "{case}");
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_matched_case_does_not_also_run_the_step_next() {
    for (case, then_yaml) in [
        ("list", "          - step: done\n"),
        ("map", "          next:\n            - step: done\n"),
    ] {
        let dir = scratch(case);
        let pb = playbook_with_then(&dir, "case_then_no_double_route", then_yaml);
        run_ok(pb);
        assert!(dir.join("DONE").exists(), "{case}");
        assert!(
            !dir.join("OTHER").exists(),
            "{case}: the step's own `next:` ran after a matched case"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unmatched_case_falls_through_to_the_step_next() {
    let dir = scratch("unmatched");
    let mut yaml = header("case_then_unmatched", &dir);
    yaml.push_str("  - step: start\n");
    yaml.push_str(&touch("STARTED"));
    yaml.push_str(
        "    case:\n      - when: \"{{ false }}\"\n        then:\n          - step: done\n    next: other\n  - step: done\n",
    );
    yaml.push_str(&touch("DONE"));
    yaml.push_str("  - step: other\n");
    yaml.push_str(&touch("OTHER"));
    let pb = dir.join("playbook.yaml");
    std::fs::write(&pb, yaml).unwrap();

    let outcome = run_ok(pb);
    assert_eq!(outcome.executed_steps, steps(&["start", "other"]));
    assert!(!dir.join("DONE").exists());
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn several_steps_with_cases_each_route() {
    let dir = scratch("chain");
    let mut yaml = header("case_then_chain", &dir);
    yaml.push_str("  - step: start\n");
    yaml.push_str(&touch("STARTED"));
    yaml.push_str("    case:\n      - when: \"{{ true }}\"\n        then:\n          - step: middle\n");
    yaml.push_str("  - step: middle\n");
    yaml.push_str(&touch("MIDDLE"));
    yaml.push_str(
        "    case:\n      - when: \"{{ false }}\"\n        then:\n          - step: start\n      - when: \"{{ true }}\"\n        then:\n          next:\n            step: done\n",
    );
    yaml.push_str("  - step: done\n");
    yaml.push_str(&touch("DONE"));
    let pb = dir.join("playbook.yaml");
    std::fs::write(&pb, yaml).unwrap();

    let outcome = run_ok(pb);
    assert_eq!(outcome.executed_steps, steps(&["start", "middle", "done"]));
    std::fs::remove_dir_all(&dir).ok();
}

/// Quiet (`--json`) means nothing on stderr, a case-routed run included: the
/// deprecation warning for `case:` and the old verbose-only `pipe` note were
/// the two ways this path could print.
#[test]
fn quiet_case_routing_prints_nothing_on_stderr() {
    let dir = scratch("quiet");
    let pb = playbook_with_then(&dir, "case_then_quiet", "          - step: done\n");
    let out = Command::new(env!("CARGO_BIN_EXE_noetl"))
        .args(["run", "-r", "local", "--json"])
        .arg(&pb)
        .env("HOME", &dir)
        .env("NOETL_LOCAL_DIR", dir.join("local"))
        .env_remove("NOETL_LOCAL_STRICT")
        .output()
        .expect("noetl binary runs");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "run failed:\n{stderr}");
    // The one line allowed is the CLI's runtime-provenance banner, printed by
    // `noetl run` before the runner starts (on stderr by design, so stdout
    // stays JSON).  Nothing from the runner itself.
    let runner_lines: Vec<&str> = stderr.lines().filter(|l| !l.starts_with("runtime: local (")).collect();
    assert!(runner_lines.is_empty(), "quiet run wrote to stderr:\n{stderr}");
    let outcome: serde_json::Value = serde_json::from_slice(&out.stdout).expect("stdout is the JSON outcome");
    assert_eq!(outcome["status"], "ok");
    assert_eq!(outcome["executed_steps"], serde_json::json!(["start", "done"]));
    std::fs::remove_dir_all(&dir).ok();
}

// --------------------------------------------------------------------------
// Load-time refusal: before any step runs
// --------------------------------------------------------------------------

/// A playbook whose FIRST step touches STARTED and whose second step,
/// `route`, carries a case with `then_yaml`.  If STARTED exists after the
/// run, the refusal came too late.
fn playbook_with_bad_then(dir: &Path, then_yaml: &str) -> PathBuf {
    let mut yaml = header("case_then_bad", dir);
    yaml.push_str("  - step: start\n");
    yaml.push_str(&touch("STARTED"));
    yaml.push_str("    next: route\n  - step: route\n");
    yaml.push_str(&touch("ROUTE"));
    yaml.push_str("    case:\n      - when: \"{{ false }}\"\n        then:\n          - step: done\n");
    yaml.push_str("      - when: \"{{ true }}\"\n        then:");
    yaml.push_str(then_yaml);
    yaml.push_str("  - step: done\n");
    yaml.push_str(&touch("DONE"));
    let path = dir.join("playbook.yaml");
    std::fs::write(&path, yaml).unwrap();
    path
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_routes_and_pipe_are_refused_naming_step_and_case() {
    for (case, then_yaml, needles) in [
        (
            "empty-list",
            " []\n",
            &["step 'route': case[1].then: an empty list routes nowhere"][..],
        ),
        (
            "empty-next",
            "\n          next: []\n",
            &["step 'route': case[1].then.next: an empty list routes nowhere"][..],
        ),
        (
            "null-pipe",
            "\n          next:\n            - step: done\n          pipe: ~\n",
            &["step 'route': case[1].then.pipe: `pipe` needs the distributed runtime"][..],
        ),
        (
            "pipe",
            "\n          next:\n            - step: done\n          pipe:\n            kind: x\n",
            &[
                "step 'route': case[1].then.pipe: `pipe` needs the distributed runtime",
                "--runtime distributed",
            ][..],
        ),
    ] {
        let dir = scratch(case);
        let pb = playbook_with_bad_then(&dir, then_yaml);
        let msg = run_err(pb.clone());
        assert!(msg.contains(&pb.display().to_string()), "{case}: {msg}");
        assert!(
            msg.contains("problem(s) in case `then:`/`else:` blocks the local runtime cannot run"),
            "{case}: {msg}"
        );
        for needle in needles {
            assert!(msg.contains(needle), "{case}: missing `{needle}` in: {msg}");
        }
        assert!(
            !dir.join("STARTED").exists(),
            "{case}: a step ran before the load-time error"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// The count is of problems, not blocks: one `then:` with an empty `next`
/// and a `pipe` is two problems in one block.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_problem_is_listed_and_counted_not_just_the_first() {
    let dir = scratch("all");
    let pb = playbook_with_bad_then(&dir, "\n          next: []\n          pipe: x\n");
    let msg = run_err(pb);
    assert!(msg.contains(": 2 problem(s) in case"), "{msg}");
    assert!(
        msg.contains("case[1].then.next:") && msg.contains("case[1].then.pipe:"),
        "{msg}"
    );
    std::fs::remove_dir_all(&dir).ok();

    // Three problems across two routes of one block and its `else`.
    let dir = scratch("all-nested");
    let pb = playbook_with_bad_then(
        &dir,
        "\n          - next: []\n          - when: \"{{ true }}\"\n            then: []\n        else: []\n",
    );
    let msg = run_err(pb);
    assert!(msg.contains(": 3 problem(s) in case"), "{msg}");
    std::fs::remove_dir_all(&dir).ok();
}

/// Regression (review of plan issue #5): `then: [{step: done, whne: ...}]`
/// used to drop the misspelt `when`, leaving an unconditional route that ran
/// `done`.  A typo beside a valid `step` is a parse error, at any depth and in
/// `else:` too, before any step runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_typo_beside_a_valid_step_is_refused_before_any_side_effect() {
    for (case, then_yaml, needle) in [
        (
            "whne",
            "\n          - step: done\n            whne: \"{{ false }}\"\n",
            "then[0]: unknown field `whne`",
        ),
        (
            "whne-next-map",
            "\n          next:\n            step: done\n            whne: \"{{ false }}\"\n",
            "then.next: unknown field `whne`",
        ),
        (
            "whne-nested",
            "\n          - next:\n              - step: done\n                whne: \"{{ false }}\"\n",
            "then[0].next[0]: unknown field `whne`",
        ),
        (
            "whne-else",
            "\n          - step: done\n        else:\n          - step: done\n            whne: x\n",
            "else[0]: unknown field `whne`",
        ),
        (
            "then-without-when",
            "\n          - then:\n              - step: done\n",
            "then[0]: missing field `when`",
        ),
    ] {
        let dir = scratch(case);
        let pb = playbook_with_bad_then(&dir, then_yaml);
        let msg = run_err(pb.clone());
        assert!(msg.contains("Failed to parse playbook YAML"), "{case}: {msg}");
        assert!(msg.contains(&pb.display().to_string()), "{case}: {msg}");
        assert!(msg.contains("workflow[1].case[1]"), "{case}: no path in: {msg}");
        assert!(msg.contains("(step 'route')"), "{case}: no step name in: {msg}");
        assert!(msg.contains(needle), "{case}: missing `{needle}` in: {msg}");
        assert!(!dir.join("STARTED").exists(), "{case}: a step ran before the error");
        assert!(!dir.join("DONE").exists(), "{case}: the typo'd route ran");
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// Empty lists nested under a case route nowhere just like a top-level
/// `then: []`; each is refused before any step runs, with its full path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nested_empty_routes_are_refused_before_any_side_effect() {
    for (case, then_yaml, needle) in [
        (
            "list-next-empty",
            "\n          - next: []\n",
            "step 'route': case[1].then[0].next: an empty list routes nowhere",
        ),
        (
            "list-conditional-empty",
            "\n          - when: \"{{ true }}\"\n            then: []\n",
            "step 'route': case[1].then[0].then: an empty list routes nowhere",
        ),
        (
            "map-deeply-nested",
            "\n          next:\n            - next:\n                - when: \"{{ true }}\"\n                  then: []\n",
            "step 'route': case[1].then.next[0].next[0].then: an empty list routes nowhere",
        ),
        (
            "map-one-route-next-empty",
            "\n          next:\n            next: []\n",
            "step 'route': case[1].then.next.next: an empty list routes nowhere",
        ),
        (
            "else-empty",
            "\n          - step: done\n        else: []\n",
            "step 'route': case[1].else: an empty list routes nowhere",
        ),
        (
            "else-nested-empty",
            "\n          - step: done\n        else:\n          - next: []\n",
            "step 'route': case[1].else[0].next: an empty list routes nowhere",
        ),
    ] {
        let dir = scratch(case);
        let pb = playbook_with_bad_then(&dir, then_yaml);
        let msg = run_err(pb);
        assert!(msg.contains(": 1 problem(s) in case"), "{case}: {msg}");
        assert!(msg.contains(needle), "{case}: missing `{needle}` in: {msg}");
        assert!(!dir.join("STARTED").exists(), "{case}: a step ran before the error");
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// The strict reading still accepts every valid nested shape.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn valid_nested_case_routes_still_route() {
    for (case, then_yaml) in [
        ("nested-next", "          - next:\n              - step: done\n"),
        (
            "nested-conditional",
            "          - when: \"{{ true }}\"\n            then:\n              - step: done\n",
        ),
        (
            "step-with-args",
            "          - step: done\n            when: \"{{ true }}\"\n            args:\n              k: v\n",
        ),
    ] {
        let dir = scratch(case);
        let pb = playbook_with_then(&dir, "case_then_nested", then_yaml);
        let outcome = run_ok(pb);
        assert_eq!(outcome.executed_steps, steps(&["start", "done"]), "{case}");
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_then_is_a_parse_error_at_its_path() {
    for (case, then_yaml, needle) in [
        ("scalar", " done\n", "must be a list of routes or a `{next: ...}` map"),
        ("unknown-key", "\n          foo: 1\n", "unknown field `foo`"),
        (
            "typo",
            "\n          nxt:\n            - step: done\n",
            "unknown field `nxt`",
        ),
        (
            "missing-next",
            "\n          pipe:\n            kind: x\n",
            "missing field `next`",
        ),
        ("bad-route", "\n          - bogus: 1\n", "`then:` list"),
        ("bare-name-next", "\n          next: done\n", "`then:` map"),
    ] {
        let dir = scratch(case);
        let pb = playbook_with_bad_then(&dir, then_yaml);
        let msg = run_err(pb.clone());
        assert!(msg.contains("Failed to parse playbook YAML"), "{case}: {msg}");
        assert!(msg.contains(&pb.display().to_string()), "{case}: {msg}");
        assert!(msg.contains("workflow[1].case[1]"), "{case}: no path in: {msg}");
        assert!(msg.contains("(step 'route')"), "{case}: no step name in: {msg}");
        assert!(msg.contains(needle), "{case}: missing `{needle}` in: {msg}");
        assert!(
            !dir.join("STARTED").exists(),
            "{case}: a step ran before the parse error"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// Review r2: an unknown key on the case entry itself (`els:` beside `when`
/// / `then`) used to be dropped by the flattened reading, so the fallback
/// silently never ran.  It is a load-time error naming the step, the case
/// index and the key.
const ELS: &str = "\n          - step: done\n        els:\n          - step: done\n";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_key_on_a_case_entry_is_refused_naming_step_case_and_key() {
    let dir = scratch("els");
    let pb = playbook_with_bad_then(&dir, ELS);
    let msg = run_err(pb.clone());
    assert!(msg.contains("Failed to parse playbook YAML"), "{msg}");
    assert!(msg.contains(&pb.display().to_string()), "{msg}");
    assert!(msg.contains("workflow[1].case[1] (step 'route')"), "{msg}");
    assert!(msg.contains("case entry: unknown key `els`"), "{msg}");
    assert!(!dir.join("STARTED").exists(), "a step ran before the parse error");
    std::fs::remove_dir_all(&dir).ok();
}

/// Quiet (`--json`) silences warnings, not this error.
#[test]
fn an_unknown_case_entry_key_is_refused_when_quiet_too() {
    let dir = scratch("els-quiet");
    let pb = playbook_with_bad_then(&dir, ELS);
    let out = Command::new(env!("CARGO_BIN_EXE_noetl"))
        .args(["run", "-r", "local", "--json"])
        .arg(&pb)
        .env("HOME", &dir)
        .env("NOETL_LOCAL_DIR", dir.join("local"))
        .env_remove("NOETL_LOCAL_STRICT")
        .output()
        .expect("noetl binary runs");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "a playbook with `els:` ran:\n{stderr}");
    assert!(
        stderr.contains("workflow[1].case[1] (step 'route')") && stderr.contains("unknown key `els`"),
        "{stderr}"
    );
    assert!(!dir.join("STARTED").exists(), "a step ran before the parse error");
    std::fs::remove_dir_all(&dir).ok();
}

/// Sub-playbooks load through the same path: a bad `then:` in the child is
/// refused before the child's first step runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sub_playbook_with_a_bad_then_is_refused_before_it_runs() {
    let dir = scratch("child");
    let child_dir = dir.join("child");
    std::fs::create_dir_all(&child_dir).unwrap();
    let child = playbook_with_bad_then(&child_dir, " []\n");

    let parent = dir.join("parent.yaml");
    let mut yaml = header("case_then_parent", &dir);
    yaml.push_str(&format!(
        "  - step: call\n    tool:\n      kind: playbook\n      path: \"{}\"\n",
        child.display()
    ));
    std::fs::write(&parent, yaml).unwrap();

    let msg = run_err(parent);
    assert!(msg.contains("step 'route': case[1].then: an empty list"), "{msg}");
    assert!(!child_dir.join("STARTED").exists(), "the child ran a step first");
    std::fs::remove_dir_all(&dir).ok();
}

// --------------------------------------------------------------------------
// Follow-up (not fixed here)
// --------------------------------------------------------------------------

/// `else` runs its routes, stops evaluating later cases, and leaves
/// `case_matched` false, so the step's own `next:` ALSO runs: one unmatched
/// case with an `else` double-routes.  Today this run executes
/// `start, fallback, other`.
///
/// Follow-up issue: "local runtime: case `else` also runs the step's own
/// `next:`" (text in the PR description for plan issue #5). Un-ignore this
/// test in the PR that fixes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "follow-up: case `else` also runs the step's own next (plan issue #5 follow-up)"]
async fn else_does_not_also_run_the_step_next() {
    let dir = scratch("else");
    let mut yaml = header("case_then_else", &dir);
    yaml.push_str("  - step: start\n");
    yaml.push_str(&touch("STARTED"));
    yaml.push_str(
        "    case:\n      - when: \"{{ false }}\"\n        then:\n          - step: done\n        else:\n          - step: fallback\n    next: other\n",
    );
    yaml.push_str("  - step: done\n");
    yaml.push_str(&touch("DONE"));
    yaml.push_str("  - step: fallback\n");
    yaml.push_str(&touch("FALLBACK"));
    yaml.push_str("  - step: other\n");
    yaml.push_str(&touch("OTHER"));
    let pb = dir.join("playbook.yaml");
    std::fs::write(&pb, yaml).unwrap();

    let outcome = run_ok(pb);
    assert_eq!(outcome.executed_steps, steps(&["start", "fallback"]));
    assert!(
        !dir.join("OTHER").exists(),
        "else double-routed into the step's own next"
    );
    std::fs::remove_dir_all(&dir).ok();
}
