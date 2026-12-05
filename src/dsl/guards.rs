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

use std::collections::{BTreeSet, HashMap, HashSet};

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
/// the local runtime has no value for: a local run has no snowflake
/// execution id, no catalog entry and no catalog version.  (`path` is the
/// playbook's `metadata.path`, bound in a guard when the playbook has one.)
const RUN_METADATA: &[&str] = &["execution_id", "catalog_id", "version"];

/// Owner decision (P12c, issues/10 item 1): a guard that references a name
/// the server binds but the local runtime does not still evaluates as
/// undefined (empty, false) locally, but is one `local_runtime` finding per
/// guard, refused by `--strict`.
///
/// noetl/cli#132: a guard now sees what the server's guard context binds
/// (the runner's `ExecutionContext::guard_variables`): a bare `{{ <step> }}`,
/// `event` on a loop step's `next:` arcs, `path` (`metadata.path`), the whole
/// `ctx` / `workload`, and a path at any depth, including under the
/// `<step>.data` alias.  What is left: `execution_id`, `catalog_id`,
/// `version`, `path` without `metadata.path`, and `event` anywhere but a loop
/// step's `next:`.  `steps.*` (the result envelope), a bracket-form
/// `<step>['data']`, and `keychain.*` are findings elsewhere.  Dotted
/// `<step>.data` is bound.
///
/// Review r5: the run metadata names (and `path` without `metadata.path`)
/// are findings even when a workload / `set` key has the same name, because
/// the server's metadata wins; and a field read through the whole `ctx` /
/// `workload` namespace that is not a workload key is a second finding.
///
/// Review r7 #2: except where the name is bound locally with the server's
/// own precedence: `path` from a workload key when the playbook has no
/// `metadata.path`, and any of these names written right before the guard,
/// which wins over the run metadata in both runtimes (the runner's
/// `ExecutionContext::immediate`): the step's own `set:` on its `next:` arcs
/// when it has no `when:` (a skipped step applies no `set:`), and the target
/// `args` / arc `set:` on a step's `when:` when every transition into it
/// writes the name ([`transition_bound`]).
///
/// Review r7 #1: a field read through `ctx` / `workload` is a finding even on
/// the arcs of a step so named: a skipped step follows them without having
/// completed, so its result may not have replaced the namespace.
///
/// The transition exemption holds only when the step is entered through a
/// transition; `noetl run --target <step>` enters any step directly.  So for
/// each step whose `when:` findings the exemption changed, the findings it
/// has when entered directly are returned too ([`DirectEntry`]), for
/// [`super::LocalPlaybook::enter_at`] (review r1 #1 on noetl/cli#140).
pub(super) fn unbound_guard_findings(
    workload: Option<&Value>,
    workflow: &[Value],
    step_names: &HashSet<String>,
    has_metadata_path: bool,
    entered_directly: &[&str],
    has_cases: bool,
) -> (Vec<Finding>, HashMap<String, DirectEntry>) {
    let bound = locally_bound_names(workload, workflow);
    let workload_keys: BTreeSet<String> = match workload {
        Some(Value::Mapping(m)) => m.keys().filter_map(Value::as_str).map(str::to_string).collect(),
        _ => BTreeSet::new(),
    };
    let incoming = transition_bound(workflow, entered_directly, has_cases);
    let none = BTreeSet::new();
    let mut out = Vec::new();
    let mut direct_entry = HashMap::new();
    for (i, step) in workflow.iter().enumerate() {
        let Some(map) = step.as_mapping() else { continue };
        let Some(label) = map.get(Value::from("step")).and_then(Value::as_str) else {
            continue;
        };
        let base = format!("workflow[{i}]");
        let is_loop = map.contains_key(Value::from("loop"));
        // The step's own `set:`, applied before its `next:` guards whenever
        // it ran; a step with a `when:` may be skipped instead.  `when: null`
        // is no guard (it parses to none): that step always runs.
        let own_set = match (map.get(Value::from("when")), map.get(Value::from("set"))) {
            (None | Some(Value::Null), Some(set)) => root_keys(set, true),
            _ => BTreeSet::new(),
        };
        for (path, text) in guard_leaves(step, &base) {
            let on_next = path.starts_with(&format!("{base}.next"));
            let on_when = path == format!("{base}.when");
            let immediate = if on_next {
                &own_set
            } else if on_when {
                incoming.get(label).unwrap_or(&none)
            } else {
                &none
            };
            let scope = GuardScope {
                loop_arc: is_loop && on_next,
                path_bound: has_metadata_path || workload_keys.contains("path"),
                immediate,
            };
            let ctx = LeafContext {
                label,
                bound: &bound,
                step_names,
                workload_keys: &workload_keys,
            };
            let found = leaf_findings(&ctx, &path, text, scope);
            if on_when && !immediate.is_empty() {
                let direct = leaf_findings(
                    &ctx,
                    &path,
                    text,
                    GuardScope {
                        immediate: &none,
                        ..scope
                    },
                );
                if direct != found {
                    direct_entry.insert(
                        label.to_string(),
                        DirectEntry {
                            exempt: found.clone(),
                            direct,
                        },
                    );
                }
            }
            out.extend(found);
        }
    }
    (out, direct_entry)
}

/// A step's `when:` findings with the transition exemption (`exempt`, among
/// the loader findings) and without it (`direct`), for a run entering the
/// step directly (`--target`).
#[derive(Debug, Clone)]
pub(crate) struct DirectEntry {
    pub(crate) exempt: Vec<Finding>,
    pub(crate) direct: Vec<Finding>,
}

/// What a guard's findings are checked against.
struct LeafContext<'a> {
    label: &'a str,
    bound: &'a BTreeSet<String>,
    step_names: &'a HashSet<String>,
    workload_keys: &'a BTreeSet<String>,
}

/// The findings of one guard text at `path`.
fn leaf_findings(ctx: &LeafContext, path: &str, text: &str, scope: GuardScope) -> Vec<Finding> {
    let mut out = Vec::new();
    let mut names: Vec<String> = Vec::new();
    let mut fields: Vec<String> = Vec::new();
    for expr in aliases::expressions(text) {
        for reference in aliases::identifiers(expr) {
            if whole_namespace_field(&reference, ctx.workload_keys) {
                if !fields.contains(&reference) {
                    fields.push(reference);
                }
            } else if server_only(&reference, ctx.bound, ctx.step_names, scope) && !names.contains(&reference) {
                names.push(reference);
            }
        }
    }
    let list = |names: &[String]| names.iter().map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", ");
    if !names.is_empty() {
        let shadowed: Vec<String> = names
            .iter()
            .filter(|n| ctx.bound.contains(n.split('.').next().unwrap_or(n)))
            .cloned()
            .collect();
        let mut message = format!(
            "guard references {}, which the server binds but the local runtime does not; it evaluates as empty \
             (false) locally",
            list(&names)
        );
        if !shadowed.is_empty() {
            message.push_str(&format!(
                ", except {}: a workload / `set` key of that name binds it locally, but the server's run metadata \
                 outranks that key",
                list(&shadowed)
            ));
        }
        out.push(Finding {
            rule: RULE_LOCAL_RUNTIME,
            step: Some(ctx.label.to_string()),
            path: path.to_string(),
            message,
        });
    }
    if !fields.is_empty() {
        out.push(Finding {
            rule: RULE_LOCAL_RUNTIME,
            step: Some(ctx.label.to_string()),
            path: path.to_string(),
            message: format!(
                "guard reads {} through the whole `ctx` / `workload` namespace; the server resolves it from its \
                 whole execution context, which the local runtime does not build, so the value may differ locally \
                 (only workload keys match)",
                list(&fields)
            ),
        });
    }
    out
}

/// Where a guard sits, for the names the server binds only there.
#[derive(Clone, Copy)]
struct GuardScope<'a> {
    /// Under a loop step's `next:` (`event.name == "loop.done"`).
    loop_arc: bool,
    /// `path` is bound with the server's value: the playbook has
    /// `metadata.path`, or, without it, a workload key `path`.
    path_bound: bool,
    /// The names written right before this guard (the step's own `set:` on
    /// its `next:`, the target `args` / arc `set:` on its `when:`): they win
    /// over the run metadata in both runtimes.
    immediate: &'a BTreeSet<String>,
}

/// Whether `reference` (a dotted path) is bound on the server but not by the
/// local runtime.
fn server_only(reference: &str, bound: &BTreeSet<String>, step_names: &HashSet<String>, scope: GuardScope) -> bool {
    let head = reference.split('.').next().unwrap_or(reference);
    if head == "keychain" {
        return false; // reported by the keychain finding
    }
    // The server's `steps.<name>` envelope is the alias finding's (noetl/cli#131).
    if !step_names.contains("steps") && aliases::is_namespace(reference) {
        return false;
    }
    if scope.immediate.contains(head) {
        return false; // written right before the guard: it wins on both sides
    }
    // The server's run metadata outranks a workload / `set` key of the same
    // name, so a local binding of that name would diverge (review r5 #1).
    if RUN_METADATA.contains(&head) || (head == "path" && !scope.path_bound) {
        return true;
    }
    if bound.contains(head) {
        return false;
    }
    head == "event" && !scope.loop_arc
}

/// Whether `reference` reads a field through the whole `ctx` / `workload`
/// namespace (`ctx.execution_id`, `ctx.steps`, `workload.<set var>`) that is
/// not a workload key: the server resolves it from its whole execution
/// context, which the local runtime does not build (review r5 #2).  A bare
/// `{{ ctx }}` / `{{ workload }}` is not.  A step named `ctx` / `workload`
/// does not change that, even on its own arcs (review r7 #1).
fn whole_namespace_field(reference: &str, workload_keys: &BTreeSet<String>) -> bool {
    let mut parts = reference.split('.');
    let (Some(head), Some(field)) = (parts.next(), parts.next()) else {
        return false;
    };
    matches!(head, "ctx" | "workload") && !workload_keys.contains(field)
}

/// The top-level names a `set:` (`strip`: scope prefix `ctx.` / `iter.` /
/// `step.` removed, as the runner's `apply_set` does) or `args:` mapping
/// writes whole.  A dotted key writes a path below its root, not the root.
fn root_keys(map: &Value, strip: bool) -> BTreeSet<String> {
    let Some(map) = map.as_mapping() else {
        return BTreeSet::new();
    };
    map.keys()
        .filter_map(Value::as_str)
        .map(|key| match key.split_once('.') {
            Some(("ctx" | "iter" | "step", rest)) if strip => rest,
            _ => key,
        })
        .filter(|key| !key.contains('.'))
        .map(str::to_string)
        .collect()
}

/// One transition of a `next:`: its target and the names it writes before
/// the target's `when:` (target `args` keys, arc `set:` keys), as the
/// runner's `apply_transition` does.  `None` for a shape not read here.
fn arcs_of(next: &Value) -> Option<Vec<(String, BTreeSet<String>)>> {
    let named = |item: &Value, key: &str, strip: bool| -> Option<(String, BTreeSet<String>)> {
        let target = item.get("step")?.as_str()?.to_string();
        let names = item.get(key).map(|v| root_keys(v, strip)).unwrap_or_default();
        Some((target, names))
    };
    match next {
        Value::String(s) => Some(vec![(s.clone(), BTreeSet::new())]),
        // `next: [a, {step, when, args}]`.
        Value::Sequence(items) => items
            .iter()
            .map(|item| match item {
                Value::String(s) => Some((s.clone(), BTreeSet::new())),
                Value::Mapping(_) => named(item, "args", false),
                _ => None,
            })
            .collect(),
        // `next: {spec, arcs: [{step, when, set}]}`.
        Value::Mapping(m) => m
            .get(Value::from("arcs"))?
            .as_sequence()?
            .iter()
            .map(|arc| named(arc, "set", true))
            .collect(),
        _ => None,
    }
}

/// For each step, the names EVERY transition into it writes before its
/// `when:` is evaluated, intersected over its incoming arcs ([`arcs_of`]).
/// A step entered without a transition (`entered_directly`: the entry step,
/// `final_step`) gets none.  Nothing at all when the workflow has a `case:`
/// (its routes are not in `workflow`) or a `next:` of a shape not read here.
fn transition_bound(
    workflow: &[Value],
    entered_directly: &[&str],
    has_cases: bool,
) -> HashMap<String, BTreeSet<String>> {
    let mut out: HashMap<String, BTreeSet<String>> = HashMap::new();
    if has_cases {
        return out;
    }
    let mut arcs: Vec<(String, BTreeSet<String>)> = Vec::new();
    for step in workflow {
        let Some(next) = step.get("next") else { continue };
        match arcs_of(next) {
            Some(found) => arcs.extend(found),
            None => return out,
        }
    }
    for (target, names) in arcs {
        out.entry(target)
            .and_modify(|all| all.retain(|n| names.contains(n)))
            .or_insert(names);
    }
    for name in entered_directly {
        out.remove(*name);
    }
    out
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

    fn unbound_with(workload: &str, yaml: &str, has_metadata_path: bool) -> Vec<(String, String, String)> {
        let workload: Value = serde_yaml::from_str(workload).unwrap();
        let steps: Vec<Value> = serde_yaml::from_str(yaml).unwrap();
        let names: HashSet<String> = steps
            .iter()
            .filter_map(|s| s.get("step").and_then(Value::as_str).map(str::to_string))
            .collect();
        unbound_guard_findings(Some(&workload), &steps, &names, has_metadata_path, &["start"], false)
            .0
            .into_iter()
            .map(|f| (f.step.unwrap(), f.path, f.message))
            .collect()
    }

    fn unbound(workload: &str, yaml: &str) -> Vec<(String, String, String)> {
        unbound_with(workload, yaml, true)
    }

    /// noetl/cli#132: what is still unbound locally: run metadata with no
    /// local value, `path` without `metadata.path`, and `event` outside a
    /// loop step's `next:`.
    #[test]
    fn server_only_names_in_guards_are_findings() {
        let yaml = r#"
- step: start
  when: "{{ event.name == 'loop.done' }}"
  next:
    - step: fetch
      when: "{{ event.name == 'loop.done' }}"
    - step: fetch
      when: "{{ execution_id }} and {{ catalog_id }}"
    - step: fetch
      when: "{{ not version }}"
    - step: fetch
      when: "{{ path }}"
- step: fetch
  loop: {in: "{{ workload.items }}", iterator: row}
  when: "{{ event }}"
  case:
    - when: "{{ event.name }}"
      then: [{step: start}]
"#;
        let got = unbound_with("{flag: true}", yaml, false);
        let want = [
            ("start", "workflow[0].when", "`event.name`"),
            ("start", "workflow[0].next[0].when", "`event.name`"),
            ("start", "workflow[0].next[1].when", "`execution_id`, `catalog_id`"),
            ("start", "workflow[0].next[2].when", "`version`"),
            ("start", "workflow[0].next[3].when", "`path`"),
            ("fetch", "workflow[1].when", "`event`"),
            ("fetch", "workflow[1].case[0].when", "`event.name`"),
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
        // With `metadata.path`, `path` is bound.
        let got = unbound_with("{flag: true}", yaml, true);
        assert_eq!(got.len(), want.len() - 1, "{got:#?}");
        assert!(!got.iter().any(|(_, p, _)| p == "workflow[0].next[3].when"), "{got:#?}");
    }

    /// noetl/cli#132: names a guard now resolves like the server are quiet.
    #[test]
    fn names_bound_at_guard_time_are_quiet() {
        let got = unbound(
            "{cfg: {a: {b: {c: {d: {e: 1}}}}}, rows: [{a: {b: {c: {d: {e: 1}}}}}]}",
            r#"
- step: start
  when: "{{ fetch and path }}"
  next:
    - step: fetch
      when: "{{ ctx }}"
    - step: fetch
      when: "{{ workload or not workload }}"
    - step: fetch
      when: "{{ cfg.a.b.c.d.e and workload.cfg.a.b.c.d.e and ctx.cfg.a.b.c.d.e }}"
    - step: fetch
      when: "{{ rows.0.a.b.c.d.e and workload.rows.0.a.b.c.d.e }}"
- step: fetch
  loop: {in: "{{ workload.items }}", iterator: row}
  next:
    arcs:
      - {step: start, when: "{{ event.name == 'loop.done' and fetch.x.a.b.c.d.e }}"}
      - {step: start, when: "{{ event }}"}
"#,
        );
        assert!(got.is_empty(), "{got:#?}");
    }

    /// Review r5 #1: a workload / durable `set` key named like run metadata
    /// does not silence the finding (the server's metadata wins); `path`
    /// likewise without `metadata.path` and without a workload key `path`.
    #[test]
    fn run_metadata_warns_despite_a_same_named_key() {
        let yaml = r#"
- step: start
  set: {catalog_id: 1, ctx.version: 2, path: s}
  next: [b]
- step: b
  next:
    - step: b
      when: "{{ execution_id and catalog_id and version and path }}"
"#;
        for has_metadata_path in [false, true] {
            let got = unbound_with("{execution_id: 1}", yaml, has_metadata_path);
            assert_eq!(got.len(), 1, "{got:#?}");
            let want = if has_metadata_path {
                "`execution_id`, `catalog_id`, `version`, which"
            } else {
                "`execution_id`, `catalog_id`, `version`, `path`, which"
            };
            assert!(got[0].2.contains(want), "{got:#?}");
        }
    }

    /// Review r7 #2: no finding where the name is bound locally with the
    /// server's precedence: `path` from a workload key without
    /// `metadata.path`; a name the step's own `set:` writes, on its `next:`
    /// (when it has no `when:`, so it cannot be skipped); a name every
    /// transition into a step writes (target `args`, arc `set:`), on its
    /// `when:`.  Anywhere else the finding stays.
    #[test]
    fn metadata_names_written_right_before_the_guard_are_quiet() {
        let quiet = [
            // `path` from a workload key, without `metadata.path`.
            (
                "{path: p}",
                "- step: start\n  next: [{step: b, when: \"{{ path }}\"}]\n- step: b\n",
            ),
            // The step's own `set:` (scope prefix stripped) on its `next:`.
            (
                "{}",
                "- step: start\n  set: {ctx.execution_id: x, catalog_id: 1, step.version: 2}\n  next:\n    \
                 - {step: b, when: \"{{ execution_id and catalog_id and version }}\"}\n- step: b\n",
            ),
            // `when: null` is no guard: the step always runs and applies its `set:`.
            (
                "{}",
                "- step: start\n  next: [s]\n- step: s\n  when: null\n  set: {execution_id: x}\n  next: [{step: b, \
                 when: \"{{ execution_id }}\"}]\n- step: b\n",
            ),
            // Target `args` on every transition into `b`.
            (
                "{}",
                "- step: start\n  next: [{step: a, args: {catalog_id: 1}}, {step: b, args: {catalog_id: 2, \
                 version: 1}}]\n- step: a\n  next: [{step: b, args: {catalog_id: 3}}]\n- step: b\n  when: \"{{ \
                 catalog_id }}\"\n",
            ),
            // Arc `set:` on every transition into `b`.
            (
                "{}",
                "- step: start\n  next:\n    arcs:\n      - {step: b, set: {ctx.version: 1}}\n- step: b\n  when: \
                 \"{{ version }}\"\n",
            ),
        ];
        for (workload, yaml) in quiet {
            let got = unbound_with(workload, yaml, false);
            assert!(got.is_empty(), "{yaml}: {got:#?}");
        }
        let flagged = [
            // `path` with neither `metadata.path` nor a workload key.
            (
                "{}",
                "- step: start\n  next: [{step: b, when: \"{{ path }}\"}]\n- step: b\n",
                "`path`",
            ),
            // A step with a `when:` may be skipped: its `set:` is not applied.
            (
                "{}",
                "- step: start\n  next: [s]\n- step: s\n  when: \"{{ true }}\"\n  set: {execution_id: x}\n  next: \
                 [{step: b, when: \"{{ execution_id }}\"}]\n- step: b\n",
                "`execution_id`",
            ),
            // A dotted `set:` key writes below the root, not the root.
            (
                "{}",
                "- step: start\n  set: {version.k: 1}\n  next: [{step: b, when: \"{{ version }}\"}]\n- step: b\n",
                "`version`",
            ),
            // One transition into `b` (from `a`) does not write it.
            (
                "{}",
                "- step: start\n  next: [{step: a}, {step: b, args: {catalog_id: 2}}]\n- step: a\n  next: [b]\n\
                 - step: b\n  when: \"{{ catalog_id }}\"\n",
                "`catalog_id`",
            ),
            // `start` is entered without a transition.
            (
                "{}",
                "- step: start\n  when: \"{{ version }}\"\n  next: [b]\n- step: b\n  next: [{step: start, args: \
                 {version: 1}}]\n",
                "`version`",
            ),
            // Target `args` hold only for the target's `when:`, not its arcs.
            (
                "{}",
                "- step: start\n  next: [{step: b, args: {version: 1}}]\n- step: b\n  next: [{step: c, when: \"{{ \
                 version }}\"}]\n- step: c\n",
                "`version`",
            ),
        ];
        for (workload, yaml, want) in flagged {
            let got = unbound_with(workload, yaml, false);
            assert_eq!(got.len(), 1, "{yaml}: {got:#?}");
            assert!(
                got[0].2.starts_with(&format!("guard references {want}, which")),
                "{yaml}: {got:#?}"
            );
        }
        // A `case:` routes outside `next:`: no transition exemption at all.
        let steps: Vec<Value> = serde_yaml::from_str(
            "- step: start\n  next: [{step: b, args: {version: 1}}]\n- step: b\n  when: \"{{ version }}\"\n",
        )
        .unwrap();
        let names: HashSet<String> = ["start", "b"].iter().map(|s| s.to_string()).collect();
        let (got, direct) = unbound_guard_findings(None, &steps, &names, true, &["start"], true);
        assert!(direct.is_empty(), "{direct:#?}");
        assert_eq!(got.len(), 1, "{got:#?}");
        // Without a `case:` the exemption holds for a transition entry only;
        // entered directly (`--target b`), `b`'s `when:` has the finding.
        let (got, direct) = unbound_guard_findings(None, &steps, &names, true, &["start"], false);
        assert!(got.is_empty(), "{got:#?}");
        let b = &direct["b"];
        assert!(b.exempt.is_empty(), "{b:#?}");
        assert_eq!(b.direct.len(), 1, "{b:#?}");
        assert_eq!(b.direct[0].path, "workflow[1].when");
        assert!(
            b.direct[0].message.starts_with("guard references `version`, which"),
            "{b:#?}"
        );
        assert_eq!(direct.len(), 1, "{direct:#?}");
    }

    /// Review r5 #2: a field read through the whole `ctx` / `workload` that is
    /// not a workload key is a finding; a workload key and a bare namespace
    /// are not.  Review r7 #1: on the arcs of a step named `ctx` it still is:
    /// a skipped step follows them without a result.
    #[test]
    fn whole_namespace_field_access_is_a_finding() {
        let yaml = r#"
- step: start
  set: {seen: 1}
  next:
    - step: b
      when: "{{ ctx.execution_id and ctx.steps.start.status and ctx.start.status and ctx.seen }}"
    - step: b
      when: "{{ workload.execution_id or workload.flag or ctx.flag or ctx or not workload }}"
- step: b
"#;
        let got = unbound("{flag: true}", yaml);
        assert_eq!(got.len(), 2, "{got:#?}");
        assert_eq!(got[0].1, "workflow[0].next[0].when");
        assert!(
            got[0].2.starts_with(
                "guard reads `ctx.execution_id`, `ctx.steps.start.status`, `ctx.start.status`, `ctx.seen` through \
                 the whole `ctx` / `workload` namespace"
            ),
            "{got:#?}"
        );
        assert_eq!(got[1].1, "workflow[0].next[1].when");
        assert!(
            got[1].2.starts_with("guard reads `workload.execution_id` through"),
            "{got:#?}"
        );
        for name in ["ctx", "workload"] {
            for when in ["", "  when: \"{{ flag }}\"\n"] {
                let got = unbound(
                    "{flag: true}",
                    &format!("- step: {name}\n{when}  next:\n    - {{step: b, when: \"{{{{ {name}.status }}}}\"}}\n- step: b\n"),
                );
                assert_eq!(got.len(), 1, "{name} {when}: {got:#?}");
                assert!(
                    got[0].2.starts_with(&format!("guard reads `{name}.status` through")),
                    "{got:#?}"
                );
            }
        }
    }

    /// Review r6 #1: before a step named `ctx` / `workload` has completed
    /// (a guard on an arc into it, or its own `when:`) a field read through
    /// the namespace is still a finding.
    #[test]
    fn namespace_named_step_does_not_hide_reads_before_it_completes() {
        for name in ["ctx", "workload"] {
            let yaml = format!(
                "- step: start\n  next:\n    - {{step: {name}, when: \"{{{{ {name}.execution_id }}}}\"}}\n\
                 - step: {name}\n  when: \"{{{{ {name}.status }}}}\"\n"
            );
            let got = unbound("{flag: true}", &yaml);
            assert_eq!(got.len(), 2, "{name}: {got:#?}");
            assert_eq!(got[0].1, "workflow[0].next[0].when");
            assert!(
                got[0]
                    .2
                    .starts_with(&format!("guard reads `{name}.execution_id` through")),
                "{got:#?}"
            );
            assert_eq!(got[1].1, "workflow[1].when");
            assert!(
                got[1].2.starts_with(&format!("guard reads `{name}.status` through")),
                "{got:#?}"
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

    /// `<step>.data` is bound locally (noetl/cli#131), and a guard resolves a
    /// path below the bind depth (noetl/cli#132), so neither depth is an
    /// unbound finding.  `steps.*` (the server's envelope) is the alias
    /// finding's, at any depth, not this check's.
    #[test]
    fn result_aliases_are_not_unbound_guard_findings() {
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
        assert!(got.is_empty(), "{got:#?}");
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
