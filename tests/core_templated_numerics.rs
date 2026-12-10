//! Templated numeric loop / frame fields (noetl/server#617, core 0.3.x).
//!
//! `loop.spec.max_in_flight` and the `loop.spec.frame.*` numbers may be a
//! number or a template string (`NumberOrTemplate<T>`). Core <= 0.2.x refused
//! a template ("invalid type: string, expected ..."); these tests pin that the
//! CLI now parses them, through the same entry point `noetl dsl validate`
//! uses, and that a literal still parses exactly as before.
//!
//! The local runtime reads none of these fields (`mode: cursor`, the only
//! mode that reads `frame.max_rows` / `frame.row_concurrency`, is refused
//! locally), so a templated value never needs rendering here.

use noetl::dsl::local_parse_options;
use noetl::dsl::validate::{validate_str_at, Runtime};
use noetl::PlaybookRunner;
use noetl_orchestrate_core::parse::{parse_playbook_with, ParseOptions, RULE_IGNORED_FIELD, RULE_UNKNOWN_KEY};
use noetl_orchestrate_core::playbook::NumberOrTemplate;
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> (PathBuf, String) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/e2e/core_0_3")
        .join(name);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    (path, text)
}

/// The complete warning set of a verdict, as `(rule, path)` in order.
fn rule_paths(warnings: &[noetl::dsl::Finding]) -> Vec<(&str, &str)> {
    warnings.iter().map(|w| (w.rule, w.path.as_str())).collect()
}

/// Both vendored noetl/e2e fixtures parse: the server's verdict
/// (`--runtime distributed`) has no error, and its warnings are exactly the
/// listed set (rule and path): the core's `ignored_field` warnings for the
/// advisory numeric fields, plus, for state_report_synthetic_load only, an
/// `unknown_key` warning for its `loop.spec.policy` block, a key the core's
/// loop spec does not define. Any other warning fails the test.
#[test]
fn e2e_fixtures_parse_with_the_core() {
    for (name, expected) in [
        (
            "frame_heartbeat_regression.yaml",
            vec![
                (RULE_IGNORED_FIELD, "workflow[2].loop.spec.max_in_flight"),
                (RULE_IGNORED_FIELD, "workflow[2].loop.spec.frame.max_seconds"),
                (RULE_IGNORED_FIELD, "workflow[2].loop.spec.frame.max_bytes"),
                (RULE_IGNORED_FIELD, "workflow[2].loop.spec.frame.lease_seconds"),
                (RULE_IGNORED_FIELD, "workflow[2].loop.spec.frame.heartbeat_seconds"),
                (RULE_IGNORED_FIELD, "workflow[2].loop.spec.frame.process"),
            ],
        ),
        (
            "state_report_synthetic_load.yaml",
            vec![
                (RULE_UNKNOWN_KEY, "workflow[25].loop.spec.policy"),
                (RULE_IGNORED_FIELD, "workflow[25].loop.spec.max_in_flight"),
            ],
        ),
    ] {
        let (path, text) = fixture(name);
        let (errors, warnings) = validate_str_at(&path, &text, Runtime::Distributed, false);
        assert!(errors.is_empty(), "{name}: {errors:?}");
        assert_eq!(rule_paths(&warnings), expected, "{name}: {warnings:?}");
    }
}

/// Both unmodified fixtures parse with the local runtime's parse options
/// (the shared core parser `load_local` uses). `validate --runtime local`
/// refuses these fixtures for their python / postgres tools before it reaches
/// that parser, so this calls it directly.
#[test]
fn e2e_fixtures_parse_with_local_parse_options() {
    for name in ["frame_heartbeat_regression.yaml", "state_report_synthetic_load.yaml"] {
        let (_, text) = fixture(name);
        if let Err(e) = parse_playbook_with(&text, &local_parse_options()) {
            panic!("{name}: local parse error: {e}");
        }
    }
}

/// `noetl dsl validate --runtime local` refuses both fixtures only for what
/// the local runtime cannot run (python / postgres kinds, tool policy rules),
/// never for a numeric field.
#[test]
fn e2e_fixtures_are_refused_locally_only_for_runtime_limits() {
    for name in ["frame_heartbeat_regression.yaml", "state_report_synthetic_load.yaml"] {
        let (path, text) = fixture(name);
        let (errors, _) = validate_str_at(&path, &text, Runtime::Local, false);
        assert!(!errors.is_empty(), "{name}: expected a local runtime refusal");
        for e in &errors {
            assert!(
                e.starts_with("uses tool kinds the local runtime cannot run")
                    || e.contains("tool policy rules are not supported by the local runtime"),
                "{name}: unexpected local error: {e}"
            );
            for needle in [
                "invalid type",
                "Parse error",
                "max_in_flight",
                "lease_seconds",
                "heartbeat_seconds",
            ] {
                assert!(!e.contains(needle), "{name}: {e}");
            }
        }
    }
}

const HEAD: &str = "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: templated\n  path: tests/templated\n";

fn loop_doc(max_in_flight: &str, lease_seconds: &str) -> String {
    format!(
        "{HEAD}workload:\n  conc: 2\n  lease: 120\nworkflow:\n  - step: start\n    loop:\n      in: \"[1, 2, 3]\"\n      \
         iterator: n\n      spec:\n        mode: parallel\n        max_in_flight: {max_in_flight}\n        frame:\n          \
         lease_seconds: {lease_seconds}\n    tool: {{ kind: shell, cmds: ['echo {{{{ n }}}}'] }}\n"
    )
}

/// A templated `max_in_flight` / `frame.lease_seconds` parses as a template,
/// a literal as the same number as before, and both give the same findings.
#[test]
fn templated_and_literal_numerics_parse() {
    let literal = loop_doc("2", "120");
    let templated = loop_doc("\"{{ workload.conc }}\"", "'{{ workload.lease }}'");

    let spec = |doc: &str| {
        let pb = parse_playbook_with(doc, &ParseOptions::default())
            .expect("core parses it")
            .playbook;
        pb.workflow[0].r#loop.as_ref().unwrap().spec.clone().unwrap()
    };
    let lit = spec(&literal);
    assert_eq!(lit.max_in_flight, Some(NumberOrTemplate::Number(2)));
    assert_eq!(
        lit.frame.as_ref().unwrap().lease_seconds,
        Some(NumberOrTemplate::Number(120.0))
    );
    let tpl = spec(&templated);
    assert_eq!(
        tpl.max_in_flight,
        Some(NumberOrTemplate::Template("{{ workload.conc }}".to_string()))
    );
    assert_eq!(
        tpl.frame.as_ref().unwrap().lease_seconds,
        Some(NumberOrTemplate::Template("{{ workload.lease }}".to_string()))
    );

    for runtime in [Runtime::Local, Runtime::Distributed] {
        let verdict = |doc: &str| {
            let (errors, warnings) = validate_str_at(Path::new("pb.yaml"), doc, runtime, false);
            assert!(errors.is_empty(), "{runtime:?}: {errors:?}");
            warnings.into_iter().map(|w| (w.rule, w.path)).collect::<Vec<_>>()
        };
        let lit = verdict(&literal);
        assert_eq!(lit, verdict(&templated), "{runtime:?}");
        if runtime == Runtime::Distributed {
            assert!(
                lit.iter()
                    .any(|(r, p)| *r == RULE_IGNORED_FIELD && p == "workflow[0].loop.spec.max_in_flight"),
                "{lit:?}"
            );
        }
    }
}

/// The local runtime does not read `max_in_flight`: a templated value runs
/// exactly like a literal one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn templated_max_in_flight_runs_locally_like_a_literal() {
    let dir = tempfile::tempdir().unwrap();
    let run = |doc: String, file: &str| {
        let path = dir.path().join(file);
        std::fs::write(&path, doc).unwrap();
        let _scrub = noetl_executor::secret_scrubber::test_lock();
        PlaybookRunner::new(path)
            .with_quiet(true)
            .run()
            .expect("playbook runs")
            .step_results
            .get("start")
            .cloned()
            .expect("loop result")
    };
    let lit = run(loop_doc("2", "120"), "literal.yaml");
    let tpl = run(
        loop_doc("\"{{ workload.conc }}\"", "'{{ workload.lease }}'"),
        "templated.yaml",
    );
    assert_eq!(lit, tpl);
}
