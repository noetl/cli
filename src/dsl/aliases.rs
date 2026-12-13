//! Template-reference scanning shared by the guard checks ([`super::guards`]):
//! the string leaves of a step, the `{{ }}` expressions in a text, and the
//! dotted references in an expression.
//!
//! The server's result alias `<name>.data` is bound by the local runtime in
//! its dotted form (noetl/cli#131).  The local renderer looks a reference up
//! by its exact text, so the bracket form (`fetch['data'].id`) would stay
//! unresolved text: each such reference is a `local_runtime` finding, refused
//! by `--strict`.
//!
//! The server's `steps.<name>` is the worker's result envelope (`{status,
//! context: {result: {status, context: {data, stdout, stderr, ...}}}}`,
//! orchestrate-core 0.2.1 `build_context`), which the local runtime does not
//! produce, so it is not bound: every `steps.<x>` reference, dotted or
//! bracket, is a `local_runtime` finding too (review r4 #1).  A step named
//! `steps` has its own finding instead ([`steps_named_step_findings`]).

use std::collections::HashSet;

use serde_yaml::Value;

use super::{Finding, RULE_LOCAL_RUNTIME};

/// Every reference to the `steps` namespace (absent a step named `steps`),
/// and every bracket-form reference to a `<known-step>['data']` alias, inside
/// a `{{ }}` expression of each workflow step, once per step and reference.
pub(super) fn alias_findings(workflow: &[Value], step_names: &HashSet<String>) -> Vec<Finding> {
    let namespace = !step_names.contains("steps");
    let mut out = Vec::new();
    for (i, step) in workflow.iter().enumerate() {
        let Some(map) = step.as_mapping() else { continue };
        let Some(label) = map.get(Value::from("step")).and_then(Value::as_str) else {
            continue;
        };
        let mut seen: HashSet<String> = HashSet::new();
        let mut leaves = Vec::new();
        strings(step, &format!("workflow[{i}]"), &mut leaves);
        for (path, text) in leaves {
            for expr in expressions(text) {
                for (folded, raw) in references(expr) {
                    let envelope = namespace && is_namespace(&folded);
                    let bracket = raw != folded && is_result_alias(&folded, step_names);
                    if !(envelope || bracket) || !seen.insert(raw.to_string()) {
                        continue;
                    }
                    let message = if envelope {
                        format!(
                            "`{raw}`: the server's `steps.<name>` is the worker's result envelope \
                             (`{{status, context: {{result: ...}}}}`), which the local runtime does not \
                             produce, so it stays unbound locally. Use `<name>.<field>` / `<name>.data` for \
                             the step's result, or run it with `--runtime distributed`"
                        )
                    } else {
                        format!(
                            "`{raw}`: the local runtime binds the server's result aliases only in dotted form, \
                             so this bracket form stays unresolved text. Write `{folded}`, or run it with \
                             `--runtime distributed`"
                        )
                    };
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

/// A step literally named `steps`: on the server `steps.<x>` is the result
/// namespace (`steps.<step>`), locally it stays that step's own field `<x>`
/// where one exists.  One `local_runtime` finding, at the step's name.
pub(super) fn steps_named_step_findings(workflow: &[Value]) -> Vec<Finding> {
    workflow
        .iter()
        .enumerate()
        .filter(|(_, step)| step.get("step").and_then(Value::as_str) == Some("steps"))
        .map(|(i, _)| Finding {
            rule: RULE_LOCAL_RUNTIME,
            step: Some("steps".to_string()),
            path: format!("workflow[{i}].step"),
            message: "a step named `steps` makes `steps.<x>` ambiguous: the local runtime resolves it to \
                      that step's own field `<x>` where it has one, the server to its `steps` result \
                      namespace (`steps.<step>`). Rename the step, or run it with `--runtime distributed`"
                .to_string(),
        })
        .collect()
}

/// A step whose name collides with another step's result alias: `<other>.data`
/// (or `<other>.data.<x>`, any depth), or a name in the server's `steps.<x>`
/// namespace.  The server resolves `a.data.x` to step `a`'s `data`, the
/// local runtime to step `a.data`'s own field `x` (its explicit binding wins
/// over the alias, review r7 #2).  One `local_runtime` finding per such step,
/// at its name, naming both steps.
pub(super) fn colliding_name_findings(workflow: &[Value], step_names: &HashSet<String>) -> Vec<Finding> {
    let mut out = Vec::new();
    for (i, step) in workflow.iter().enumerate() {
        let Some(name) = step.get("step").and_then(Value::as_str) else {
            continue;
        };
        let message = if let Some(rest) = name.strip_prefix("steps.") {
            format!(
                "a step named `{name}` collides with the server's result namespace: the server resolves \
                 `{name}.<x>` to step `{rest}`'s result envelope (`steps.<step>`), the local runtime to step \
                 `{name}`'s own field `<x>`. Rename the step, or run it with `--runtime distributed`"
            )
        } else {
            // The nearest such step (`a.data` for `a.data.data`).
            let owner = name.rmatch_indices(".data").map(|(at, _)| &name[..at]).find(|owner| {
                let after = &name[owner.len() + ".data".len()..];
                (after.is_empty() || after.starts_with('.')) && step_names.contains(*owner)
            });
            let Some(owner) = owner else { continue };
            format!(
                "a step named `{name}` collides with step `{owner}`'s result alias `{owner}.data`: the server \
                 resolves `{name}.<x>` to step `{owner}`'s result, the local runtime to step `{name}`'s own \
                 field `<x>`. Rename the step, or run it with `--runtime distributed`"
            )
        };
        out.push(Finding {
            rule: RULE_LOCAL_RUNTIME,
            step: Some(name.to_string()),
            path: format!("workflow[{i}].step"),
            message,
        });
    }
    out
}

/// Whether a dotted reference is a server result alias: `steps.<x>...` or
/// `<known-step>.data...`.
pub(super) fn is_result_alias(reference: &str, step_names: &HashSet<String>) -> bool {
    let mut parts = reference.split('.');
    let (Some(head), Some(second)) = (parts.next(), parts.next()) else {
        return false;
    };
    head == "steps" || (second == "data" && step_names.contains(head))
}

/// Whether a dotted reference reads the server's `steps` namespace
/// (`steps.<x>...`).
pub(super) fn is_namespace(reference: &str) -> bool {
    reference.starts_with("steps.")
}

/// Every string leaf (map values and sequence items) with its path, plus
/// every map KEY that holds a `{{ }}` template: both runtimes render
/// structured mapping keys (review r12 #3).  A key's path is the path of its
/// value.
pub(super) fn strings<'a>(value: &'a Value, path: &str, out: &mut Vec<(String, &'a str)>) {
    match value {
        Value::String(s) => out.push((path.to_string(), s)),
        Value::Sequence(items) => {
            for (j, item) in items.iter().enumerate() {
                strings(item, &format!("{path}[{j}]"), out);
            }
        }
        Value::Mapping(map) => {
            for (k, v) in map {
                let key = match k {
                    Value::String(s) => s.clone(),
                    other => serde_yaml::to_string(other).unwrap_or_default().trim().to_string(),
                };
                if let Value::String(s) = k {
                    if s.contains("{{") {
                        out.push((format!("{path}.{key}"), s));
                    }
                }
                strings(v, &format!("{path}.{key}"), out);
            }
        }
        Value::Tagged(t) => strings(&t.value, path, out),
        _ => {}
    }
}

/// The bodies of the `{{ ... }}` expressions in `text`.
pub(super) fn expressions(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else { break };
        out.push(&after[..end]);
        rest = &after[end + 2..];
    }
    out
}

/// Dotted identifiers (`a.b.c`) outside string literals, with a quoted
/// bracket component folded into the dotted form (`steps["fetch"].status`,
/// `fetch['data'].id` -> `steps.fetch.status`, `fetch.data.id`; review r12
/// #3).  A name right after a `.` or `|` (attribute access on a literal, a
/// filter) is not a reference head.
pub(super) fn identifiers(expr: &str) -> Vec<String> {
    references(expr).into_iter().map(|(folded, _)| folded).collect()
}

/// [`identifiers`], each with the text it was folded from.
pub(super) fn references(expr: &str) -> Vec<(String, &str)> {
    let bytes = expr.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let c = bytes[i];
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if c == b'\'' || c == b'"' {
            quote = Some(c);
            i += 1;
            continue;
        }
        if c.is_ascii_alphabetic() || c == b'_' {
            let start = i;
            let mut reference = String::new();
            loop {
                let from = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.') {
                    i += 1;
                }
                reference.push_str(&expr[from..i]);
                match quoted_subscript(expr, i) {
                    Some((name, next)) => {
                        reference.push('.');
                        reference.push_str(name);
                        i = next;
                    }
                    None => break,
                }
            }
            let prev = expr[..start].trim_end().as_bytes().last().copied();
            if !matches!(prev, Some(b'.') | Some(b'|')) {
                let raw = expr[start..i].trim_end_matches('.');
                out.push((reference.trim_end_matches('.').to_string(), raw));
            }
            continue;
        }
        i += 1;
    }
    out
}

/// A `["name"]` / `['name']` subscript starting at byte `at`: the quoted
/// name and the offset after the `]`.
fn quoted_subscript(expr: &str, at: usize) -> Option<(&str, usize)> {
    let rest = expr.get(at..)?.strip_prefix('[')?;
    let inner = rest.trim_start();
    let q = inner.chars().next().filter(|c| *c == '"' || *c == '\'')?;
    let body = &inner[1..];
    let end = body.find(q)?;
    let name = &body[..end];
    let after = body[end + 1..].trim_start().strip_prefix(']')?;
    Some((name, expr.len() - after.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// noetl/cli#131 review r2 #3: a step named `steps` is one finding.
    #[test]
    fn a_step_named_steps_is_reported() {
        let steps: Vec<Value> = serde_yaml::from_str("- step: a\n- step: steps\n- step: stepsx\n").unwrap();
        let got = steps_named_step_findings(&steps);
        assert_eq!(got.len(), 1, "{got:#?}");
        assert_eq!(got[0].path, "workflow[1].step");
        assert_eq!(got[0].step.as_deref(), Some("steps"));
        assert!(got[0].message.contains("ambiguous"), "{got:#?}");
    }

    /// Review r7 #2: a step named `<other>.data` (at any depth) or
    /// `steps.<x>` is one finding naming both steps; other dotted names are
    /// quiet.
    #[test]
    fn steps_colliding_with_a_result_alias_are_reported() {
        let yaml = "- step: a\n- step: a.data\n- step: a.data.data\n- step: a.datax\n- step: b.data\n- step: a.x\n- step: steps.a\n";
        let steps: Vec<Value> = serde_yaml::from_str(yaml).unwrap();
        let names: HashSet<String> = steps.iter().map(|s| s["step"].as_str().unwrap().to_string()).collect();
        let got = colliding_name_findings(&steps, &names);
        let at: Vec<(&str, &str)> = got
            .iter()
            .map(|f| (f.path.as_str(), f.step.as_deref().unwrap()))
            .collect();
        assert_eq!(
            at,
            vec![
                ("workflow[1].step", "a.data"),
                ("workflow[2].step", "a.data.data"),
                ("workflow[6].step", "steps.a"),
            ],
            "{got:#?}"
        );
        assert!(got.iter().all(|f| f.rule == RULE_LOCAL_RUNTIME), "{got:#?}");
        assert!(
            got[0]
                .message
                .contains("named `a.data` collides with step `a`'s result alias `a.data`"),
            "{got:#?}"
        );
        assert!(got[1].message.contains("with step `a.data`'s result alias"), "{got:#?}");
        assert!(got[2].message.contains("step `a`'s result envelope"), "{got:#?}");
    }

    #[test]
    fn identifiers_skip_string_literals_and_filters() {
        assert_eq!(
            identifiers(" steps.fetch.status == 'steps.x' and fetch.data.id | lower "),
            vec!["steps.fetch.status", "and", "fetch.data.id"]
        );
    }

    #[test]
    fn identifiers_fold_quoted_subscripts() {
        assert_eq!(
            identifiers(r#" steps["fetch"].status ~ fetch['data'].id ~ steps[ 'a' ]['b'] ~ xs[0].data ~ m[k] "#),
            vec!["steps.fetch.status", "fetch.data.id", "steps.a.b", "xs", "m", "k"]
        );
    }

    /// noetl/cli#131 review r1 #1 / r4 #1: every `steps.<x>` reference (the
    /// server's envelope, not bound locally) and the bracket form of
    /// `<step>.data` are findings; the dotted `<step>.data` is bound locally.
    /// With a step named `steps`, a dotted `steps.<x>` is that step's field
    /// (reported once, as ambiguous, elsewhere).
    #[test]
    fn steps_namespace_and_bracket_data_aliases_are_reported() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: s
  tool:
    kind: shell
    command: "{{ steps['fetch'].status }} {{ fetch[\"data\"].id }} {{ steps.fetch.status }} {{ fetch.data.id }}"
  next:
    - step: s
      when: "{{ steps[\"fetch\"] and fetch['status'] and m['data'] and steps['fetch'].status }}"
"#,
        )
        .unwrap();
        let refs = |names: &[&str]| -> Vec<(String, String)> {
            let names: HashSet<String> = names.iter().map(|s| s.to_string()).collect();
            alias_findings(&steps, &names)
                .into_iter()
                .map(|f| (f.path, f.message))
                .collect()
        };
        let quoted = |got: &[(String, String)]| -> Vec<(String, String)> {
            got.iter()
                .map(|(p, m)| (p.clone(), m.split('`').nth(1).unwrap().to_string()))
                .collect()
        };
        let pair = |p: &str, r: &str| (p.to_string(), r.to_string());

        let got = refs(&["fetch", "s"]);
        assert_eq!(
            quoted(&got),
            vec![
                pair("workflow[0].tool.command", "steps['fetch'].status"),
                pair("workflow[0].tool.command", "fetch[\"data\"].id"),
                pair("workflow[0].tool.command", "steps.fetch.status"),
                pair("workflow[0].next[0].when", "steps[\"fetch\"]"),
            ],
            "{got:#?}"
        );
        assert!(got[0].1.contains("result envelope"), "{got:#?}");
        assert!(got[1].1.contains("Write `fetch.data.id`"), "{got:#?}");

        let got = refs(&["fetch", "s", "steps"]);
        assert_eq!(
            quoted(&got),
            vec![
                pair("workflow[0].tool.command", "steps['fetch'].status"),
                pair("workflow[0].tool.command", "fetch[\"data\"].id"),
                pair("workflow[0].next[0].when", "steps[\"fetch\"]"),
            ],
            "{got:#?}"
        );
        assert!(got[0].1.contains("Write `steps.fetch.status`"), "{got:#?}");
    }
}
