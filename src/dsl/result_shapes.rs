//! References to the local runtime's former tool result shapes
//! (noetl/cli#133).
//!
//! The local runtime now binds the worker's result for `kind: shell`,
//! `kind: duckdb` and `kind: http` (noetl-tools' `ToolResult.data`, as the
//! server binds it at step level):
//!
//! - shell: `{exit_code, stdout, stderr}`, where the CLI used to bind the
//!   command's stdout (a string, or the object a JSON stdout parsed to);
//! - duckdb: `{columns, rows, row_count}` / `{affected_rows}`, where it used
//!   to bind the rows array / `{"status": "ok"}`;
//! - http: `{status_code, headers, data, body}` plus the local `status`
//!   alias of `status_code`, which the server does not bind.
//!
//! A reference written for the old shape no longer reads what it used to
//! (or, for http `status`, reads a value the server does not have), so each
//! is a `local_runtime` finding: once per referencing step and reference,
//! for every step whose `tool:` is a single mapping of one of these kinds
//! and that has no `loop:` (a loop step's result is the loop's, not one
//! tool call's).
//!
//! A reference whose root name is bound by something that outranks the step
//! result in the referencing step's scope is not a finding: a workload key, a
//! `set:` key (any scope, anywhere in the workflow), an `args:` / `input:` key
//! on the step itself or on any arc targeting it (which also binds the
//! `args` / `input` namespaces there), or the step's own loop iterator. The
//! check errs toward silence whenever such shadowing is possible.

use std::collections::{HashMap, HashSet};

use serde_yaml::Value;

use super::aliases::{expressions, references, strings};
use super::{Finding, RULE_LOCAL_RUNTIME};

/// The tool kinds whose result shape changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    Shell,
    Duckdb,
    Http,
}

/// Every reference, inside a `{{ }}` expression of any workflow step, that
/// reads a shell / duckdb / http step's result in the local runtime's former
/// shape (see the module docs).
pub(super) fn result_shape_findings(
    workload: Option<&Value>,
    workflow: &[Value],
    step_names: &HashSet<String>,
) -> Vec<Finding> {
    let shaped: HashMap<&str, Shape> = workflow.iter().filter_map(shaped_step).collect();
    if shaped.is_empty() {
        return Vec::new();
    }
    let global = globally_shadowed(workload, workflow);
    let targeted = target_overlays(workflow);
    let mut out = Vec::new();
    for (i, step) in workflow.iter().enumerate() {
        let Some(label) = step.get("step").and_then(Value::as_str) else {
            continue;
        };
        let iterator = step
            .get("loop")
            .and_then(|lp| lp.get("iterator"))
            .and_then(Value::as_str);
        let overlay = targeted.get(label);
        let shadowed = |root: &str| {
            global.contains(root) || iterator == Some(root) || overlay.is_some_and(|names| names.contains(root))
        };
        let mut seen: HashSet<String> = HashSet::new();
        let mut leaves = Vec::new();
        strings(step, &format!("workflow[{i}]"), &mut leaves);
        for (path, text) in leaves {
            for expr in expressions(text) {
                for (folded, raw) in references(expr) {
                    let Some((owner, rest)) = owning_step(&folded, step_names) else {
                        continue;
                    };
                    let Some(shape) = shaped.get(owner) else { continue };
                    // A workload / `set:` / args / input / iterator binding of
                    // the root name wins over the step result (noetl/cli#133
                    // review P2).
                    let root = folded.split('.').next().unwrap_or_default();
                    if shadowed(root) {
                        continue;
                    }
                    let index = index_after(expr, raw).filter(|_| rest.is_empty());
                    let shown = format!("{raw}{}", index.unwrap_or_default());
                    let Some(message) = message(*shape, owner, rest, &shown) else {
                        continue;
                    };
                    if !seen.insert(shown) {
                        continue;
                    }
                    out.push(Finding {
                        rule: RULE_LOCAL_RUNTIME,
                        step: Some(label.to_string()),
                        path: path.clone(),
                        message,
                    });
                }
            }
        }
    }
    out
}

/// Root names bound for every step: workload keys and every `set:` key
/// (`ctx.` / `iter.` / `step.` / `vars.` scope prefix stripped), at any depth
/// of the workflow (step `set:`, arc `set:`, nested arcs).
fn globally_shadowed(workload: Option<&Value>, workflow: &[Value]) -> HashSet<String> {
    let mut out = HashSet::new();
    if let Some(Value::Mapping(m)) = workload {
        out.extend(m.keys().filter_map(Value::as_str).map(str::to_string));
    }
    fn walk(v: &Value, out: &mut HashSet<String>) {
        match v {
            Value::Mapping(m) => {
                for (k, child) in m {
                    if let (Some("set"), Value::Mapping(keys)) = (k.as_str(), child) {
                        out.extend(keys.keys().filter_map(Value::as_str).map(set_root));
                    }
                    walk(child, out);
                }
            }
            Value::Sequence(items) => items.iter().for_each(|i| walk(i, out)),
            Value::Tagged(t) => walk(&t.value, out),
            _ => {}
        }
    }
    workflow.iter().for_each(|step| walk(step, &mut out));
    out
}

/// The root name a `set:` / `args:` key binds: `ctx.x.y` -> `x`, `a.b` -> `a`.
fn set_root(key: &str) -> String {
    let bare = match key.split_once('.') {
        Some(("ctx" | "iter" | "step" | "vars", rest)) => rest,
        _ => key,
    };
    bare.split('.').next().unwrap_or(bare).to_string()
}

/// Per target step, the root names its `args:` / `input:` overlays bind: the
/// keys of an `args:` / `input:` mapping on any mapping with `step: <target>`
/// (the step itself or an arc to it, at any depth), plus the `args` / `input`
/// namespaces whenever such an overlay exists.
fn target_overlays(workflow: &[Value]) -> HashMap<String, HashSet<String>> {
    let mut out: HashMap<String, HashSet<String>> = HashMap::new();
    fn walk(v: &Value, out: &mut HashMap<String, HashSet<String>>) {
        match v {
            Value::Mapping(m) => {
                if let Some(target) = m.get(Value::from("step")).and_then(Value::as_str) {
                    for field in ["args", "input"] {
                        let Some(overlay) = m.get(Value::from(field)) else {
                            continue;
                        };
                        let names = out.entry(target.to_string()).or_default();
                        names.extend(["args".to_string(), "input".to_string()]);
                        if let Value::Mapping(keys) = overlay {
                            names.extend(keys.keys().filter_map(Value::as_str).map(set_root));
                        }
                    }
                }
                m.values().for_each(|child| walk(child, out));
            }
            Value::Sequence(items) => items.iter().for_each(|i| walk(i, out)),
            Value::Tagged(t) => walk(&t.value, out),
            _ => {}
        }
    }
    workflow.iter().for_each(|step| walk(step, &mut out));
    out
}

/// Names that are also template namespaces; a step so named is not checked.
const NAMESPACES: &[&str] = &["workload", "ctx", "vars", "iter", "steps", "event", "output", "result"];

/// A step's name and result shape, when its `tool:` is a single mapping of a
/// kind whose shape changed and it has no `loop:`.
fn shaped_step(step: &Value) -> Option<(&str, Shape)> {
    let name = step.get("step")?.as_str()?;
    // A step named like a namespace (`workload`, `ctx`, ...) would claim
    // every `workload.<x>` reference; those are not about its result shape.
    if NAMESPACES.contains(&name) || step.get("loop").is_some() {
        return None;
    }
    let tool = step.get("tool").filter(|t| t.is_mapping())?;
    let shape = match tool.get("kind")?.as_str()? {
        "shell" => Shape::Shell,
        "duckdb" => Shape::Duckdb,
        "http" => Shape::Http,
        _ => return None,
    };
    Some((name, shape))
}

/// The step a dotted reference reads and the rest of the reference after
/// `<step>.` (empty for the bare name): the longest step name that is the
/// reference or a dotted prefix of it, so `a.b.x` belongs to step `a.b`, not
/// to step `a`.
fn owning_step<'a>(reference: &'a str, step_names: &'a HashSet<String>) -> Option<(&'a str, &'a str)> {
    step_names
        .iter()
        .filter_map(|name| {
            if reference == name.as_str() {
                Some((name.as_str(), ""))
            } else {
                let rest = reference.strip_prefix(name.as_str())?.strip_prefix('.')?;
                Some((name.as_str(), rest))
            }
        })
        .max_by_key(|(name, _)| name.len())
}

/// The unquoted subscript (`[0]`) right after `raw` in `expr`, if any; `raw`
/// is a slice of `expr` ([`references`]).
fn index_after<'a>(expr: &'a str, raw: &str) -> Option<&'a str> {
    let end = (raw.as_ptr() as usize).checked_sub(expr.as_ptr() as usize)? + raw.len();
    let after = expr.get(end..)?.trim_start();
    if !after.starts_with('[') {
        return None;
    }
    let close = after.find(']')?;
    Some(&after[..=close])
}

/// The finding message for reference `shown` (the rest after `<step>.` is
/// `rest`) to `step`'s result of `shape`, or `None` when it reads the new
/// shape.
fn message(shape: Shape, step: &str, rest: &str, shown: &str) -> Option<String> {
    let field = rest.split('.').next().unwrap_or_default();
    match shape {
        Shape::Shell => match field {
            "" | "result" => Some(format!(
                "`{shown}`: step `{step}` (kind: shell) now returns the worker's result object `{{exit_code, \
                 stdout, stderr}}` (noetl/cli#133), so `{shown}` is that whole object, not the command's output. \
                 Read `{step}.stdout` (or `{step}.stderr` / `{step}.exit_code`), or run it with `--runtime \
                 distributed`"
            )),
            "stdout" | "stderr" | "exit_code" | "data" => None,
            other => Some(format!(
                "`{shown}`: step `{step}` (kind: shell) now returns the worker's result object `{{exit_code, \
                 stdout, stderr}}` (noetl/cli#133), which has no field `{other}`: the command's JSON output is \
                 no longer read as the result (the server never did). Read `{step}.stdout`, or run it with \
                 `--runtime distributed`"
            )),
        },
        Shape::Duckdb => {
            let index = !field.is_empty() && field.bytes().all(|b| b.is_ascii_digit());
            match field {
                "" | "result" => Some(duckdb_rows_message(step, shown)),
                _ if index => Some(duckdb_rows_message(step, shown)),
                "status" => Some(format!(
                    "`{shown}`: step `{step}` (kind: duckdb) now returns the worker's `{{affected_rows}}` for a \
                     statement without rows (noetl/cli#133); the local `{{status: \"ok\"}}` result is gone. Read \
                     `{step}.affected_rows`, or run it with `--runtime distributed`"
                )),
                _ => None,
            }
        }
        Shape::Http if field == "status" => Some(format!(
            "`{shown}`: `{step}.status` is a local compatibility alias of `{step}.status_code` that the server \
             does not bind (noetl/cli#133). Use `{step}.status_code` (a non-2xx response fails the step on both \
             runtimes)"
        )),
        Shape::Http => None,
    }
}

/// A duckdb reference that reads the former rows array (`Q`, `Q[0]`,
/// `Q.result`, `Q.0`).
fn duckdb_rows_message(step: &str, shown: &str) -> String {
    format!(
        "`{shown}`: step `{step}` (kind: duckdb) now returns the worker's result object `{{columns, rows, \
         row_count}}` (`{{affected_rows}}` for a statement without rows; noetl/cli#133), not the rows array. \
         Read `{step}.rows` (e.g. `{step}.rows[0]`), or run it with `--runtime distributed`"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn findings(yaml: &str) -> Vec<Finding> {
        findings_with(None, yaml)
    }

    fn findings_with(workload: Option<&str>, yaml: &str) -> Vec<Finding> {
        let workload: Option<Value> = workload.map(|w| serde_yaml::from_str(w).unwrap());
        let steps: Vec<Value> = serde_yaml::from_str(yaml).unwrap();
        let names: HashSet<String> = steps
            .iter()
            .filter_map(|s| s.get("step").and_then(Value::as_str).map(str::to_string))
            .collect();
        result_shape_findings(workload.as_ref(), &steps, &names)
    }

    /// The quoted reference each finding names, with its path.
    fn quoted(got: &[Finding]) -> Vec<(String, String)> {
        got.iter()
            .map(|f| (f.path.clone(), f.message.split('`').nth(1).unwrap().to_string()))
            .collect()
    }

    fn pair(p: &str, r: &str) -> (String, String) {
        (p.to_string(), r.to_string())
    }

    #[test]
    fn old_shell_forms_are_reported_once_per_step_and_reference() {
        let got = findings(
            r#"
- step: cmd
  tool: { kind: shell, command: echo hi }
- step: use
  tool:
    kind: noop
    message: "{{ cmd.result }} {{ cmd.result | trim }} {{ cmd }} {{ cmd.order_id }}"
  next:
    - step: end
      when: "{{ cmd.result == 'hi' }}"
- step: end
  tool: { kind: noop }
"#,
        );
        assert_eq!(
            quoted(&got),
            vec![
                pair("workflow[1].tool.message", "cmd.result"),
                pair("workflow[1].tool.message", "cmd"),
                pair("workflow[1].tool.message", "cmd.order_id"),
            ],
            "{got:#?}"
        );
        assert!(got.iter().all(|f| f.rule == RULE_LOCAL_RUNTIME), "{got:#?}");
        assert!(got.iter().all(|f| f.step.as_deref() == Some("use")), "{got:#?}");
        assert!(got[0].message.contains("(kind: shell)"), "{got:#?}");
        assert!(got[0].message.contains("Read `cmd.stdout`"), "{got:#?}");
        assert!(got[2].message.contains("no field `order_id`"), "{got:#?}");
    }

    #[test]
    fn canonical_shell_forms_are_quiet() {
        let got = findings(
            r#"
- step: cmd
  tool: { kind: shell, command: echo hi }
  next:
    - step: use
      when: "{{ cmd.exit_code == 0 }}"
- step: use
  tool:
    kind: noop
    message: "{{ cmd.stdout }} {{ cmd.stderr }} {{ cmd.exit_code }} {{ cmd.data.stdout }} {{ cmdx.result }}"
"#,
        );
        assert!(got.is_empty(), "{got:#?}");
    }

    #[test]
    fn old_duckdb_forms_are_reported() {
        let got = findings(
            r#"
- step: q
  tool: { kind: duckdb, command: SELECT 1 AS n }
- step: use
  tool:
    kind: noop
    message: "{{ q[0].n }} {{ q.0.n }} {{ q.result }} {{ q.result[0].n }} {{ q }} {{ q.status }}"
"#,
        );
        assert_eq!(
            quoted(&got),
            vec![
                pair("workflow[1].tool.message", "q[0]"),
                pair("workflow[1].tool.message", "q.0.n"),
                pair("workflow[1].tool.message", "q.result"),
                pair("workflow[1].tool.message", "q"),
                pair("workflow[1].tool.message", "q.status"),
            ],
            "{got:#?}"
        );
        assert!(got[0].message.contains("Read `q.rows`"), "{got:#?}");
        assert!(got[4].message.contains("`q.affected_rows`"), "{got:#?}");
    }

    #[test]
    fn canonical_duckdb_forms_are_quiet() {
        let got = findings(
            r#"
- step: q
  tool: { kind: duckdb, query: SELECT 1 AS n }
  next:
    - step: use
      when: "{{ q.row_count > 0 }}"
- step: use
  tool:
    kind: noop
    message: "{{ q.rows }} {{ q.columns }} {{ q.row_count }} {{ q.affected_rows }} {{ q['rows'] }}"
"#,
        );
        assert!(got.is_empty(), "{got:#?}");
    }

    #[test]
    fn http_status_alias_is_reported_and_status_code_is_quiet() {
        let got = findings(
            r#"
- step: req
  tool: { kind: http, method: GET, url: "http://example.test" }
  next:
    - step: use
      when: "{{ req.status == 200 }}"
- step: use
  tool:
    kind: noop
    message: "{{ req.status_code }} {{ req.headers.content-type }} {{ req.status }}"
    result: "{{ req.data.id }} {{ req.body.id }}"
"#,
        );
        assert_eq!(
            quoted(&got),
            vec![
                pair("workflow[0].next[0].when", "req.status"),
                pair("workflow[1].tool.message", "req.status"),
            ],
            "{got:#?}"
        );
        assert!(got[0].message.contains("Use `req.status_code`"), "{got:#?}");
        assert_eq!(got[0].step.as_deref(), Some("req"));
        assert_eq!(got[1].step.as_deref(), Some("use"));
    }

    #[test]
    fn loops_pipelines_other_kinds_and_longer_step_names_are_quiet() {
        let got = findings(
            r#"
- step: looped
  loop: { in: "{{ workload.items }}", iterator: it }
  tool: { kind: shell, command: echo x }
- step: piped
  tool:
    - name: a
      kind: shell
      command: echo x
- step: py
  tool: { kind: python, code: "x" }
- step: a
  tool: { kind: shell, command: echo x }
- step: a.b
  tool: { kind: noop }
- step: workload
  tool: { kind: shell, command: echo x }
- step: use
  tool:
    kind: noop
    message: "{{ looped.result }} {{ piped.result }} {{ py.result }} {{ a.b.x }} {{ 'a.result' }} {{ workload.out }}"
"#,
        );
        assert!(got.is_empty(), "{got:#?}");
    }

    /// The base playbook for the shadowing tests: a shell step `cmd`, a shell
    /// step `input`, and a step `use` reading both in their old shape, with
    /// `{extra}` spliced into `use` and `{arc}` onto the arc from `cmd`.
    fn shadow_yaml(arc: &str, extra: &str) -> String {
        format!(
            r#"
- step: cmd
  tool: {{ kind: shell, command: echo hi }}
  next:
    - step: use{arc}
- step: input
  tool: {{ kind: shell, command: echo hi }}
- step: use
{extra}  tool:
    kind: noop
    message: "{{{{ cmd }}}} {{{{ cmd.result }}}} {{{{ input.k }}}}"
"#
        )
    }

    /// Codex P2 (noetl/cli#133): without any shadowing binding, the
    /// result-shape references are findings.
    #[test]
    fn unshadowed_references_are_reported() {
        let got = findings(&shadow_yaml("", ""));
        assert_eq!(
            quoted(&got),
            vec![
                pair("workflow[2].tool.message", "cmd"),
                pair("workflow[2].tool.message", "cmd.result"),
                pair("workflow[2].tool.message", "input.k"),
            ],
            "{got:#?}"
        );
    }

    /// Codex P2: arc `args:` targeting the referencing step shadow the root
    /// name and bind the `input` / `args` namespaces there.
    #[test]
    fn arc_args_shadow_the_step_result() {
        let got = findings(&shadow_yaml("\n      args: { cmd: true }", ""));
        assert!(got.is_empty(), "{got:#?}");
        // Mapping-form arcs (`next: {arcs: [...]}`) too.
        let got = findings(
            r#"
- step: cmd
  tool: { kind: shell, command: echo hi }
  next:
    arcs:
      - { step: use, args: { cmd: 1 } }
- step: use
  tool: { kind: noop, message: "{{ cmd.result }}" }
"#,
        );
        assert!(got.is_empty(), "{got:#?}");
    }

    /// Codex P2: arc args shadow only in their target step.
    #[test]
    fn arc_args_do_not_shadow_other_steps() {
        let got = findings(
            r#"
- step: cmd
  tool: { kind: shell, command: echo hi }
  next:
    - { step: other, args: { cmd: 1 } }
    - { step: use }
- step: other
  tool: { kind: noop }
- step: use
  tool: { kind: noop, message: "{{ cmd.result }}" }
"#,
        );
        assert_eq!(
            quoted(&got),
            vec![pair("workflow[2].tool.message", "cmd.result")],
            "{got:#?}"
        );
    }

    /// Codex P2: a step-level `input:` / `args:` shadows its keys' roots and
    /// the `input` / `args` namespaces in that step.
    #[test]
    fn step_level_input_and_args_shadow_the_step_result() {
        for extra in ["  input: { cmd: 1 }\n", "  args: { cmd: 1 }\n"] {
            let got = findings(&shadow_yaml("", extra));
            assert!(got.is_empty(), "{extra}: {got:#?}");
        }
    }

    /// Codex P2: a `set:` key with that root anywhere in the workflow (step
    /// or arc `set:`, any scope prefix) shadows the step result.
    #[test]
    fn set_keys_shadow_the_step_result() {
        for (arc, extra) in [
            ("\n      set: { ctx.cmd: 1, input: 2 }", ""),
            ("", "  set: { cmd.x: 1, iter.input: 2 }\n"),
            ("", "  set: { vars.cmd: 1, step.input.k: 2 }\n"),
        ] {
            let got = findings(&shadow_yaml(arc, extra));
            assert!(got.is_empty(), "{arc}{extra}: {got:#?}");
        }
    }

    /// Codex P2: a workload key of that name shadows the step result.
    #[test]
    fn workload_keys_shadow_the_step_result() {
        let got = findings_with(Some("{ cmd: x, input: { k: 1 } }"), &shadow_yaml("", ""));
        assert!(got.is_empty(), "{got:#?}");
        // An unrelated workload key does not.
        let got = findings_with(Some("{ other: x }"), &shadow_yaml("", ""));
        assert_eq!(got.len(), 3, "{got:#?}");
    }

    /// Codex P2: the referencing step's own loop iterator shadows the step
    /// result there, and only there.
    #[test]
    fn loop_iterator_shadows_the_step_result() {
        let got = findings(
            r#"
- step: cmd
  tool: { kind: shell, command: echo hi }
- step: use
  loop: { in: "{{ workload.items }}", iterator: cmd }
  tool: { kind: noop, message: "{{ cmd.result }}" }
- step: later
  tool: { kind: noop, message: "{{ cmd.result }}" }
"#,
        );
        assert_eq!(
            quoted(&got),
            vec![pair("workflow[2].tool.message", "cmd.result")],
            "{got:#?}"
        );
    }
}
