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
pub(super) fn result_shape_findings(workflow: &[Value], step_names: &HashSet<String>) -> Vec<Finding> {
    let shaped: HashMap<&str, Shape> = workflow.iter().filter_map(shaped_step).collect();
    if shaped.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (i, step) in workflow.iter().enumerate() {
        let Some(label) = step.get("step").and_then(Value::as_str) else {
            continue;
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
        let steps: Vec<Value> = serde_yaml::from_str(yaml).unwrap();
        let names: HashSet<String> = steps
            .iter()
            .filter_map(|s| s.get("step").and_then(Value::as_str).map(str::to_string))
            .collect();
        result_shape_findings(&steps, &names)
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
}
