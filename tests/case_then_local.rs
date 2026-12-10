//! Case `then:` blocks in the local runtime (plan issue #5).
//!
//! - `then: [..routes..]` routes. It used to parse as the free-form map
//!   variant, match the case, route nowhere and suppress the step's own
//!   `next:`, ending the branch silently.
//! - `then: {next: ...}` keeps working, with one route or a list.
//! - A scalar, a wrong type, a missing `next` / `when`, an empty list, a
//!   `pipe` (`pipe: ~` included) or a route to a step the playbook does not
//!   have is refused when the playbook loads, before any step runs, naming
//!   the step and the case.  That holds at every depth of `then:` and
//!   `else:`.
//! - An unknown key (on the case entry or in any route) follows the
//!   playbook-wide policy (owner decision: warnings until 10.0.0): a
//!   `warning[dialect]:` naming its path, an error before any step runs under
//!   `--strict` / `NOETL_LOCAL_STRICT=1`.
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
    let _scrub = noetl_executor::secret_scrubber::test_lock();
    PlaybookRunner::new(path).with_quiet(true).run().expect("playbook runs")
}

fn run_err(path: PathBuf) -> String {
    let scrub_lock = noetl_executor::secret_scrubber::test_lock();
    let err = PlaybookRunner::new(path)
        .with_quiet(true)
        .run()
        .expect_err("playbook must not load");
    drop(scrub_lock);
    format!("{err:#}")
}

fn run_strict_err(path: PathBuf) -> String {
    let scrub_lock = noetl_executor::secret_scrubber::test_lock();
    let err = PlaybookRunner::new(path)
        .with_quiet(true)
        .with_strict(true)
        .run()
        .expect_err("strict mode must refuse the playbook");
    drop(scrub_lock);
    format!("{err:#}")
}

/// Run the `noetl` binary (`run -r local <extra> <pb>`), never strict from
/// the environment unless `strict_env`.
fn run_bin(dir: &Path, pb: &Path, extra: &[&str], strict_env: bool) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_noetl"));
    cmd.args(["run", "-r", "local"])
        .args(extra)
        .arg(pb)
        .env("HOME", dir)
        .env("NOETL_LOCAL_DIR", dir.join("local"));
    if strict_env {
        cmd.env("NOETL_LOCAL_STRICT", "1");
    } else {
        cmd.env_remove("NOETL_LOCAL_STRICT");
    }
    cmd.output().expect("noetl binary runs")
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

/// A case then-list in a playbook whose shell tool uses `command:` (one
/// script, one process: noetl/tools#126) still routes.  (noetl/cli#126 tested
/// the old `command` alias rewrite here; this branch has no rewrite.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_then_list_routes_in_a_playbook_using_the_shell_command_alias() {
    let dir = scratch("list-command-alias");
    let pb = playbook_with_then(&dir, "case_then_alias", "          - step: done\n");
    let yaml = std::fs::read_to_string(&pb).unwrap();
    let aliased = yaml.replacen("      cmds:\n        - |\n", "      command: |\n", 1);
    assert_ne!(yaml, aliased);
    std::fs::write(&pb, aliased).unwrap();
    let outcome = run_ok(pb);
    assert_eq!(outcome.executed_steps, steps(&["start", "done"]));
    assert!(dir.join("STARTED").exists(), "the `command` script did not run");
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
///
/// Review r4: quiet dominates verbose.  `--json --verbose` gives the same
/// result: exactly one JSON document on stdout (no "Execution Context"
/// block) and only the provenance line on stderr (no case-evaluation
/// chatter).
#[test]
fn quiet_case_routing_prints_nothing_on_stderr() {
    for (case, extra) in [
        ("json", &["--json"][..]),
        ("json-verbose", &["--json", "--verbose"][..]),
    ] {
        let dir = scratch(&format!("quiet-{case}"));
        let pb = playbook_with_then(&dir, "case_then_quiet", "          - step: done\n");
        let out = run_bin(&dir, &pb, extra, false);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{case}: run failed:\n{stderr}");
        // The one line allowed is the CLI's runtime-provenance banner, printed
        // by `noetl run` before the runner starts (on stderr by design, so
        // stdout stays JSON).  Nothing from the runner itself.
        let runner_lines: Vec<&str> = stderr.lines().filter(|l| !l.starts_with("runtime: local (")).collect();
        assert!(runner_lines.is_empty(), "{case}: quiet run wrote to stderr:\n{stderr}");
        // `from_slice` rejects trailing non-whitespace, so this also proves
        // stdout is ONE document with nothing before or after it.
        let outcome: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "{case}: stdout is not exactly one JSON document ({e}):\n{}",
                String::from_utf8_lossy(&out.stdout)
            )
        });
        assert_eq!(outcome["status"], "ok", "{case}");
        assert_eq!(
            outcome["executed_steps"],
            serde_json::json!(["start", "done"]),
            "{case}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// Quiet beats verbose in the library too, whichever builder runs last.
#[test]
fn quiet_dominates_verbose_in_either_builder_order() {
    let a = PlaybookRunner::new(PathBuf::from("x.yaml"))
        .with_verbose(true)
        .with_quiet(true);
    let b = PlaybookRunner::new(PathBuf::from("x.yaml"))
        .with_quiet(true)
        .with_verbose(true);
    assert!(!a.is_verbose() && !b.is_verbose());
    let c = PlaybookRunner::new(PathBuf::from("x.yaml")).with_verbose(true);
    assert!(c.is_verbose());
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
            &["step 'route': case[1].then.pipe: `pipe` inside `case:` cannot run in the local runtime"][..],
        ),
        (
            "pipe",
            "\n          next:\n            - step: done\n          pipe:\n            kind: x\n",
            &[
                "step 'route': case[1].then.pipe: `pipe` inside `case:` cannot run in the local runtime",
                "the server rejects every `case:` block",
                "rewrite the whole `case:` block in the canonical server syntax",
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
        // Review r8: the server rejects every `case:`, so the remedy is never
        // "switch to the distributed runtime".
        assert!(!msg.contains("--runtime distributed"), "{case}: {msg}");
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

/// Typos beside a valid `step`, at every depth and in `else:`.  Each is a
/// `then_yaml` for [`playbook_with_bad_then`] and the path the dialect check
/// reports.
const TYPOS: &[(&str, &str, &str)] = &[
    (
        "whne",
        "\n          - step: done\n            whne: \"{{ false }}\"\n",
        "case[1].then[0].whne",
    ),
    (
        "whne-next-map",
        "\n          next:\n            step: done\n            whne: \"{{ false }}\"\n",
        "case[1].then.next.whne",
    ),
    (
        "whne-nested",
        "\n          - next:\n              - step: done\n                whne: \"{{ false }}\"\n",
        "case[1].then[0].next[0].whne",
    ),
    (
        "whne-else",
        "\n          - step: done\n        else:\n          - step: done\n            whne: x\n",
        "case[1].else[0].whne",
    ),
    (
        "then-map-extra",
        "\n          next: [{step: done}]\n          foo: 1\n",
        "case[1].then.foo",
    ),
];

/// Owner decision (unknown keys warn until 10.0.0), review r3: a typo beside
/// a valid `step` (`then: [{step: done, whne: ...}]`) is ignored by the
/// local parser, so the route is unconditional; it is a `warning[dialect]:`
/// naming the step and the path, and the playbook runs.
#[test]
fn a_typo_beside_a_valid_step_is_a_warning_naming_its_path() {
    for (case, then_yaml, path) in TYPOS {
        let dir = scratch(case);
        let pb = playbook_with_bad_then(&dir, then_yaml);
        let out = run_bin(&dir, &pb, &[], false);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{case}: run failed:\n{stderr}");
        let line = stderr
            .lines()
            .find(|l| l.contains(&format!("unknown key `{path}`")))
            .unwrap_or_else(|| panic!("{case}: no warning for `{path}` in:\n{stderr}"));
        assert!(line.starts_with("warning[dialect]:"), "{case}: {line}");
        assert!(line.contains("step 'route'"), "{case}: {line}");
        assert!(line.contains("ignored by the local runtime"), "{case}: {line}");
        assert!(dir.join("DONE").exists(), "{case}: the route did not run");
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// The same typos are refused under `--strict` (and `NOETL_LOCAL_STRICT=1`)
/// before any step runs, so the unconditional route never fires.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_typo_beside_a_valid_step_is_refused_under_strict_before_any_side_effect() {
    for (case, then_yaml, path) in TYPOS {
        let dir = scratch(case);
        let pb = playbook_with_bad_then(&dir, then_yaml);
        let msg = run_strict_err(pb.clone());
        assert!(msg.contains("error[dialect]:"), "{case}: {msg}");
        assert!(msg.contains(&pb.display().to_string()), "{case}: {msg}");
        assert!(
            msg.contains(&format!("step 'route': unknown key `{path}`")),
            "{case}: missing `{path}` in: {msg}"
        );
        assert!(!dir.join("STARTED").exists(), "{case}: a step ran before the error");
        assert!(!dir.join("DONE").exists(), "{case}: the typo'd route ran");
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// Shape errors are not dialect warnings: a legacy `{then: [...]}` route
/// without `when` never runs, and is a parse error in every mode.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_then_route_without_when_is_refused_before_any_side_effect() {
    let dir = scratch("then-without-when");
    let pb = playbook_with_bad_then(&dir, "\n          - then:\n              - step: done\n");
    let msg = run_err(pb.clone());
    assert!(msg.contains("the playbook does not load"), "{msg}");
    assert!(msg.contains("step 'route'"), "{msg}");
    assert!(msg.contains("workflow[1].case[1]"), "{msg}");
    assert!(msg.contains("then[0]: missing field `when`"), "{msg}");
    // The loader reads the case from a `serde_yaml::Value` (no spans) and
    // takes serde_yaml's position from the text.
    assert!(
        msg.contains(" line ") && msg.contains(" column "),
        "no line/column in: {msg}"
    );
    assert!(!dir.join("STARTED").exists(), "a step ran before the error");
    std::fs::remove_dir_all(&dir).ok();
}

/// Review r3: a case route to a step the playbook does not have used to pass
/// loading, let earlier steps run (side effects included) and fail only when
/// the case matched.  Every case target, at every depth and in `else:`, is
/// checked against the workflow's step names before any step runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_case_route_to_an_unknown_step_is_refused_before_any_side_effect() {
    for (case, then_yaml, needle) in [
        (
            "list",
            "\n          - step: typo\n",
            "step 'route': case[1].then[0]: references unknown step 'typo'",
        ),
        (
            "next-map-one",
            "\n          next:\n            step: typo\n",
            "step 'route': case[1].then.next: references unknown step 'typo'",
        ),
        (
            "next-map-list",
            "\n          next:\n            - step: done\n            - step: typo\n",
            "step 'route': case[1].then.next[1]: references unknown step 'typo'",
        ),
        (
            "nested-conditional",
            "\n          - when: \"{{ true }}\"\n            then:\n              - next:\n                  - step: typo\n",
            "step 'route': case[1].then[0].then[0].next[0]: references unknown step 'typo'",
        ),
        (
            "else",
            "\n          - step: done\n        else:\n          - step: typo\n",
            "step 'route': case[1].else[0]: references unknown step 'typo'",
        ),
    ] {
        let dir = scratch(case);
        let pb = playbook_with_bad_then(&dir, then_yaml);
        let msg = run_err(pb.clone());
        assert!(msg.contains(&pb.display().to_string()), "{case}: {msg}");
        assert!(msg.contains(": 1 problem(s) in case"), "{case}: {msg}");
        assert!(msg.contains(needle), "{case}: missing `{needle}` in: {msg}");
        assert!(
            !dir.join("STARTED").exists(),
            "{case}: the earlier step ran before the unknown target was refused"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    // The unmatched case (case[0], `when: false`) is checked too: a typo
    // there would otherwise surface only on the run where it matches.
    let dir = scratch("unmatched-typo");
    let mut yaml = header("case_then_unknown_unmatched", &dir);
    yaml.push_str("  - step: start\n");
    yaml.push_str(&touch("STARTED"));
    yaml.push_str("    case:\n      - when: \"{{ false }}\"\n        then:\n          - step: typo\n");
    yaml.push_str("    next: done\n  - step: done\n");
    yaml.push_str(&touch("DONE"));
    let pb = dir.join("playbook.yaml");
    std::fs::write(&pb, yaml).unwrap();
    let msg = run_err(pb);
    assert!(
        msg.contains("step 'start': case[0].then[0]: references unknown step 'typo'"),
        "{msg}"
    );
    assert!(!dir.join("STARTED").exists(), "a step ran before the error");
    std::fs::remove_dir_all(&dir).ok();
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
        ("unknown-key", "\n          foo: 1\n", "missing field `next`"),
        (
            "typo",
            "\n          nxt:\n            - step: done\n",
            "missing field `next`",
        ),
        (
            "two-conditions",
            "\n          - step: done\n        rhai: \"true\"\n",
            "`when` and `rhai` together",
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
        // The shared loader (plan issue #6) names the file, the document
        // path and the step.
        assert!(msg.contains("the playbook does not load"), "{case}: {msg}");
        assert!(msg.contains(&pb.display().to_string()), "{case}: {msg}");
        assert!(msg.contains("workflow[1].case[1]"), "{case}: no path in: {msg}");
        assert!(msg.contains("step 'route'"), "{case}: no step name in: {msg}");
        assert!(msg.contains(needle), "{case}: missing `{needle}` in: {msg}");
        assert!(
            !dir.join("STARTED").exists(),
            "{case}: a step ran before the parse error"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// Review r2/r3: an unknown key on the case entry itself (`els:` beside
/// `when` / `then`) used to be dropped without a word, so the fallback never
/// ran.  It is a `warning[dialect]:` naming the step and `case[1].els`, and
/// an error before any step runs under `--strict` / `NOETL_LOCAL_STRICT=1`.
const ELS: &str = "\n          - step: done\n        els:\n          - step: done\n";

#[test]
fn an_unknown_key_on_a_case_entry_is_a_warning_naming_step_and_path() {
    let dir = scratch("els");
    let pb = playbook_with_bad_then(&dir, ELS);
    let out = run_bin(&dir, &pb, &[], false);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "run failed:\n{stderr}");
    assert!(
        stderr.lines().any(|l| l.starts_with("warning[dialect]:")
            && l.contains(&pb.display().to_string())
            && l.contains("step 'route': unknown key `case[1].els`")),
        "{stderr}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// Quiet (`--json`) silences the warning; strict refuses it, quiet or not,
/// from the flag and from the environment.
#[test]
fn an_unknown_case_entry_key_is_silent_when_quiet_and_refused_when_strict() {
    let dir = scratch("els-quiet");
    let pb = playbook_with_bad_then(&dir, ELS);
    let out = run_bin(&dir, &pb, &["--json"], false);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "quiet run failed:\n{stderr}");
    assert!(!stderr.contains("warning[dialect]"), "quiet run warned:\n{stderr}");
    std::fs::remove_dir_all(&dir).ok();

    for (case, extra, env) in [
        ("flag", &["--strict"][..], false),
        ("flag-json", &["--strict", "--json"][..], false),
        ("env-json", &["--json"][..], true),
    ] {
        let dir = scratch(&format!("els-strict-{case}"));
        let pb = playbook_with_bad_then(&dir, ELS);
        let out = run_bin(&dir, &pb, extra, env);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success(),
            "{case}: strict ran a playbook with `els:`:\n{stderr}"
        );
        assert!(
            stderr.contains("error[dialect]:") && stderr.contains("step 'route': unknown key `case[1].els`"),
            "{case}: {stderr}"
        );
        assert!(!dir.join("STARTED").exists(), "{case}: a step ran before the error");
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// Review r8: non-string unknown keys on a case entry, a `then:` map and
/// routes at every depth (including `else:`).  The typed parser used to refuse
/// the whole playbook on them; they are unknown keys like any string typo.
/// Each is a `then_yaml` for [`playbook_with_bad_then`] and the path the
/// dialect check reports (one-line YAML flow).
const NON_STRING_KEYS: &[(&str, &str, &str)] = &[
    (
        "then-map-complex",
        "\n          next: {step: done}\n          ? [extension, key]\n          : ignored\n",
        "case[1].then.[extension, key]",
    ),
    (
        "then-map-number",
        "\n          next: [{step: done}]\n          42: x\n",
        "case[1].then.42",
    ),
    (
        "entry-complex",
        "\n          - step: done\n        ? [extension, key]\n        : ignored\n",
        "case[1].[extension, key]",
    ),
    (
        "entry-bool",
        "\n          - step: done\n        true: x\n",
        "case[1].true",
    ),
    (
        "route-number",
        "\n          - step: done\n            1: x\n",
        "case[1].then[0].1",
    ),
    (
        "next-route-map-key",
        "\n          next:\n            step: done\n            ? {k: v}\n            : x\n",
        "case[1].then.next.{k: v}",
    ),
    (
        "nested-route-complex",
        "\n          - next:\n              - step: done\n                ? [a]\n                : x\n",
        "case[1].then[0].next[0].[a]",
    ),
    (
        "else-route-number",
        "\n          - step: done\n        else:\n          - step: done\n            7: x\n",
        "case[1].else[0].7",
    ),
];

#[test]
fn a_non_string_unknown_case_key_warns_by_default() {
    for (case, then_yaml, path) in NON_STRING_KEYS {
        let dir = scratch(case);
        let pb = playbook_with_bad_then(&dir, then_yaml);
        let out = run_bin(&dir, &pb, &[], false);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{case}: run failed:\n{stderr}");
        let line = stderr
            .lines()
            .find(|l| l.contains(&format!("unknown key `{path}`")))
            .unwrap_or_else(|| panic!("{case}: no warning for `{path}` in:\n{stderr}"));
        assert!(line.starts_with("warning[dialect]:"), "{case}: {line}");
        assert!(line.contains("step 'route'"), "{case}: {line}");
        assert!(dir.join("DONE").exists(), "{case}: the route did not run");
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[test]
fn a_non_string_unknown_case_key_is_silent_when_quiet_and_refused_when_strict() {
    for (case, then_yaml, path) in NON_STRING_KEYS {
        let dir = scratch(&format!("{case}-quiet"));
        let pb = playbook_with_bad_then(&dir, then_yaml);
        let out = run_bin(&dir, &pb, &["--json"], false);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{case}: quiet run failed:\n{stderr}");
        assert!(
            !stderr.contains("warning[dialect]"),
            "{case}: quiet run warned:\n{stderr}"
        );
        assert!(dir.join("DONE").exists(), "{case}: the route did not run");
        std::fs::remove_dir_all(&dir).ok();

        for (mode, extra, env) in [("flag", &["--strict"][..], false), ("env-json", &["--json"][..], true)] {
            let dir = scratch(&format!("{case}-strict-{mode}"));
            let pb = playbook_with_bad_then(&dir, then_yaml);
            let out = run_bin(&dir, &pb, extra, env);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{case}/{mode}: strict ran it:\n{stderr}");
            assert!(
                stderr.contains("error[dialect]:") && stderr.contains(&format!("step 'route': unknown key `{path}`")),
                "{case}/{mode}: {stderr}"
            );
            assert!(!stderr.contains("Failed to parse"), "{case}/{mode}: {stderr}");
            assert!(
                !dir.join("STARTED").exists(),
                "{case}/{mode}: a step ran before the error"
            );
            std::fs::remove_dir_all(&dir).ok();
        }
    }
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
// `else`
// --------------------------------------------------------------------------

/// Review r7 (issues/01): taking a case's `else` routes the step, so the
/// step's own `next:` does not run as well.  This run used to execute
/// `start, fallback, other`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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

/// Two case entries: the first is unmatched and has no `else`, the second is
/// unmatched and takes its `else`.  The `else` routes once; the step's own
/// `next:` does not run.  And an `else` on the first entry still ends case
/// evaluation (unchanged): the later, matching entry is not evaluated.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn else_on_a_later_entry_routes_once_and_an_earlier_else_ends_evaluation() {
    for (case, cases_yaml, expected) in [
        (
            "second-else",
            "    case:\n      - when: \"{{ false }}\"\n        then:\n          - step: done\n      - when: \"{{ false }}\"\n        then:\n          - step: done\n        else:\n          - step: fallback\n",
            ["start", "fallback"],
        ),
        (
            "first-else",
            "    case:\n      - when: \"{{ false }}\"\n        then:\n          - step: done\n        else:\n          - step: fallback\n      - when: \"{{ true }}\"\n        then:\n          - step: done\n",
            ["start", "fallback"],
        ),
    ] {
        let dir = scratch(&format!("else-two-{case}"));
        let mut yaml = header("case_then_else_two", &dir);
        yaml.push_str("  - step: start\n");
        yaml.push_str(&touch("STARTED"));
        yaml.push_str(cases_yaml);
        yaml.push_str("    next: other\n  - step: done\n");
        yaml.push_str(&touch("DONE"));
        yaml.push_str("  - step: fallback\n");
        yaml.push_str(&touch("FALLBACK"));
        yaml.push_str("  - step: other\n");
        yaml.push_str(&touch("OTHER"));
        let pb = dir.join("playbook.yaml");
        std::fs::write(&pb, yaml).unwrap();

        let outcome = run_ok(pb);
        assert_eq!(outcome.executed_steps, steps(&expected), "{case}");
        assert!(dir.join("FALLBACK").exists(), "{case}: the else did not run");
        assert!(!dir.join("DONE").exists(), "{case}: a then ran");
        assert!(
            !dir.join("OTHER").exists(),
            "{case}: else double-routed into the step's own next"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// noetl/cli#129: an unmatched entry without `else` does not end evaluation.
/// The next entry that matches routes the step (first match wins), and the
/// step's own `next:` does not run as well.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unmatched_entry_without_else_falls_through_to_a_later_match() {
    let dir = scratch("no-else-then-match");
    let mut yaml = header("case_then_no_else_then_match", &dir);
    yaml.push_str("  - step: start\n");
    yaml.push_str(&touch("STARTED"));
    yaml.push_str(
        "    case:\n      - when: \"{{ false }}\"\n        then:\n          - step: fallback\n      - when: \"{{ true }}\"\n        then:\n          - step: done\n    next: other\n",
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
    assert_eq!(outcome.executed_steps, steps(&["start", "done"]));
    assert!(dir.join("DONE").exists(), "the matching entry did not route");
    assert!(!dir.join("FALLBACK").exists(), "the unmatched entry routed");
    assert!(
        !dir.join("OTHER").exists(),
        "a matched case double-routed into the step's own next"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// Review r7 (noetl/cli#126): a malformed case in a playbook whose shell tool
/// uses `command:` still reports its line and column (and path and step), and
/// nothing runs.  The loader works on a `serde_yaml::Value`, which has no
/// source spans, so the location is read back from the text.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_malformed_case_keeps_its_line_and_column_beside_the_command_alias() {
    let dir = scratch("alias-location");
    let pb = playbook_with_bad_then(&dir, "\n          - then:\n              - step: done\n");
    let yaml = std::fs::read_to_string(&pb).unwrap();
    let aliased = yaml.replacen("      cmds:\n        - |\n", "      command: |\n", 1);
    assert_ne!(yaml, aliased, "the fixture must use `command:`");
    std::fs::write(&pb, aliased).unwrap();

    let msg = run_err(pb.clone());
    assert!(msg.contains("the playbook does not load"), "{msg}");
    assert!(msg.contains("step 'route': workflow[1].case[1]"), "{msg}");
    assert!(msg.contains("then[0]: missing field `when`"), "{msg}");
    assert!(
        msg.contains(" line ") && msg.contains(" column "),
        "no line/column in: {msg}"
    );
    assert!(!dir.join("STARTED").exists(), "a step ran before the error");
    std::fs::remove_dir_all(&dir).ok();
}
