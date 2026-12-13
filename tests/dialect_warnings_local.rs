//! The local runtime stops ignoring things silently (plan issue #6, PR 1;
//! updated for the shared core parser, PR 4).
//!
//! - A bare `next: name` (and `next: [a, b]`) routes, as on the server.
//! - A `next:` the grammar does not accept is a load-time error naming the step.
//! - Constructs the server ignores or rejects (router-arc `args`, `case`, step
//!   `vars`) each print one `warning[dialect]:` line naming the step,
//!   suppressed by quiet (`--json`), and refused before any step runs in strict
//!   mode (`--strict` or `NOETL_LOCAL_STRICT=1`).  `loop` and step / arc `set`
//!   are no longer findings: the local runtime runs them with server semantics
//!   (tests/dialect_parity_local.rs).
//!
//! Warnings are asserted on the real binary's stderr; routing and errors run
//! in-process.

use noetl::PlaybookRunner;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A fresh scratch directory per test.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "noetl-dialect-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Header shared by every playbook here.  `workload.out` is the scratch dir
/// the shell steps write their markers into.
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
  items: "[1, 2]"
workflow:
"#,
        out = out.display()
    )
}

/// A shell step body that touches `<out>/<marker>` and echoes the marker.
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

/// [`touch`] as a one-task pipeline: the step's `tool:` is a list, so its
/// result is the pipeline's, not a single shell call's, and a bare `{{ <step> }}`
/// or `{{ <step>.<field> }}` reference to it is not a `local_runtime`
/// result-shape finding (noetl/cli#133).
fn touch_task(marker: &str) -> String {
    format!(
        r#"    tool:
      - name: touch
        kind: shell
        cmds:
          - |
            set -eu
            touch "{{{{ workload.out }}}}/{marker}"
            echo {marker}
"#
    )
}

/// Every construct the dialect check reports, once each, on named steps.
/// The run itself succeeds: warnings never change what the runtime does.
fn every_construct(dir: &Path) -> PathBuf {
    let mut yaml = header("dialect_every_construct", dir);
    yaml.push_str("  - step: start\n");
    yaml.push_str(&touch("STARTED"));
    yaml.push_str(
        r#"    set:
      a: 1
    next:
      arcs:
        - step: looped
          args:
            k: v
          set:
            b: 2
  - step: looped
    loop:
      in: "{{ workload.items }}"
      iterator: it
    vars:
      v: "x"
"#,
    );
    yaml.push_str(&touch("LOOPED"));
    yaml.push_str(
        r#"    case:
      - when: "{{ true }}"
        then:
          next:
            - step: done
  - step: done
"#,
    );
    yaml.push_str(&touch("DONE"));
    let path = dir.join("playbook.yaml");
    std::fs::write(&path, yaml).unwrap();
    path
}

/// The real `noetl` binary, `run -r local`, with HOME pointed at the scratch
/// dir so no user config is read, and strict mode off unless `env` sets it.
fn noetl_run(dir: &Path, playbook: &Path, extra: &[&str], env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_noetl"));
    cmd.arg("run")
        .arg("-r")
        .arg("local")
        .args(extra)
        .arg(playbook)
        .env("HOME", dir)
        .env("NOETL_LOCAL_DIR", dir.join("local"))
        .env_remove("NOETL_LOCAL_STRICT");
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().expect("noetl binary runs")
}

fn dialect_lines(stderr: &str) -> Vec<&str> {
    stderr.lines().filter(|l| l.starts_with("warning[dialect]:")).collect()
}

#[test]
fn each_warning_fires_once_with_its_step_name() {
    let dir = scratch("every");
    let pb = every_construct(&dir);
    let out = noetl_run(&dir, &pb, &[], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "run failed:\n{stderr}");

    let lines = dialect_lines(&stderr);
    let expected = [
        ("start", "next.arcs[0].args is ignored. Use 'set:' on the arc"),
        ("looped", "step `vars` is ignored by the server; use `set`"),
        (
            "looped",
            "`case:` is rejected by the server and is deprecated in the local runtime; it will be removed \
             in 10.0.0 (the next major release, after at least two 9.x minor releases of warnings)",
        ),
    ];
    assert_eq!(lines.len(), expected.len(), "dialect lines:\n{}", lines.join("\n"));
    for (step, msg) in expected {
        let hits: Vec<&&str> = lines
            .iter()
            .filter(|l| l.contains(&format!("step '{step}': ")) && l.contains(msg))
            .collect();
        assert_eq!(hits.len(), 1, "expected one `{msg}` on step '{step}', got:\n{stderr}");
    }
    // Each line names the playbook file, so a sub-playbook's findings are
    // attributable.
    assert!(lines.iter().all(|l| l.contains(&pb.display().to_string())));

    // Warnings do not change behaviour: everything still ran.
    for m in ["STARTED", "LOOPED", "DONE"] {
        assert!(dir.join(m).exists(), "{m} missing");
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn quiet_suppresses_dialect_warnings() {
    let dir = scratch("quiet");
    let pb = every_construct(&dir);
    // `--json` sets the runner's quiet mode: stdout is the outcome envelope.
    // stderr is not empty: `noetl run` always prints its one `runtime:`
    // provenance line.  That line, and nothing else, is the whole of stderr.
    let out = noetl_run(&dir, &pb, &["--json"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "run failed:\n{stderr}");
    assert_eq!(stderr, "runtime: local (--runtime flag)\n", "quiet stderr");
    let outcome: serde_json::Value = serde_json::from_slice(&out.stdout).expect("stdout is the JSON outcome");
    assert_eq!(outcome["status"], "ok");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn strict_env_refuses_before_any_step_runs() {
    let dir = scratch("strict-env");
    let pb = every_construct(&dir);
    let out = noetl_run(&dir, &pb, &[], &[("NOETL_LOCAL_STRICT", "1")]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "strict run succeeded:\n{stderr}");
    assert!(stderr.contains("error[dialect]:"), "{stderr}");
    assert!(stderr.contains("refuses 3 construct(s)"), "{stderr}");
    assert!(stderr.contains("step 'looped': `case:` is rejected"), "{stderr}");
    assert!(
        !dir.join("STARTED").exists(),
        "the first step ran before the strict check"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn strict_flag_refuses_before_any_step_runs() {
    let dir = scratch("strict-flag");
    let pb = every_construct(&dir);
    let out = noetl_run(&dir, &pb, &["--strict"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "strict run succeeded:\n{stderr}");
    assert!(stderr.contains("error[dialect]:"), "{stderr}");
    assert!(
        !dir.join("STARTED").exists(),
        "the first step ran before the strict check"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// Step `spec.timeout` / `spec.on_error`: one finding each, not one from the
/// core parser plus one from the CLI (review r5 #5); `--strict` refuses two.
#[test]
fn step_timeout_and_on_error_are_reported_once_each() {
    let dir = scratch("spec-once");
    let mut yaml = header("dialect_spec_once", &dir);
    yaml.push_str("  - step: start\n");
    yaml.push_str(&touch("STARTED"));
    yaml.push_str("    spec:\n      timeout: 30\n      on_error: continue\n");
    let pb = dir.join("playbook.yaml");
    std::fs::write(&pb, yaml).unwrap();

    let out = noetl_run(&dir, &pb, &[], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "run failed:\n{stderr}");
    let lines = dialect_lines(&stderr);
    assert_eq!(lines.len(), 2, "dialect lines:\n{}", lines.join("\n"));
    for field in ["timeout", "on_error"] {
        let n = lines.iter().filter(|l| l.contains(&format!("spec.{field}"))).count();
        assert_eq!(n, 1, "spec.{field} reported {n} times:\n{stderr}");
    }

    std::fs::remove_file(dir.join("STARTED")).ok();
    let out = noetl_run(&dir, &pb, &["--strict"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "strict run succeeded:\n{stderr}");
    assert!(stderr.contains("refuses 2 construct(s)"), "{stderr}");
    assert!(!dir.join("STARTED").exists(), "a step ran before the strict check");
    std::fs::remove_dir_all(&dir).ok();
}

/// A root `keychain:` entry the local runtime cannot resolve is one
/// `local_runtime` finding, and `--strict` refuses it before any step runs
/// (review r5 #1).
#[test]
fn a_root_keychain_is_one_local_runtime_finding() {
    let dir = scratch("keychain");
    let mut yaml = header("dialect_keychain", &dir);
    yaml.push_str("  - step: start\n");
    yaml.push_str(&touch("STARTED"));
    yaml.push_str("keychain:\n  - name: api\n    map: {token: API_TOKEN}\n");
    let pb = dir.join("playbook.yaml");
    std::fs::write(&pb, &yaml).unwrap();

    let out = noetl_run(&dir, &pb, &[], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "run failed:\n{stderr}");
    let lines = dialect_lines(&stderr);
    assert_eq!(lines.len(), 1, "dialect lines:\n{}", lines.join("\n"));
    assert!(
        lines[0].contains("`keychain:` entry `api`: the entry has neither `provider:` nor `credential:`"),
        "{}",
        lines[0]
    );

    std::fs::remove_file(dir.join("STARTED")).ok();
    let out = noetl_run(&dir, &pb, &["--strict"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "strict run succeeded:\n{stderr}");
    assert!(
        stderr.contains("error[dialect]:") && stderr.contains("keychain"),
        "{stderr}"
    );
    assert!(!dir.join("STARTED").exists(), "a step ran before the strict check");

    // A resolvable entry (`provider: gcp`, `credential:`) is nothing to report.
    std::fs::write(
        &pb,
        yaml.split("keychain:").next().unwrap().to_string()
            + "keychain:
  - name: g
    provider: gcp
  - name: c
    credential: x
",
    )
    .unwrap();
    let out = noetl_run(&dir, &pb, &["--strict"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success() && dialect_lines(&stderr).is_empty(), "{stderr}");

    // An empty `keychain: []` is nothing to report.
    std::fs::write(
        &pb,
        yaml.split("keychain:").next().unwrap().to_string() + "keychain: []\n",
    )
    .unwrap();
    let out = noetl_run(&dir, &pb, &[], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(dialect_lines(&stderr).is_empty(), "{stderr}");
    std::fs::remove_dir_all(&dir).ok();
}

/// The server's `<name>.data` result alias renders locally (noetl/cli#131,
/// replacing the review r5 #2 findings): for a flat object result,
/// `{{ a.data.x }}` and `{{ a.x }}` are the same value, in a shell command
/// and in a `when:`; a result with its own `data` field keeps it.  No dialect
/// warning, and `--strict` runs it.  (`steps.<name>` is the server's result
/// envelope, not bound locally: see the findings test below.)
#[test]
fn server_result_aliases_render_locally() {
    let dir = scratch("aliases");
    let mut yaml = header("dialect_aliases", &dir);
    yaml.push_str(
        r#"  - step: start
    tool: {kind: noop, result: {id: 7, status: ok}}
    next: own
  - step: own
    tool: {kind: noop, result: {data: {id: 1}, id: 2}}
    next: use
  - step: use
    tool:
      kind: shell
      cmds:
        - echo "{{ start.data.id }} {{ start.id }} {{ start.data.status }} {{ own.data.id }} {{ own.id }}" > "{{ workload.out }}/ECHO"
    next:
      arcs:
        - {step: via_data, when: "{{ start.data.status == 'ok' }}"}
        - {step: done}
  - step: via_data
"#,
    );
    yaml.push_str(&touch("VIA_DATA"));
    yaml.push_str("    next: done\n  - step: done\n    tool: {kind: noop}\n");
    let pb = dir.join("playbook.yaml");
    std::fs::write(&pb, yaml).unwrap();

    for extra in [&[][..], &["--strict"][..]] {
        for marker in ["ECHO", "VIA_DATA"] {
            std::fs::remove_file(dir.join(marker)).ok();
        }
        let out = noetl_run(&dir, &pb, extra, &[]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{extra:?}: run failed:\n{stderr}");
        assert!(dialect_lines(&stderr).is_empty(), "{extra:?}: {stderr}");
        let echoed = std::fs::read_to_string(dir.join("ECHO")).expect("the shell step ran");
        assert_eq!(echoed.trim(), "7 7 ok 1 2", "{extra:?}");
        assert!(
            dir.join("VIA_DATA").exists(),
            "{extra:?}: `<step>.data` guard was false"
        );
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// noetl/cli#131 review r4 #2: a pipeline step's result is the `{label:
/// result}` map, which the server flattens (orchestrate-core
/// `flatten_task_sequence_data`) before binding it: `{t: {x: 1}}` gives
/// `step.x` and `step.data.x`, and `step.t.x` stays.  On a collision the
/// later label (sorted) wins; a task's own `data` field is the step's
/// `data`.  The same in a shell command and in a guard, quiet under
/// `--strict`.
#[test]
fn pipeline_results_are_flattened_like_the_server() {
    let dir = scratch("pipeline-flatten");
    let mut yaml = header("dialect_pipeline_flatten", &dir);
    yaml.push_str(
        r#"  - step: start
    tool:
      - name: t
        kind: noop
        result: {x: 1, s: ok}
    next: two
  - step: two
    tool:
      - name: t2
        kind: noop
        result: {x: 2}
      - name: t1
        kind: noop
        result: {x: 1, y: 5}
    next: own
  - step: own
    tool:
      - name: t
        kind: noop
        result: {data: {k: 3}, status: ok}
    next: use
  - step: use
    tool:
      kind: shell
      cmds:
        - echo "{{ start.x }} {{ start.data.x }} {{ start.t.x }} {{ two.x }} {{ two.y }} {{ two.data.x }} {{ own.data.k }} {{ own.status }}" > "{{ workload.out }}/ECHO"
    next:
      arcs:
        - {step: via_flat, when: "{{ start.s == 'ok' and start.data.s == 'ok' }}"}
        - {step: done}
  - step: via_flat
"#,
    );
    yaml.push_str(&touch("VIA_FLAT"));
    yaml.push_str("    next: done\n  - step: done\n    tool: {kind: noop}\n");
    let pb = dir.join("playbook.yaml");
    std::fs::write(&pb, yaml).unwrap();

    for extra in [&[][..], &["--strict"][..]] {
        for marker in ["ECHO", "VIA_FLAT"] {
            std::fs::remove_file(dir.join(marker)).ok();
        }
        let out = noetl_run(&dir, &pb, extra, &[]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{extra:?}: run failed:\n{stderr}");
        assert!(dialect_lines(&stderr).is_empty(), "{extra:?}: {stderr}");
        let echoed = std::fs::read_to_string(dir.join("ECHO")).expect("the shell step ran");
        assert_eq!(echoed.trim(), "1 1 1 2 5 2 3 ok", "{extra:?}");
        assert!(dir.join("VIA_FLAT").exists(), "{extra:?}: flattened guard was false");
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// noetl/cli#131 review r2 #1: after a fan-out `start -> [a, b]`, a
/// `final_step` run after quiescence (on the parent context the branches'
/// results are absorbed into) renders `a.data.x` and `a.x`.
#[test]
fn fan_out_result_aliases_reach_the_final_step() {
    let dir = scratch("fanout-aliases");
    let mut yaml = header("dialect_fanout_aliases", &dir).replace(
        "  version: noetl-runtime/1\n",
        "  version: noetl-runtime/1\n  spec: {final_step: fin}\n",
    );
    yaml.push_str(
        r#"  - step: start
    tool: {kind: noop}
    next: [a, b]
  - step: a
    tool: {kind: noop, result: {x: 1}}
  - step: b
    tool: {kind: noop, result: {x: 2}}
  - step: fin
    tool:
      kind: shell
      cmds:
        - echo "{{ a.data.x }} {{ a.x }} {{ b.data.x }} {{ b.x }}" > "{{ workload.out }}/ECHO"
"#,
    );
    let pb = dir.join("playbook.yaml");
    std::fs::write(&pb, yaml).unwrap();
    for extra in [&[][..], &["--strict"][..]] {
        std::fs::remove_file(dir.join("ECHO")).ok();
        let out = noetl_run(&dir, &pb, extra, &[]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{extra:?}: run failed:\n{stderr}");
        let echoed = std::fs::read_to_string(dir.join("ECHO")).expect("the final step ran");
        assert_eq!(echoed.trim(), "1 1 2 2", "{extra:?}");
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// noetl/cli#131 review r1 #1 / r4 #1: the local renderer binds `<step>.data`
/// in dotted form only, so a bracket-form `start['data'].id` is one
/// `local_runtime` finding; `steps.<name>` is the server's result envelope,
/// which the local runtime does not produce, so every `steps` reference,
/// dotted or bracket, is one too (the server's `steps.start.id` would read
/// the envelope, not the user's `id`).  For `run` and `dsl validate --runtime
/// local`; `--strict` refuses them before any step runs.  The dotted
/// `<step>.data` stays quiet (test above).
#[test]
fn bracket_form_result_aliases_are_findings() {
    let dir = scratch("bracket-aliases");
    let mut yaml = header("dialect_bracket_aliases", &dir);
    yaml.push_str("  - step: start\n");
    yaml.push_str(&touch("STARTED"));
    yaml.push_str(
        r#"    next:
      - step: use
        when: "{{ steps['start'] }}"
  - step: use
    tool:
      kind: shell
      cmds:
        - echo "{{ steps["start"].id }} {{ start['data'].id }} {{ steps.start.id }}"
"#,
    );
    let pb = dir.join("playbook.yaml");
    std::fs::write(&pb, yaml).unwrap();
    let pb_s = pb.to_str().unwrap();
    let wanted = [
        ("`steps['start']`", "result envelope"),
        ("`steps[\"start\"].id`", "result envelope"),
        ("`start['data'].id`", "only in dotted form"),
        ("`steps.start.id`", "result envelope"),
    ];

    let out = noetl_run(&dir, &pb, &[], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "run failed:\n{stderr}");
    let lines = dialect_lines(&stderr);
    assert_eq!(lines.len(), 4, "{stderr}");
    for (line, (want, why)) in lines.iter().zip(wanted) {
        assert!(line.contains(want) && line.contains(why), "{want}: {stderr}");
    }

    std::fs::remove_file(dir.join("STARTED")).ok();
    let out = noetl_run(&dir, &pb, &["--strict"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "strict run succeeded:\n{stderr}");
    assert!(stderr.contains("refuses 4 construct(s)"), "{stderr}");
    assert!(!dir.join("STARTED").exists(), "a step ran before the strict check");

    let val = noetl_validate(&dir, &["--json", pb_s]);
    assert!(val.status.success(), "{}", String::from_utf8_lossy(&val.stderr));
    let v: serde_json::Value = serde_json::from_slice(&val.stdout).unwrap();
    let messages: Vec<&str> = v[0]["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|w| w["rule"] == "local_runtime")
        .map(|w| w["message"].as_str().unwrap())
        .collect();
    assert_eq!(messages.len(), 4, "{v:#}");
    for (message, (want, why)) in messages.iter().zip(wanted) {
        assert!(message.contains(want) && message.contains(why), "{want}: {v:#}");
    }

    let val = noetl_validate(&dir, &["--strict", pb_s]);
    let val_out = String::from_utf8_lossy(&val.stdout);
    assert!(!val.status.success(), "validate --strict accepted it:\n{val_out}");
    assert!(val_out.contains("strict mode refuses 4 warning(s)"), "{val_out}");
    std::fs::remove_dir_all(&dir).ok();
}

/// Review r7 #2: steps `a` and `a.data` both bind `a.data.x` (`a`'s result
/// alias, `a.data`'s own field).  The explicit step wins whichever completes
/// first (sequential in both orders, and a fan-out), and the name is one
/// `local_runtime` finding naming both steps, for `run` and `dsl validate
/// --runtime local`; `--strict` refuses it.
#[test]
fn a_step_named_like_a_data_alias_is_deterministic_and_a_finding() {
    let a = "  - step: a\n    tool: {kind: noop, result: {x: alias, y: alias}}\n";
    let a_data = "  - step: a.data\n    tool: {kind: noop, result: {x: step}}\n";
    let echo = r#"    tool:
      kind: shell
      cmds:
        - echo "{{ a.data.x }} {{ a.x }}" > "{{ workload.out }}/ECHO"
"#;
    let orders = [
        format!("  - step: start\n    tool: {{kind: noop}}\n    next: a\n{a}    next: a.data\n{a_data}    next: use\n  - step: use\n{echo}"),
        format!("  - step: start\n    tool: {{kind: noop}}\n    next: a.data\n{a_data}    next: a\n{a}    next: use\n  - step: use\n{echo}"),
        format!("  - step: start\n    tool: {{kind: noop}}\n    next: [a, a.data]\n{a}    next: use\n{a_data}    next: use\n  - step: use\n{echo}"),
    ];
    for (i, body) in orders.iter().enumerate() {
        let dir = scratch(&format!("data-collision-{i}"));
        let mut yaml = header(&format!("dialect_data_collision_{i}"), &dir);
        yaml.push_str(body);
        let pb = dir.join("playbook.yaml");
        std::fs::write(&pb, yaml).unwrap();

        let out = noetl_run(&dir, &pb, &[], &[]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{i}: run failed:\n{stderr}");
        let echoed = std::fs::read_to_string(dir.join("ECHO")).expect("the use step ran");
        assert_eq!(echoed.trim(), "step alias", "{i}");
        let lines = dialect_lines(&stderr);
        assert_eq!(lines.len(), 1, "{i}: {stderr}");
        assert!(
            lines[0].contains("step 'a.data'") && lines[0].contains("collides with step `a`'s result alias `a.data`"),
            "{i}: {stderr}"
        );

        std::fs::remove_file(dir.join("ECHO")).ok();
        let out = noetl_run(&dir, &pb, &["--strict"], &[]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{i}: strict run succeeded:\n{stderr}");
        assert!(stderr.contains("refuses 1 construct(s)"), "{i}: {stderr}");
        assert!(!dir.join("ECHO").exists(), "{i}: a step ran before the strict check");

        let pb_s = pb.to_str().unwrap();
        let val = noetl_validate(&dir, &["--json", pb_s]);
        assert!(val.status.success(), "{}", String::from_utf8_lossy(&val.stderr));
        let v: serde_json::Value = serde_json::from_slice(&val.stdout).unwrap();
        let found: Vec<&serde_json::Value> = v[0]["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|w| w["rule"] == "local_runtime")
            .collect();
        assert_eq!(found.len(), 1, "{i}: {v:#}");
        assert!(
            found[0]["message"]
                .as_str()
                .unwrap()
                .contains("a step named `a.data` collides with step `a`'s result alias"),
            "{i}: {v:#}"
        );
        let val = noetl_validate(&dir, &["--strict", pb_s]);
        let val_out = String::from_utf8_lossy(&val.stdout);
        assert!(!val.status.success(), "{i}: validate --strict accepted it:\n{val_out}");
        assert!(val_out.contains("strict mode refuses 1 warning(s)"), "{i}: {val_out}");
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// `noetl dsl validate --runtime local`, isolated like [`noetl_run`].
fn noetl_validate(dir: &Path, extra: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_noetl"))
        .args(["dsl", "validate", "--runtime", "local"])
        .args(extra)
        .env("HOME", dir)
        .env("NOETL_LOCAL_DIR", dir.join("local"))
        .env_remove("NOETL_LOCAL_STRICT")
        .output()
        .expect("noetl binary runs")
}

/// `noetl dsl validate --runtime local --json` on one playbook: its warnings.
fn validate_warnings(dir: &Path, playbook: &Path) -> Vec<String> {
    let out = Command::new(env!("CARGO_BIN_EXE_noetl"))
        .args(["dsl", "validate", "--runtime", "local", "--json"])
        .arg(playbook)
        .env("HOME", dir)
        .env("NOETL_LOCAL_DIR", dir.join("local"))
        .env_remove("NOETL_LOCAL_STRICT")
        .output()
        .expect("noetl binary runs");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "validate failed:\n{stdout}");
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("validate --json");
    assert_eq!(v[0]["valid"], true, "{v:#}");
    v[0]["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w.as_str().map(str::to_string).unwrap_or_else(|| w.to_string()))
        .collect()
}

/// noetl/cli#132 (after owner decision P12c): a guard sees the names the
/// server's guard context binds, with the server's values: a bare
/// `{{ <step> }}`, `event.name` on a loop step's `next:`, `path`
/// (`metadata.path`), the whole `ctx` / `workload`, and a path at any depth
/// (array indexes included), with the server's precedence when a workload key
/// has the same name.
/// Those guards evaluate as on the server and are quiet in `run` and in `dsl
/// validate --runtime local`; `--strict` runs them.  A name with no local
/// value (`execution_id`, `catalog_id`, `version`) or bound only elsewhere
/// (`event` outside a loop step's `next:`) is still false locally and one
/// `local_runtime` finding, refused by `--strict` before any step runs.
#[test]
fn guards_on_server_bound_names_follow_the_server() {
    // (name, start is a loop step, guard, finding, the guard is true)
    let cases = [
        ("bare-step", false, "{{ start }}", None, true),
        ("event", true, "{{ event.name == 'loop.done' }}", None, true),
        ("path", false, "{{ path == 'tests/dialect_guard_path' }}", None, true),
        ("whole-ctx", false, "{{ ctx }}", None, true),
        ("whole-workload", false, "{{ workload }}", None, true),
        ("not-whole-workload", false, "{{ not workload }}", None, false),
        (
            "deep-path",
            false,
            "{{ cfg.a.b.c.d.e == 'deep' and workload.cfg.a.b.c.d.e == 'deep' }}",
            None,
            true,
        ),
        ("deep-path-missing", false, "{{ cfg.a.b.c.d.x }}", None, false),
        (
            "deep-array",
            false,
            "{{ rows.0.a.b.c.d.e == 'deep' and workload.rows.0.a.b.c.d.e == 'deep' and ctx.rows.0.a.b.c.d.e == 'deep' }}",
            None,
            true,
        ),
        ("deep-array-missing", false, "{{ rows.1.a.b.c.d.e }}", None, false),
        // Review r1 #1, the server's precedence: `metadata.path` over the
        // workload key `path`, the step result over the workload key `start`.
        (
            "path-over-workload",
            false,
            "{{ path == 'tests/dialect_guard_path_over_workload' }}",
            None,
            true,
        ),
        // `start.w` is the workload's `1` locally before the fix; the step's
        // result has no `w`.
        ("step-over-workload", false, "{{ start.w }}", None, false),
        ("bound", false, "{{ workload.items and out }}", None, true),
        ("metadata", false, "{{ execution_id }}", Some("`execution_id`"), false),
        (
            "event-not-loop",
            false,
            "{{ event.name == 'loop.done' }}",
            Some("`event.name`"),
            false,
        ),
    ];
    for (name, is_loop, guard, want, fires) in cases {
        let dir = scratch(&format!("guard-{name}"));
        let mut yaml = header(&format!("dialect_guard_{}", name.replace('-', "_")), &dir).replace(
            "workload:\n",
            "workload:\n  cfg: {a: {b: {c: {d: {e: deep}}}}}\n  rows: [{a: {b: {c: {d: {e: deep}}}}}]\n  path: \
                 other\n  start: {w: 1}\n",
        );
        yaml.push_str("  - step: start\n");
        if is_loop {
            yaml.push_str("    loop: {in: \"{{ workload.items }}\", iterator: it}\n");
        }
        // A guard on the bare step name, or on a field of its result, reads
        // a single shell step's `{exit_code, stdout, stderr}` object, which
        // is a result-shape finding (noetl/cli#133): those cases run the same
        // touch as a one-task pipeline, whose result is bound the same way.
        if guard.contains("{{ start }}") || guard.contains("{{ start.") {
            yaml.push_str(&touch_task("STARTED"));
        } else {
            yaml.push_str(&touch("STARTED"));
        }
        yaml.push_str(&format!(
            "    next:\n      - step: done\n        when: \"{guard}\"\n  - step: done\n"
        ));
        yaml.push_str(&touch("DONE"));
        let pb = dir.join("playbook.yaml");
        std::fs::write(&pb, yaml).unwrap();

        let out = noetl_run(&dir, &pb, &[], &[]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{name}: run failed:\n{stderr}");
        assert!(dir.join("STARTED").exists(), "{name}: {stderr}");
        assert_eq!(dir.join("DONE").exists(), fires, "{name}: guard `{guard}`:\n{stderr}");
        let lines = dialect_lines(&stderr);
        let warnings = validate_warnings(&dir, &pb);
        let Some(want) = want else {
            assert!(lines.is_empty(), "{name}: {stderr}");
            assert!(warnings.is_empty(), "{name}: validate: {warnings:#?}");
            std::fs::remove_file(dir.join("DONE")).ok();
            let out = noetl_run(&dir, &pb, &["--strict"], &[]);
            assert!(out.status.success(), "{name}: {}", String::from_utf8_lossy(&out.stderr));
            assert_eq!(dir.join("DONE").exists(), fires, "{name}: --strict");
            std::fs::remove_dir_all(&dir).ok();
            continue;
        };
        let message = format!(
            "step 'start': guard references {want}, which the server binds but the local runtime does not; it \
             evaluates as empty (false) locally"
        );
        assert_eq!(lines.len(), 1, "{name}: {stderr}");
        assert!(lines[0].contains(&message), "{name}: {stderr}");
        assert_eq!(warnings.len(), 1, "{name}: validate: {warnings:#?}");
        assert!(
            warnings[0].contains(&message["step 'start': ".len()..]),
            "{name}: validate: {warnings:#?}"
        );

        std::fs::remove_file(dir.join("STARTED")).ok();
        let out = noetl_run(&dir, &pb, &["--strict"], &[]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{name}: strict run succeeded:\n{stderr}");
        assert!(stderr.contains("refuses 1 construct(s)"), "{name}: {stderr}");
        assert!(
            !dir.join("STARTED").exists(),
            "{name}: a step ran before the strict check"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// noetl/cli#132 review r5: run metadata stays unbound locally and the
/// server's metadata outranks a workload key of the same name, so the guard
/// is a finding even when that key binds it locally (#1); a field read
/// through the whole `ctx` / `workload` that is not a workload key is a
/// finding too (#2).  One finding in `run` and in `dsl validate --runtime
/// local`; `--strict` refuses it before any step runs.
#[test]
fn metadata_and_whole_namespace_fields_in_guards_are_findings() {
    // (name, guard, finding fragment, the guard is true locally)
    let cases = [
        (
            "metadata-over-workload",
            "{{ execution_id and catalog_id and version }}",
            "guard references `execution_id`, `catalog_id`, `version`, which the server binds but the local runtime \
             does not; it evaluates as empty (false) locally, except `execution_id`, `catalog_id`, `version`: a \
             workload / `set` key of that name binds it locally, but the server's run metadata outranks that key",
            true,
        ),
        (
            "ctx-metadata-field",
            "{{ ctx.execution_id }}",
            "guard reads `ctx.execution_id` through the whole `ctx` / `workload` namespace; the server resolves it \
             from its whole execution context",
            false,
        ),
        (
            "ctx-steps-field",
            "{{ ctx.steps }}",
            "guard reads `ctx.steps` through the whole `ctx` / `workload` namespace",
            false,
        ),
        (
            "ctx-step-field",
            "{{ ctx.start.status }}",
            "guard reads `ctx.start.status` through the whole `ctx` / `workload` namespace",
            false,
        ),
        (
            "workload-field",
            "{{ workload.steps }}",
            "guard reads `workload.steps` through the whole `ctx` / `workload` namespace",
            false,
        ),
    ];
    for (name, guard, want, fires) in cases {
        let dir = scratch(&format!("guard-r5-{name}"));
        let mut yaml = header(&format!("dialect_guard_r5_{}", name.replace('-', "_")), &dir);
        if name == "metadata-over-workload" {
            // Workload keys named like the run metadata.
            yaml = yaml.replace(
                "workload:\n",
                "workload:\n  execution_id: wl\n  catalog_id: wl\n  version: wl\n",
            );
        }
        yaml.push_str("  - step: start\n");
        yaml.push_str(&touch("STARTED"));
        yaml.push_str(&format!(
            "    next:\n      - step: done\n        when: \"{guard}\"\n  - step: done\n"
        ));
        yaml.push_str(&touch("DONE"));
        let pb = dir.join("playbook.yaml");
        std::fs::write(&pb, yaml).unwrap();

        let out = noetl_run(&dir, &pb, &[], &[]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{name}: run failed:\n{stderr}");
        assert_eq!(dir.join("DONE").exists(), fires, "{name}: guard `{guard}`:\n{stderr}");
        let lines = dialect_lines(&stderr);
        assert_eq!(lines.len(), 1, "{name}: {stderr}");
        assert!(lines[0].contains(&format!("step 'start': {want}")), "{name}: {stderr}");
        let warnings = validate_warnings(&dir, &pb);
        assert_eq!(warnings.len(), 1, "{name}: validate: {warnings:#?}");
        assert!(warnings[0].contains(want), "{name}: validate: {warnings:#?}");

        std::fs::remove_file(dir.join("STARTED")).ok();
        let out = noetl_run(&dir, &pb, &["--strict"], &[]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{name}: strict run succeeded:\n{stderr}");
        assert!(stderr.contains("refuses 1 construct(s)"), "{name}: {stderr}");
        assert!(
            !dir.join("STARTED").exists(),
            "{name}: a step ran before the strict check"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// Owner decision (noetl/cli#140): a run metadata name in a guard has
/// exactly two exemptions, quiet in `run`, `--strict` and `dsl validate
/// --runtime local`, and evaluated like the server: `path` from a workload
/// key when the playbook has no `metadata.path`, and a name the step's own
/// `set:` writes with a constant value, on its `next:`, when the step cannot
/// be skipped (no `when:`, or `when: null`).
#[test]
fn only_two_metadata_exemptions_are_quiet() {
    let cases: [(&str, &str); 3] = [
        (
            "workload-path",
            "  - step: start\n    tool: {kind: noop}\n    next:\n      - step: done\n        when: \"{{ path == 'wl' }}\"\n",
        ),
        (
            "step-set-metadata",
            "  - step: start\n    tool: {kind: noop}\n    set: {ctx.execution_id: x, catalog_id: c, step.version: v}\n    \
             next:\n      - step: done\n        when: \"{{ execution_id == 'x' and catalog_id == 'c' and version == 'v' }}\"\n",
        ),
        (
            "null-when-step-set",
            "  - step: start\n    tool: {kind: noop}\n    next: [s]\n  - step: s\n    when: null\n    tool: {kind: noop}\n    \
             set: {execution_id: x}\n    next:\n      - step: done\n        when: \"{{ execution_id == 'x' }}\"\n",
        ),
    ];
    for (name, steps) in cases {
        let dir = scratch(&format!("guard-exempt-{name}"));
        let pb_name = format!("dialect_guard_exempt_{}", name.replace('-', "_"));
        let mut yaml = header(&pb_name, &dir);
        if name == "workload-path" {
            yaml = yaml
                .replace(&format!("  path: tests/{pb_name}\n"), "")
                .replace("workload:\n", "workload:\n  path: wl\n");
        }
        yaml.push_str(steps);
        yaml.push_str("  - step: done\n");
        yaml.push_str(&touch("DONE"));
        let pb = dir.join("playbook.yaml");
        std::fs::write(&pb, yaml).unwrap();
        assert_routes(name, &dir, &pb, &[("DONE", true)]);
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// Owner decision (noetl/cli#140): outside those two exemptions a run
/// metadata name in a guard is always one `local_runtime` finding, in `run`
/// and `dsl validate --runtime local`, refused by `--strict` before any step
/// runs, even where the local value would match (over-warning is accepted):
/// target `args` and an arc `set:` into the guarded step, a templated own
/// `set:`, an own `set:` where several constant keys write the same name
/// (`execution_id` and `ctx.execution_id`), `--set path=x` (the loader does not see run variables), and a
/// `--target` entry.
#[test]
fn metadata_names_outside_the_exemptions_are_findings() {
    // (name, `start`'s `set:` line, `start`'s `next:`, `done`'s `when:`
    // line, run args, the step with the finding, the name)
    type Case<'a> = (&'a str, &'a str, &'a str, &'a str, &'a [&'a str], &'a str, &'a str);
    let cases: [Case; 6] = [
        (
            "target-args",
            "",
            "    next:\n      - step: done\n        args: {version: v}\n",
            "    when: \"{{ version == 'v' }}\"\n",
            &[],
            "done",
            "`version`",
        ),
        (
            "arc-set",
            "",
            "    next:\n      arcs:\n        - step: done\n          set: {ctx.version: v}\n",
            "    when: \"{{ version == 'v' }}\"\n",
            &[],
            "done",
            "`version`",
        ),
        (
            "templated-set",
            "    set: {execution_id: \"{{ workload.items }}\"}\n",
            "    next:\n      - step: done\n        when: \"{{ execution_id }}\"\n",
            "",
            &[],
            "start",
            "`execution_id`",
        ),
        (
            "constant-alias-collision",
            "    set: {execution_id: a, ctx.execution_id: b}\n",
            "    next:\n      - step: done\n        when: \"{{ execution_id == 'a' }}\"\n",
            "",
            &[],
            "start",
            "`execution_id`",
        ),
        (
            "set-path",
            "",
            "    next:\n      - step: done\n        when: \"{{ path == 'x' }}\"\n",
            "",
            &["--set", "path=x"],
            "start",
            "`path`",
        ),
        (
            "target-entry",
            "",
            "    next:\n      - step: done\n        args: {version: v}\n",
            "    when: \"{{ version }}\"\n",
            &["--target", "done"],
            "done",
            "`version`",
        ),
    ];
    for (name, set, next, when, args, step, want) in cases {
        let dir = scratch(&format!("guard-always-{name}"));
        let pb_name = format!("dialect_guard_always_{}", name.replace('-', "_"));
        let mut yaml = header(&pb_name, &dir);
        if name == "set-path" {
            yaml = yaml.replace(&format!("  path: tests/{pb_name}\n"), "");
        }
        yaml.push_str("  - step: start\n");
        yaml.push_str(set);
        yaml.push_str(&touch("STARTED"));
        yaml.push_str(next);
        yaml.push_str("  - step: done\n");
        yaml.push_str(when);
        yaml.push_str(&touch("DONE"));
        let pb = dir.join("playbook.yaml");
        std::fs::write(&pb, yaml).unwrap();

        let message =
            format!("step '{step}': guard references {want}, which the server binds but the local runtime does not");
        let out = noetl_run(&dir, &pb, args, &[]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{name}: run failed:\n{stderr}");
        let lines = dialect_lines(&stderr);
        assert_eq!(lines.len(), 1, "{name}: {stderr}");
        assert!(lines[0].contains(&message), "{name}: {stderr}");
        let warnings = validate_warnings(&dir, &pb);
        assert_eq!(warnings.len(), 1, "{name}: validate: {warnings:#?}");
        assert!(
            warnings[0].contains(&message["step '".len() + step.len() + "': ".len()..]),
            "{name}: validate: {warnings:#?}"
        );

        for marker in ["STARTED", "DONE"] {
            std::fs::remove_file(dir.join(marker)).ok();
        }
        let strict: Vec<&str> = std::iter::once("--strict").chain(args.iter().copied()).collect();
        let out = noetl_run(&dir, &pb, &strict, &[]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{name}: strict run succeeded:\n{stderr}");
        assert!(stderr.contains("refuses 1 construct(s)"), "{name}: {stderr}");
        assert!(stderr.contains(&message), "{name}: {stderr}");
        for marker in ["STARTED", "DONE"] {
            assert!(
                !dir.join(marker).exists(),
                "{name}: a step ran under --strict:\n{stderr}"
            );
        }
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// noetl/cli#132 review r7: a skipped step applies no `set:` and has no
/// result, yet its `next:` is followed, so on its arcs a run metadata name
/// its `set:` writes (#2) and a field read through a namespace the step is
/// named after (#1) are still unbound locally while the server binds them:
/// one finding each in `run` and `dsl validate --runtime local`, refused by
/// `--strict` before any step runs.  Owner decision (noetl/cli#140): a field
/// read through `ctx` / `workload` on the arcs of a step so named is a
/// finding even when that step runs.
#[test]
fn a_skipped_steps_set_and_name_do_not_bind_its_arcs() {
    // (name, the step, its `when:` line, its `set:` line, its arc's guard,
    // finding)
    let skipped = "    when: \"{{ not out }}\"\n";
    let cases = [
        (
            "skipped-set",
            "s",
            skipped,
            "    set: {execution_id: x}\n",
            "{{ execution_id }}",
            "guard references `execution_id`, which the server binds but the local runtime does not",
        ),
        (
            "skipped-ctx-step",
            "ctx",
            skipped,
            "",
            "{{ ctx.execution_id }}",
            "guard reads `ctx.execution_id` through the whole `ctx` / `workload` namespace",
        ),
        (
            "ran-ctx-step",
            "ctx",
            "",
            "",
            "{{ ctx.execution_id }}",
            "guard reads `ctx.execution_id` through the whole `ctx` / `workload` namespace",
        ),
    ];
    for (name, step, when, set, guard, want) in cases {
        let dir = scratch(&format!("guard-r7-{name}"));
        let mut yaml = header(&format!("dialect_guard_r7_{}", name.replace('-', "_")), &dir);
        yaml.push_str(&format!(
            "  - step: start\n    tool: {{kind: noop}}\n    next: [{step}]\n"
        ));
        yaml.push_str(&format!(
            "  - step: {step}\n{when}    tool: {{kind: noop}}\n{set}    next:\n      - step: done\n        when: \
             \"{guard}\"\n"
        ));
        yaml.push_str("  - step: done\n");
        yaml.push_str(&touch("DONE"));
        let pb = dir.join("playbook.yaml");
        std::fs::write(&pb, yaml).unwrap();

        let out = noetl_run(&dir, &pb, &[], &[]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{name}: run failed:\n{stderr}");
        assert!(!dir.join("DONE").exists(), "{name}: unbound locally:\n{stderr}");
        let lines = dialect_lines(&stderr);
        assert_eq!(lines.len(), 1, "{name}: {stderr}");
        assert!(lines[0].contains(&format!("step '{step}': {want}")), "{name}: {stderr}");
        let warnings = validate_warnings(&dir, &pb);
        assert_eq!(warnings.len(), 1, "{name}: validate: {warnings:#?}");
        assert!(warnings[0].contains(want), "{name}: validate: {warnings:#?}");

        let out = noetl_run(&dir, &pb, &["--strict"], &[]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{name}: strict run succeeded:\n{stderr}");
        assert!(stderr.contains("refuses 1 construct(s)"), "{name}: {stderr}");
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// noetl/cli#132 review r2 #1: a step named like a namespace the guard
/// context binds (`workload`, `ctx`) replaces that namespace with its result,
/// as on the server: a result `false` makes `{{ <name> }}` false and leaves
/// none of the namespace's fields.  Quiet in `run`, `--strict` and `dsl
/// validate --runtime local`.  The `false` result is a `kind: noop`
/// `result:` (a shell step's result is the `{exit_code, stdout, stderr}`
/// object since noetl/cli#133, and every reference to its name would be a
/// result-shape finding).
#[test]
fn a_step_named_like_a_namespace_replaces_it_in_guards() {
    for name in ["workload", "ctx"] {
        let dir = scratch(&format!("guard-step-named-{name}"));
        let mut yaml = header(&format!("dialect_guard_step_named_{name}"), &dir)
            .replace("workload:\n", "workload:\n  flag: true\n");
        yaml.push_str("  - step: start\n");
        yaml.push_str(&touch("STARTED"));
        // `{{ <name> }}`, `{{ <name>.flag }}` (the namespace's field) and
        // `{{ not <name> }}`, one arc each.
        yaml.push_str(&format!(
            "    next:\n      - step: {name}\n  - step: {name}\n    tool: {{kind: noop, result: false}}\n    \
             next:\n      - step: truthy\n        when: \"{{{{ {name} }}}}\"\n      - step: field\n        \
             when: \"{{{{ {name}.flag }}}}\"\n      - step: falsy\n        when: \"{{{{ not {name} }}}}\"\n  - step: \
             truthy\n"
        ));
        yaml.push_str(&touch("TRUTHY"));
        yaml.push_str("  - step: field\n");
        yaml.push_str(&touch("FIELD"));
        yaml.push_str("  - step: falsy\n");
        yaml.push_str(&touch("FALSY"));
        let pb = dir.join("playbook.yaml");
        std::fs::write(&pb, yaml).unwrap();

        for extra in [&[][..], &["--strict"][..]] {
            for marker in ["STARTED", "TRUTHY", "FIELD", "FALSY"] {
                std::fs::remove_file(dir.join(marker)).ok();
            }
            let out = noetl_run(&dir, &pb, extra, &[]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{name} {extra:?}: run failed:\n{stderr}");
            assert!(dialect_lines(&stderr).is_empty(), "{name} {extra:?}: {stderr}");
            assert!(dir.join("STARTED").exists(), "{name} {extra:?}: {stderr}");
            for marker in ["TRUTHY", "FIELD"] {
                assert!(
                    !dir.join(marker).exists(),
                    "{name} {extra:?}: {marker}: the namespace won:\n{stderr}"
                );
            }
            assert!(dir.join("FALSY").exists(), "{name} {extra:?}: {stderr}");
        }
        let warnings = validate_warnings(&dir, &pb);
        assert!(warnings.is_empty(), "{name}: validate: {warnings:#?}");
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// Run `pb` plain and with `--strict`: quiet, and each marker in `want`
/// exists exactly when expected; `dsl validate --runtime local` is quiet too.
fn assert_routes(name: &str, dir: &Path, pb: &Path, want: &[(&str, bool)]) {
    for extra in [&[][..], &["--strict"][..]] {
        for (marker, _) in want {
            std::fs::remove_file(dir.join(marker)).ok();
        }
        let out = noetl_run(dir, pb, extra, &[]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{name} {extra:?}: run failed:\n{stderr}");
        assert!(dialect_lines(&stderr).is_empty(), "{name} {extra:?}: {stderr}");
        for (marker, exists) in want {
            assert_eq!(
                dir.join(marker).exists(),
                *exists,
                "{name} {extra:?}: {marker}:\n{stderr}"
            );
        }
    }
    let warnings = validate_warnings(dir, pb);
    assert!(warnings.is_empty(), "{name}: validate: {warnings:#?}");
}

/// noetl/cli#132 review r3 #1: the server applies the just-completed step's
/// `set:`, the target `args` and the arc `set:` to the context it built
/// (`build_context`: workload, step results, persisted context, `path`), so
/// for the guards right after them they win over `path` and over a completed
/// step's result.  At the next completion the context is built afresh and
/// `metadata.path` wins again.
#[test]
fn set_and_target_args_win_over_path_and_step_results_in_guards() {
    // (name, steps, markers and whether each exists)
    type Case<'a> = (&'a str, &'a str, &'a [(&'a str, bool)]);
    let cases: [Case; 3] = [
        (
            "step-set-over-path",
            "  - step: start\n    set: {ctx.path: x}\n    tool: {kind: shell, cmds: [\"echo started\"]}\n    next:\n      \
             - step: done\n        when: \"{{ path == 'x' }}\"\n  - step: done\n    next:\n      - step: after\n        \
             when: \"{{ path == 'tests/dialect_guard_step_set_over_path' }}\"\n",
            &[("DONE", true), ("AFTER", true)],
        ),
        (
            "arc-set-over-path",
            "  - step: start\n    tool: {kind: shell, cmds: [\"echo started\"]}\n    next:\n      arcs:\n        - step: done\n          \
             set: {ctx.path: y}\n  - step: done\n    when: \"{{ path == 'y' }}\"\n",
            &[("DONE", true)],
        ),
        (
            "args-over-step-result",
            // A noop's `false`: a guard on a shell step's bare name is a
            // result-shape finding (noetl/cli#133).
            "  - step: start\n    tool: {kind: noop, result: false}\n    next:\n      - step: done\n        args: {start: \
             true}\n  - step: done\n    when: \"{{ start }}\"\n",
            &[("DONE", true)],
        ),
    ];
    for (name, steps, want) in cases {
        let dir = scratch(&format!("guard-{name}"));
        let mut yaml = header(&format!("dialect_guard_{}", name.replace('-', "_")), &dir);
        yaml.push_str(steps);
        yaml.push_str(&touch("DONE"));
        if want.iter().any(|(m, _)| *m == "AFTER") {
            yaml.push_str("  - step: after\n");
            yaml.push_str(&touch("AFTER"));
        }
        let pb = dir.join("playbook.yaml");
        std::fs::write(&pb, yaml).unwrap();
        assert_routes(name, &dir, &pb, want);
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// noetl/cli#132 review r4 #2: target `args` and an arc `set:` only overlay
/// the target's context.  A step `set:` is durable: once the target
/// completes, later guards see `persisted` again, not the overlay's
/// `temporary`, in `run`, `--strict` and `dsl validate --runtime local`.
#[test]
fn target_args_and_arc_set_do_not_replace_a_durable_set() {
    let cases: [(&str, &str); 2] = [
        (
            "args-over-durable-set",
            "  - step: start\n    set: {ctx.mode: persisted}\n    tool: {kind: shell, cmds: [\"echo started\"]}\n    \
             next:\n      - step: done\n        args: {mode: temporary}\n",
        ),
        (
            "arc-set-over-durable-set",
            "  - step: start\n    set: {ctx.mode: persisted}\n    tool: {kind: shell, cmds: [\"echo started\"]}\n    \
             next:\n      arcs:\n        - step: done\n          set: {ctx.mode: temporary}\n",
        ),
    ];
    for (name, start) in cases {
        let dir = scratch(&format!("guard-{name}"));
        let mut yaml = header(&format!("dialect_guard_{}", name.replace('-', "_")), &dir);
        yaml.push_str(start);
        yaml.push_str(
            "  - step: done\n    when: \"{{ mode == 'temporary' }}\"\n    next:\n      - step: after\n        when: \
             \"{{ mode == 'persisted' }}\"\n",
        );
        yaml.push_str(&touch("DONE"));
        yaml.push_str("  - step: after\n");
        yaml.push_str(&touch("AFTER"));
        let pb = dir.join("playbook.yaml");
        std::fs::write(&pb, yaml).unwrap();
        assert_routes(name, &dir, &pb, &[("DONE", true), ("AFTER", true)]);
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// noetl/cli#132 review r6 #2: every target `args` / arc `set:` value ends
/// when the target completes, not only one over a durable `set:`: `args:
/// {ctx: false}` makes `{{ ctx }}` false for the target only, a workload key
/// it overlaid holds the workload value again, and a name it added is
/// unbound, in `run`, `--strict` and `dsl validate --runtime local`.
#[test]
fn target_args_and_arc_set_end_when_the_target_completes() {
    // (name, start's arc, the target's guard, after the target: the first
    // arc's guard (to `stale`, must not fire), the second's (to `after`))
    let cases: [(&str, &str, &str, &str, &str); 3] = [
        (
            "args-ctx-false",
            "      - step: done\n        args: {ctx: false}\n",
            "{{ not ctx }}",
            "{{ not ctx }}",
            "{{ ctx }}",
        ),
        (
            "args-over-workload-key",
            "      - step: done\n        args: {flag: false, added: yes}\n",
            "{{ not flag and added }}",
            "{{ added }}",
            "{{ flag }}",
        ),
        (
            "arc-set-over-workload-key",
            "      arcs:\n        - step: done\n          set: {ctx.flag: false, ctx.added: yes}\n",
            "{{ not flag and added }}",
            "{{ added }}",
            "{{ flag }}",
        ),
    ];
    for (name, arc, during, stale, after) in cases {
        let dir = scratch(&format!("guard-{name}"));
        let mut yaml = header(&format!("dialect_guard_{}", name.replace('-', "_")), &dir)
            .replace("workload:\n", "workload:\n  flag: true\n");
        yaml.push_str("  - step: start\n    tool: {kind: shell, cmds: [\"echo started\"]}\n    next:\n");
        yaml.push_str(arc);
        yaml.push_str(&format!(
            "  - step: done\n    when: \"{during}\"\n    next:\n      - step: stale\n        when: \"{stale}\"\n      \
             - step: after\n        when: \"{after}\"\n"
        ));
        yaml.push_str(&touch("DONE"));
        yaml.push_str("  - step: stale\n");
        yaml.push_str(&touch("STALE"));
        yaml.push_str("  - step: after\n");
        yaml.push_str(&touch("AFTER"));
        let pb = dir.join("playbook.yaml");
        std::fs::write(&pb, yaml).unwrap();
        assert_routes(name, &dir, &pb, &[("DONE", true), ("STALE", false), ("AFTER", true)]);
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// noetl/cli#132 review r3 #2: a loop step's result is a top-level array;
/// `{{ loop_step.0.ok }}` indexes it as on the server, in `run` and
/// `--strict`, and `dsl validate --runtime local` is quiet.  Each iteration's
/// object is a `kind: noop` `result:` (a shell step's JSON stdout is no longer
/// read as its result, noetl/cli#133).
#[test]
fn guards_index_a_loop_steps_array_result() {
    let dir = scratch("guard-loop-array");
    let mut yaml = header("dialect_guard_loop_array", &dir);
    yaml.push_str(
        "  - step: start\n    tool: {kind: shell, cmds: [\"echo started\"]}\n    next:\n      - step: loop_step\n  - \
         step: loop_step\n    loop: {in: \"{{ workload.items }}\", iterator: it}\n    tool: {kind: noop, result: \
         {ok: true, n: \"{{ it }}\"}}\n    next:\n      - step: missing\n        when: \"{{ \
         loop_step.5.ok }}\"\n      - step: first\n        when: \"{{ loop_step.0.ok and loop_step.1.n == 2 }}\"\n  \
         - step: first\n",
    );
    yaml.push_str(&touch("FIRST"));
    yaml.push_str("  - step: missing\n");
    yaml.push_str(&touch("MISSING"));
    let pb = dir.join("playbook.yaml");
    std::fs::write(&pb, yaml).unwrap();
    assert_routes("loop-array", &dir, &pb, &[("FIRST", true), ("MISSING", false)]);
    std::fs::remove_dir_all(&dir).ok();
}

/// Review r10 #2: a guard mixing `{{ }}` with text is rendered and checked
/// for truthiness as on the server (`{{ workload.flag }} == 'off'` renders
/// `on == 'off'`, true), and is one `local_runtime` finding, refused by
/// `--strict`.  A whole `{{ expression }}` is quiet.
#[test]
fn mixed_template_guards_follow_the_server_and_are_findings() {
    let dir = scratch("mixed-guard");
    let mut yaml = header("dialect_mixed_guard", &dir).replace("workload:\n", "workload:\n  flag: \"on\"\n");
    yaml.push_str("  - step: start\n");
    yaml.push_str(&touch("STARTED"));
    yaml.push_str(
        r#"    next:
      spec: {mode: exclusive}
      arcs:
        - {step: mixed, when: "{{ workload.flag }} == 'off'"}
        - {step: whole}
  - step: mixed
"#,
    );
    yaml.push_str(&touch("MIXED"));
    yaml.push_str("    next:\n      - step: whole\n        when: \"{{ workload.flag == 'off' }}\"\n  - step: whole\n");
    yaml.push_str(&touch("WHOLE"));
    let pb = dir.join("playbook.yaml");
    std::fs::write(&pb, yaml).unwrap();

    let out = noetl_run(&dir, &pb, &[], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "run failed:\n{stderr}");
    assert!(
        dir.join("MIXED").exists(),
        "the server takes the mixed arc (truthy text):\n{stderr}"
    );
    assert!(
        !dir.join("WHOLE").exists(),
        "`{{{{ flag == 'off' }}}}` is false:\n{stderr}"
    );
    let lines = dialect_lines(&stderr);
    assert_eq!(lines.len(), 1, "dialect lines:\n{}", lines.join("\n"));
    assert!(
        lines[0].contains("step 'start': ") && lines[0].contains("mixed template guard `{{ workload.flag }} == 'off'`"),
        "{stderr}"
    );

    for marker in ["STARTED", "MIXED"] {
        std::fs::remove_file(dir.join(marker)).ok();
    }
    let out = noetl_run(&dir, &pb, &["--strict"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "strict run succeeded:\n{stderr}");
    assert!(
        stderr.contains("error[dialect]:") && stderr.contains("mixed template guard"),
        "{stderr}"
    );
    assert!(!dir.join("STARTED").exists(), "a step ran before the strict check");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn strict_builder_refuses_in_process_even_when_quiet() {
    let dir = scratch("strict-builder");
    let pb = every_construct(&dir);
    let scrub_lock = noetl_executor::secret_scrubber::test_lock();
    let err = PlaybookRunner::new(pb)
        .with_quiet(true)
        .with_strict(true)
        .run()
        .expect_err("strict mode refuses the playbook");
    drop(scrub_lock);
    let msg = format!("{err:#}");
    assert!(msg.contains("error[dialect]:"), "{msg}");
    assert!(msg.contains("step 'start': next.arcs[0].args is ignored"), "{msg}");
    assert!(!dir.join("STARTED").exists());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn sub_playbook_findings_are_reported_against_the_child() {
    let dir = scratch("child");
    let child = dir.join("child.yaml");
    let mut child_yaml = header("dialect_child", &dir);
    child_yaml.push_str("  - step: start\n    vars:\n      v: x\n");
    child_yaml.push_str(&touch("CHILD"));
    std::fs::write(&child, child_yaml).unwrap();

    let parent = dir.join("parent.yaml");
    let mut parent_yaml = header("dialect_parent", &dir);
    parent_yaml.push_str(&format!(
        "  - step: start\n    tool:\n      kind: playbook\n      path: \"{}\"\n",
        child.display()
    ));
    std::fs::write(&parent, parent_yaml).unwrap();

    let out = noetl_run(&dir, &parent, &[], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "run failed:\n{stderr}");
    let lines = dialect_lines(&stderr);
    assert_eq!(lines.len(), 1, "{stderr}");
    assert!(lines[0].contains(&child.display().to_string()), "{}", lines[0]);
    assert!(lines[0].contains("step 'start': step `vars`"), "{}", lines[0]);
    assert!(dir.join("CHILD").exists());

    // Strict mode reaches the child too.
    std::fs::remove_file(dir.join("CHILD")).unwrap();
    let out = noetl_run(&dir, &parent, &["--strict"], &[]);
    assert!(!out.status.success());
    assert!(!dir.join("CHILD").exists(), "the child ran under --strict");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_clean_playbook_prints_no_dialect_warnings() {
    let dir = scratch("clean");
    let mut yaml = header("dialect_clean", &dir);
    yaml.push_str("  - step: start\n");
    yaml.push_str(&touch("STARTED"));
    yaml.push_str("    next:\n      - step: done\n        args:\n          k: v\n  - step: done\n");
    yaml.push_str(&touch("DONE"));
    let pb = dir.join("playbook.yaml");
    std::fs::write(&pb, yaml).unwrap();

    let out = noetl_run(&dir, &pb, &["--strict"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "clean playbook failed under --strict:\n{stderr}");
    assert!(dialect_lines(&stderr).is_empty(), "{stderr}");
    assert!(dir.join("DONE").exists());
    std::fs::remove_dir_all(&dir).ok();
}

// --------------------------------------------------------------------------
// Routing (in-process)
// --------------------------------------------------------------------------

fn run_ok(path: PathBuf) -> noetl::RunOutcome {
    let _scrub = noetl_executor::secret_scrubber::test_lock();
    PlaybookRunner::new(path).with_quiet(true).run().expect("playbook runs")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bare_next_routes_to_the_named_step() {
    let dir = scratch("bare");
    let mut yaml = header("dialect_bare_next", &dir);
    yaml.push_str("  - step: start\n");
    yaml.push_str(&touch("STARTED"));
    yaml.push_str("    next: done\n  - step: done\n");
    yaml.push_str(&touch("DONE"));
    let pb = dir.join("playbook.yaml");
    std::fs::write(&pb, yaml).unwrap();

    let outcome = run_ok(pb);
    assert_eq!(outcome.executed_steps, vec!["start".to_string(), "done".to_string()]);
    assert!(dir.join("DONE").exists(), "bare next was dropped");
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_list_of_bare_names_runs_every_one() {
    let dir = scratch("bare-list");
    let mut yaml = header("dialect_bare_list", &dir);
    yaml.push_str("  - step: start\n");
    yaml.push_str(&touch("STARTED"));
    yaml.push_str("    next: [left, right]\n  - step: left\n");
    yaml.push_str(&touch("LEFT"));
    yaml.push_str("  - step: right\n");
    yaml.push_str(&touch("RIGHT"));
    let pb = dir.join("playbook.yaml");
    std::fs::write(&pb, yaml).unwrap();

    let outcome = run_ok(pb);
    assert_eq!(
        outcome.executed_steps,
        vec!["start".to_string(), "left".to_string(), "right".to_string()]
    );
    assert!(dir.join("LEFT").exists() && dir.join("RIGHT").exists());
    std::fs::remove_dir_all(&dir).ok();
}

/// A shell step that appends to `<out>/<name>_HITS`, after checking that
/// each of `after`'s markers exists (so it fails if it runs too early).
fn join_body(name: &str, after: &[&str]) -> String {
    let checks: String = after
        .iter()
        .map(|m| format!("test -f \"{{{{ workload.out }}}}/{m}\"\n          "))
        .collect();
    format!(
        r#"    tool:
      kind: shell
      cmds:
        - |
          set -eu
          {checks}echo hit >> "{{{{ workload.out }}}}/{name}_HITS"
"#
    )
}

fn hits(dir: &Path, name: &str) -> usize {
    std::fs::read_to_string(dir.join(format!("{name}_HITS")))
        .unwrap_or_default()
        .lines()
        .count()
}

/// A diamond (`start -> [left, right]`, `left -> right`): `right` has two
/// forward upstreams, so it is a join.  The server's reduce barrier runs it
/// once, after both upstreams; so does the local runtime (Codex r4 finding 6).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_fan_out_runs_a_diamond_join_once_after_its_upstreams() {
    let dir = scratch("diamond");
    let mut yaml = header("dialect_diamond", &dir);
    yaml.push_str("  - step: start\n");
    yaml.push_str(&touch("STARTED"));
    yaml.push_str("    next: [left, right]\n  - step: left\n");
    yaml.push_str(&touch("LEFT"));
    yaml.push_str("    next: right\n  - step: right\n");
    yaml.push_str(&join_body("RIGHT", &["STARTED", "LEFT"]));
    let pb = dir.join("playbook.yaml");
    std::fs::write(&pb, yaml).unwrap();

    let outcome = run_ok(pb);
    let steps: Vec<&str> = outcome.executed_steps.iter().map(String::as_str).collect();
    assert_eq!(steps, vec!["start", "left", "right"]);
    assert_eq!(hits(&dir, "RIGHT"), 1, "right must run exactly once");
    std::fs::remove_dir_all(&dir).ok();
}

/// `executor.spec.final_step` naming a step that already ran (here the
/// diamond's join, run while the fan-out drained) does not run it again;
/// a final step the graph never reached still runs after quiescence.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn final_step_does_not_rerun_a_step_that_already_ran() {
    for (final_step, right_hits, tail_hits) in [("right", 1, 0), ("tail", 1, 1)] {
        let dir = scratch("final-step");
        let mut yaml = header("dialect_final_step", &dir).replace(
            "  version: noetl-runtime/1\n",
            &format!("  version: noetl-runtime/1\n  spec: {{final_step: {final_step}}}\n"),
        );
        yaml.push_str("  - step: start\n");
        yaml.push_str(&touch("STARTED"));
        yaml.push_str("    next: [left, right]\n  - step: left\n");
        yaml.push_str(&touch("LEFT"));
        yaml.push_str("    next: right\n  - step: right\n");
        yaml.push_str(&join_body("RIGHT", &["LEFT"]));
        yaml.push_str("  - step: tail\n");
        yaml.push_str(&join_body("TAIL", &["RIGHT_HITS"]));
        assert!(yaml.contains("final_step"), "{yaml}");
        let pb = dir.join("playbook.yaml");
        std::fs::write(&pb, yaml).unwrap();

        run_ok(pb);
        assert_eq!(hits(&dir, "RIGHT"), right_hits, "final_step {final_step}: right");
        assert_eq!(hits(&dir, "TAIL"), tail_hits, "final_step {final_step}: tail");
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// A loop back-edge into a join (`check -> right`) re-runs it, like the
/// server's loop re-entry; the fan-in arrivals still run it only once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_loop_back_edge_re_arms_the_join_for_the_next_pass() {
    let dir = scratch("join-loop");
    let mut yaml = header("dialect_join_loop", &dir);
    yaml.push_str("  - step: start\n");
    yaml.push_str(&touch("STARTED"));
    yaml.push_str("    next: [left, right]\n  - step: left\n");
    yaml.push_str(&touch("LEFT"));
    yaml.push_str("    next: right\n  - step: right\n");
    yaml.push_str(&join_body("RIGHT", &["LEFT"]));
    yaml.push_str(
        r#"    next: check
  - step: check
    tool:
      kind: shell
      cmds:
        - '[ "$(wc -l < "{{ workload.out }}/RIGHT_HITS" | tr -d " ")" = 1 ] && echo again || true'
    next:
      spec: {mode: exclusive}
      arcs:
        - step: right
          when: "{{ check.stdout }}"
        - step: done
  - step: done
"#,
    );
    yaml.push_str(&touch("DONE"));
    let pb = dir.join("playbook.yaml");
    std::fs::write(&pb, yaml).unwrap();

    let outcome = run_ok(pb);
    assert_eq!(hits(&dir, "RIGHT"), 2, "one fan-in run plus one loop pass");
    let steps: Vec<&str> = outcome.executed_steps.iter().map(String::as_str).collect();
    assert_eq!(steps, vec!["start", "left", "right", "check", "done"]);
    assert!(dir.join("DONE").exists());
    std::fs::remove_dir_all(&dir).ok();
}

/// Fan-in across nested fan-outs (`start -> [a, b]`, `a -> [c, d]`,
/// `c, d, b -> join`, `join -> tail`): `join` runs once, after all three
/// upstreams, sees every upstream's result, and its successor runs once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nested_fan_in_runs_the_join_once_with_every_upstream_result() {
    let dir = scratch("fan-in");
    let mut yaml = header("dialect_fan_in", &dir);
    yaml.push_str("  - step: start\n");
    yaml.push_str(&touch("STARTED"));
    yaml.push_str("    next: [a, b]\n  - step: a\n");
    yaml.push_str(&touch("A"));
    yaml.push_str("    next: [c, d]\n  - step: c\n");
    yaml.push_str(&touch("C"));
    yaml.push_str("    next: join\n  - step: d\n");
    yaml.push_str(&touch("D"));
    yaml.push_str("    next: join\n  - step: b\n");
    yaml.push_str(&touch("B"));
    yaml.push_str("    next: join\n  - step: join\n");
    yaml.push_str(
        r#"    tool:
      kind: shell
      cmds:
        - |
          set -eu
          test -f "{{ workload.out }}/B"
          test -f "{{ workload.out }}/C"
          test -f "{{ workload.out }}/D"
          echo "{{ b.stdout }}/{{ c.stdout }}/{{ d.stdout }}" > "{{ workload.out }}/SEEN"
          echo hit >> "{{ workload.out }}/JOIN_HITS"
"#,
    );
    yaml.push_str("    next: tail\n  - step: tail\n");
    yaml.push_str(&join_body("TAIL", &["SEEN"]));
    let pb = dir.join("playbook.yaml");
    std::fs::write(&pb, yaml).unwrap();

    let outcome = run_ok(pb);
    let steps: Vec<&str> = outcome.executed_steps.iter().map(String::as_str).collect();
    assert_eq!(steps, vec!["start", "a", "c", "d", "b", "join", "tail"]);
    assert_eq!(hits(&dir, "JOIN"), 1, "join must run exactly once");
    assert_eq!(hits(&dir, "TAIL"), 1, "the join's successor must run once");
    let seen = std::fs::read_to_string(dir.join("SEEN")).unwrap();
    for marker in ["B", "C", "D"] {
        assert!(seen.contains(marker), "join saw {seen:?}, missing {marker}");
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// Router shapes the server accepts (it reads them as no-ops, or ignores the
/// odd key) are warnings by default and errors only under `--strict`.
#[test]
fn server_valid_router_shapes_warn_by_default_and_fail_under_strict() {
    for (case, next, needle) in [
        (
            "router-without-arcs",
            // `{step: done}` (no `arcs`) is refused since core 0.2.1; a
            // router with only a `spec` is still server-valid.
            "    next:\n      spec: {mode: exclusive}\n",
            "router map with no `arcs`",
        ),
        (
            "non-map-arc-args",
            "    next:\n      arcs:\n        - step: done\n          args: [1]\n",
            // Since the shared core (PR 4) these are the server's own warnings.
            "next.arcs[0].args is ignored",
        ),
        (
            "unknown-arc-key",
            "    next:\n      arcs:\n        - step: done\n          condition: x\n",
            "unknown key 'workflow[0].next.arcs[0].condition'",
        ),
        (
            "misspelled-target-when",
            "    next:\n      - step: done\n        whem: \"{{ false }}\"\n",
            "unknown key 'workflow[0].next[0].whem'",
        ),
        // Review r9 #2: the same keys in a mixed legacy `{when, then}` list.
        (
            "legacy-list-target-whem",
            "    next:\n      - when: \"{{ false }}\"\n        then: [done]\n      - step: done\n        whem: \"{{ false }}\"\n",
            "unknown key 'workflow[0].next[1].whem'",
        ),
        (
            "legacy-then-entry-whne",
            "    next:\n      - when: \"{{ true }}\"\n        whne: x\n        then: [done]\n",
            "unknown key 'workflow[0].next[0].whne'",
        ),
        (
            "legacy-then-target-whem",
            "    next:\n      - when: \"{{ true }}\"\n        then: [{step: done, whem: x}]\n",
            "unknown key 'workflow[0].next[0].then[0].whem'",
        ),
    ] {
        let dir = scratch(case);
        let mut yaml = header("dialect_server_valid_router", &dir);
        yaml.push_str("  - step: start\n");
        yaml.push_str(&touch("STARTED"));
        yaml.push_str(next);
        yaml.push_str("  - step: done\n");
        yaml.push_str(&touch("DONE"));
        let pb = dir.join("playbook.yaml");
        std::fs::write(&pb, yaml).unwrap();

        let out = noetl_run(&dir, &pb, &[], &[]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{case}: default mode refused it:\n{stderr}");
        assert!(
            dialect_lines(&stderr)
                .iter()
                .any(|l| l.contains("step 'start': ") && l.contains(needle)),
            "{case}: no `{needle}` warning:\n{stderr}"
        );
        assert!(dir.join("STARTED").exists(), "{case}");

        std::fs::remove_file(dir.join("STARTED")).unwrap();
        let out = noetl_run(&dir, &pb, &["--strict"], &[]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{case}: --strict accepted it:\n{stderr}");
        assert!(
            stderr.contains("error[dialect]:") && stderr.contains(needle),
            "{case}:\n{stderr}"
        );
        assert!(!dir.join("STARTED").exists(), "{case}: a step ran under --strict");
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// Only shapes the server rejects too are load-time errors.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_next_is_a_load_time_error_naming_the_step() {
    for (case, next) in [
        ("number", "    next: 42\n"),
        (
            "arc-without-step",
            "    next:\n      arcs:\n        - when: \"{{ true }}\"\n",
        ),
        ("null-arcs", "    next:\n      arcs: ~\n"),
        (
            "scalar-arc-set",
            "    next:\n      arcs:\n        - step: done\n          set: 1\n",
        ),
    ] {
        let dir = scratch(case);
        let mut yaml = header("dialect_malformed_next", &dir);
        yaml.push_str("  - step: start\n");
        yaml.push_str(&touch("STARTED"));
        yaml.push_str(next);
        yaml.push_str("  - step: done\n");
        yaml.push_str(&touch("DONE"));
        let pb = dir.join("playbook.yaml");
        std::fs::write(&pb, yaml).unwrap();

        let scrub_lock = noetl_executor::secret_scrubber::test_lock();
        let err = PlaybookRunner::new(pb)
            .with_quiet(true)
            .run()
            .expect_err("malformed next must not load");
        drop(scrub_lock);
        let msg = format!("{err:#}");
        assert!(msg.contains("step 'start'"), "{case}: {msg}");
        assert!(
            msg.contains("is not a form the playbook grammar accepts"),
            "{case}: {msg}"
        );
        assert!(
            !dir.join("STARTED").exists(),
            "{case}: a step ran before the load-time error"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// A `next` naming a step that does not exist is refused before any step
/// runs, in every form (server: parse-time `validate_next_refs`).  Before,
/// the first step ran its tool and only then failed to find the target.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_next_target_is_refused_before_any_step_runs() {
    for (case, next, where_) in [
        ("bare", "    next: typo\n", "in next"),
        ("bare-list", "    next: [done, typo]\n", "in next"),
        ("target-list", "    next:\n      - step: typo\n", "in next"),
        (
            "router-arc",
            "    next:\n      arcs:\n        - step: done\n        - step: typo\n",
            "in next.arcs",
        ),
    ] {
        let dir = scratch(case);
        let mut yaml = header("dialect_unknown_target", &dir);
        yaml.push_str("  - step: start\n");
        yaml.push_str(&touch("STARTED"));
        yaml.push_str("    next: middle\n  - step: middle\n");
        yaml.push_str(next);
        yaml.push_str("  - step: done\n");
        yaml.push_str(&touch("DONE"));
        let pb = dir.join("playbook.yaml");
        std::fs::write(&pb, yaml).unwrap();

        let scrub_lock = noetl_executor::secret_scrubber::test_lock();
        let err = PlaybookRunner::new(pb)
            .with_quiet(true)
            .run()
            .expect_err("unknown next target must not load");
        drop(scrub_lock);
        let msg = format!("{err:#}");
        assert!(
            msg.contains(&format!("Step 'middle' references unknown step 'typo' {where_}")),
            "{case}: {msg}"
        );
        assert!(
            !dir.join("STARTED").exists(),
            "{case}: the first step ran before the load-time error"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
