//! Server result-context aliases the local runtime does not bind (review r5 #2).
//!
//! The server's template context exposes a step's result as `steps.<name>`
//! and, for a flat user result, as a synthetic `<name>.data` (orchestrate-core
//! `state.rs`). The local runtime binds only `<name>.result` and
//! `<name>.<field>`, and leaves an unknown template untouched, so a reference
//! to either alias would silently stay text. Until the aliases are implemented
//! (follow-up), each reference is a `local_runtime` finding, refused by
//! `--strict`.

use std::collections::HashSet;

use serde_yaml::Value;

use super::{Finding, RULE_LOCAL_RUNTIME};

/// Report every `steps.<x>` / `<known-step>.data` reference inside a `{{ }}`
/// expression of each workflow step, once per step and reference.
pub(super) fn alias_findings(workflow: &[Value], step_names: &HashSet<String>) -> Vec<Finding> {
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
                for reference in identifiers(expr) {
                    let Some(alias) = unbound_alias(&reference, step_names) else {
                        continue;
                    };
                    if !seen.insert(reference.clone()) {
                        continue;
                    }
                    out.push(Finding {
                        rule: RULE_LOCAL_RUNTIME,
                        step: Some(label.to_string()),
                        path: path.clone(),
                        message: format!(
                            "`{reference}`: the server's {alias} alias is not bound by the local runtime, so the \
                             template stays unresolved text. Use `{}` locally, or run it with `--runtime \
                             distributed`",
                            local_spelling(&reference)
                        ),
                    });
                }
            }
        }
    }
    out
}

/// Which alias a dotted reference uses, if the local runtime lacks it.
pub(super) fn unbound_alias(reference: &str, step_names: &HashSet<String>) -> Option<&'static str> {
    let mut parts = reference.split('.');
    let head = parts.next()?;
    let second = parts.next()?;
    if head == "steps" && !step_names.contains("steps") {
        return Some("`steps.<name>`");
    }
    if second == "data" && step_names.contains(head) {
        return Some("`<step>.data`");
    }
    None
}

/// The spelling the local runtime binds: `<step>.result` / `<step>.<field>`.
fn local_spelling(reference: &str) -> String {
    let parts: Vec<&str> = reference.split('.').collect();
    let (step, rest) = if parts[0] == "steps" {
        (parts.get(1).copied().unwrap_or("<name>"), &parts[parts.len().min(2)..])
    } else {
        (parts[0], &parts[2..])
    };
    if rest.is_empty() {
        format!("{step}.result")
    } else {
        format!("{step}.{}", rest.join("."))
    }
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
                out.push(reference.trim_end_matches('.').to_string());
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

    fn names(n: &[&str]) -> HashSet<String> {
        n.iter().map(|s| s.to_string()).collect()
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

    #[test]
    fn templated_mapping_keys_are_scanned() {
        let step: Value =
            serde_yaml::from_str("step: s\ntool: {kind: http, body: {'{{ fetch.data.id }}': value, plain: 1}}\n")
                .unwrap();
        let findings = alias_findings(&[step], &names(&["fetch", "s"]));
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].path, "workflow[0].tool.body.{{ fetch.data.id }}");
        assert!(
            findings[0].message.contains("`fetch.data.id`"),
            "{}",
            findings[0].message
        );
    }

    #[test]
    fn only_the_unbound_aliases_are_reported() {
        let steps = names(&["fetch", "start"]);
        assert_eq!(unbound_alias("steps.fetch.status", &steps), Some("`steps.<name>`"));
        assert_eq!(unbound_alias("fetch.data.id", &steps), Some("`<step>.data`"));
        assert_eq!(unbound_alias("fetch.result", &steps), None);
        assert_eq!(unbound_alias("fetch.status", &steps), None);
        // `data` of something that is not a step (a workload key) is fine.
        assert_eq!(unbound_alias("payload.data", &steps), None);
        // A step actually named `steps` is bound locally.
        assert_eq!(unbound_alias("steps.result", &names(&["steps"])), None);
        assert_eq!(local_spelling("steps.fetch.status"), "fetch.status");
        assert_eq!(local_spelling("steps.fetch"), "fetch.result");
        assert_eq!(local_spelling("fetch.data.id"), "fetch.id");
        assert_eq!(local_spelling("fetch.data"), "fetch.result");
    }
}
