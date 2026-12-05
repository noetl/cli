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
//! [`DialectWarning`] per occurrence, naming the step.  The runner prints each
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

/// What the local runtime does differently from what the playbook says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialectIssue {
    /// `loop:` on a step: not executed locally yet, the step runs once.
    Loop,
    /// Step-level `set:`: ignored locally.
    StepSet,
    /// `set:` on a `next` target or router arc: ignored locally.
    ArcSet { target: String },
    /// `args:` on a router arc (`next: {arcs: [...]}`): applied locally,
    /// dropped by the server.
    RouterArcArgs { target: String },
    /// `case:` on a step: rejected by the server, deprecated locally.
    Case,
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
            DialectIssue::ArcSet { target } => {
                format!("`set` on the next target '{target}' is ignored by the local runtime")
            }
            DialectIssue::RouterArcArgs { target } => format!(
                "`args` on the router arc '{target}' works locally, but the server ignores args on router arcs; \
                 use set or canonical next targets"
            ),
            DialectIssue::Case => "`case:` is rejected by the server and is deprecated in the local runtime; it will \
                                   be removed no earlier than 6.7.0. Use step `when:` and `next[].when:`"
                .to_string(),
            DialectIssue::Vars => "step `vars` is ignored by the server; use `set` (the local runtime still applies \
                                   `vars` during the deprecation window)"
                .to_string(),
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
            Some(Value::Sequence(targets)) => scan_targets(targets, &mut push),
            Some(router @ Value::Mapping(_)) => {
                if let Some(Value::Sequence(arcs)) = router.get("arcs") {
                    for arc in arcs {
                        let target = target_name(arc);
                        if present(arc, "set") {
                            push(DialectIssue::ArcSet { target: target.clone() });
                        }
                        if present(arc, "args") {
                            push(DialectIssue::RouterArcArgs { target });
                        }
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// List-form `next` targets, including the legacy `{when, then: [...]}` and
/// `{next: [...]}` entries, which nest further targets.
fn scan_targets(targets: &[Value], push: &mut impl FnMut(DialectIssue)) {
    for t in targets {
        if !matches!(t, Value::Mapping(_)) {
            continue;
        }
        if present(t, "set") {
            push(DialectIssue::ArcSet { target: target_name(t) });
        }
        for nested in ["then", "next"] {
            if let Some(Value::Sequence(inner)) = t.get(nested) {
                scan_targets(inner, push);
            }
        }
    }
}

fn target_name(v: &Value) -> String {
    v.get("step")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| "<unnamed>".to_string())
}

/// The key exists and is not `null` (`set:` with no value is not a finding).
fn present(v: &Value, key: &str) -> bool {
    matches!(v.get(key), Some(x) if !x.is_null())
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
                ("s_router", &DialectIssue::ArcSet { target: "s_set".into() }),
                ("s_list", &DialectIssue::ArcSet { target: "end".into() }),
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
        assert_eq!(w[0].issue, DialectIssue::ArcSet { target: "b".into() });
        assert_eq!(w[0].step, "a");
    }

    #[test]
    fn null_values_are_not_findings() {
        let w = check_str(
            r#"
workflow:
  - step: a
    set:
    vars: ~
"#,
        );
        assert!(w.is_empty(), "{w:?}");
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
