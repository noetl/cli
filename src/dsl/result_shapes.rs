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
//! The warnings are advisory: renaming the referencing step's binding (or
//! the shaped step) always avoids them. Suppression is sound and
//! conservative: a reference is not a finding only where a binding of that
//! exact reference path is guaranteed to exist whenever the referencing
//! expression is evaluated, so the runtime resolves it from that binding
//! instead of the step result. Anything order- or path-dependent keeps the
//! warning. The guaranteed bindings, each for a reference outside a `when:`
//! guard (where the step's result replaces its whole root), in any
//! expression form: the renderer's context materializes every bound key, so
//! `{{ <path> }}`, `{{ <path> == 1 }}`, a bracket form (`cmd['order_id']`)
//! or a filter with arguments all read the binding (codex r11 #1):
//!
//! - a workload key spelled exactly as the reference (a literal dotted key
//!   `cmd.order_id` for `{{ cmd.order_id }}`): bound for every step, and not
//!   rewritten by the step result, except below `<step>.result` /
//!   `<step>.data` and an http step's `status`, which the result binds (so
//!   those are never suppressed), and except when the workload also has a
//!   key named like the (undotted) step: the completed step replaces that
//!   workload root, the bare key and every key below it (codex r8 #3,
//!   `drop_replaced_root`), so neither `{{ cmd }}` with workload `cmd` nor
//!   `{{ cmd.order_id }}` with workload `cmd` and `cmd.order_id` is
//!   suppressed. Fields nested in a workload value do not count (an override
//!   can replace the value);
//! - in the step's own `tool:`, its CLI-only step-level `input:` key `k`,
//!   for exactly `input.k`;
//! - in the step's own `tool:`, its loop iterator, for exactly that name.
//!
//! Nothing else suppresses: a `set:` (its values render before it applies,
//! and it runs only on the paths through its step), an arc's `args:` /
//! `set:` (a step can be entered by another arc, or directly), a pipeline
//! task's label / `input:` / `set:` (available only from that task on), or
//! a binding of an ancestor path (`cmd` does not bind `cmd.order_id`: the
//! renderer looks up the flat key). `<step>.result` is never shadowed, in
//! any form (a plain token, a filter, an unspaced or bracket token; codex
//! r12 #1): the renderer's context binds it from the step results after
//! every variable, and `noetl_executor::template::resolve_plain` reads it
//! from the step results before any variable, so neither a workload key nor
//! an `input:` key or loop iterator spelled `<step>.result` hides it.
//!
//! A bracket form (`<step>['data'].id`, `<step>['stdout']`) in a template is
//! checked as the dotted path it reads: minijinja resolves it the same way
//! (codex r8 #1). A bracket-form result alias in a `when:` guard is not: the
//! local condition evaluator leaves it unresolved, and
//! [`super::aliases::alias_findings`] already reports it. Statement operands
//! (`{% if cmd.result %}`, `{% for r in q %}`) are checked like `{{ }}`
//! bodies (codex r8 #2). A template local (`{% for cmd in rows %}{{
//! cmd.order_id }}{% endfor %}`, a `set` / `with` name, a macro parameter)
//! is no step reference inside its scope (codex r10 #1), a destructured
//! name included; a name an `{% if %}` branch assigns only where it is
//! assigned on every path (codex r11 #3, #4).
//!
//! Nor is `steps.<step>...`: it reads the server's stored envelope (the
//! worker's `ToolResult` under `context.result.context`), which the local
//! runtime binds with the server's shape (noetl/cli#131), not the step's
//! user data, so no former local shape applies.  It is never owned by
//! `<step>` here: a `steps` / `steps.<x>...` reference is skipped before
//! step ownership, so a step named `steps` or `steps.a` (the namespace wins
//! over it) never makes `{{ steps.a.status }}` a finding (codex r6 #3).
//!
//! A step's own result exists only after it completes, so a reference to
//! the step's own label is checked only in its `set:`, `next:` and legacy
//! `case:` (evaluated after the tool ran); in its `when:`, `loop:`, `tool:`,
//! `args:` or `input:` the name is some other context value.

use std::collections::{HashMap, HashSet};

use serde_yaml::Value;

use super::aliases::{expressions, guard_leaves, is_local, is_result_alias, leaf_addr, references, strings};
use super::{Finding, RULE_LOCAL_RUNTIME};

/// The tool kinds whose result shape changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    Shell,
    Duckdb,
    Http,
}

/// The fields of a shell step's result object (also its `data` alias's).
const SHELL_FIELDS: &[&str] = &["exit_code", "stdout", "stderr"];

/// Every reference, inside an expression (`{{ }}` or a `{% %}` operand) of
/// any workflow step, that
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
    let workload_keys = workload_keys(workload);
    let mut out = Vec::new();
    for (i, step) in workflow.iter().enumerate() {
        let Some(label) = step.get("step").and_then(Value::as_str) else {
            continue;
        };
        let base = format!("workflow[{i}]");
        let tool_field = format!("{base}.tool");
        let input_keys = step_input_keys(step);
        let iterator = step
            .get("loop")
            .and_then(|lp| lp.get("iterator"))
            .and_then(Value::as_str);
        // Fields evaluated after the step completed, where its own result is
        // bound (review P2).
        let after_completion = ["set", "next", "case"].map(|f| format!("{base}.{f}"));
        let mut seen: HashSet<String> = HashSet::new();
        let mut leaves = Vec::new();
        strings(step, &base, &mut leaves);
        // Guards by DSL position, not by a key named `when` (codex r13 #1).
        let guards = guard_leaves(step);
        for (path, text) in leaves {
            let completed = after_completion.iter().any(|f| under_path(&path, f));
            let in_tool = under_path(&path, &tool_field);
            let in_guard = guards.contains(&leaf_addr(text));
            for (expr, locals) in expressions(text) {
                for (folded, raw) in references(expr) {
                    // A template local (`{% for cmd in rows %}{{ cmd.x }}`)
                    // is never a step's result (codex r10 #1).
                    if is_local(&folded, &locals) {
                        continue;
                    }
                    // `steps.<x>...` reads the namespace, which wins over any
                    // step named `steps` or `steps.<x>` (codex r6 #3): never
                    // a shaped step's result.
                    if folded == "steps" || folded.starts_with("steps.") {
                        continue;
                    }
                    let Some((owner, rest)) = owning_step(&folded, step_names) else {
                        continue;
                    };
                    let Some(shape) = shaped.get(owner) else { continue };
                    if owner == label && !completed {
                        continue;
                    }
                    // A bracket-form result alias (`<step>['data']...`) in a
                    // guard is never resolved by the local condition
                    // evaluator: it is already a finding (`alias_findings`),
                    // not a read of any result shape.  In a template it reads
                    // the dotted path it spells (codex r8 #1).
                    if in_guard && raw != folded && is_result_alias(&folded, step_names) {
                        continue;
                    }
                    // `<step>.result` is never shadowed, in any form: the
                    // context binds it from the step results after every
                    // variable, and `resolve_plain` reads it from them first
                    // (review P2, codex r12 #1).  Otherwise only a binding of
                    // this exact path that is guaranteed to exist here does
                    // (see the module docs).
                    let result_path = rest == "result";
                    let workload_bound = workload_keys.contains(folded.as_str())
                        && !result_binds(*shape, rest)
                        && !replaces_workload_root(owner, &workload_keys);
                    let tool_bound = in_tool && (input_keys.contains(&folded) || iterator == Some(folded.as_str()));
                    // The context materializes every bound key, so the exact
                    // binding is what any expression form reads there
                    // (`{{ cmd.order_id == 1 }}`, `{{ cmd['order_id'] }}`, a
                    // filter with arguments; codex r11 #1).
                    let guaranteed = !result_path && !in_guard && (workload_bound || tool_bound);
                    if guaranteed {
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

/// Whether leaf `path` is the field `field` or below it.
fn under_path(path: &str, field: &str) -> bool {
    path.strip_prefix(field)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.') || rest.starts_with('['))
}

/// Whether the local runtime's result binding of a `shape` step writes (or
/// drops) the variable `<step>.<rest>`, so a workload key of that spelling
/// does not survive the step: `<step>.result`, everything below
/// `<step>.data`, and an http step's fields (`status` among them).
fn result_binds(shape: Shape, rest: &str) -> bool {
    let field = rest.split('.').next().unwrap_or_default();
    shape == Shape::Http || field == "result" || field == "data"
}

/// Whether completing step `owner` drops the workload's bindings under its
/// name: a workload key named exactly like an undotted step is replaced by
/// the step's result, with every key below it (`drop_replaced_root`, codex
/// r3 #1), so no workload key rooted there survives the step (codex r8 #3).
/// A dotted step name replaces nothing.
fn replaces_workload_root(owner: &str, workload_keys: &HashSet<&str>) -> bool {
    !owner.contains('.') && workload_keys.contains(owner)
}

/// The workload's top-level keys, as written: each binds exactly that flat
/// variable name for every step.
fn workload_keys(workload: Option<&Value>) -> HashSet<&str> {
    match workload {
        Some(Value::Mapping(m)) => m.keys().filter_map(Value::as_str).collect(),
        _ => HashSet::new(),
    }
}

/// The `input.<key>` names a step's CLI-only step-level `input:` binds
/// before its tool runs (step-level `args:` binds none).
fn step_input_keys(step: &Value) -> HashSet<String> {
    match step.get("input") {
        Some(Value::Mapping(input)) => input
            .keys()
            .filter_map(Value::as_str)
            .map(|k| format!("input.{k}"))
            .collect(),
        _ => HashSet::new(),
    }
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
            // A scalar field itself reads the new shape; a path below it read
            // the former parsed JSON stdout (review P2).
            "stdout" | "stderr" | "exit_code" => rest
                .split('.')
                .nth(1)
                .map(|child| shell_scalar_message(step, field, child, shown)),
            // `data` is an alias of the result object: only its own scalar
            // fields themselves (review P2).
            "data" => {
                let mut below = rest.split('.').skip(1);
                match (below.next(), below.next()) {
                    (None, _) => None,
                    (Some(child), None) if SHELL_FIELDS.contains(&child) => None,
                    (Some(child), Some(grandchild)) if SHELL_FIELDS.contains(&child) => {
                        Some(shell_scalar_message(step, &format!("data.{child}"), grandchild, shown))
                    }
                    (Some(child), _) => Some(format!(
                        "`{shown}`: step `{step}` (kind: shell) now returns the worker's result object `{{exit_code, \
                         stdout, stderr}}` (noetl/cli#133), and `{step}.data` is an alias of that object, which has \
                         no field `{child}`: the command's JSON output is no longer parsed into `{step}.data` (the \
                         server never did). Read `{step}.stdout`, or run it with `--runtime distributed`"
                    )),
                }
            }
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

/// A shell reference below the scalar field `field` (`stdout`, `stderr`,
/// `exit_code`, or the same under `data.`): `child` read the former parsed
/// JSON stdout's field, but the field is now a plain value.
fn shell_scalar_message(step: &str, field: &str, child: &str, shown: &str) -> String {
    format!(
        "`{shown}`: step `{step}` (kind: shell) now returns the worker's result object `{{exit_code, stdout, \
         stderr}}` (noetl/cli#133), where `{step}.{field}` is a plain value (the command's raw output text or \
         exit status) with no field `{child}`: the command's JSON output is no longer parsed (the server never \
         did). Read `{step}.{field}` itself, or run it with `--runtime distributed`"
    )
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

    /// noetl/cli#131: `steps.<step>` reads the envelope, bound with the
    /// server's shape, so no reference to it is an old-shape finding, even
    /// one spelled like a former shape (`steps.cmd.result`, `steps.q.0`).
    #[test]
    fn steps_namespace_references_are_not_shape_findings() {
        let got = findings(
            r#"
- step: cmd
  tool: { kind: shell, command: echo hi }
- step: q
  tool: { kind: duckdb, query: "select 1" }
- step: h
  tool: { kind: http, url: "http://example.invalid" }
- step: use
  tool:
    kind: noop
    message: "{{ steps.cmd.result }} {{ steps.cmd.context.result.context.stdout }} {{ steps.q.0 }} {{ steps.h.status }}"
  next:
    - step: end
      when: "{{ steps.cmd.status == 'COMPLETED' and steps.h.context.result.context.data.status_code == 200 }}"
- step: end
  tool: { kind: noop }
"#,
        );
        assert!(got.is_empty(), "{got:#?}");
    }

    /// Codex r6 #3: a shaped step literally named `steps.a` (or `steps`)
    /// does not own `steps.a...` references: the namespace wins, so
    /// `{{ steps.a.status }}` reads step `a`'s envelope, not an old shape.
    #[test]
    fn a_step_named_like_a_namespace_path_owns_no_steps_reference() {
        let got = findings(
            r#"
- step: steps.a
  tool: { kind: shell, command: echo hi }
- step: a
  tool: { kind: noop }
- step: use
  tool:
    kind: noop
    message: "{{ steps.a.status }} {{ steps.a }} {{ steps.a.result }} {{ steps.a.foo }}"
"#,
        );
        assert!(got.is_empty(), "{got:#?}");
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
    message: "{{{{ cmd }}}} {{{{ cmd.result }}}} {{{{ cmd.order_id }}}} {{{{ input.k }}}}"
"#
        )
    }

    /// [`quoted`] references of [`shadow_yaml`]'s `use` message.
    fn in_use(refs: &[&str]) -> Vec<(String, String)> {
        refs.iter().map(|r| pair("workflow[2].tool.message", r)).collect()
    }

    const ALL: &[&str] = &["cmd", "cmd.result", "cmd.order_id", "input.k"];

    /// Without any binding, every result-shape reference is a finding.
    #[test]
    fn unshadowed_references_are_reported() {
        let got = findings(&shadow_yaml("", ""));
        assert_eq!(quoted(&got), in_use(ALL), "{got:#?}");
    }

    /// Codex P2 (unshadowable `.result`): `resolve_plain` reads a plain
    /// `{{ <step>.result }}` from the step results before any variable, so no
    /// binding hides it, not even a workload key spelled `cmd.result`.
    #[test]
    fn plain_result_tokens_are_never_shadowed() {
        let got = findings_with(Some("{ cmd.result: y }"), &shadow_yaml("", ""));
        assert_eq!(quoted(&got), in_use(ALL), "{got:#?}");
        // The loop iterator neither.
        let got = findings(
            r#"
- step: cmd
  tool: { kind: shell, command: echo hi }
- step: use
  loop: { in: "{{ workload.items }}", iterator: cmd }
  tool: { kind: noop, message: "{{ cmd.result }}" }
"#,
        );
        assert_eq!(
            quoted(&got),
            vec![pair("workflow[1].tool.message", "cmd.result")],
            "{got:#?}"
        );
    }

    /// Codex P2 (unshadowable `.result`): the other forms of `<step>.result`
    /// (a filter, an expression, an unspaced or bracket token) are findings
    /// whatever the workload binds: the result binding writes
    /// `<step>.result` over a workload key of that spelling, and a binding of
    /// the root `cmd` is not one of `cmd.result`.
    #[test]
    fn non_plain_result_forms_are_reported_whatever_the_workload() {
        for message in [
            "{{ cmd.result | trim }}",
            "{{ cmd.result == 'hi' }}",
            "{{cmd.result}}",
            "{{ cmd['result'] }}",
        ] {
            let yaml = format!(
                "
- step: cmd
  tool: {{ kind: shell, command: echo hi }}
- step: use
  tool: {{ kind: noop, message: \"{message}\" }}
"
            );
            for workload in [None, Some("{ cmd: x }"), Some("{ cmd.result: x }")] {
                let got = findings_with(workload, &yaml);
                assert_eq!(got.len(), 1, "{message} {workload:?}: {got:#?}");
            }
        }
    }

    /// Codex r12 #1: the context binds `<step>.result` from the step results
    /// after every variable, so an `input:` key `result` (or a loop iterator
    /// spelled `input.result`) never shadows a shaped step `input`'s result,
    /// in any expression form; its other exact keys still do (codex r11 #1).
    #[test]
    fn tool_bindings_never_shadow_a_result_path() {
        let yaml = r#"
- step: input
  tool: { kind: shell, command: echo hi }
- step: use
  input: { result: 1, k: 2 }
  tool:
    kind: noop
    plain: "{{ input.result }}"
    filter: "{{ input.result | trim }}"
    unspaced: "{{input.result}}"
    bracket: "{{ input['result'] }}"
    cmp: "{{ input.result == 1 }}"
    stmt: "{% if input.result %}yes{% endif %}"
    k: "{{ input.k | trim }} {{input.k}} {{ input['k'] }}"
"#;
        let got = findings(yaml);
        assert_eq!(
            quoted(&got),
            vec![
                pair("workflow[1].tool.plain", "input.result"),
                pair("workflow[1].tool.bracket", "input['result']"),
            ],
            "{got:#?}"
        );
        // Each form is reported on its own (`seen` dedupes by spelling).
        for message in [
            "{{ input.result | trim }}",
            "{{input.result}}",
            "{{ input.result == 1 }}",
            "{% if input.result %}yes{% endif %}",
        ] {
            let yaml = format!(
                "
- step: input
  tool: {{ kind: shell, command: echo hi }}
- step: use
  input: {{ result: 1 }}
  tool: {{ kind: noop, message: \"{message}\" }}
"
            );
            assert_eq!(findings(&yaml).len(), 1, "{message}");
        }
        // A loop iterator spelled `<step>.result` neither.
        let got = findings(
            r#"
- step: cmd
  tool: { kind: shell, command: echo hi }
- step: use
  loop: { in: "{{ workload.items }}", iterator: cmd.result }
  tool: { kind: noop, message: "{{ cmd.result | trim }}" }
"#,
        );
        assert_eq!(
            quoted(&got),
            vec![pair("workflow[1].tool.message", "cmd.result")],
            "{got:#?}"
        );
    }

    /// Codex P2 round 3 (concrete paths): a workload key binds exactly the
    /// path spelled like it, never `cmd.order_id` for a workload `cmd`, and a
    /// field nested in a workload value does not count either.
    #[test]
    fn workload_keys_bind_only_their_exact_path() {
        // Workload `cmd` is replaced by step `cmd`'s result once it completes
        // (codex r8 #3), so it shadows nothing.
        let got = findings_with(Some("{ cmd: x, input: { k: 1 } }"), &shadow_yaml("", ""));
        assert_eq!(quoted(&got), in_use(ALL), "{got:#?}");
        // Literal dotted keys bind exactly those paths.
        let got = findings_with(Some("{ cmd.order_id: 1, input.k: 2 }"), &shadow_yaml("", ""));
        assert_eq!(quoted(&got), in_use(&["cmd", "cmd.result"]), "{got:#?}");
        let got = findings_with(Some("{ cmd.order_id: 1 }"), &shadow_yaml("", ""));
        assert_eq!(quoted(&got), in_use(&["cmd", "cmd.result", "input.k"]), "{got:#?}");
        // An unrelated workload key does not.
        let got = findings_with(Some("{ other: x }"), &shadow_yaml("", ""));
        assert_eq!(quoted(&got), in_use(ALL), "{got:#?}");
    }

    /// Codex r8 #3: a completed shell / http / duckdb step replaces a
    /// workload key named like it, the bare key and every key below it
    /// (`drop_replaced_root`), so a later `{{ cmd }}` reads the step's new
    /// result shape: neither `cmd` nor a literal `cmd.order_id` next to it
    /// suppresses the warning.  Without a workload `cmd` the literal key
    /// survives the step and still does; a dotted step name replaces
    /// nothing, so its exact workload key still shadows.
    #[test]
    fn a_workload_root_replaced_by_the_step_does_not_shadow() {
        let got = findings_with(Some("{ cmd: x }"), &shadow_yaml("", ""));
        assert_eq!(quoted(&got), in_use(ALL), "{got:#?}");
        assert!(got[0].message.contains("Read `cmd.stdout`"), "{got:#?}");
        let got = findings_with(Some("{ cmd: x, cmd.order_id: 1, input.k: 2 }"), &shadow_yaml("", ""));
        assert_eq!(quoted(&got), in_use(&["cmd", "cmd.result", "cmd.order_id"]), "{got:#?}");
        let got = findings_with(Some("{ cmd.order_id: 1, input: x, input.k: 2 }"), &shadow_yaml("", ""));
        assert_eq!(quoted(&got), in_use(&["cmd", "cmd.result", "input.k"]), "{got:#?}");
        let dotted = r#"
- step: a.b
  tool: { kind: shell, command: echo hi }
- step: use
  tool: { kind: noop, message: "{{ a.b }}" }
"#;
        assert!(findings_with(Some("{ a.b: x }"), dotted).is_empty());
        assert_eq!(findings(dotted).len(), 1);
    }

    /// The workload binding suppresses only outside a guard, and never a
    /// path the step's result binds (`<step>.data.*`, an http step's
    /// `status`).
    #[test]
    fn workload_keys_do_not_bind_guards_or_result_paths() {
        let got = findings_with(
            Some("{ cmd.order_id: 1, cmd.data.order_id: 2, req.status: 3 }"),
            r#"
- step: cmd
  tool: { kind: shell, command: echo hi }
  next:
    - step: use
      when: "{{ cmd.order_id }}"
- step: req
  tool: { kind: http, method: GET, url: "http://example.test" }
- step: use
  tool:
    kind: noop
    ok: "{{ cmd.order_id }} {{ cmd.order_id | trim }}"
    data: "{{ cmd.data.order_id }}"
    http: "{{ req.status }}"
"#,
        );
        assert_eq!(
            quoted(&got),
            vec![
                pair("workflow[0].next[0].when", "cmd.order_id"),
                pair("workflow[2].tool.data", "cmd.data.order_id"),
                pair("workflow[2].tool.http", "req.status"),
            ],
            "{got:#?}"
        );
    }

    /// Codex r11 #1: the context materializes every bound key, so a
    /// surviving exact binding is what every expression form reads (a
    /// comparison, a bracket form, a filter with arguments, a statement
    /// operand), not only a lone token.  A guard, a result path, a replaced
    /// workload root and a path below the binding are still reported.
    #[test]
    fn exact_bindings_hold_in_every_expression_form() {
        let yaml = r#"
- step: cmd
  tool: { kind: shell, command: echo hi }
  next:
    - step: use
      when: "{{ cmd['order_id'] == 1 }}"
- step: input
  tool: { kind: shell, command: echo hi }
- step: use
  input: { k: 1 }
  tool:
    kind: noop
    cmp: "{{ cmd.order_id == 1 }}"
    bracket: "{{ cmd['order_id'] }} {{ cmd[\"order_id\"] | string }}"
    filter: "{{ cmd.order_id | default('none') }} {{ cmd.order_id ~ '!' }}"
    stmt: "{% if cmd.order_id > 0 %}yes{% endif %}"
    input: "{{ input.k + 1 }} {{ input['k'] }}"
    below: "{{ cmd.order_id.x }}"
    result: "{{ cmd['result'] }}"
"#;
        let got = findings_with(Some("{ cmd.order_id: 1 }"), yaml);
        assert_eq!(
            quoted(&got),
            vec![
                pair("workflow[0].next[0].when", "cmd['order_id']"),
                pair("workflow[2].tool.below", "cmd.order_id.x"),
                pair("workflow[2].tool.result", "cmd['result']"),
            ],
            "{got:#?}"
        );
        // A workload root the step replaces still shadows nothing.
        let got = quoted(&findings_with(Some("{ cmd: x, cmd.order_id: 1 }"), yaml));
        assert!(got.contains(&pair("workflow[2].tool.cmp", "cmd.order_id")), "{got:#?}");
    }

    /// Codex P2 round 3 (set ordering): a `set:` key never suppresses, a
    /// step's or an arc's, earlier or in the referencing step: its values
    /// render before it applies, and it runs only on the paths through its
    /// step.
    #[test]
    fn set_keys_never_shadow() {
        let got = findings(
            r#"
- step: cmd
  tool: { kind: shell, command: echo hi }
- step: use
  tool: { kind: noop }
  set: { cmd.order_id: 2, copy: "{{ cmd.order_id }}" }
"#,
        );
        assert_eq!(
            quoted(&got),
            vec![pair("workflow[1].set.copy", "cmd.order_id")],
            "{got:#?}"
        );
        for (arc, extra) in [
            ("", "  set: { cmd: 1, cmd.order_id: 2, input.k: 3, ctx.input: 4 }\n"),
            ("\n      set: { cmd: 1, cmd.order_id: 2, input.k: 3 }", ""),
        ] {
            let got = findings(&shadow_yaml(arc, extra));
            assert_eq!(quoted(&got), in_use(ALL), "{arc}{extra}: {got:#?}");
        }
        // Nor a `set:` of an earlier step.
        let got = findings(
            r#"
- step: cmd
  tool: { kind: shell, command: echo hi }
- step: setter
  set: { cmd.order_id: 1 }
  tool: { kind: noop }
- step: last
  tool: { kind: noop, message: "{{ cmd.order_id }}" }
"#,
        );
        assert_eq!(
            quoted(&got),
            vec![pair("workflow[2].tool.message", "cmd.order_id")],
            "{got:#?}"
        );
    }

    /// Codex P2 round 3 (incoming transitions): an arc's `args:` never
    /// suppresses, even of the exact path: the target can be entered by
    /// another arc without it, or directly (`--target`).
    #[test]
    fn arc_args_never_shadow() {
        let got = findings(&shadow_yaml(
            "\n      args: { cmd: 1, cmd.order_id: 2, input.k: 3 }",
            "",
        ));
        assert_eq!(quoted(&got), in_use(ALL), "{got:#?}");
        let got = findings(
            r#"
- step: cmd
  tool: { kind: shell, command: echo hi }
  next:
    arcs:
      - { step: use, args: { cmd.order_id: 1 } }
- step: other
  tool: { kind: noop }
  next:
    - { step: use }
- step: use
  tool: { kind: noop, message: "{{ cmd.order_id }}" }
"#,
        );
        assert_eq!(
            quoted(&got),
            vec![pair("workflow[2].tool.message", "cmd.order_id")],
            "{got:#?}"
        );
    }

    /// Codex P2 round 3 (pipeline scope): a pipeline task's label, `input:`
    /// keys and `set:` keys never suppress, in an earlier task (not yet
    /// bound) or a later one.
    #[test]
    fn pipeline_task_bindings_never_shadow() {
        let got = findings(
            r#"
- step: cmd
  tool: { kind: shell, command: echo hi }
- step: piped
  tool:
    - name: a
      kind: noop
      message: "{{ cmd.order_id }}"
    - name: cmd
      kind: noop
      input: { cmd.order_id: 1 }
      set: { cmd.order_id: 1 }
"#,
        );
        assert_eq!(
            quoted(&got),
            vec![pair("workflow[1].tool[0].message", "cmd.order_id")],
            "{got:#?}"
        );
        let got = findings(
            r#"
- step: cmd
  tool: { kind: shell, command: echo hi }
- step: piped
  tool:
    - name: a
      kind: noop
      input: { cmd.order_id: 1 }
      set: { cmd.order_id: 1 }
    - name: b
      kind: noop
      message: "{{ cmd.order_id }}"
"#,
        );
        assert_eq!(
            quoted(&got),
            vec![pair("workflow[1].tool[1].message", "cmd.order_id")],
            "{got:#?}"
        );
    }

    /// The CLI-only step-level `input:` key `k` binds exactly `input.k`, in
    /// that step's own `tool:` only; step-level `args:` binds nothing.
    #[test]
    fn step_input_binds_its_exact_keys_in_its_tool_only() {
        let got = findings(&shadow_yaml("", "  input: { k: 1 }\n"));
        assert_eq!(quoted(&got), in_use(&["cmd", "cmd.result", "cmd.order_id"]), "{got:#?}");
        for extra in [
            "  args: { cmd: 1, k: 2, input: 3 }\n",
            "  input: { cmd: 1, order_id: 2 }\n",
        ] {
            let got = findings(&shadow_yaml("", extra));
            assert_eq!(quoted(&got), in_use(ALL), "{extra}: {got:#?}");
        }
        // Outside the step's tool, and in any other step, it binds nothing.
        let got = findings(
            r#"
- step: input
  tool: { kind: shell, command: echo hi }
- step: use
  input: { k: 1 }
  tool: { kind: noop, message: "{{ input.k }}" }
  set: { out: "{{ input.k }}" }
- step: later
  tool: { kind: noop, message: "{{ input.k }}" }
"#,
        );
        assert_eq!(
            quoted(&got),
            vec![
                pair("workflow[1].set.out", "input.k"),
                pair("workflow[2].tool.message", "input.k"),
            ],
            "{got:#?}"
        );
    }

    /// The referencing step's own loop iterator binds exactly its name, in
    /// that step's `tool:` only.
    #[test]
    fn loop_iterator_binds_its_exact_name_in_its_tool_only() {
        let got = findings(
            r#"
- step: cmd
  tool: { kind: shell, command: echo hi }
- step: use
  when: "{{ cmd }}"
  loop: { in: "{{ workload.items }}", iterator: cmd }
  tool: { kind: noop, message: "{{ cmd }} {{ cmd | trim }} {{ cmd.order_id }}" }
- step: later
  tool: { kind: noop, message: "{{ cmd }}" }
"#,
        );
        assert_eq!(
            quoted(&got),
            vec![
                pair("workflow[1].when", "cmd"),
                pair("workflow[1].tool.message", "cmd.order_id"),
                pair("workflow[2].tool.message", "cmd"),
            ],
            "{got:#?}"
        );
    }

    /// Codex P2 round 3 (scalar descendants): `stdout`, `stderr` and
    /// `exit_code` (and the same under `data.`) are plain values; a path
    /// below one read the former parsed JSON stdout (`{"stdout": {"id": 1}}`)
    /// and is a finding.
    #[test]
    fn paths_below_shell_scalar_fields_are_reported() {
        let got = findings(
            r#"
- step: cmd
  tool: { kind: shell, command: echo hi }
- step: use
  tool:
    kind: noop
    ok: "{{ cmd.stdout }} {{ cmd.stderr }} {{ cmd.exit_code }} {{ cmd.data.stdout }} {{ cmd.data.exit_code }}"
    old: "{{ cmd.stdout.id }} {{ cmd.stderr.x.y }} {{ cmd.exit_code.code }} {{ cmd.data.stdout.id }}"
"#,
        );
        assert_eq!(
            quoted(&got),
            vec![
                pair("workflow[1].tool.old", "cmd.stdout.id"),
                pair("workflow[1].tool.old", "cmd.stderr.x.y"),
                pair("workflow[1].tool.old", "cmd.exit_code.code"),
                pair("workflow[1].tool.old", "cmd.data.stdout.id"),
            ],
            "{got:#?}"
        );
        assert!(got[0].message.contains("`cmd.stdout` is a plain value"), "{got:#?}");
        assert!(got[0].message.contains("no field `id`"), "{got:#?}");
        assert!(got[1].message.contains("no field `x`"), "{got:#?}");
        assert!(
            got[3].message.contains("`cmd.data.stdout` is a plain value"),
            "{got:#?}"
        );
    }

    /// Codex P2 (`data` alias): only `<step>.data` and its canonical fields
    /// read the new shape; any other path below it read the former parsed
    /// JSON stdout.
    #[test]
    fn shell_data_alias_allows_only_its_canonical_fields() {
        let got = findings(
            r#"
- step: cmd
  tool: { kind: shell, command: echo hi }
- step: use
  tool:
    kind: noop
    ok: "{{ cmd.data }} {{ cmd.data.exit_code }} {{ cmd.data.stdout }} {{ cmd.data.stderr }}"
    ok2: "{{ cmd['data']['stdout'] }} {{ cmd.data.stdout | trim }}"
    old: "{{ cmd.data.order_id }} {{ cmd.data.items.id }}"
    bracket: "{{ cmd['data'].result }} {{ cmd[\"data\"].id }}"
"#,
        );
        // The bracket forms resolve as the dotted path they spell (codex r8
        // #1), so they read the new shape too.
        assert_eq!(
            quoted(&got),
            vec![
                pair("workflow[1].tool.old", "cmd.data.order_id"),
                pair("workflow[1].tool.old", "cmd.data.items.id"),
                pair("workflow[1].tool.bracket", "cmd['data'].result"),
                pair("workflow[1].tool.bracket", "cmd[\"data\"].id"),
            ],
            "{got:#?}"
        );
        assert!(got[0].message.contains("no field `order_id`"), "{got:#?}");
        assert!(got[1].message.contains("no field `items`"), "{got:#?}");
        assert!(got[2].message.contains("no field `result`"), "{got:#?}");
    }

    /// Codex P2 (self results): a step's own label read before it completes
    /// (`when:`, `args:`, `tool:`) is not its result; in its `set:` and
    /// `next:` (guards, arc `set:` / `args:`) it is, and is checked. Another
    /// step's result is checked everywhere.
    #[test]
    fn own_label_is_checked_only_after_completion() {
        let got = findings(
            r#"
- step: other
  tool: { kind: shell, command: echo hi }
- step: cmd
  when: "{{ cmd.order_id and other.order_id }}"
  args: { x: "{{ cmd }}" }
  tool: { kind: shell, command: "echo {{ cmd.result }} {{ other.result }}" }
  set: { out: "{{ cmd.result }}" }
  next:
    - step: end
      when: "{{ cmd.order_id }}"
      set: { y: "{{ cmd }}" }
- step: end
  tool: { kind: noop }
"#,
        );
        assert_eq!(
            quoted(&got),
            vec![
                pair("workflow[1].when", "other.order_id"),
                pair("workflow[1].tool.command", "other.result"),
                pair("workflow[1].set.out", "cmd.result"),
                pair("workflow[1].next[0].when", "cmd.order_id"),
                pair("workflow[1].next[0].set.y", "cmd"),
            ],
            "{got:#?}"
        );
        assert!(got.iter().all(|f| f.step.as_deref() == Some("cmd")), "{got:#?}");
    }

    /// Codex r8 #2: `{% ... %}` statement operands are read like `{{ }}`
    /// bodies (an `if` condition, a `for` iterable); comments and raw blocks
    /// are not.
    #[test]
    fn statement_operands_are_checked() {
        let got = findings(
            r#"
- step: cmd
  tool: { kind: shell, command: echo hi }
- step: q
  tool: { kind: duckdb, query: "select 1" }
- step: use
  tool:
    kind: noop
    message: "{% if cmd.result %}{% for r in q %}{{ r }}{% endfor %}{% endif %}{% raw %}{{ cmd.order_id }}{% endraw %}{# {{ q.status }} #}{% set ok = cmd.stdout %}"
"#,
        );
        assert_eq!(
            quoted(&got),
            vec![
                pair("workflow[2].tool.message", "cmd.result"),
                pair("workflow[2].tool.message", "q"),
            ],
            "{got:#?}"
        );
    }

    /// Codex r10 #1: a name a template statement declares (a `for` target
    /// and `loop`, a `set` / `with` name, a macro's parameters and name, a
    /// call block's parameters, an imported name) is a local inside its
    /// scope, never a step's result, so `--strict` does not refuse it.
    #[test]
    fn template_locals_shadow_step_names_in_their_scope() {
        let got = findings(
            r#"
- step: cmd
  tool: { kind: shell, command: echo hi }
- step: use
  tool:
    kind: noop
    rows: "{% for cmd in rows %}{{ cmd.order_id }}{% endfor %}"
    filtered: "{% for cmd in rows if cmd.ok %}{{ cmd.result }}{{ loop.index }}{% endfor %}"
    set: "{% set cmd = {'result': 1} %}{{ cmd.result }}"
    with: "{% with cmd = rows %}{{ cmd.result }}{% endwith %}"
    macro: "{% macro m(cmd, x=cmd.result) %}{{ cmd.stdin }}{% endmacro %}{{ m(1) }}"
    named: "{% macro cmd(x) %}{{ x }}{% endmacro %}{{ cmd(1) }}"
    call: "{% macro w() %}{{ caller(1) }}{% endmacro %}{% call(cmd) w() %}{{ cmd.result }}{% endcall %}"
    from: "{% from 'lib' import cmd %}{{ cmd.result }}"
    import: "{% import 'lib' as cmd %}{{ cmd.order_id }}"
  next:
    - step: end
      when: "{% for cmd in rows %}{{ cmd.result }}{% endfor %}"
- step: end
  tool: { kind: noop }
"#,
        );
        assert!(got.is_empty(), "{got:#?}");
    }

    /// Codex r10 #1: outside a local's scope (after its loop, in the loop's
    /// `else`, before its `set`, after its `with` block, in its own iterable
    /// or value, after a loop that `set` it) the name is the step again.
    #[test]
    fn step_references_outside_a_locals_scope_are_reported() {
        let got = findings(
            r#"
- step: cmd
  tool: { kind: shell, command: echo hi }
- step: use
  tool:
    kind: noop
    after: "{% for cmd in rows %}{{ cmd.x }}{% endfor %}{{ cmd.a }}"
    else: "{% for cmd in rows %}{% else %}{{ cmd.b }}{% endfor %}"
    before: "{{ cmd.c }}{% set cmd = 1 %}{{ cmd.z }}"
    iterable: "{% for cmd in cmd.d %}{{ cmd }}{% endfor %}"
    with: "{% with cmd = cmd.e %}{{ cmd.y }}{% endwith %}{{ cmd.f }}"
    nested: "{% for i in rows %}{% set cmd = i %}{% endfor %}{{ cmd.g }}"
    macro: "{% macro m(x) %}{{ cmd.h }}{% endmacro %}"
    value: "{% set cmd = cmd.i %}"
"#,
        );
        let at = |field: &str, r: &str| pair(&format!("workflow[1].tool.{field}"), r);
        assert_eq!(
            quoted(&got),
            vec![
                at("after", "cmd.a"),
                at("else", "cmd.b"),
                at("before", "cmd.c"),
                at("iterable", "cmd.d"),
                at("with", "cmd.e"),
                at("with", "cmd.f"),
                at("nested", "cmd.g"),
                at("macro", "cmd.h"),
                at("value", "cmd.i"),
            ],
            "{got:#?}"
        );
    }

    /// Codex r11 #2-#4: a call block's parameters are no locals in its
    /// callable; every name of a destructuring target is one; an `if`
    /// branch's assignment is one after the `{% endif %}` only when every
    /// branch assigns it.
    #[test]
    fn call_destructuring_and_conditional_locals() {
        let got = findings(
            r#"
- step: cmd
  tool: { kind: shell, command: echo hi }
- step: use
  tool:
    kind: noop
    callee: "{% call(cmd) w(cmd.h) %}{{ cmd.result }}{% endcall %}"
    default: "{% call(cmd, x=cmd.result) w() %}{% endcall %}"
    set: "{% set (cmd, ignored) = ({'order_id': 1}, 0) %}{{ cmd.order_id }}"
    nested: "{% set a, (cmd, b) = 1, ({'result': 1}, 2) %}{{ cmd.result }}"
    for: "{% for (cmd, n) in pairs %}{{ cmd.result }}{% endfor %}"
    with: "{% with (cmd, n) = pair %}{{ cmd.result }}{% endwith %}"
    attr: "{% set cmd.x = 1 %}{{ cmd.a }}"
    early: "{{ cmd.b }}{% set (cmd, n) = (1, 2) %}"
    if: "{% if f %}{% set cmd = {'order_id': 1} %}{{ cmd.result }}{% endif %}{{ cmd.order_id }}"
    both: "{% if f %}{% set cmd = 1 %}{% elif g %}{% set cmd = 2 %}{% else %}{% set cmd = 3 %}{% endif %}{{ cmd.result }}"
    before: "{% set cmd = 1 %}{% if f %}{% set cmd = 2 %}{% endif %}{{ cmd.result }}"
    one: "{% if f %}{% set cmd = 1 %}{% else %}{% set other = 2 %}{% endif %}{{ cmd.c }}"
    elif: "{% if f %}{% set cmd = 1 %}{% elif g %}{% set cmd = 2 %}{% endif %}{{ cmd.d }}"
    other: "{% if f %}{% set cmd = 1 %}{% else %}{{ cmd.e }}{% endif %}"
    macro: "{% if f %}{% macro cmd() %}{% endmacro %}{% endif %}{{ cmd.g }}"
"#,
        );
        let at = |field: &str, r: &str| pair(&format!("workflow[1].tool.{field}"), r);
        assert_eq!(
            quoted(&got),
            vec![
                at("callee", "cmd.h"),
                at("attr", "cmd.a"),
                at("early", "cmd.b"),
                at("if", "cmd.order_id"),
                at("one", "cmd.c"),
                at("elif", "cmd.d"),
                at("other", "cmd.e"),
                at("macro", "cmd.g"),
            ],
            "{got:#?}"
        );
    }
}
