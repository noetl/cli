//! Dialect messages and helpers for the local runtime (`noetl run --runtime
//! local`, `noetl dsl validate --runtime local`).
//!
//! The playbook itself is parsed and validated by the shared loader
//! ([`crate::dsl::load_local`], built on orchestrate-core). This module holds
//! what that loader reports in the local runtime's own words: the `case:` and
//! step `vars` deprecations (both still applied locally until 10.0.0), unknown
//! keys inside a deprecated `case:` block, and the warning / error prefixes
//! and strict-mode switch. The runner prints each finding with
//! [`WARNING_PREFIX`] on stderr unless `quiet` is set, and in strict mode
//! (`--strict` or `NOETL_LOCAL_STRICT=1`) refuses the playbook before any step
//! runs.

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

/// A local-runtime dialect finding the shared loader words here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialectIssue {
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

/// The paths (`case[1].then[0].whne`) of the unknown keys in a step's
/// `case:` list, for the shared loader ([`crate::dsl::load_local`]).
pub(crate) fn unknown_case_key_paths(cases: &[Value]) -> Vec<String> {
    let mut out = Vec::new();
    scan_cases(cases, &mut |path| out.push(path));
    out
}

/// Unknown keys in a step's `case:` list, at every depth of `then:` and
/// `else:`.  The key sets and the route classification come from the parser
/// (`noetl_executor::playbook::CASE_*_KEYS`, `case_route_keys`), so this
/// reports exactly the keys the parser ignores.  Shapes the parser refuses
/// (a scalar route, a route with none of `step` / `then` / `next`) never
/// reach here: the playbook failed to load.
fn scan_cases(cases: &[Value], push: &mut dyn FnMut(String)) {
    use noetl_executor::playbook::{CASE_ENTRY_KEYS, CASE_THEN_MAP_KEYS};

    let unknown = |map: &serde_yaml::Mapping, known: &[&str], path: &str, push: &mut dyn FnMut(String)| {
        for k in unknown_key_names(map, known) {
            push(format!("{path}.{k}"));
        }
    };

    fn routes(list: &Value, path: &str, push: &mut dyn FnMut(String)) {
        if let Value::Sequence(items) = list {
            for (i, item) in items.iter().enumerate() {
                route(item, &format!("{path}[{i}]"), push);
            }
        }
    }

    fn route(item: &Value, path: &str, push: &mut dyn FnMut(String)) {
        let Value::Mapping(map) = item else { return };
        let Some(known) = noetl_executor::playbook::case_route_keys(map) else {
            return;
        };
        for k in unknown_key_names(map, known) {
            push(format!("{path}.{k}"));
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The unknown-key paths of the first step's `case:` list.
    fn case_paths(yaml: &str) -> Vec<String> {
        let doc: Value = serde_yaml::from_str(yaml).unwrap();
        let Some(Value::Sequence(cases)) = doc["workflow"][0].get("case") else {
            panic!("no case list");
        };
        unknown_case_key_paths(cases)
    }

    /// Owner decision (unknown keys warn until 10.0.0): every key a case
    /// entry or route does not define is a finding with its full path, at
    /// every depth, and nothing else is.
    #[test]
    fn unknown_case_keys_are_warnings_with_their_path() {
        let got = case_paths(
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
        assert_eq!(
            got,
            vec![
                "case[0].els",
                "case[0].then[0].whne",
                "case[0].then[1].then[0].set",
                "case[0].then[2].next[0].wen",
                "case[1].then.foo",
                "case[1].then.next.condtion",
                "case[1].else[1].junk",
                "case[2].then.next[0].bad",
            ]
        );
    }

    /// Review r8: non-string keys are unknown keys, reported on one line.
    #[test]
    fn non_string_case_keys_are_reported_on_one_line() {
        let got = case_paths(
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
        assert_eq!(
            got,
            vec![
                "case[0].42",
                "case[0].then.[extension, key]",
                "case[0].then.next.7",
                "case[0].else[0].{k: [1, 2]}",
                "case[0].else[1].true",
            ]
        );
    }

    /// Review r8: the `vars` warning states when local application stops,
    /// in the same words as the `case:` removal.
    #[test]
    fn vars_warning_states_the_10_0_0_timeline() {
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
    fn display_names_the_step() {
        let w = DialectWarning {
            step: "fetch".into(),
            issue: DialectIssue::Case,
        };
        let shown = w.to_string();
        assert!(
            shown.starts_with("step 'fetch': `case:` is rejected by the server and is deprecated"),
            "{shown}"
        );
        assert!(shown.contains(CASE_REMOVAL), "{shown}");
    }
}
