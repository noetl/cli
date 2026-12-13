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
//! A reference is not a finding where the runtime resolves it from another
//! binding instead of the step result, in the referencing step's scope (the
//! names each construct binds, as the runner binds them):
//!
//! - a workload key `k` binds `k` (and `k.<field>`) for every step;
//! - a step-level `set:` key binds its name with only a `ctx.` / `iter.` /
//!   `step.` prefix stripped (`apply_set`; `vars.x` stays the key `vars.x`),
//!   durably, so for every step;
//! - a transition (arc) binds, in its target step only, each `args:` key as
//!   written (and `ctx.<key>`) and each `set:` key like a step `set:`; it
//!   binds no `args` / `input` namespace;
//! - step-level `args:` is handed to the tool and binds no template name;
//!   the CLI-only step-level `input:` binds `input.<key>` in that step;
//! - a loop step binds its iterator; a pipeline step binds, in its tool,
//!   each task's label, `input:` keys and `set:` roots.
//!
//! A bound name shadows the reference that is that name or a dotted path
//! below it. A plain `{{ <step>.result }}` token is never shadowed:
//! `noetl_executor::template::resolve_plain` reads `<step>.result` from the
//! step results before any variable.
//!
//! A bracket-form result alias (`<step>['data']...`) is not checked here: the
//! local runtime leaves it unresolved, and [`super::aliases::alias_findings`]
//! already reports it ("only in dotted form").
//!
//! A step's own result exists only after it completes, so a reference to
//! the step's own label is checked only in its `set:`, `next:` and legacy
//! `case:` (evaluated after the tool ran); in its `when:`, `loop:`, `tool:`,
//! `args:` or `input:` the name is some other context value.

use std::collections::{HashMap, HashSet};

use serde_yaml::Value;

use super::aliases::{expressions, is_result_alias, references, strings};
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
    let global = global_names(workload, workflow);
    let targeted = transition_names(workflow);
    let none = HashSet::new();
    let mut out = Vec::new();
    for (i, step) in workflow.iter().enumerate() {
        let Some(label) = step.get("step").and_then(Value::as_str) else {
            continue;
        };
        let base = format!("workflow[{i}]");
        let local = step_local_names(step);
        let overlay = targeted.get(label).unwrap_or(&none);
        let shadowed = |reference: &str| [&global, &local, overlay].iter().any(|names| binds(names, reference));
        // Fields evaluated after the step completed, where its own result is
        // bound (review P2).
        let after_completion = ["set", "next", "case"].map(|f| format!("{base}.{f}"));
        let mut seen: HashSet<String> = HashSet::new();
        let mut leaves = Vec::new();
        strings(step, &base, &mut leaves);
        for (path, text) in leaves {
            let completed = after_completion.iter().any(|f| under_path(&path, f));
            for expr in expressions(text) {
                for (folded, raw) in references(expr) {
                    let Some((owner, rest)) = owning_step(&folded, step_names) else {
                        continue;
                    };
                    let Some(shape) = shaped.get(owner) else { continue };
                    if owner == label && !completed {
                        continue;
                    }
                    // A bracket-form result alias (`<step>['data']...`) is
                    // never resolved locally: it stays unresolved text and is
                    // already a finding (`alias_findings`, "only in dotted
                    // form"), not a read of any result shape.
                    if raw != folded && is_result_alias(&folded, step_names) {
                        continue;
                    }
                    // `resolve_plain` reads a plain `{{ <step>.result }}` from
                    // the step results first; nothing shadows it (review P2).
                    // Any other reference reads the variables, where a
                    // binding of the name wins.
                    let plain_result = rest == "result" && raw == folded && expr == format!(" {raw} ");
                    if !plain_result && shadowed(&folded) {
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

/// Whether one of `names` binds `reference`: the reference is the name or a
/// dotted path below it.
fn binds(names: &HashSet<String>, reference: &str) -> bool {
    names.iter().any(|name| {
        reference
            .strip_prefix(name.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    })
}

/// Names bound for every step: workload keys and every step-level `set:`
/// key's name ([`set_name`]; a step's own `set:` is durable).
fn global_names(workload: Option<&Value>, workflow: &[Value]) -> HashSet<String> {
    let mut out = HashSet::new();
    if let Some(Value::Mapping(m)) = workload {
        out.extend(m.keys().filter_map(Value::as_str).map(str::to_string));
    }
    for step in workflow {
        if let Some(Value::Mapping(keys)) = step.get("set") {
            out.extend(keys.keys().filter_map(Value::as_str).map(set_name));
        }
    }
    out
}

/// The name a step or arc `set:` key binds, as `apply_set` does: only a
/// `ctx.` / `iter.` / `step.` prefix is stripped (`ctx.x.y` -> `x.y`;
/// `vars.x` stays `vars.x`).
fn set_name(key: &str) -> String {
    match key.split_once('.') {
        Some(("ctx" | "iter" | "step", rest)) => rest.to_string(),
        _ => key.to_string(),
    }
}

/// The names a step binds in its own scope: its loop iterator, the
/// `input.<key>` names of its CLI-only step-level `input:` (step `args:` binds
/// none), and for a pipeline each task's label, `input:` keys and `set:`
/// roots (`a.b` writes into the object `a`).
fn step_local_names(step: &Value) -> HashSet<String> {
    let mut out = HashSet::new();
    let iterator = step.get("loop").and_then(|lp| lp.get("iterator"));
    if let Some(iterator) = iterator.and_then(Value::as_str) {
        out.insert(iterator.to_string());
    }
    if let Some(Value::Mapping(input)) = step.get("input") {
        out.extend(input.keys().filter_map(Value::as_str).map(|k| format!("input.{k}")));
    }
    if let Some(Value::Sequence(tasks)) = step.get("tool") {
        for task in tasks {
            for field in ["name", "label"] {
                if let Some(name) = task.get(field).and_then(Value::as_str) {
                    out.insert(name.to_string());
                }
            }
            if let Some(Value::Mapping(input)) = task.get("input") {
                out.extend(input.keys().filter_map(Value::as_str).map(str::to_string));
            }
            if let Some(Value::Mapping(set)) = task.get("set") {
                out.extend(
                    set.keys()
                        .filter_map(Value::as_str)
                        .map(|k| k.split('.').next().unwrap_or(k).to_string()),
                );
            }
        }
    }
    out
}

/// Per target step, the names its incoming transitions bind there: each arc
/// `args:` key as written (`apply_transition`; also `ctx.<key>`, a namespace
/// no shaped step has) and each arc `set:` key's [`set_name`]. Transitions are
/// the mappings with a `step:` target under a step's `next:` or legacy
/// `case:`, never the step definitions themselves.
fn transition_names(workflow: &[Value]) -> HashMap<String, HashSet<String>> {
    let mut out: HashMap<String, HashSet<String>> = HashMap::new();
    fn walk(v: &Value, out: &mut HashMap<String, HashSet<String>>) {
        match v {
            Value::Mapping(m) => {
                if let Some(target) = m.get(Value::from("step")).and_then(Value::as_str) {
                    let names = out.entry(target.to_string()).or_default();
                    if let Some(Value::Mapping(args)) = m.get(Value::from("args")) {
                        names.extend(args.keys().filter_map(Value::as_str).map(str::to_string));
                    }
                    if let Some(Value::Mapping(set)) = m.get(Value::from("set")) {
                        names.extend(set.keys().filter_map(Value::as_str).map(set_name));
                    }
                }
                m.values().for_each(|child| walk(child, out));
            }
            Value::Sequence(items) => items.iter().for_each(|i| walk(i, out)),
            Value::Tagged(t) => walk(&t.value, out),
            _ => {}
        }
    }
    for step in workflow {
        for field in ["next", "case"] {
            if let Some(routes) = step.get(field) {
                walk(routes, &mut out);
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
            "stdout" | "stderr" | "exit_code" => None,
            // `data` is an alias of the result object: only its own fields
            // (review P2).
            "data" => match rest.split('.').nth(1) {
                None => None,
                Some(child) if SHELL_FIELDS.contains(&child) => None,
                Some(child) => Some(format!(
                    "`{shown}`: step `{step}` (kind: shell) now returns the worker's result object `{{exit_code, \
                     stdout, stderr}}` (noetl/cli#133), and `{step}.data` is an alias of that object, which has no \
                     field `{child}`: the command's JSON output is no longer parsed into `{step}.data` (the server \
                     never did). Read `{step}.stdout`, or run it with `--runtime distributed`"
                )),
            },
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
    /// workload / `set:` / args / iterator binding of the root hides it.
    #[test]
    fn plain_result_tokens_are_never_shadowed() {
        let got = findings_with(
            Some("{ cmd: x }"),
            &shadow_yaml("\n      args: { cmd: 1 }", "  set: { cmd: 2 }\n"),
        );
        assert_eq!(quoted(&got), in_use(&["cmd.result", "input.k"]), "{got:#?}");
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
    /// (a filter, an expression, an unspaced or bracket token) read the
    /// variables, where a binding of the root wins; unbound, they are
    /// findings.
    #[test]
    fn non_plain_result_forms_follow_the_bindings() {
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
            let got = findings_with(Some("{ cmd: x }"), &yaml);
            assert!(got.is_empty(), "{message}: {got:#?}");
            let got = findings(&yaml);
            assert_eq!(got.len(), 1, "{message}: {got:#?}");
        }
    }

    /// Codex P2 (scopes): an arc's `args:` binds each key as written, in the
    /// target step only, and no `args` / `input` namespace.
    #[test]
    fn arc_args_bind_their_keys_in_the_target_only() {
        let got = findings(&shadow_yaml("\n      args: { cmd: true }", ""));
        assert_eq!(quoted(&got), in_use(&["cmd.result", "input.k"]), "{got:#?}");
        // `args: {k: ..}` binds `k`, not `input.k` / `args.k`.
        let got = findings(&shadow_yaml("\n      args: { k: 1 }", ""));
        assert_eq!(quoted(&got), in_use(ALL), "{got:#?}");
        // A key is bound as written: `ctx.cmd` does not bind `cmd`.
        let got = findings(&shadow_yaml("\n      args: { ctx.cmd: 1 }", ""));
        assert_eq!(quoted(&got), in_use(ALL), "{got:#?}");
        // Mapping-form arcs (`next: {arcs: [...]}`) too.
        let got = findings(
            r#"
- step: cmd
  tool: { kind: shell, command: echo hi }
  next:
    arcs:
      - { step: use, args: { cmd: 1 } }
- step: use
  tool: { kind: noop, message: "{{ cmd.order_id }}" }
"#,
        );
        assert!(got.is_empty(), "{got:#?}");
        // Only in their target step.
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
  tool: { kind: noop, message: "{{ cmd.order_id }}" }
"#,
        );
        assert_eq!(
            quoted(&got),
            vec![pair("workflow[2].tool.message", "cmd.order_id")],
            "{got:#?}"
        );
    }

    /// Codex P2 (scopes): step-level `args:` goes to the tool and binds no
    /// template name; the CLI-only step-level `input:` binds `input.<key>`
    /// only, not the key's root.
    #[test]
    fn step_level_args_bind_nothing_and_input_binds_input_keys() {
        for extra in ["  args: { cmd: 1, k: 2, input: 3 }\n", "  input: { cmd: 1 }\n"] {
            let got = findings(&shadow_yaml("", extra));
            assert_eq!(quoted(&got), in_use(ALL), "{extra}: {got:#?}");
        }
        let got = findings(&shadow_yaml("", "  input: { k: 1 }\n"));
        assert_eq!(quoted(&got), in_use(&["cmd", "cmd.result", "cmd.order_id"]), "{got:#?}");
        // A step definition is not a transition: its `args:` / `input:` keys
        // bind nothing in another step either.
        let got = findings(
            r#"
- step: cmd
  tool: { kind: shell, command: echo hi }
- step: use
  args: { cmd: 1 }
  input: { cmd: 1 }
  tool: { kind: noop }
- step: later
  tool: { kind: noop, message: "{{ cmd.order_id }}" }
"#,
        );
        assert_eq!(
            quoted(&got),
            vec![pair("workflow[2].tool.message", "cmd.order_id")],
            "{got:#?}"
        );
    }

    /// Codex P2 (`vars.`): a `set:` key binds its name with only `ctx.` /
    /// `iter.` / `step.` stripped, like `apply_set`; `vars.cmd` stays the key
    /// `vars.cmd` and binds nothing under `cmd`.
    #[test]
    fn set_keys_bind_their_names_like_apply_set() {
        let got = findings(&shadow_yaml("", "  set: { vars.cmd: 1, vars.input: 2 }\n"));
        assert_eq!(quoted(&got), in_use(ALL), "{got:#?}");
        for (arc, extra) in [
            ("\n      set: { ctx.cmd: 1, input: 2 }", ""),
            ("", "  set: { iter.cmd: 1, step.input.k: 2 }\n"),
            ("", "  set: { cmd: 1, ctx.input: 2 }\n"),
        ] {
            let got = findings(&shadow_yaml(arc, extra));
            assert_eq!(quoted(&got), in_use(&["cmd.result"]), "{arc}{extra}: {got:#?}");
        }
        // A dotted key binds that path, not its root.
        let got = findings(&shadow_yaml("", "  set: { cmd.order_id: 1 }\n"));
        assert_eq!(quoted(&got), in_use(&["cmd", "cmd.result", "input.k"]), "{got:#?}");
    }

    /// A step's own `set:` is durable (every step), an arc's `set:` only
    /// overlays its target.
    #[test]
    fn arc_set_binds_in_the_target_only() {
        let got = findings(
            r#"
- step: cmd
  tool: { kind: shell, command: echo hi }
  next:
    - { step: other, set: { cmd: 1 } }
    - { step: use }
- step: other
  tool: { kind: noop, message: "{{ cmd.order_id }}" }
- step: use
  tool: { kind: noop, message: "{{ cmd.order_id }}" }
- step: setter
  set: { input: 1 }
  tool: { kind: noop }
- step: input
  tool: { kind: shell, command: echo hi }
- step: last
  tool: { kind: noop, message: "{{ input.k }}" }
"#,
        );
        assert_eq!(
            quoted(&got),
            vec![pair("workflow[2].tool.message", "cmd.order_id")],
            "{got:#?}"
        );
    }

    /// A workload key binds its name for every step.
    #[test]
    fn workload_keys_shadow_the_step_result() {
        let got = findings_with(Some("{ cmd: x, input: { k: 1 } }"), &shadow_yaml("", ""));
        assert_eq!(quoted(&got), in_use(&["cmd.result"]), "{got:#?}");
        // An unrelated workload key does not.
        let got = findings_with(Some("{ other: x }"), &shadow_yaml("", ""));
        assert_eq!(quoted(&got), in_use(ALL), "{got:#?}");
    }

    /// The referencing step's own loop iterator binds its name there, and
    /// only there.
    #[test]
    fn loop_iterator_shadows_the_step_result() {
        let got = findings(
            r#"
- step: cmd
  tool: { kind: shell, command: echo hi }
- step: use
  loop: { in: "{{ workload.items }}", iterator: cmd }
  tool: { kind: noop, message: "{{ cmd.order_id }}" }
- step: later
  tool: { kind: noop, message: "{{ cmd.order_id }}" }
"#,
        );
        assert_eq!(
            quoted(&got),
            vec![pair("workflow[2].tool.message", "cmd.order_id")],
            "{got:#?}"
        );
    }

    /// A pipeline task's label, `input:` keys and `set:` roots bind in that
    /// step's tool only.
    #[test]
    fn pipeline_task_bindings_are_local_to_the_step() {
        let got = findings(
            r#"
- step: cmd
  tool: { kind: shell, command: echo hi }
- step: piped
  tool:
    - name: a
      kind: noop
      input: { q: 1 }
      set: { cmd.x: 1 }
    - name: b
      kind: noop
      message: "{{ cmd.order_id }}"
- step: later
  tool: { kind: noop, message: "{{ cmd.order_id }}" }
"#,
        );
        assert_eq!(
            quoted(&got),
            vec![pair("workflow[2].tool.message", "cmd.order_id")],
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
        // The bracket forms stay unresolved text locally: they are the alias
        // check's "only in dotted form" finding, not a result-shape one.
        assert_eq!(
            quoted(&got),
            vec![
                pair("workflow[1].tool.old", "cmd.data.order_id"),
                pair("workflow[1].tool.old", "cmd.data.items.id"),
            ],
            "{got:#?}"
        );
        assert!(got[0].message.contains("no field `order_id`"), "{got:#?}");
        assert!(got[1].message.contains("no field `items`"), "{got:#?}");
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
}
