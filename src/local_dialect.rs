//! Load-time dialect check for the local runtime (`noetl run --runtime local`).
//!
//! The local runtime and the server read the same playbook YAML but do not
//! accept the same dialect.  Until the two share one parser, the local
//! runtime used to drop some fields without a word: a `loop:` step ran once,
//! a step or arc `set:` did nothing, and a bare `next: name` ended the branch.
//! This module makes those differences loud.
//!
//! [`check`] walks the raw YAML (not the typed model, which drops arc `set`
//! and cannot tell a router arc from a list target) and returns one
//! [`DialectWarning`] per occurrence, naming the step.  It also reports
//! `next` shapes the server accepts but that do nothing (a router with no
//! `arcs`, unknown router/arc/list-target keys, router-arc `args` that is not
//! a map), and unknown keys inside a deprecated `case:` block (on the entry
//! and in every `then:` / `else:` route), which the local parser ignores;
//! shapes the server rejects are load-time errors in the runner instead.
//! The runner prints each
//! with the [`WARNING_PREFIX`] prefix on stderr unless `quiet` is set, and in
//! strict mode (`--strict` or `NOETL_LOCAL_STRICT=1`) refuses the playbook
//! before any step runs.

use serde_yaml::Value;
use std::fmt;

/// Stable prefix of every dialect warning line on stderr.
pub const WARNING_PREFIX: &str = "warning[dialect]:";

/// Stable prefix of the strict-mode error.
pub const ERROR_PREFIX: &str = "error[dialect]:";

/// Environment variable that turns every dialect warning into an error.
pub const STRICT_ENV: &str = "NOETL_LOCAL_STRICT";

/// When `case:` goes away (owner decision, Dec 4 2026): CLI 7.0.0 and 8.0.0
/// shipped with `case:` still working, so it and the other deprecated forms
/// are removed in 10.0.0, the next major, after at least two 9.x minor
/// releases of warnings. The removal itself is a separate owner-approved PR.
pub const CASE_REMOVAL: &str =
    "will be removed in 10.0.0 (the next major release, after at least two 9.x minor releases of warnings)";

/// The step `vars` timeline (same owner decision and wording as
/// [`CASE_REMOVAL`]): the local runtime keeps applying `vars` through the
/// 9.x deprecation window and stops in 10.0.0, after which `vars` is ignored
/// locally just as the server ignores it.
pub const VARS_TIMELINE: &str = "The local runtime still applies `vars` through the 9.x deprecation window; \
     that stops in 10.0.0 (the next major release, after at least two 9.x minor releases of warnings), after \
     which `vars` is ignored like on the server";

/// What the local runtime does differently from what the playbook says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialectIssue {
    /// `loop:` on a step: not executed locally yet, the step runs once.
    Loop,
    /// Step-level `set:`: ignored locally.
    StepSet,
    /// `set:` on a router arc (`next: {arcs: [{step, set}]}`): the server
    /// applies it, the local runtime ignores it.
    RouterArcSet { target: String },
    /// `set:` on a list-form `next` target (`next: [{step, set}]`): ignored
    /// by the local runtime and by the server alike.
    ListTargetSet { target: String },
    /// `args:` map on a router arc: applied locally, ignored by the server.
    RouterArcArgs { target: String },
    /// `args:` on a router arc that is not a map: ignored everywhere.
    RouterArcArgsNotMap { target: String },
    /// A router map (`next: {...}`) with no `arcs`: routes nowhere, here and
    /// on the server.
    RouterWithoutArcs,
    /// A key the router grammar does not define, e.g.
    /// `next.arcs[0].condition`: ignored here and by the server.
    UnknownNextKey { path: String },
    /// `case:` on a step: rejected by the server, deprecated locally.
    Case,
    /// A key a case entry or a case `then:` / `else:` route does not define,
    /// e.g. `case[0].els` or `case[0].then[1].whne`: ignored locally.
    UnknownCaseKey { path: String },
    /// Step-level `vars:`: ignored by the server, deprecated locally.
    Vars,
}

/// One dialect finding, tied to the step it was found on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialectWarning {
    /// The step's `step:` name (or `workflow[<i>]` when it has none).
    pub step: String,
    pub issue: DialectIssue,
}

impl DialectWarning {
    /// The human-readable explanation, without the step name.
    pub fn message(&self) -> String {
        match &self.issue {
            DialectIssue::Loop => "`loop` is not executed by the local runtime yet; the step runs once".to_string(),
            DialectIssue::StepSet => "step `set` is ignored by the local runtime".to_string(),
            DialectIssue::RouterArcSet { target } => {
                format!("`set` on the router arc '{target}' is ignored by the local runtime (the server applies it)")
            }
            DialectIssue::ListTargetSet { target } => format!(
                "`set` on the next list entry '{target}' is ignored by the local runtime and by the server; \
                 to set variables when a transition fires, use the router form \
                 `next: {{arcs: [{{step, when, set}}]}}`"
            ),
            DialectIssue::RouterArcArgs { target } => format!(
                "`args` on the router arc '{target}' works locally, but the server ignores args on router arcs; \
                 use set or canonical next targets"
            ),
            DialectIssue::RouterArcArgsNotMap { target } => format!(
                "`args` on the router arc '{target}' is not a map, so it is ignored by the local runtime and by \
                 the server; use `set` on the arc"
            ),
            DialectIssue::RouterWithoutArcs => "`next` is a router map with no `arcs`, so the step routes nowhere \
                                                (the server reads it the same way). For one target write \
                                                `next: <step>` or `next: [{step: <step>}]`"
                .to_string(),
            DialectIssue::UnknownNextKey { path } => {
                format!("unknown key `{path}` is ignored by the local runtime and by the server")
            }
            DialectIssue::UnknownCaseKey { path } => format!(
                "unknown key `{path}` is ignored by the local runtime (a misspelt `when` makes the route \
                 unconditional, a misspelt `else` never runs)"
            ),
            DialectIssue::Case => format!(
                "`case:` is rejected by the server and is deprecated in the local runtime; it {CASE_REMOVAL}. Use \
                 step `when:` and `next[].when:`"
            ),
            DialectIssue::Vars => format!("step `vars` is ignored by the server; use `set`. {VARS_TIMELINE}"),
        }
    }
}

impl fmt::Display for DialectWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "step '{}': {}", self.step, self.message())
    }
}

/// True when `NOETL_LOCAL_STRICT` is set to `1`, `true`, `yes` or `on`.
pub fn strict_from_env() -> bool {
    std::env::var(STRICT_ENV)
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false)
}

/// Every dialect finding in a playbook, in workflow order.
///
/// `raw` is the whole playbook document.  A document without a `workflow`
/// list yields nothing: the typed parse has already rejected it.
pub fn check(raw: &Value) -> Vec<DialectWarning> {
    let mut out = Vec::new();
    let Some(Value::Sequence(steps)) = raw.get("workflow") else {
        return out;
    };
    for (i, step) in steps.iter().enumerate() {
        let Value::Mapping(_) = step else { continue };
        let name = step
            .get("step")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("workflow[{i}]"));
        let mut push = |issue| {
            out.push(DialectWarning {
                step: name.clone(),
                issue,
            })
        };

        if present(step, "case") {
            push(DialectIssue::Case);
            if let Some(Value::Sequence(cases)) = step.get("case") {
                scan_cases(cases, &mut push);
            }
        }
        if present(step, "vars") {
            push(DialectIssue::Vars);
        }
        if present(step, "loop") {
            push(DialectIssue::Loop);
        }
        if present(step, "set") {
            push(DialectIssue::StepSet);
        }
        match step.get("next") {
            Some(Value::Sequence(targets)) => scan_targets(targets, "next", &mut push),
            Some(router @ Value::Mapping(map)) => {
                unknown_keys(map, ROUTER_KEYS, "next", &mut push);
                if let Some(Value::Mapping(spec)) = router.get("spec") {
                    unknown_keys(spec, ROUTER_SPEC_KEYS, "next.spec", &mut push);
                }
                match router.get("arcs") {
                    Some(Value::Sequence(arcs)) => {
                        for (j, arc) in arcs.iter().enumerate() {
                            let Value::Mapping(arc_map) = arc else { continue };
                            unknown_keys(arc_map, ARC_KEYS, &format!("next.arcs[{j}]"), &mut push);
                            let target = target_name(arc);
                            if present(arc, "set") {
                                push(DialectIssue::RouterArcSet { target: target.clone() });
                            }
                            match arc.get("args") {
                                None => {}
                                Some(Value::Mapping(_)) => push(DialectIssue::RouterArcArgs { target }),
                                Some(_) => push(DialectIssue::RouterArcArgsNotMap { target }),
                            }
                        }
                    }
                    None => push(DialectIssue::RouterWithoutArcs),
                    // Not a list (null included): the runner refuses it at
                    // load time, as the server does.
                    Some(_) => {}
                }
            }
            _ => {}
        }
    }
    out
}

/// List-form `next` targets, including the legacy `{when, then: [...]}` and
/// `{next: [...]}` entries, which nest further targets.
///
/// A key outside the target grammar is reported: a misspelled `when` (say
/// `whem`) would otherwise turn a guarded transition into an unconditional
/// one without a word.
fn scan_targets(targets: &[Value], path: &str, push: &mut impl FnMut(DialectIssue)) {
    for (j, t) in targets.iter().enumerate() {
        let Value::Mapping(map) = t else { continue };
        let tpath = format!("{path}[{j}]");
        // `{step, ...}` is the server's CanonicalNextTarget; entries without
        // `step` are the local-only legacy forms.
        let known: &[&str] = if present(t, "step") {
            TARGET_KEYS
        } else if present(t, "then") {
            LEGACY_THEN_KEYS
        } else {
            LEGACY_NEXT_KEYS
        };
        unknown_keys(map, known, &tpath, push);
        if present(t, "set") {
            push(DialectIssue::ListTargetSet { target: target_name(t) });
        }
        for nested in ["then", "next"] {
            if let Some(Value::Sequence(inner)) = t.get(nested) {
                scan_targets(inner, &format!("{tpath}.{nested}"), push);
            }
        }
    }
}

/// The paths (`case[1].then[0].whne`) of the unknown keys in a step's
/// `case:` list, for the shared loader ([`crate::dsl::load_local`]).
pub(crate) fn unknown_case_key_paths(cases: &[Value]) -> Vec<String> {
    let mut out = Vec::new();
    scan_cases(cases, &mut |issue| {
        if let DialectIssue::UnknownCaseKey { path } = issue {
            out.push(path);
        }
    });
    out
}

/// Unknown keys in a step's `case:` list, at every depth of `then:` and
/// `else:`.  The key sets and the route classification come from the parser
/// (`noetl_executor::playbook::CASE_*_KEYS`, `case_route_keys`), so this
/// reports exactly the keys the parser ignores.  Shapes the parser refuses
/// (a scalar route, a route with none of `step` / `then` / `next`) never
/// reach here: the playbook failed to load.
fn scan_cases(cases: &[Value], push: &mut impl FnMut(DialectIssue)) {
    use noetl_executor::playbook::{CASE_ENTRY_KEYS, CASE_THEN_MAP_KEYS};

    let unknown = |map: &serde_yaml::Mapping, known: &[&str], path: &str, push: &mut dyn FnMut(DialectIssue)| {
        for k in unknown_key_names(map, known) {
            push(DialectIssue::UnknownCaseKey {
                path: format!("{path}.{k}"),
            });
        }
    };

    fn routes(list: &Value, path: &str, push: &mut dyn FnMut(DialectIssue)) {
        if let Value::Sequence(items) = list {
            for (i, item) in items.iter().enumerate() {
                route(item, &format!("{path}[{i}]"), push);
            }
        }
    }

    fn route(item: &Value, path: &str, push: &mut dyn FnMut(DialectIssue)) {
        let Value::Mapping(map) = item else { return };
        let Some(known) = noetl_executor::playbook::case_route_keys(map) else {
            return;
        };
        for k in unknown_key_names(map, known) {
            push(DialectIssue::UnknownCaseKey {
                path: format!("{path}.{k}"),
            });
        }
        // Only the nested list the parser reads for this kind of route.
        for nested in ["then", "next"] {
            if known.contains(&nested) {
                if let Some(inner) = item.get(nested) {
                    routes(inner, &format!("{path}.{nested}"), push);
                }
            }
        }
    }

    for (i, case) in cases.iter().enumerate() {
        let Value::Mapping(map) = case else { continue };
        let at = format!("case[{i}]");
        unknown(map, CASE_ENTRY_KEYS, &at, push);
        match case.get("then") {
            Some(list @ Value::Sequence(_)) => routes(list, &format!("{at}.then"), push),
            Some(Value::Mapping(then_map)) => {
                unknown(then_map, CASE_THEN_MAP_KEYS, &format!("{at}.then"), push);
                match then_map.get(Value::from("next")) {
                    Some(list @ Value::Sequence(_)) => routes(list, &format!("{at}.then.next"), push),
                    Some(one @ Value::Mapping(_)) => route(one, &format!("{at}.then.next"), push),
                    _ => {}
                }
            }
            _ => {}
        }
        if let Some(list) = case.get("else") {
            routes(list, &format!("{at}.else"), push);
        }
    }
}

fn target_name(v: &Value) -> String {
    v.get("step")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| "<unnamed>".to_string())
}

/// Keys of the router map, its `spec`, and a router arc, as the server's
/// grammar defines them (orchestrate-core `ROUTER_KEYS`, `ROUTER_SPEC_KEYS`,
/// `ARC_KEYS`).  `args` on an arc is reported on its own.
const ROUTER_KEYS: &[&str] = &["spec", "arcs"];
const ROUTER_SPEC_KEYS: &[&str] = &["mode"];
const ARC_KEYS: &[&str] = &["step", "when", "set", "args"];
/// A list-form target (orchestrate-core `TARGET_KEYS`, `CanonicalNextTarget`).
/// `set` is reported on its own.
const TARGET_KEYS: &[&str] = &["step", "when", "args", "set"];
/// Local-only legacy list entries `{when, then: [...]}` and `{next: [...]}`.
const LEGACY_THEN_KEYS: &[&str] = &["when", "then"];
const LEGACY_NEXT_KEYS: &[&str] = &["next"];

fn unknown_keys(map: &serde_yaml::Mapping, known: &[&str], path: &str, push: &mut impl FnMut(DialectIssue)) {
    for k in unknown_key_names(map, known) {
        push(DialectIssue::UnknownNextKey {
            path: format!("{path}.{k}"),
        });
    }
}

/// The keys of `map` not in `known`, in document order.  A non-string key is
/// never known (the parser drops it) and is rendered as one-line YAML flow
/// (`42`, `true`, `[extension, key]`), so the warning stays on one line.
fn unknown_key_names(map: &serde_yaml::Mapping, known: &[&str]) -> Vec<String> {
    map.keys()
        .filter_map(|key| match key.as_str() {
            Some(s) => (!known.contains(&s)).then(|| s.to_string()),
            None => Some(flow(key)),
        })
        .collect()
}

/// One-line YAML flow rendering of a (key) value.
pub(crate) fn flow(v: &Value) -> String {
    match v {
        Value::Sequence(items) => format!("[{}]", items.iter().map(flow).collect::<Vec<_>>().join(", ")),
        Value::Mapping(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(k, v)| format!("{}: {}", flow(k), flow(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Tagged(t) => format!("{} {}", t.tag, flow(&t.value)),
        scalar => serde_yaml::to_string(scalar)
            .map(|s| s.trim().replace('\n', " "))
            .unwrap_or_default(),
    }
}

/// The key exists, whatever its value: `case: ~` is still a `case` key, and
/// the server rejects it by key presence.
fn present(v: &Value, key: &str) -> bool {
    v.get(key).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check_str(yaml: &str) -> Vec<DialectWarning> {
        check(&serde_yaml::from_str(yaml).unwrap())
    }

    #[test]
    fn a_clean_playbook_has_no_findings() {
        let w = check_str(
            r#"
workflow:
  - step: start
    tool: {kind: shell, cmds: [echo hi]}
    next:
      - step: end
        when: "{{ true }}"
        args: {a: 1}
  - step: end
"#,
        );
        assert!(w.is_empty(), "{w:?}");
    }

    #[test]
    fn each_construct_is_reported_once_with_its_step() {
        let w = check_str(
            r#"
workflow:
  - step: s_loop
    loop: {in: "{{ items }}", iterator: it}
  - step: s_set
    set: {x: 1}
  - step: s_case
    case:
      - when: "{{ true }}"
        then: [{step: end}]
  - step: s_vars
    vars: {y: "{{ result }}"}
  - step: s_router
    next:
      arcs:
        - step: end
          args: {a: 1}
        - step: s_set
          set: {b: 2}
  - step: s_list
    next:
      - step: end
        set: {c: 3}
  - step: end
"#,
        );
        let got: Vec<(&str, &DialectIssue)> = w.iter().map(|w| (w.step.as_str(), &w.issue)).collect();
        assert_eq!(
            got,
            vec![
                ("s_loop", &DialectIssue::Loop),
                ("s_set", &DialectIssue::StepSet),
                ("s_case", &DialectIssue::Case),
                ("s_vars", &DialectIssue::Vars),
                ("s_router", &DialectIssue::RouterArcArgs { target: "end".into() }),
                ("s_router", &DialectIssue::RouterArcSet { target: "s_set".into() }),
                ("s_list", &DialectIssue::ListTargetSet { target: "end".into() }),
            ]
        );
    }

    #[test]
    fn nested_legacy_targets_are_scanned() {
        let w = check_str(
            r#"
workflow:
  - step: a
    next:
      - when: "{{ true }}"
        then:
          - step: b
            set: {x: 1}
  - step: b
"#,
        );
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].issue, DialectIssue::ListTargetSet { target: "b".into() });
        assert_eq!(w[0].step, "a");
    }

    /// Detection is by key presence: the server rejects `case: ~` just as it
    /// rejects any other `case`, so a null value must not slip past `--strict`.
    #[test]
    fn null_values_are_still_findings() {
        let w = check_str(
            r#"
workflow:
  - step: a
    case: ~
    vars:
    loop: ~
    set:
    next:
      - step: b
        set: ~
      - step: b
  - step: r
    next:
      arcs:
        - step: b
          set: ~
          args: ~
  - step: b
"#,
        );
        let got: Vec<(&str, &DialectIssue)> = w.iter().map(|w| (w.step.as_str(), &w.issue)).collect();
        assert_eq!(
            got,
            vec![
                ("a", &DialectIssue::Case),
                ("a", &DialectIssue::Vars),
                ("a", &DialectIssue::Loop),
                ("a", &DialectIssue::StepSet),
                ("a", &DialectIssue::ListTargetSet { target: "b".into() }),
                ("r", &DialectIssue::RouterArcSet { target: "b".into() }),
                ("r", &DialectIssue::RouterArcArgsNotMap { target: "b".into() }),
            ]
        );
    }

    /// Router shapes the server accepts but that do nothing, or that carry
    /// keys it ignores, are warnings (errors only under `--strict`).
    #[test]
    fn server_valid_router_shapes_are_warnings() {
        let w = check_str(
            r#"
workflow:
  - step: no_arcs
    next:
      step: b
  - step: spec_only
    next:
      spec: {mode: inclusive, order: 1}
  - step: odd_arc
    next:
      arcs:
        - step: b
          condition: "{{ true }}"
          args: [1]
  - step: b
"#,
        );
        let unknown = |p: &str| DialectIssue::UnknownNextKey { path: p.into() };
        let got: Vec<(&str, DialectIssue)> = w.iter().map(|w| (w.step.as_str(), w.issue.clone())).collect();
        assert_eq!(
            got,
            vec![
                ("no_arcs", unknown("next.step")),
                ("no_arcs", DialectIssue::RouterWithoutArcs),
                ("spec_only", unknown("next.spec.order")),
                ("spec_only", DialectIssue::RouterWithoutArcs),
                ("odd_arc", unknown("next.arcs[0].condition")),
                ("odd_arc", DialectIssue::RouterArcArgsNotMap { target: "b".into() }),
            ]
        );
    }

    /// A misspelled key on a list target (`whem`) would make the transition
    /// unconditional; it is reported with its path, nested entries included.
    #[test]
    fn unknown_list_target_keys_are_warnings() {
        let w = check_str(
            r#"
workflow:
  - step: a
    next:
      - step: b
        whem: "{{ false }}"
      - step: b
        when: "{{ true }}"
        args: {x: 1}
      - when: "{{ true }}"
        then:
          - step: b
            condtion: x
      - whne: "{{ true }}"
        then: [{step: b}]
  - step: b
"#,
        );
        let got: Vec<DialectIssue> = w.into_iter().map(|w| w.issue).collect();
        let unknown = |p: &str| DialectIssue::UnknownNextKey { path: p.into() };
        assert_eq!(
            got,
            vec![
                unknown("next[0].whem"),
                unknown("next[2].then[0].condtion"),
                unknown("next[3].whne"),
            ]
        );
    }

    /// Owner decision (unknown keys warn until 10.0.0): every key a case
    /// entry or route does not define is a finding with its full path, at
    /// every depth, and nothing else is.
    #[test]
    fn unknown_case_keys_are_warnings_with_their_path() {
        let w = check_str(
            r#"
workflow:
  - step: a
    case:
      - when: "{{ true }}"
        then:
          - step: b
            whne: "{{ false }}"
          - when: x
            then:
              - step: b
                args: {k: v}
                set: {x: 1}
          - next:
              - step: b
                wen: x
        els:
          - step: b
      - rhai: "true"
        then:
          next:
            step: b
            condtion: x
          foo: 1
        else:
          - step: b
            when: y
          - when: x
            then: [{step: b}]
            junk: 1
      - when_rhai: "true"
        then: {next: [{step: b, bad: 1}], pipe: ~}
  - step: b
"#,
        );
        let got: Vec<DialectIssue> = w.into_iter().map(|w| w.issue).collect();
        let unknown = |p: &str| DialectIssue::UnknownCaseKey { path: p.into() };
        assert_eq!(
            got,
            vec![
                DialectIssue::Case,
                unknown("case[0].els"),
                unknown("case[0].then[0].whne"),
                unknown("case[0].then[1].then[0].set"),
                unknown("case[0].then[2].next[0].wen"),
                unknown("case[1].then.foo"),
                unknown("case[1].then.next.condtion"),
                unknown("case[1].else[1].junk"),
                unknown("case[2].then.next[0].bad"),
            ]
        );
    }

    /// Review r8: non-string keys are unknown keys, reported on one line.
    #[test]
    fn non_string_case_keys_are_reported_on_one_line() {
        let w = check_str(
            r#"
workflow:
  - step: a
    case:
      - when: "{{ true }}"
        then:
          next: {step: b, 7: x}
          ? [extension, key]
          : ignored
        42: x
        else:
          - step: b
            ? {k: [1, 2]}
            : v
          - step: b
            true: y
  - step: b
"#,
        );
        let got: Vec<DialectIssue> = w.into_iter().map(|w| w.issue).collect();
        let unknown = |p: &str| DialectIssue::UnknownCaseKey { path: p.into() };
        assert_eq!(
            got,
            vec![
                DialectIssue::Case,
                unknown("case[0].42"),
                unknown("case[0].then.[extension, key]"),
                unknown("case[0].then.next.7"),
                unknown("case[0].else[0].{k: [1, 2]}"),
                unknown("case[0].else[1].true"),
            ]
        );
    }

    /// Review r8: the `vars` warning states when local application stops,
    /// in the same words as the `case:` removal.
    #[test]
    fn vars_warning_states_the_9_0_0_timeline() {
        let msg = DialectWarning {
            step: "s".into(),
            issue: DialectIssue::Vars,
        }
        .message();
        let window = "10.0.0 (the next major release, after at least two 9.x minor releases of warnings)";
        assert!(CASE_REMOVAL.contains(window));
        assert!(msg.contains(window), "{msg}");
        assert!(msg.contains("through the 9.x deprecation window"), "{msg}");
        assert!(msg.contains("ignored like on the server"), "{msg}");
        assert!(msg.contains("use `set`"), "{msg}");
    }

    #[test]
    fn set_messages_tell_router_arcs_from_list_entries() {
        let msg = |issue| {
            DialectWarning {
                step: "s".into(),
                issue,
            }
            .message()
        };
        let router = msg(DialectIssue::RouterArcSet { target: "t".into() });
        assert!(router.contains("the server applies it"), "{router}");
        let list = msg(DialectIssue::ListTargetSet { target: "t".into() });
        assert!(
            list.contains("ignored by the local runtime and by the server"),
            "{list}"
        );
        assert!(list.contains("router form"), "{list}");
    }

    #[test]
    fn display_names_the_step() {
        let w = DialectWarning {
            step: "fetch".into(),
            issue: DialectIssue::Loop,
        };
        assert_eq!(
            w.to_string(),
            "step 'fetch': `loop` is not executed by the local runtime yet; the step runs once"
        );
    }
}
