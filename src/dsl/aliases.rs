//! Template-reference scanning shared by the guard checks ([`super::guards`]):
//! the string leaves of a step, the `{{ }}` expressions in a text, and the
//! dotted references in an expression.
//!
//! The server's result aliases `steps.<name>` and `<name>.data` used to be
//! reported from here as unbound locally (review r5 #2); the local runtime now
//! binds both (noetl/cli#131), so they are no longer findings.

use serde_yaml::Value;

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
}
