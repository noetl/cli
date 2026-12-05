//! Guards that mix template tokens with text (review r10 #2).
//!
//! The server renders a `when:` that contains `{{ }}` as one template and
//! checks the rendered TEXT for truthiness (orchestrate-core
//! `TemplateRenderer::evaluate_condition`), so in `{{ x }} == 'y'` the `== 'y'`
//! is text and the guard is true whenever `x` renders anything.  The local
//! runtime now does the same (`noetl_executor::condition::evaluate_guard`);
//! CLI 8.0.1 evaluated the comparison instead.  Because that is almost never
//! what the author meant, and the branch taken changed, each such guard is a
//! `local_runtime` finding, refused by `--strict`.

use std::collections::{BTreeSet, HashSet};

use serde_yaml::Value;

use super::{aliases, Finding, RULE_LOCAL_RUNTIME};

/// The guard texts of a step: its own `when:` and every `when:` under its
/// `next:` or legacy `case:`, with their paths.
fn guard_leaves<'a>(step: &'a Value, base: &str) -> Vec<(String, &'a str)> {
    let mut leaves = Vec::new();
    aliases::strings(step, base, &mut leaves);
    leaves.retain(|(path, _)| {
        path == &format!("{base}.when")
            || (path.ends_with(".when")
                && [".next", ".case"]
                    .iter()
                    .any(|k| path.strip_prefix(base).is_some_and(|rest| rest.starts_with(k))))
    });
    leaves
}

/// One finding per step `when:` and per `when:` under the step's `next:` or
/// legacy `case:` whose text mixes `{{ }}` tokens with other text.
pub(super) fn mixed_guard_findings(workflow: &[Value]) -> Vec<Finding> {
    let mut out = Vec::new();
    for (i, step) in workflow.iter().enumerate() {
        let Some(map) = step.as_mapping() else { continue };
        let Some(label) = map.get(Value::from("step")).and_then(Value::as_str) else {
            continue;
        };
        let base = format!("workflow[{i}]");
        for (path, text) in guard_leaves(step, &base) {
            if !noetl_executor::condition::is_mixed_template_guard(text) {
                continue;
            }
            out.push(Finding {
                rule: RULE_LOCAL_RUNTIME,
                step: Some(label.to_string()),
                path,
                message: format!(
                    "mixed template guard `{}`: the server renders the whole text and treats it as truthy, so \
                     the text outside `{{{{ }}}}` is not evaluated (this is usually always true). Put the whole \
                     expression inside one `{{{{ }}}}`, e.g. `{{{{ x == 'y' }}}}`",
                    text.trim()
                ),
            });
        }
    }
    out
}

/// Run metadata the server's context carries (`state::build_context`) and
/// the local runtime does not bind.
const RUN_METADATA: &[&str] = &["execution_id", "catalog_id", "path", "version"];

/// Owner decision (P12c, issues/10 item 1): a guard that references a name
/// the server binds but the local runtime does not still evaluates as
/// undefined (empty, false) locally, but is one `local_runtime` finding per
/// guard, refused by `--strict`.  Classes: a bare `{{ <step> }}`, `event.*`,
/// run metadata, the whole `ctx` / `workload` object, and a path deeper than
/// the local context binds (`BIND_DEPTH` in the runner).  `keychain.*` is
/// already a finding elsewhere.
pub(super) fn unbound_guard_findings(
    workload: Option<&Value>,
    workflow: &[Value],
    step_names: &HashSet<String>,
) -> Vec<Finding> {
    let bound = locally_bound_names(workload, workflow);
    let mut out = Vec::new();
    for (i, step) in workflow.iter().enumerate() {
        let Some(map) = step.as_mapping() else { continue };
        let Some(label) = map.get(Value::from("step")).and_then(Value::as_str) else {
            continue;
        };
        for (path, text) in guard_leaves(step, &format!("workflow[{i}]")) {
            let mut names: Vec<String> = Vec::new();
            for expr in aliases::expressions(text) {
                for reference in aliases::identifiers(expr) {
                    if server_only(&reference, &bound, step_names) && !names.contains(&reference) {
                        names.push(reference);
                    }
                }
            }
            if names.is_empty() {
                continue;
            }
            let list = names.iter().map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", ");
            out.push(Finding {
                rule: RULE_LOCAL_RUNTIME,
                step: Some(label.to_string()),
                path,
                message: format!(
                    "guard references {list}, which the server binds but the local runtime does not; it \
                     evaluates as empty (false) locally"
                ),
            });
        }
    }
    out
}

/// Whether `reference` (a dotted path) is bound on the server but not by the
/// local runtime.
fn server_only(reference: &str, bound: &BTreeSet<String>, step_names: &HashSet<String>) -> bool {
    let segs: Vec<&str> = reference.split('.').collect();
    let head = segs[0];
    if head == "keychain" {
        return false; // reported by the keychain finding
    }
    let locally_bound = bound.contains(head);
    if !locally_bound {
        if segs.len() == 1 && (step_names.contains(head) || head == "ctx" || head == "workload") {
            return true;
        }
        if head == "event" || RUN_METADATA.contains(&head) {
            return true;
        }
    }
    // The runner binds a value's fields down to `BIND_DEPTH` (4) levels below
    // the key that holds it: `<key>` and `<step>.<field>` hold a value, and
    // `workload.<key>`, `ctx.<key>`, `iter.<key>`, `output.data` are keys too,
    // as are the result aliases `steps.<step>` and `<step>.data`.
    let step_alias = (head == "steps" && segs.len() > 1 && step_names.contains(segs[1]))
        || (step_names.contains(head) && segs.get(1) == Some(&"data"));
    let rooted_deeper =
        matches!(head, "workload" | "ctx" | "iter") || (head == "output" && segs.get(1) == Some(&"data")) || step_alias;
    let known = locally_bound || step_names.contains(head) || rooted_deeper || head == "output";
    let max = if rooted_deeper { 6 } else { 5 };
    known && segs.len() > max
}

/// Top-level names the local runtime binds from the document: workload keys,
/// `set` / arc `args` keys (scope prefix stripped), loop iterators, pipeline
/// task labels, and the loop / arc built-ins.
fn locally_bound_names(workload: Option<&Value>, workflow: &[Value]) -> BTreeSet<String> {
    let mut out: BTreeSet<String> = ["output", "result", "_index", "_total", "iter", "vars", "args", "input"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    if let Some(Value::Mapping(m)) = workload {
        out.extend(m.keys().filter_map(Value::as_str).map(str::to_string));
    }
    fn walk(v: &Value, out: &mut BTreeSet<String>) {
        match v {
            Value::Mapping(m) => {
                for (k, child) in m {
                    match (k.as_str(), child) {
                        (Some("set" | "args"), Value::Mapping(keys)) => {
                            for key in keys.keys().filter_map(Value::as_str) {
                                let bare = match key.split_once('.') {
                                    Some(("ctx" | "iter" | "step", rest)) => rest,
                                    _ => key,
                                };
                                out.insert(bare.split('.').next().unwrap_or(bare).to_string());
                            }
                        }
                        (Some("loop"), Value::Mapping(lp)) => {
                            if let Some(it) = lp.get(Value::from("iterator")).and_then(Value::as_str) {
                                out.insert(it.to_string());
                            }
                        }
                        (Some("tool"), Value::Sequence(tasks)) => {
                            for task in tasks {
                                let Some(t) = task.as_mapping() else { continue };
                                match t.get(Value::from("name")).and_then(Value::as_str) {
                                    Some(n) => {
                                        out.insert(n.to_string());
                                    }
                                    None if t.len() == 1 => {
                                        out.extend(t.keys().filter_map(Value::as_str).map(str::to_string));
                                    }
                                    None => {}
                                }
                            }
                        }
                        _ => {}
                    }
                    walk(child, out);
                }
            }
            Value::Sequence(items) => items.iter().for_each(|i| walk(i, out)),
            Value::Tagged(t) => walk(&t.value, out),
            _ => {}
        }
    }
    for step in workflow {
        walk(step, &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unbound(workload: &str, yaml: &str) -> Vec<(String, String, String)> {
        let workload: Value = serde_yaml::from_str(workload).unwrap();
        let steps: Vec<Value> = serde_yaml::from_str(yaml).unwrap();
        let names: HashSet<String> = steps
            .iter()
            .filter_map(|s| s.get("step").and_then(Value::as_str).map(str::to_string))
            .collect();
        unbound_guard_findings(Some(&workload), &steps, &names)
            .into_iter()
            .map(|f| (f.step.unwrap(), f.path, f.message))
            .collect()
    }

    #[test]
    fn server_only_names_in_guards_are_findings() {
        let got = unbound(
            "{flag: true, cfg: {a: {b: {c: {d: {e: 1}}}}}, path: p}",
            r#"
- step: start
  when: "{{ fetch }}"
  next:
    - step: fetch
      when: "{{ event.name == 'loop.done' }}"
    - step: fetch
      when: "{{ execution_id }} and {{ catalog_id }}"
    - step: fetch
      when: "{{ not version }}"
    - step: fetch
      when: "{{ ctx }}"
    - step: fetch
      when: "{{ workload or flag }}"
    - step: fetch
      when: "{{ cfg.a.b.c.d.e }}"
- step: fetch
  case:
    - when: "{{ fetch.x.a.b.c.d }}"
      then: [{step: start}]
"#,
        );
        let want = [
            ("start", "workflow[0].when", "`fetch`"),
            ("start", "workflow[0].next[0].when", "`event.name`"),
            ("start", "workflow[0].next[1].when", "`execution_id`, `catalog_id`"),
            ("start", "workflow[0].next[2].when", "`version`"),
            ("start", "workflow[0].next[3].when", "`ctx`"),
            ("start", "workflow[0].next[4].when", "`workload`"),
            ("start", "workflow[0].next[5].when", "`cfg.a.b.c.d.e`"),
            ("fetch", "workflow[1].case[0].when", "`fetch.x.a.b.c.d`"),
        ];
        assert_eq!(got.len(), want.len(), "{got:#?}");
        for ((step, path, msg), (ws, wp, wn)) in got.iter().zip(want) {
            assert_eq!((step.as_str(), path.as_str()), (ws, wp));
            assert_eq!(
                msg,
                &format!(
                    "guard references {wn}, which the server binds but the local runtime does not; it evaluates \
                     as empty (false) locally"
                )
            );
        }
    }

    #[test]
    fn locally_bound_names_are_quiet() {
        let got = unbound(
            "{flag: true, cfg: {a: 1}, path: p, event: e}",
            r#"
- step: start
  when: "{{ flag and cfg.a.b.c.d and workload.cfg.a.b.c.d and ctx.flag and path and event.name }}"
  set: {ctx.seen: 1}
  loop: {in: "{{ workload.items }}", iterator: row}
  next:
    - step: b
      when: "{{ seen and row.id and iter.row.id and _index and output.data.a.b.c.d and start.status }}"
      args: {fetch_id: 1}
    - step: b
      when: "{{ fetch_id and b.result and steps.b.status and b.data and keychain.k.v and 'execution_id' }}"
    - step: b
      when: "plain {{ no_such_name }}"
- step: b
  tool: [{name: t1, kind: noop}]
  when: "{{ t1.status }}"
"#,
        );
        assert!(got.is_empty(), "{got:#?}");
    }

    /// The result aliases `steps.<step>` and `<step>.data` are bound locally,
    /// as deep as `<step>.<field>`; only a path deeper than that is reported.
    #[test]
    fn result_aliases_are_bound_down_to_the_field_depth() {
        let got = unbound(
            "{}",
            r#"
- step: b
  when: "{{ steps.b.x.a.b.c and b.data.x.a.b.c and steps.b and b.data }}"
  next:
    - step: b
      when: "{{ steps.b.x.a.b.c.d }}"
    - step: b
      when: "{{ b.data.x.a.b.c.d }}"
"#,
        );
        let paths: Vec<(&str, &str)> = got.iter().map(|(_, p, m)| (p.as_str(), m.as_str())).collect();
        assert_eq!(paths.len(), 2, "{got:#?}");
        assert_eq!(paths[0].0, "workflow[0].next[0].when");
        assert!(paths[0].1.contains("`steps.b.x.a.b.c.d`"), "{got:#?}");
        assert_eq!(paths[1].0, "workflow[0].next[1].when");
        assert!(paths[1].1.contains("`b.data.x.a.b.c.d`"), "{got:#?}");
    }

    fn findings(yaml: &str) -> Vec<(String, String)> {
        let steps: Vec<Value> = serde_yaml::from_str(yaml).unwrap();
        mixed_guard_findings(&steps)
            .into_iter()
            .map(|f| (f.step.unwrap(), f.path))
            .collect()
    }

    #[test]
    fn reports_each_mixed_guard_once_and_nothing_else() {
        let got = findings(
            r#"
- step: start
  when: "{{ a }} == 'x'"
  tool: {kind: shell, command: "echo {{ a }} == x", spec: {policy: {rules: [{when: "{{ a }} == 1"}]}}}
  next:
    arcs:
      - {step: b, when: "{{ a }} == 'y'"}
      - {step: c, when: "{{ a == 'y' }}"}
- step: b
  case:
    - when: "{{ x }} and {{ y }}"
      then: [{step: c}]
  next: [{step: c, when: "x == 'y'"}, {step: c, when: "  {{ ok }}  "}]
- step: c
"#,
        );
        assert_eq!(
            got,
            vec![
                ("start".to_string(), "workflow[0].when".to_string()),
                ("start".to_string(), "workflow[0].next.arcs[0].when".to_string()),
                ("b".to_string(), "workflow[1].case[0].when".to_string()),
            ]
        );
    }
}
