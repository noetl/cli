//! The JSON Schema subset `expose.webhook.input_schema` is checked with.
//!
//! A webhook body comes from outside, so its schema is enforced at every
//! depth, not only on the top-level keys (as `check_arguments` does for MCP
//! arguments). Only the keywords below are understood; a schema using any
//! other one (`$ref`, `oneOf`, `patternProperties`, ...) is refused when the
//! playbook is loaded, so nothing the author wrote is silently ignored.
//!
//! | Keyword | Applies to |
//! |---|---|
//! | `type` (a name or a list of names; `integer` refuses `2.0`) | any |
//! | `enum`, `const` | any |
//! | `properties`, `required`, `additionalProperties` (bool or a schema) | objects |
//! | `items` (one schema), `minItems`, `maxItems` | arrays |
//! | `minLength`, `maxLength` (characters), `pattern` (Rust `regex`, unanchored) | strings |
//! | `minimum`, `maximum`, `exclusiveMinimum`, `exclusiveMaximum` (numbers) | numbers |
//! | `title`, `description`, `default`, `examples`, `format`, `$comment` | ignored (annotations) |
//!
//! Unknown keys: an object schema that lists `properties`, and the top-level
//! schema always, refuse keys they do not name unless `additionalProperties`
//! is `true` (or a schema the extra values must match). An object schema
//! without `properties` accepts any keys unless `additionalProperties: false`.
//!
//! Error messages name the location (`$.order.items[2].sku`) and the rule,
//! never the value that was sent.

use serde_json::{Map, Value};

const MAX_SCHEMA_DEPTH: usize = 32;
const MAX_ERRORS: usize = 20;
const MAX_PATTERN_BYTES: usize = 1024;
/// Shown key names are cut to this many characters.
const MAX_SHOWN_KEY: usize = 64;

const ANNOTATIONS: &[&str] = &["title", "description", "default", "examples", "format", "$comment"];
const KEYWORDS: &[&str] = &[
    "type",
    "enum",
    "const",
    "properties",
    "required",
    "additionalProperties",
    "items",
    "minItems",
    "maxItems",
    "minLength",
    "maxLength",
    "pattern",
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
];
const TYPES: &[&str] = &["object", "array", "string", "number", "integer", "boolean", "null"];

fn shown_key(k: &str) -> String {
    let mut s: String = k.chars().take(MAX_SHOWN_KEY).collect();
    if k.chars().count() > MAX_SHOWN_KEY {
        s.push('…');
    }
    s
}

fn child(at: &str, key: &str) -> String {
    let k = shown_key(key);
    if !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        format!("{at}.{k}")
    } else {
        format!("{at}[{}]", Value::String(k))
    }
}

fn compile(pattern: &str) -> Result<regex::Regex, String> {
    if pattern.len() > MAX_PATTERN_BYTES {
        return Err(format!("is longer than {MAX_PATTERN_BYTES} bytes"));
    }
    regex::RegexBuilder::new(pattern)
        .size_limit(1 << 20)
        .build()
        .map_err(|e| format!("does not compile: {e}"))
}

/// Check that `schema` only uses the supported keywords with well-formed
/// values. Run when a playbook is loaded.
pub fn check_schema(schema: &Value) -> Result<(), String> {
    check_at(schema, "$", 0)
}

fn check_at(schema: &Value, at: &str, depth: usize) -> Result<(), String> {
    if depth > MAX_SCHEMA_DEPTH {
        return Err(format!(
            "the schema nests deeper than {MAX_SCHEMA_DEPTH} levels at `{at}`"
        ));
    }
    let Some(obj) = schema.as_object() else {
        return Err(format!("the schema at `{at}` must be a mapping"));
    };
    for k in obj.keys() {
        if !KEYWORDS.contains(&k.as_str()) && !ANNOTATIONS.contains(&k.as_str()) {
            return Err(format!(
                "`{}` at `{at}` is not supported in a webhook input_schema (supported: {})",
                shown_key(k),
                KEYWORDS.join(", ")
            ));
        }
    }
    if let Some(t) = obj.get("type") {
        let names: Vec<&Value> = match t {
            Value::Array(a) if !a.is_empty() => a.iter().collect(),
            Value::String(_) => vec![t],
            _ => {
                return Err(format!(
                    "`type` at `{at}` must be a type name or a non-empty list of them"
                ))
            }
        };
        for n in names {
            if !n.as_str().is_some_and(|n| TYPES.contains(&n)) {
                return Err(format!("`type` at `{at}` must be one of {}", TYPES.join(", ")));
            }
        }
    }
    if let Some(e) = obj.get("enum") {
        if !e.as_array().is_some_and(|a| !a.is_empty()) {
            return Err(format!("`enum` at `{at}` must be a non-empty list"));
        }
    }
    if let Some(p) = obj.get("properties") {
        let Some(props) = p.as_object() else {
            return Err(format!("`properties` at `{at}` must be a mapping"));
        };
        for (k, s) in props {
            check_at(s, &child(at, k), depth + 1)?;
        }
    }
    if let Some(r) = obj.get("required") {
        if !r.as_array().is_some_and(|a| a.iter().all(Value::is_string)) {
            return Err(format!("`required` at `{at}` must be a list of property names"));
        }
    }
    match obj.get("additionalProperties") {
        None | Some(Value::Bool(_)) => {}
        Some(s @ Value::Object(_)) => check_at(s, &format!("{at}.*"), depth + 1)?,
        Some(_) => {
            return Err(format!(
                "`additionalProperties` at `{at}` must be true, false or a schema"
            ))
        }
    }
    if let Some(items) = obj.get("items") {
        if !items.is_object() {
            return Err(format!(
                "`items` at `{at}` must be one schema (tuple forms are not supported)"
            ));
        }
        check_at(items, &format!("{at}[]"), depth + 1)?;
    }
    for k in ["minItems", "maxItems", "minLength", "maxLength"] {
        if let Some(v) = obj.get(k) {
            if v.as_u64().is_none() {
                return Err(format!("`{k}` at `{at}` must be a non-negative integer"));
            }
        }
    }
    for k in ["minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum"] {
        if let Some(v) = obj.get(k) {
            if !v.is_number() {
                return Err(format!("`{k}` at `{at}` must be a number"));
            }
        }
    }
    if let Some(p) = obj.get("pattern") {
        let Some(p) = p.as_str() else {
            return Err(format!("`pattern` at `{at}` must be a string"));
        };
        compile(p).map_err(|e| format!("`pattern` at `{at}` {e}"))?;
    }
    Ok(())
}

/// Validate `value` against `schema` (which passed [`check_schema`]).
/// `Err` holds at most 20 messages.
pub fn validate(schema: &Value, value: &Value) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    let mut patterns = Patterns::default();
    walk(schema, value, "$", true, &mut errors, &mut patterns);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn type_matches(name: &str, v: &Value) -> bool {
    match name {
        "object" => v.is_object(),
        "array" => v.is_array(),
        "string" => v.is_string(),
        "boolean" => v.is_boolean(),
        "null" => v.is_null(),
        "number" => v.is_number(),
        // Stricter than JSON Schema (where `2.0` is an integer): the value
        // reaches the playbook as sent, and `2.0` would render as `2.0`.
        "integer" => v.is_i64() || v.is_u64(),
        _ => false,
    }
}

/// Patterns compiled once per [`validate`] call (a long array of strings
/// against one `pattern` compiles it once).
#[derive(Default)]
struct Patterns(std::collections::HashMap<String, Option<regex::Regex>>);

impl Patterns {
    fn matches(&mut self, pattern: &str, text: &str) -> bool {
        self.0
            .entry(pattern.to_string())
            .or_insert_with(|| compile(pattern).ok())
            .as_ref()
            .is_some_and(|re| re.is_match(text))
    }
}

fn walk(schema: &Value, v: &Value, at: &str, root: bool, errors: &mut Vec<String>, patterns: &mut Patterns) {
    if errors.len() >= MAX_ERRORS {
        return;
    }
    let Some(s) = schema.as_object() else { return };
    if let Some(t) = s.get("type") {
        let names: Vec<&str> = match t {
            Value::String(n) => vec![n.as_str()],
            Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
            _ => vec![],
        };
        if !names.iter().any(|n| type_matches(n, v)) {
            errors.push(format!("{at}: must be {}", names.join(" or ")));
            return;
        }
    }
    if let Some(Value::Array(allowed)) = s.get("enum") {
        if !allowed.contains(v) {
            errors.push(format!("{at}: is not one of the allowed values"));
        }
    }
    if let Some(c) = s.get("const") {
        if c != v {
            errors.push(format!("{at}: is not the required value"));
        }
    }
    match v {
        Value::String(text) => string_rules(s, text, at, errors, patterns),
        Value::Number(n) => number_rules(s, n.as_f64().unwrap_or(f64::NAN), at, errors),
        Value::Array(items) => {
            let n = items.len() as u64;
            if let Some(min) = s.get("minItems").and_then(Value::as_u64) {
                if n < min {
                    errors.push(format!("{at}: needs at least {min} item(s)"));
                }
            }
            if let Some(max) = s.get("maxItems").and_then(Value::as_u64) {
                if n > max {
                    errors.push(format!("{at}: allows at most {max} item(s)"));
                }
            }
            if let Some(item_schema) = s.get("items") {
                for (i, item) in items.iter().enumerate() {
                    walk(item_schema, item, &format!("{at}[{i}]"), false, errors, patterns);
                }
            }
        }
        Value::Object(map) => object_rules(s, map, at, root, errors, patterns),
        _ => {}
    }
}

fn string_rules(s: &Map<String, Value>, text: &str, at: &str, errors: &mut Vec<String>, patterns: &mut Patterns) {
    let len = text.chars().count() as u64;
    if let Some(min) = s.get("minLength").and_then(Value::as_u64) {
        if len < min {
            errors.push(format!("{at}: must be at least {min} character(s)"));
        }
    }
    if let Some(max) = s.get("maxLength").and_then(Value::as_u64) {
        if len > max {
            errors.push(format!("{at}: must be at most {max} character(s)"));
        }
    }
    if let Some(p) = s.get("pattern").and_then(Value::as_str) {
        if !patterns.matches(p, text) {
            errors.push(format!("{at}: does not match the required pattern"));
        }
    }
}

fn number_rules(s: &Map<String, Value>, n: f64, at: &str, errors: &mut Vec<String>) {
    let bound = |k: &str| s.get(k).and_then(Value::as_f64);
    if let Some(min) = bound("minimum") {
        if n < min {
            errors.push(format!("{at}: must be >= {min}"));
        }
    }
    if let Some(max) = bound("maximum") {
        if n > max {
            errors.push(format!("{at}: must be <= {max}"));
        }
    }
    if let Some(min) = bound("exclusiveMinimum") {
        if n <= min {
            errors.push(format!("{at}: must be > {min}"));
        }
    }
    if let Some(max) = bound("exclusiveMaximum") {
        if n >= max {
            errors.push(format!("{at}: must be < {max}"));
        }
    }
}

fn object_rules(
    s: &Map<String, Value>,
    map: &Map<String, Value>,
    at: &str,
    root: bool,
    errors: &mut Vec<String>,
    patterns: &mut Patterns,
) {
    let props = s.get("properties").and_then(Value::as_object);
    if let Some(required) = s.get("required").and_then(Value::as_array) {
        for k in required.iter().filter_map(Value::as_str) {
            if !map.contains_key(k) {
                errors.push(format!("{}: is required", child(at, k)));
            }
        }
    }
    let extra = s.get("additionalProperties");
    let closed = match extra {
        Some(Value::Bool(b)) => !b,
        Some(_) => false,
        None => root || props.is_some(),
    };
    for (k, v) in map {
        if errors.len() >= MAX_ERRORS {
            return;
        }
        match props.and_then(|p| p.get(k)) {
            Some(ps) => walk(ps, v, &child(at, k), false, errors, patterns),
            None if closed => errors.push(format!("{}: is not an allowed property", child(at, k))),
            None => {
                if let Some(extra_schema @ Value::Object(_)) = extra {
                    walk(extra_schema, v, &child(at, k), false, errors, patterns);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn order_schema() -> Value {
        json!({
            "type": "object",
            "required": ["order"],
            "properties": {
                "order": {
                    "type": "object",
                    "required": ["id", "items"],
                    "properties": {
                        "id": {"type": "string", "pattern": "^[A-Z]{2}-[0-9]+$", "maxLength": 16},
                        "priority": {"enum": ["low", "high"]},
                        "items": {
                            "type": "array",
                            "minItems": 1,
                            "maxItems": 3,
                            "items": {
                                "type": "object",
                                "properties": {
                                    "sku": {"type": "string", "minLength": 1},
                                    "qty": {"type": "integer", "minimum": 1, "maximum": 100}
                                },
                                "required": ["sku", "qty"]
                            }
                        },
                        "meta": {"type": "object"}
                    }
                },
                "note": {"type": ["string", "null"]}
            }
        })
    }

    #[test]
    fn a_valid_body_passes() {
        let s = order_schema();
        check_schema(&s).unwrap();
        let body = json!({"order": {"id": "AB-12", "priority": "high",
            "items": [{"sku": "x", "qty": 2}], "meta": {"anything": [1, {"goes": true}]}}, "note": null});
        assert_eq!(validate(&s, &body), Ok(()));
        // Stricter than JSON Schema: 2.0 is not an integer here.
        let body = json!({"order": {"id": "AB-12", "items": [{"sku": "x", "qty": 2.0}]}});
        assert_eq!(
            validate(&s, &body).unwrap_err(),
            vec!["$.order.items[0].qty: must be integer"]
        );
    }

    #[test]
    fn nested_rules_are_enforced_and_named_by_location_only() {
        let s = order_schema();
        let body = json!({
            "order": {
                "id": "secret-value-ab",
                "priority": "urgent",
                "items": [{"sku": "", "qty": 0}, {"sku": "y", "qty": 1.5, "extra": 1}],
                "unknown": true
            },
            "smuggled": "{{ workload.secret }}"
        });
        let errs = validate(&s, &body).unwrap_err();
        let all = errs.join("\n");
        for want in [
            "$.order.id: does not match the required pattern",
            "$.order.priority: is not one of the allowed values",
            "$.order.items[0].sku: must be at least 1 character(s)",
            "$.order.items[0].qty: must be >= 1",
            "$.order.items[1].qty: must be integer",
            "$.order.items[1].extra: is not an allowed property",
            "$.order.unknown: is not an allowed property",
            "$.smuggled: is not an allowed property",
        ] {
            assert!(all.contains(want), "missing `{want}` in:\n{all}");
        }
        assert!(
            !all.contains("secret-value") && !all.contains("urgent") && !all.contains("workload"),
            "{all}"
        );
    }

    #[test]
    fn required_types_counts_and_free_form_objects() {
        let s = order_schema();
        let errs = validate(&s, &json!({})).unwrap_err();
        assert_eq!(errs, vec!["$.order: is required"]);
        let errs = validate(&s, &json!({"order": {"id": "AB-1", "items": []}})).unwrap_err();
        assert_eq!(errs, vec!["$.order.items: needs at least 1 item(s)"]);
        let errs = validate(&s, &json!({"order": "nope"})).unwrap_err();
        assert_eq!(errs, vec!["$.order: must be object"]);
        // `meta` lists no properties: any keys pass; `additionalProperties: false` closes it.
        let closed = json!({"type": "object", "properties": {"m": {"type": "object", "additionalProperties": false}}});
        assert!(validate(&closed, &json!({"m": {"k": 1}})).is_err());
        // An open root with a schema for the extras.
        let open = json!({"type": "object", "additionalProperties": {"type": "integer"}});
        assert_eq!(validate(&open, &json!({"a": 1, "b": 2})), Ok(()));
        assert_eq!(
            validate(&open, &json!({"a": "x"})).unwrap_err(),
            vec!["$.a: must be integer"]
        );
    }

    #[test]
    fn odd_keys_are_quoted_and_cut() {
        let s = json!({"type": "object", "properties": {}});
        let long = "k".repeat(200);
        let errs = validate(&s, &json!({"a b": 1, long.clone(): 2})).unwrap_err();
        assert!(errs.iter().any(|e| e.starts_with("$[\"a b\"]")), "{errs:?}");
        assert!(errs.iter().all(|e| e.len() < 120), "{errs:?}");
    }

    #[test]
    fn errors_are_capped() {
        let s = json!({"type": "object", "properties": {}});
        let body: Map<String, Value> = (0..100).map(|i| (format!("k{i}"), json!(i))).collect();
        assert_eq!(validate(&s, &Value::Object(body)).unwrap_err().len(), MAX_ERRORS);
    }

    #[test]
    fn unsupported_or_malformed_schemas_are_refused() {
        for (schema, want) in [
            (json!({"oneOf": []}), "`oneOf` at `$` is not supported"),
            (
                json!({"properties": {"a": {"$ref": "#/x"}}}),
                "`$ref` at `$.a` is not supported",
            ),
            (json!({"type": "text"}), "`type` at `$` must be one of"),
            (json!({"items": [{"type": "string"}]}), "tuple forms are not supported"),
            (json!({"pattern": "("}), "`pattern` at `$` does not compile"),
            (
                json!({"maxLength": -1}),
                "`maxLength` at `$` must be a non-negative integer",
            ),
            (json!({"required": "a"}), "`required` at `$` must be a list"),
            (json!({"enum": []}), "`enum` at `$` must be a non-empty list"),
            (json!("string"), "must be a mapping"),
        ] {
            let err = check_schema(&schema).unwrap_err();
            assert!(err.contains(want), "{schema}: {err}");
        }
        let mut deep = json!({"type": "string"});
        for _ in 0..40 {
            deep = json!({"type": "object", "properties": {"a": deep}});
        }
        assert!(check_schema(&deep).unwrap_err().contains("deeper than"));
    }
}
