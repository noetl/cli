//! Template rendering — `{{ workload.var }}` / `{{ step.result }}` /
//! `{{ result.path }}` substitution with a minimal filter set.
//!
//! Extracted from `repos/cli/src/playbook_runner.rs` lines 1448-2006
//! in R-1.1 PR-2b per § H.10.3 of Appendix H of the global hybrid
//! cloud blueprint.  The CLI's tree walker (`playbook_runner.rs`)
//! and the worker's NATS-mode runner both render templates the same
//! way; this module is the shared implementation they call into.
//!
//! Functions take `&HashMap<String, String>` slices of the
//! per-execution variables and step results so each binary owns its
//! own context shape but feeds the same data into rendering.

use anyhow::Result;
use regex::Regex;
use rhai::Dynamic;
use std::collections::HashMap;
use std::sync::LazyLock;

/// Render a template by substituting `{{ var }}`, `{{ var | filter }}`,
/// `{{ workload.var }}`, `{{ vars.var }}`, and `{{ step.result }}`
/// references against the supplied variable + step-result maps.
///
/// Supported filters: `lower`, `upper`, `trim`, `default`.
///
/// Substitution is a single left-to-right scan: a substituted value is
/// never re-scanned, so `{{ ... }}` text inside a value (e.g. an email
/// body or HTTP response) cannot pull in other variables.  Unknown
/// tokens are left untouched.
pub fn render_template(
    template: &str,
    variables: &HashMap<String, String>,
    step_results: &HashMap<String, String>,
) -> Result<String> {
    Ok(render_tokens(template, variables, step_results, None))
}

/// [`render_template`] for a value whose surrounding whitespace is data (a
/// password, a connection string): returned unchanged when it holds no `{{`,
/// otherwise rendered with the same tokens but never trimmed.
pub fn render_template_verbatim(
    template: &str,
    variables: &HashMap<String, String>,
    step_results: &HashMap<String, String>,
) -> String {
    if !template.contains("{{") {
        return template.to_string();
    }
    match render_template_tokens_with(template, variables, step_results, &|v| Some(v.to_string())) {
        Ok((rendered, _)) => rendered,
        // `wrap` never refuses, so this is unreachable; keep the input.
        Err(_) => template.to_string(),
    }
}

/// The JSON value the server's core renderer
/// (`noetl_orchestrate_core::template::TemplateRenderer::render_to_value`)
/// makes of a rendered string: a JSON object / array text parses as JSON;
/// `true` / `True` / `false` / `False` is a boolean; an integer or finite
/// float is a number; `null`, `None` or blank is null; anything else stays
/// the (untrimmed) string.  Like the core, this applies to every string, a
/// literal one included.
pub fn typed_value(rendered: &str) -> serde_json::Value {
    use serde_json::Value as J;
    let trimmed = rendered.trim();
    if (trimmed.starts_with('{') && trimmed.ends_with('}')) || (trimmed.starts_with('[') && trimmed.ends_with(']')) {
        if let Ok(v) = serde_json::from_str(rendered) {
            return v;
        }
    }
    match trimmed {
        "true" | "True" => return J::Bool(true),
        "false" | "False" => return J::Bool(false),
        _ => {}
    }
    if let Ok(i) = trimmed.parse::<i64>() {
        return J::Number(i.into());
    }
    if let Ok(f) = trimmed.parse::<f64>() {
        if let Some(n) = serde_json::Number::from_f64(f) {
            return J::Number(n);
        }
    }
    if trimmed == "null" || trimmed == "None" || trimmed.is_empty() {
        return J::Null;
    }
    J::String(rendered.to_string())
}

/// Render a tool-config structure the way the server builds a command
/// (core `TemplateRenderer::render_value`): every string leaf is rendered
/// once and typed by [`typed_value`], object KEYS are rendered too (as
/// text), containers recurse, and non-string scalars are kept.
pub fn render_value(
    value: &serde_json::Value,
    variables: &HashMap<String, String>,
    step_results: &HashMap<String, String>,
) -> Result<serde_json::Value> {
    render_value_with(value, &|s| render_template(s, variables, step_results))
}

/// [`render_value`] with the caller's string renderer (for example one that
/// also resolves `{{ result.* }}`): string leaves are rendered and typed by
/// [`typed_value`], object keys are rendered as text, containers recurse.
pub fn render_value_with(
    value: &serde_json::Value,
    render: &dyn Fn(&str) -> Result<String>,
) -> Result<serde_json::Value> {
    use serde_json::Value as J;
    Ok(match value {
        J::String(s) => typed_value(&render(s)?),
        J::Array(items) => J::Array(
            items
                .iter()
                .map(|v| render_value_with(v, render))
                .collect::<Result<_>>()?,
        ),
        J::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                out.insert(render(k)?, render_value_with(v, render)?);
            }
            J::Object(out)
        }
        other => other.clone(),
    })
}

/// Filter token: `{{ var | filter }}`.
const FILTER_PATTERN: &str = r"\{\{\s*(?P<fvar>[a-zA-Z_][a-zA-Z0-9_.]*)\s*\|\s*(?P<fname>[a-zA-Z_]+)\s*\}\}";
/// Plain token: exactly `{{ key }}` (one space each side), matching the
/// placeholders the previous `str::replace` passes looked for.
const PLAIN_PATTERN: &str = r"\{\{ (?P<key>[^{}]*?) \}\}";
/// Result token: `{{ result.path }}` with an optional filter.
const RESULT_PATTERN: &str =
    r"\{\{\s*result\.(?P<rpath>[a-zA-Z0-9_.\[\]]+)\s*(?:\|\s*(?P<rfilter>[a-zA-Z_]+(?:\([^)]*\))?))?\s*\}\}";

/// The token regex for [`render_template`] and friends: filter or plain
/// tokens.  Compiled once per process; building it on every render was the
/// largest CPU cost of a local run without I/O.
static TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!("{FILTER_PATTERN}|{PLAIN_PATTERN}")).expect("template token pattern compiles")
});
/// [`TOKEN_RE`] plus `{{ result.* }}` tokens, which take precedence.
static RESULT_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!("{RESULT_PATTERN}|{FILTER_PATTERN}|{PLAIN_PATTERN}")).expect("result token pattern compiles")
});

/// Shared single-pass renderer.  `result_json` is `Some` when called
/// from [`render_template_with_result`], which enables `{{ result.* }}`
/// tokens (taking precedence over the other token kinds, as before).
fn render_tokens(
    template: &str,
    variables: &HashMap<String, String>,
    step_results: &HashMap<String, String>,
    result_json: Option<Option<&serde_json::Value>>,
) -> String {
    let _profile = crate::profile::span(crate::profile::Phase::Render);
    let token_regex: &Regex = if result_json.is_some() {
        &RESULT_TOKEN_RE
    } else {
        &TOKEN_RE
    };

    let rendered = token_regex.replace_all(template, |caps: &regex::Captures| {
        if let Some(path) = caps.name("rpath") {
            let filter = caps.name("rfilter").map(|m| m.as_str());
            return resolve_result(result_json.flatten(), path.as_str(), filter);
        }
        if let (Some(var), Some(filter)) = (caps.name("fvar"), caps.name("fname")) {
            return resolve_filter(variables, var.as_str(), filter.as_str());
        }
        let key = &caps["key"];
        resolve_plain(variables, step_results, key)
            .map(str::to_string)
            .unwrap_or_else(|| caps[0].to_string())
    });

    rendered.trim().to_string()
}

/// Render the `{{ ... }}` tokens [`render_template`] resolves, passing each
/// substituted value through `wrap` (for example to quote it as data).
/// Unresolved tokens stay as written.  Returns the rendered text (not
/// trimmed) and the number of tokens substituted; `Err` carries the token
/// whose value `wrap` refused.
pub fn render_template_tokens_with(
    template: &str,
    variables: &HashMap<String, String>,
    step_results: &HashMap<String, String>,
    wrap: &dyn Fn(&str) -> Option<String>,
) -> std::result::Result<(String, usize), String> {
    let _profile = crate::profile::span(crate::profile::Phase::Render);
    let token_regex: &Regex = &TOKEN_RE;
    let mut count = 0usize;
    let mut refused: Option<String> = None;
    let rendered = token_regex.replace_all(template, |caps: &regex::Captures| {
        let value = if let (Some(var), Some(filter)) = (caps.name("fvar"), caps.name("fname")) {
            Some(resolve_filter(variables, var.as_str(), filter.as_str()))
        } else {
            resolve_plain(variables, step_results, &caps["key"]).map(str::to_string)
        };
        let Some(value) = value else {
            return caps[0].to_string();
        };
        count += 1;
        wrap(&value).unwrap_or_else(|| {
            refused.get_or_insert_with(|| caps[0].to_string());
            String::new()
        })
    });
    match refused {
        Some(token) => Err(token),
        None => Ok((rendered.into_owned(), count)),
    }
}

/// Resolve a `{{ var | filter }}` token.  Missing variables render as
/// the empty string (after the `workload.<name>` fallback).
///
/// A name rooted at `steps` (`steps`, `steps.<x>...`) has no
/// `workload.<name>` fallback: on the server `steps` is the result
/// namespace, which a workload key `steps` / `steps.<x>` never answers
/// (noetl/cli#131), so before step `<x>` has an envelope
/// `{{ steps.<x>.status | trim }}` renders empty, not the workload value.
fn resolve_filter(variables: &HashMap<String, String>, var_name: &str, filter_name: &str) -> String {
    let steps_root = var_name == "steps" || var_name.starts_with("steps.");
    let value = variables
        .get(var_name)
        .or_else(|| {
            if steps_root {
                None
            } else {
                variables.get(&format!("workload.{}", var_name))
            }
        })
        .map(|s| s.as_str())
        .unwrap_or("");

    match filter_name {
        "lower" => value.to_lowercase(),
        "upper" => value.to_uppercase(),
        "trim" => value.trim().to_string(),
        // `default` without an argument renders the value (empty if unset).
        _ => value.to_string(),
    }
}

/// Resolve a plain `{{ key }}` token with the same precedence as the
/// previous replace passes: `workload.*`, `vars.*`, `<step>.result`,
/// then a direct key lookup.  `None` leaves the token untouched.
///
/// `steps.result` / `steps.<x>.result` is never a step named `steps` /
/// `steps.<x>`: on the server `steps` is the result namespace, which wins
/// over a step so named (noetl/cli#131), so the key is looked up as is.
fn resolve_plain<'a>(
    variables: &'a HashMap<String, String>,
    step_results: &'a HashMap<String, String>,
    key: &str,
) -> Option<&'a str> {
    if key.starts_with("workload.") || key.starts_with("vars.") {
        if let Some(value) = variables.get(key) {
            return Some(value);
        }
    }
    if let Some(step_name) = key
        .strip_suffix(".result")
        .filter(|name| *name != "steps" && !name.starts_with("steps."))
    {
        if let Some(value) = step_results.get(step_name) {
            return Some(value);
        }
    }
    variables.get(key).map(|s| s.as_str())
}

/// Resolve a `{{ result.path | filter }}` token against the result JSON.
fn resolve_result(result_json: Option<&serde_json::Value>, path: &str, filter: Option<&str>) -> String {
    let Some(json) = result_json else {
        return "".to_string();
    };

    // Navigate the JSON path.
    let value = get_json_path(json, path);
    let value_str = match &value {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Null => "".to_string(),
        other => other.to_string(),
    };

    // Apply the default filter if present.
    match filter {
        Some(f) if (f == "default" || f.starts_with("default(")) && (value_str.is_empty() || value_str == "null") => {
            // Extract default value from default('value') or default("").
            if let Some(start) = f.find('(') {
                let inner = &f[start + 1..f.len() - 1];
                inner.trim_matches(|c| c == '\'' || c == '"').to_string()
            } else {
                "".to_string()
            }
        }
        _ => value_str,
    }
}

/// Render a template that may reference `{{ result.path }}` against the
/// supplied JSON result value (e.g. the previous step's HTTP response
/// body) along with the regular [`render_template`] references, in one
/// pass so values from the result are never re-expanded.
pub fn render_template_with_result(
    template: &str,
    variables: &HashMap<String, String>,
    step_results: &HashMap<String, String>,
    result_json: Option<&serde_json::Value>,
) -> Result<String> {
    Ok(render_tokens(template, variables, step_results, Some(result_json)))
}

/// Get a value from JSON using a path like `"status"`, `"body.name"`,
/// or `"items[0].id"`.
pub fn get_json_path(json: &serde_json::Value, path: &str) -> serde_json::Value {
    let parts: Vec<&str> = path.split('.').collect();
    let mut current = json.clone();

    for part in parts {
        // Handle array index notation like items[0].
        if part.contains('[') {
            if let Some(bracket_pos) = part.find('[') {
                let key = &part[..bracket_pos];
                let idx_str = &part[bracket_pos + 1..part.len() - 1];

                if !key.is_empty() {
                    current = current.get(key).cloned().unwrap_or(serde_json::Value::Null);
                }

                if let Ok(idx) = idx_str.parse::<usize>() {
                    current = current.get(idx).cloned().unwrap_or(serde_json::Value::Null);
                }
            }
        } else {
            current = current.get(part).cloned().unwrap_or(serde_json::Value::Null);
        }
    }

    current
}

/// Convert a `serde_json::Value` into a `rhai::Dynamic` for scripting.
pub fn json_to_rhai(value: &serde_json::Value) -> Dynamic {
    use rhai::{Array, Map};

    match value {
        serde_json::Value::Null => Dynamic::UNIT,
        serde_json::Value::Bool(b) => Dynamic::from(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Dynamic::from(i)
            } else if let Some(f) = n.as_f64() {
                Dynamic::from(f)
            } else {
                Dynamic::from(n.to_string())
            }
        }
        serde_json::Value::String(s) => Dynamic::from(s.clone()),
        serde_json::Value::Array(arr) => {
            let mut rhai_array = Array::new();
            for item in arr {
                rhai_array.push(json_to_rhai(item));
            }
            Dynamic::from(rhai_array)
        }
        serde_json::Value::Object(obj) => {
            let mut rhai_map = Map::new();
            for (k, v) in obj {
                rhai_map.insert(k.to_string().into(), json_to_rhai(v));
            }
            Dynamic::from(rhai_map)
        }
    }
}

/// Stringify a `rhai::Dynamic` value into a JSON-shaped string for
/// embedding into rendered output.
pub fn rhai_to_json_string(value: &Dynamic) -> String {
    if value.is_unit() {
        "null".to_string()
    } else if let Some(b) = value.clone().try_cast::<bool>() {
        b.to_string()
    } else if let Some(i) = value.clone().try_cast::<i64>() {
        i.to_string()
    } else if let Some(f) = value.clone().try_cast::<f64>() {
        f.to_string()
    } else if let Some(s) = value.clone().try_cast::<String>() {
        // Quote string values.
        format!("\"{}\"", s)
    } else if let Some(arr) = value.clone().try_cast::<rhai::Array>() {
        let items: Vec<String> = arr.iter().map(rhai_to_json_string).collect();
        format!("[{}]", items.join(","))
    } else if let Some(map) = value.clone().try_cast::<rhai::Map>() {
        let pairs: Vec<String> = map
            .iter()
            .map(|(k, v)| format!("\"{}\":{}", k, rhai_to_json_string(v)))
            .collect();
        format!("{{{}}}", pairs.join(","))
    } else {
        // Fallback to debug representation.
        format!("{:?}", value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cached regexes are the same patterns the renderer used to build
    /// per call: both compile, and only the result-aware one sees
    /// `{{ result.* }}`.
    #[test]
    fn cached_token_regexes_keep_their_patterns() {
        assert_eq!(TOKEN_RE.as_str(), format!("{FILTER_PATTERN}|{PLAIN_PATTERN}"));
        assert_eq!(
            RESULT_TOKEN_RE.as_str(),
            format!("{RESULT_PATTERN}|{FILTER_PATTERN}|{PLAIN_PATTERN}")
        );
        let vars: HashMap<String, String> = [("a".to_string(), "1".to_string())].into_iter().collect();
        let none = HashMap::new();
        let json = serde_json::json!({"x": 7});
        for _ in 0..3 {
            assert_eq!(
                render_template("{{ a }} {{ result.x }}", &vars, &none).unwrap(),
                "1 {{ result.x }}"
            );
            assert_eq!(
                render_template_with_result("{{ a }} {{ result.x }}", &vars, &none, Some(&json)).unwrap(),
                "1 7"
            );
        }
    }

    fn vars(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn verbatim_render_keeps_surrounding_whitespace() {
        let v = vars(&[("workload.pw", "  inner pw  ")]);
        let none = HashMap::new();
        // No `{{`: returned unchanged, spaces included.
        assert_eq!(render_template_verbatim("  lit pw  ", &v, &none), "  lit pw  ");
        assert_eq!(render_template_verbatim("\tx\n", &v, &none), "\tx\n");
        // With a token: rendered, neither the value nor the text trimmed.
        assert_eq!(
            render_template_verbatim(" {{ workload.pw }} ", &v, &none),
            "   inner pw   "
        );
        assert_eq!(render_template_verbatim("{{ workload.pw }}", &v, &none), "  inner pw  ");
        // The trimming renderer, for contrast.
        assert_eq!(render_template(" {{ workload.pw }} ", &v, &none).unwrap(), "inner pw");
        // An unknown token stays as written.
        assert_eq!(render_template_verbatim(" {{ nope }} ", &v, &none), " {{ nope }} ");
    }

    #[test]
    fn typed_value_follows_the_core_renderer() {
        use serde_json::json;
        for (text, want) in [
            ("3", json!(3)),
            ("-2", json!(-2)),
            ("2.5", json!(2.5)),
            ("true", json!(true)),
            ("False", json!(false)),
            ("null", json!(null)),
            ("None", json!(null)),
            ("", json!(null)),
            ("  ", json!(null)),
            (r#"{"a": [1]}"#, json!({"a": [1]})),
            ("[1, \"x\"]", json!([1, "x"])),
            ("{not json}", json!("{not json}")),
            ("TRUE", json!("TRUE")),
            ("n=3", json!("n=3")),
            ("inf", json!("inf")),
        ] {
            assert_eq!(typed_value(text), want, "{text:?}");
        }
    }

    #[test]
    fn render_value_renders_keys_and_types_leaves() {
        let v = vars(&[("field", "total"), ("count", "3"), ("b", "true")]);
        let none = HashMap::new();
        let value = serde_json::json!({"{{ field }}": "{{ count }}", "l": ["{{ b }}", 1, null, {"x": "{{ field }}"}]});
        assert_eq!(
            render_value(&value, &v, &none).unwrap(),
            serde_json::json!({"total": 3, "l": [true, 1, null, {"x": "total"}]})
        );
    }

    #[test]
    fn render_template_substitutes_workload_var() {
        let variables = vars(&[("workload.cluster", "noetl")]);
        let step_results = HashMap::new();
        let result = render_template(
            "kind load docker-image noetl:latest --name {{ workload.cluster }}",
            &variables,
            &step_results,
        )
        .unwrap();
        assert_eq!(result, "kind load docker-image noetl:latest --name noetl");
    }

    #[test]
    fn render_template_applies_lower_filter() {
        let variables = vars(&[("workload.NAME", "NOETL")]);
        let step_results = HashMap::new();
        let result = render_template("{{ workload.NAME | lower }}", &variables, &step_results).unwrap();
        assert_eq!(result, "noetl");
    }

    #[test]
    fn render_template_with_result_navigates_json() {
        let variables = HashMap::new();
        let step_results = HashMap::new();
        let json = serde_json::json!({"body": {"name": "noetl"}});
        let result =
            render_template_with_result("name = {{ result.body.name }}", &variables, &step_results, Some(&json))
                .unwrap();
        assert_eq!(result, "name = noetl");
    }

    #[test]
    fn render_template_does_not_reexpand_substituted_values() {
        // A substituted value must never be scanned for further `{{ }}`
        // tokens; otherwise untrusted data could pull in other variables.
        let variables = vars(&[
            ("workload.a", "{{ workload.secret }}"),
            ("workload.secret", "S"),
            ("b", "{{ vars.c }}"),
            ("vars.c", "C"),
        ]);
        let mut step_results = HashMap::new();
        step_results.insert("fetch".to_string(), "{{ workload.secret }}".to_string());
        for _ in 0..50 {
            let result = render_template(
                "x {{ workload.a }} {{ b }} {{ fetch.result }} {{ workload.a | upper }}",
                &variables,
                &step_results,
            )
            .unwrap();
            assert_eq!(
                result,
                "x {{ workload.secret }} {{ vars.c }} {{ workload.secret }} {{ WORKLOAD.SECRET }}"
            );
        }
    }

    /// noetl/cli#131: a step named `steps` does not answer `steps.result`;
    /// the variable of that name (the namespace's `steps.result`, a step
    /// named `result`) does.
    #[test]
    fn steps_result_is_the_namespace_not_a_step_named_steps() {
        let mut step_results = HashMap::new();
        step_results.insert("steps".to_string(), "named".to_string());
        step_results.insert("fetch".to_string(), "fetched".to_string());
        let variables = vars(&[("steps.result", "envelope")]);
        let render = |t: &str| render_template(t, &variables, &step_results).unwrap();
        assert_eq!(render("{{ steps.result }}"), "envelope");
        assert_eq!(render("{{ fetch.result }}"), "fetched");
        let empty = HashMap::new();
        assert_eq!(
            render_template("{{ steps.result }}", &empty, &step_results).unwrap(),
            "{{ steps.result }}"
        );
    }

    /// noetl/cli#131: a filtered `steps.<x>` token never falls back to a
    /// workload key `steps.<x>` (or `steps`): before step `a` has an
    /// envelope it renders empty, and once it has one it renders the
    /// envelope's field.  Other names keep the `workload.<name>` fallback.
    #[test]
    fn filtered_steps_token_has_no_workload_fallback() {
        let step_results = HashMap::new();
        let before = vars(&[
            ("workload.steps.a.status", " workload "),
            ("workload.steps", " ws "),
            ("workload.other", " o "),
        ]);
        let render = |t: &str, v: &HashMap<String, String>| render_template(t, v, &step_results).unwrap();
        assert_eq!(render("[{{ steps.a.status | trim }}]", &before), "[]");
        assert_eq!(render("[{{ steps | trim }}]", &before), "[]");
        assert_eq!(render("[{{ other | trim }}]", &before), "[o]");
        let after = vars(&[
            ("workload.steps.a.status", " workload "),
            ("steps.a.status", " COMPLETED "),
        ]);
        assert_eq!(render("[{{ steps.a.status | trim }}]", &after), "[COMPLETED]");
    }

    #[test]
    fn render_template_leaves_unknown_tokens_untouched() {
        let variables = vars(&[("workload.a", "A")]);
        let step_results = HashMap::new();
        let result = render_template(
            "{{ workload.a }} {{ missing }} {{workload.a}} {{ nope.result }} {{ bad}} {{ workload.a }}",
            &variables,
            &step_results,
        )
        .unwrap();
        assert_eq!(result, "A {{ missing }} {{workload.a}} {{ nope.result }} {{ bad}} A");
    }

    #[test]
    fn render_template_with_result_does_not_reexpand_json_values() {
        let variables = vars(&[("workload.secret", "S"), ("workload.name", "n")]);
        let step_results = HashMap::new();
        let json = serde_json::json!({"body": "{{ workload.secret }}"});
        for _ in 0..50 {
            let result = render_template_with_result(
                "{{ result.body }} {{ workload.name }}",
                &variables,
                &step_results,
                Some(&json),
            )
            .unwrap();
            assert_eq!(result, "{{ workload.secret }} n");
        }
    }

    #[test]
    fn get_json_path_handles_array_index() {
        let json = serde_json::json!({"items": [{"id": 42}, {"id": 99}]});
        assert_eq!(get_json_path(&json, "items[0].id"), serde_json::json!(42));
        assert_eq!(get_json_path(&json, "items[1].id"), serde_json::json!(99));
    }

    #[test]
    fn json_to_rhai_round_trip_through_rhai_to_json_string() {
        let original = serde_json::json!({"key": "value"});
        let rhai = json_to_rhai(&original);
        let stringified = rhai_to_json_string(&rhai);
        // Map ordering isn't guaranteed by rhai::Map, just confirm
        // structural shape (one key, one quoted value).
        assert!(stringified.starts_with('{'));
        assert!(stringified.ends_with('}'));
        assert!(stringified.contains("\"key\""));
        assert!(stringified.contains("\"value\""));
    }
}
