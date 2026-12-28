//! YAML types the CLI's local runtime executes.
//!
//! The playbook document itself (envelope, steps, `next`, loops, `set`) is
//! parsed and validated by the server's `noetl-orchestrate-core` crate since
//! 0.19.0 (plan issue #6, "one playbook language"); this crate's former
//! document model is gone.  What remains is what the local runtime needs on
//! top of the core model:
//!
//! - [`RuntimeCapabilities`] — the tool kinds and features of the local and
//!   distributed profiles.
//! - [`Executor`], [`ExecutorSpec`], [`ExecutorRequires`] — the root
//!   `executor:` block (the core grammar does not have it; the CLI lifts it
//!   out before parsing).
//! - [`Tool`], [`CmdsList`], [`AuthConfig`], [`SinkTarget`], [`SinkFormat`],
//!   [`PythonScript`], [`PythonScriptSource`] —
//!   the typed tool specs the local tools take, including the CLI-only kinds
//!   `provider`, `auth`, `sink` and `object_store`.
//! - [`CaseCondition`], [`ThenBlock`], [`SingleThen`], [`OneOrMany`],
//!   [`CaseStepRoute`], [`WhenCondition`], [`NextStep`] — legacy `case:`
//!   routing, kept for the deprecation window (removed in CLI 10.0.0).  Shapes
//!   are read strictly; unknown keys are ignored here and reported by the CLI
//!   (keys in [`CASE_ENTRY_KEYS`] and friends).

use serde::Deserialize;
use std::collections::HashMap;

/// Runtime capability set — defines what features a runtime supports.
#[derive(Debug, Clone, serde::Serialize, Deserialize)]
pub struct RuntimeCapabilities {
    pub runtime: String, // "local" or "distributed"
    pub version: String, // "noetl-runtime/1"
    pub tools: Vec<String>,
    pub features: Vec<String>,
}

impl RuntimeCapabilities {
    /// Local runtime capabilities.
    ///
    /// `tools` is the exact list of tool kinds the local runtime executes (one
    /// per [`Tool`] arm).  The CLI compares it with the server's
    /// vocabulary to tell local-only kinds (`auth`, `sink`, `provider`,
    /// `object_store`) from
    /// shared ones.
    pub fn local() -> Self {
        Self {
            runtime: "local".to_string(),
            version: "noetl-runtime/1".to_string(),
            tools: [
                "shell",
                "http",
                "playbook",
                "duckdb",
                "postgres",
                "auth",
                "sink",
                "rhai",
                "provider",
                "agent",
                "mcp",
                "noop",
                "subscription",
                "wasm",
                "python",
                "object_store",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            features: vec![
                "case_v1".to_string(),
                "case_v2".to_string(), // Rhai conditions
                "loop_v1".to_string(),
                "vars_v1".to_string(),
                "jinja2".to_string(),
            ],
        }
    }

    /// Distributed runtime capabilities.
    ///
    /// `tools` must not name a kind the server has retired. `iterator` used to
    /// be listed here; server 4.x rejects it, along with `gateway`, `gcs`,
    /// `playbooks`, `secrets` and `snowflake_transfer`
    /// (`ToolKind::retirement` in noetl-orchestrate-core 0.2). The CLI's
    /// server-mode check is what refuses a playbook; this list is what
    /// `executor.requires.tools` is compared against for the distributed profile.
    #[allow(dead_code)]
    pub fn distributed() -> Self {
        Self {
            runtime: "distributed".to_string(),
            version: "noetl-runtime/1".to_string(),
            tools: vec![
                "shell".to_string(),
                "http".to_string(),
                "postgres".to_string(),
                "duckdb".to_string(),
                "python".to_string(),
                "playbook".to_string(),
            ],
            features: vec![
                "case_v1".to_string(),
                "case_v2".to_string(),
                "loop_v1".to_string(),
                "loop_v2".to_string(), // Pagination
                "vars_v1".to_string(),
                "vars_v2".to_string(), // Cross-step results
                "sink_v1".to_string(),
                "jinja2".to_string(),
                "event_sourcing".to_string(),
            ],
        }
    }
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
/// Executor specification — runtime requirements and capabilities.
#[derive(Debug, Deserialize, Default)]
pub struct Executor {
    /// Runtime profile: local, distributed, or auto.
    #[serde(default = "default_profile")]
    pub profile: String,
    /// Semantic contract version: noetl-runtime/1.
    #[serde(default = "default_version")]
    pub version: String,
    /// Required capabilities.
    #[serde(default)]
    pub requires: Option<ExecutorRequires>,
    /// Executor spec for entry/final step configuration.
    #[serde(default)]
    pub spec: Option<ExecutorSpec>,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
/// Executor spec for workflow entry and termination control.
#[derive(Debug, Deserialize, Default, Clone)]
pub struct ExecutorSpec {
    /// Override entry step (default: workflow[0]).
    #[serde(default)]
    pub entry_step: Option<String>,
    /// Optional finalization step run after quiescence.
    #[serde(default)]
    pub final_step: Option<String>,
    /// Treat "no next match" as error (default: false = branch terminates).
    #[serde(default)]
    pub no_next_is_error: Option<bool>,
    /// Execution-wide defaults, result handling and limits.
    #[serde(default)]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<serde_json::Value>"))]
    pub policy: Option<serde_yaml::Value>,
}

pub fn default_profile() -> String {
    "auto".to_string()
}

pub fn default_version() -> String {
    "noetl-runtime/1".to_string()
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
/// Executor requirements.
#[derive(Debug, Deserialize, Default)]
pub struct ExecutorRequires {
    /// Required tool kinds.
    #[serde(default)]
    pub tools: Vec<String>,
    /// Required features.
    #[serde(default)]
    pub features: Vec<String>,
}

/// A short description of a YAML value for error messages.
fn describe_yaml(value: &serde_yaml::Value) -> String {
    use serde_yaml::Value;
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => format!("the boolean {b}"),
        Value::Number(n) => format!("the number {n}"),
        Value::String(s) => format!("the string {s:?}"),
        Value::Sequence(_) => "a list".to_string(),
        Value::Mapping(_) => "a map".to_string(),
        Value::Tagged(t) => format!("a value tagged {}", t.tag),
    }
}

/// One value or a list of them (`next: {step: a}` / `next: [{step: a}]`).
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum OneOrMany<T> {
    // First, so a sequence is never read as `One`.
    /// A list of values.
    Many(Vec<T>),
    /// A single value.
    One(T),
}

impl<T> OneOrMany<T> {
    /// The values, one or many, as a slice.
    pub fn as_slice(&self) -> &[T] {
        match self {
            OneOrMany::Many(v) => v,
            OneOrMany::One(t) => std::slice::from_ref(t),
        }
    }
}

// `case:` is deprecated and local-only (the server rejects it outright).  The
// case entry (see [`CaseCondition`]) and everything under a case `then:` /
// `else:` is read by SHAPE: a missing required key, a scalar where a route
// belongs, a wrong type or two conditions on one entry is a parse error that
// names its path.  Unknown keys follow the playbook-wide policy (owner
// decision: warnings until 10.0.0): the parser ignores them, and the CLI's
// dialect check reports each one with its path as a `warning[dialect]:`, an
// error under `--strict` / `NOETL_LOCAL_STRICT=1`.  The key sets are public
// ([`CASE_ENTRY_KEYS`] and friends) so that check and this parser agree.
//
// The routes are stored as [`NextStep`], which the runner already executes,
// but they are read through the shapes below instead of `NextStep`'s
// permissive untagged `Deserialize`, which stays as it is for a step's own
// `next:`.  The `Case*` types are the schema of that reading.

/// Keys of a `case:` entry ([`CaseCondition`]).  Any other key is ignored and
/// reported as a dialect warning.
pub const CASE_ENTRY_KEYS: &[&str] = &["when", "rhai", "when_rhai", "then", "else"];
/// Keys of the map form of a case `then:` ([`SingleThen`]).
pub const CASE_THEN_MAP_KEYS: &[&str] = &["next", "pipe"];
/// Keys of a case route with `step` ([`CaseStepRoute`]).
pub const CASE_STEP_ROUTE_KEYS: &[&str] = &["step", "when", "args"];
/// Keys of a legacy `{when, then: [...]}` case route (no `step`).
pub const CASE_CONDITIONAL_ROUTE_KEYS: &[&str] = &["when", "then"];
/// Keys of a legacy `{next: [...]}` case route (no `step`, no `then`).
pub const CASE_NEXT_ROUTE_KEYS: &[&str] = &["next"];

/// The key set that applies to a case route map.  A route is classified by
/// key presence, `step` first, then `then`, then `next` (the order the parser
/// uses); `None` when it has none of them, which the parser refuses.
pub fn case_route_keys(route: &serde_yaml::Mapping) -> Option<&'static [&'static str]> {
    let has = |key: &str| route.contains_key(serde_yaml::Value::from(key));
    if has("step") {
        Some(CASE_STEP_ROUTE_KEYS)
    } else if has("then") {
        Some(CASE_CONDITIONAL_ROUTE_KEYS)
    } else if has("next") {
        Some(CASE_NEXT_ROUTE_KEYS)
    } else {
        None
    }
}

/// A case route: `{step, when?, args?}`.  Other keys are ignored (and
/// reported by the CLI's dialect check).
#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct CaseStepRoute {
    /// The step to route to.
    pub step: String,
    /// Route only when this condition is true; no `when` routes always.
    #[serde(default)]
    pub when: Option<String>,
    /// Arguments handed to the target step.
    #[serde(default)]
    #[cfg_attr(
        feature = "json-schema",
        schemars(with = "Option<serde_json::Map<String, serde_json::Value>>")
    )]
    pub args: Option<HashMap<String, serde_yaml::Value>>,
}

/// Schema of one route inside a case `then:` / `else:` block.
#[cfg(feature = "json-schema")]
#[derive(schemars::JsonSchema)]
#[schemars(untagged)]
#[allow(dead_code)]
pub enum CaseRoute {
    /// `{step: name, when?: cond, args?: {...}}`.
    Step(CaseStepRoute),
    /// Legacy `{when: cond, then: [routes]}`; `when` is required.
    Conditional(CaseConditionalRoute),
    /// Legacy `{next: [routes]}`.
    Next(CaseNextRoute),
}

/// Review r5: the schema dispatches a route like the parser does
/// ([`case_route_keys`]: `step`, then `then`, then `next`, by key presence).
/// `CaseRoute` is an `anyOf`, so each lower-priority branch must refuse a map
/// that holds a higher-priority key, whatever its value; otherwise
/// `{step: 1, next: [...]}` would validate through the `next` branch while the
/// parser reads it as a step route and refuses it.  Unknown keys stay open.
#[cfg(feature = "json-schema")]
fn exclude_keys(schema: &mut schemars::Schema, keys: &[&str]) {
    let any: Vec<serde_json::Value> = keys.iter().map(|k| serde_json::json!({ "required": [k] })).collect();
    let not = match any.as_slice() {
        [one] => one.clone(),
        _ => serde_json::json!({ "anyOf": any }),
    };
    schema.insert("not".to_string(), not);
}

/// A `{then: ...}` route is only read as such without `step`.
#[cfg(feature = "json-schema")]
fn case_conditional_route_dispatch(schema: &mut schemars::Schema) {
    exclude_keys(schema, &["step"]);
}

/// A `{next: ...}` route is only read as such without `step` or `then`.
#[cfg(feature = "json-schema")]
fn case_next_route_dispatch(schema: &mut schemars::Schema) {
    exclude_keys(schema, &["step", "then"]);
}

/// Schema of a legacy conditional route inside a case block.
#[cfg(feature = "json-schema")]
#[derive(schemars::JsonSchema)]
#[schemars(transform = case_conditional_route_dispatch)]
#[allow(dead_code)]
pub struct CaseConditionalRoute {
    /// The condition; without it the routes below would never run.
    pub when: String,
    /// Routes taken when `when` is true (at least one).
    #[schemars(length(min = 1))]
    pub then: Vec<CaseRoute>,
}

/// Schema of a legacy `{next: [...]}` route inside a case block.
#[cfg(feature = "json-schema")]
#[derive(schemars::JsonSchema)]
#[schemars(transform = case_next_route_dispatch)]
#[allow(dead_code)]
pub struct CaseNextRoute {
    /// The routes (at least one).
    #[schemars(length(min = 1))]
    pub next: Vec<CaseRoute>,
}

/// Schema of `then: {next: ...}`: one route or a non-empty list.
#[cfg(feature = "json-schema")]
#[derive(schemars::JsonSchema)]
#[schemars(untagged)]
#[allow(dead_code)]
pub enum CaseNext {
    /// A list of routes (at least one).
    Many(#[schemars(length(min = 1))] Vec<CaseRoute>),
    /// A single route.
    One(CaseRoute),
}

/// Review r8: a non-string key (`42:`, `true:`, `? [a, b]`) can never be one
/// of the known keys, so on a case entry, a `then:` map or a route it is an
/// unknown key like any other: dropped here before the typed reading (whose
/// field visitor only takes strings and would refuse the whole block), and
/// reported by the CLI's dialect check with its path (a warning, an error
/// under strict).  Only the wrapper's own keys are filtered; values (`args`
/// included) are read as they are.
fn string_keys_only(value: serde_yaml::Value) -> serde_yaml::Value {
    match value {
        serde_yaml::Value::Mapping(map) => {
            serde_yaml::Value::Mapping(map.into_iter().filter(|(k, _)| k.is_string()).collect())
        }
        other => other,
    }
}

/// Read one case route by shape.  `at` is its path inside the case
/// (`then[0]`, `else[1].then[0]`, ...), used in every error.  Unknown keys are
/// ignored here; the CLI reports them (see [`case_route_keys`]).
fn case_route(value: serde_yaml::Value, at: &str) -> Result<NextStep, String> {
    use serde_yaml::Value;

    #[derive(Deserialize)]
    struct Conditional {
        when: String,
        then: Value,
    }
    #[derive(Deserialize)]
    struct Next {
        next: Value,
    }

    let Value::Mapping(map) = &value else {
        return Err(format!(
            "{at}: a route must be a map such as `{{step: name}}`, got {}",
            describe_yaml(&value)
        ));
    };
    let err = |e: serde_yaml::Error| format!("{at}: {e}");
    let keys = case_route_keys(map);
    if keys == Some(CASE_STEP_ROUTE_KEYS) {
        let r: CaseStepRoute = serde_yaml::from_value(string_keys_only(value)).map_err(err)?;
        Ok(NextStep::Canonical {
            step: r.step,
            when_condition: r.when,
            args: r.args,
        })
    } else if keys == Some(CASE_CONDITIONAL_ROUTE_KEYS) {
        let r: Conditional = serde_yaml::from_value(string_keys_only(value)).map_err(err)?;
        Ok(NextStep::Conditional {
            when: Some(r.when),
            then: case_routes(r.then, &format!("{at}.then"))?,
        })
    } else if keys == Some(CASE_NEXT_ROUTE_KEYS) {
        let r: Next = serde_yaml::from_value(string_keys_only(value)).map_err(err)?;
        Ok(NextStep::NextAction {
            next: case_routes(r.next, &format!("{at}.next"))?,
        })
    } else {
        let keys: Vec<String> = map
            .keys()
            .map(|k| k.as_str().map_or_else(|| describe_yaml(k), |s| format!("`{s}`")))
            .collect();
        let got = if keys.is_empty() {
            "an empty map".to_string()
        } else {
            format!("keys {}", keys.join(", "))
        };
        Err(format!(
            "{at}: a route needs `step`, `when` + `then`, or `next`; got {got}"
        ))
    }
}

/// Read a list of case routes (see [`case_route`]).
fn case_routes(value: serde_yaml::Value, at: &str) -> Result<Vec<NextStep>, String> {
    match value {
        serde_yaml::Value::Sequence(items) => items
            .into_iter()
            .enumerate()
            .map(|(i, item)| case_route(item, &format!("{at}[{i}]")))
            .collect(),
        other => Err(format!("{at}: must be a list of routes, got {}", describe_yaml(&other))),
    }
}

/// `else:` of a case, read like `then:`; `else: ~` is the same as no `else`.
fn de_case_else<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Vec<NextStep>>, D::Error> {
    match serde_yaml::Value::deserialize(deserializer)? {
        serde_yaml::Value::Null => Ok(None),
        value => case_routes(value, "else")
            .map(Some)
            .map_err(|e| serde::de::Error::custom(format!("`else:` list: {e}"))),
    }
}

/// The map form of a case `then:` block: `then: {next: ...}`.
///
/// `next` is required, here and in every route below it, so a scalar or a
/// missing `next` fails when the playbook loads instead of matching the case
/// and routing nowhere.  Unknown keys are ignored and reported by the CLI.
/// `pipe` is not allowed: the local runtime refuses it when the playbook
/// loads (`pipe: ~` included) and the server has no `case:`.
#[derive(Debug)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "json-schema", schemars(transform = forbid_single_then_pipe))]
pub struct SingleThen {
    /// Where the matched case routes: one route or a non-empty list.
    #[cfg_attr(feature = "json-schema", schemars(with = "CaseNext"))]
    pub next: OneOrMany<NextStep>,
    // Parsed so the load-time error can name it.
    // `Some` whenever the key is present: `pipe: ~` is `Some(Null)`.
    // Not in the schema as a usable property: `forbid_single_then_pipe`
    // publishes it as `pipe: false`, so no value (null included) validates.
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    pub pipe: Option<serde_yaml::Value>,
}

/// Review r4: the schema must refuse what every local load refuses.  The
/// object stays open (unknown keys are dialect warnings), so leaving `pipe`
/// out is not enough; `"pipe": false` rejects any value, `null` included.
#[cfg(feature = "json-schema")]
fn forbid_single_then_pipe(schema: &mut schemars::Schema) {
    if let Some(props) = schema.get_mut("properties").and_then(|p| p.as_object_mut()) {
        props.insert("pipe".to_string(), serde_json::Value::Bool(false));
    }
}

// Deserialized by shape (a sequence is always `List`, a map is always
// `Single`) rather than by trying variants in order, so an error says what was
// wrong with the block instead of "did not match any variant".  The list form
// used to be unreachable: a free-form `Single(Value)` came first and swallowed
// every sequence.
/// A case `then:` block: a non-empty list of routes, or a `{next: ...}` map.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "json-schema", schemars(untagged))]
#[derive(Debug)]
pub enum ThenBlock {
    /// List of routes: `then: [{step: a}, ...]`.
    List(#[cfg_attr(feature = "json-schema", schemars(with = "Vec<CaseRoute>", length(min = 1)))] Vec<NextStep>),
    /// Map form: `then: {next: ...}`.
    Single(SingleThen),
}

impl<'de> Deserialize<'de> for ThenBlock {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        use serde_yaml::Value;

        #[derive(Deserialize)]
        struct Map {
            next: Value,
            // Key presence, not value: `pipe: ~` is `Some(Null)` and is
            // refused like any other `pipe`.
            #[serde(default, deserialize_with = "present")]
            pipe: Option<Value>,
        }
        fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
            Value::deserialize(deserializer).map(Some)
        }

        let value = Value::deserialize(deserializer)?;
        match value {
            Value::Sequence(_) => case_routes(value, "then")
                .map(ThenBlock::List)
                .map_err(|e| D::Error::custom(format!("`then:` list: {e}"))),
            Value::Mapping(_) => {
                let map_err = |e: String| D::Error::custom(format!("`then:` map: {e}"));
                let map: Map = serde_yaml::from_value(string_keys_only(value)).map_err(|e| map_err(e.to_string()))?;
                let next = match map.next {
                    Value::Sequence(_) => OneOrMany::Many(case_routes(map.next, "then.next").map_err(map_err)?),
                    Value::Mapping(_) => OneOrMany::One(case_route(map.next, "then.next").map_err(map_err)?),
                    other => {
                        return Err(map_err(format!(
                            "then.next: must be a route map or a list of routes, got {}",
                            describe_yaml(&other)
                        )))
                    }
                };
                Ok(ThenBlock::Single(SingleThen { next, pipe: map.pipe }))
            }
            other => Err(D::Error::custom(format!(
                "`then:` must be a list of routes or a `{{next: ...}}` map, got {}",
                describe_yaml(&other)
            ))),
        }
    }
}

// Two conditions at once is a load-time error: the derived reading (a
// flattened untagged condition) silently picked one.  Any other key (`els:`
// beside `when` / `then`) is ignored here and reported by the CLI's dialect
// check, with its path, as a warning (an error under `--strict`).
/// One entry of a step's `case:` list: exactly one condition (`when`, `rhai`
/// or its alias `when_rhai`), `then:` and an optional `else:`.  Other keys
/// are ignored, and the CLI reports them as dialect warnings.
// Deserialized by hand (below), so the field attributes are schemars-only.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug)]
pub struct CaseCondition {
    #[cfg_attr(feature = "json-schema", schemars(flatten, with = "CaseWhenSchema"))]
    pub when: WhenCondition,
    pub then: ThenBlock,
    /// Routes taken when the condition is false (a non-empty list), read like
    /// `then:`.
    #[cfg_attr(
        feature = "json-schema",
        schemars(rename = "else", default, with = "Option<Vec<CaseRoute>>", length(min = 1))
    )]
    pub else_steps: Option<Vec<NextStep>>,
}

impl<'de> Deserialize<'de> for CaseCondition {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_yaml::Value::deserialize(deserializer)?;
        CaseCondition::try_from(value).map_err(serde::de::Error::custom)
    }
}

impl TryFrom<serde_yaml::Value> for CaseCondition {
    type Error = String;

    fn try_from(value: serde_yaml::Value) -> Result<Self, String> {
        use serde_yaml::Value;

        /// The derived reading, used once the keys are known to be valid.
        #[derive(Deserialize)]
        struct Raw {
            #[serde(flatten)]
            when: WhenCondition,
            then: ThenBlock,
            #[serde(rename = "else")]
            #[serde(default, deserialize_with = "de_case_else")]
            else_steps: Option<Vec<NextStep>>,
        }

        const ALLOWED: &str = "`when` (or `rhai`), `then` and `else`";

        let Value::Mapping(map) = &value else {
            return Err(format!(
                "case entry: must be a map with {ALLOWED}, got {}",
                describe_yaml(&value)
            ));
        };
        // Unknown keys are not refused here: the CLI's dialect check reports
        // them against `CASE_ENTRY_KEYS` (a warning, an error under strict).
        let conditions: Vec<&str> = ["when", "rhai", "when_rhai"]
            .into_iter()
            .filter(|k| map.contains_key(Value::from(*k)))
            .collect();
        match conditions.as_slice() {
            [] => {
                return Err(format!(
                    "case entry: needs a condition: `when`, `rhai` or `when_rhai` (keys: {})",
                    map.keys()
                        .map(|k| k.as_str().map_or_else(|| describe_yaml(k), |s| format!("`{s}`")))
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            }
            [one] => {
                if let Some(v) = map.get(Value::from(*one)).filter(|v| !v.is_string()) {
                    return Err(format!(
                        "case entry: `{one}` must be a string, got {}",
                        describe_yaml(v)
                    ));
                }
            }
            many => {
                return Err(format!(
                    "case entry: `{}` together; give exactly one condition",
                    many.join("` and `")
                ))
            }
        }
        let raw: Raw = serde_yaml::from_value(string_keys_only(value)).map_err(|e| e.to_string())?;
        Ok(CaseCondition {
            when: raw.when,
            then: raw.then,
            else_steps: raw.else_steps,
        })
    }
}

/// Schema of a case entry's condition: exactly one of `when`, `rhai` or
/// `when_rhai` (an alias of `rhai`), the rule the parser applies.  The parser
/// counts conditions by key PRESENCE, so each branch also refuses the other two
/// keys whatever their value (review r5): with `oneOf` alone,
/// `{when: "{{ x }}", rhai: null}` matched exactly one branch and validated.
#[cfg(feature = "json-schema")]
struct CaseWhenSchema;

#[cfg(feature = "json-schema")]
impl schemars::JsonSchema for CaseWhenSchema {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "CaseWhen".into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        const KEYS: [&str; 3] = ["when", "rhai", "when_rhai"];
        let branch = |key: &str, description: &str| {
            let others: Vec<serde_json::Value> = KEYS
                .iter()
                .filter(|k| **k != key)
                .map(|k| serde_json::json!({ "required": [k] }))
                .collect();
            serde_json::json!({
                "type": "object",
                "description": description,
                "properties": { key: { "type": "string" } },
                "required": [key],
                "not": { "anyOf": others },
            })
        };
        schemars::json_schema!({
            "oneOf": [
                branch("when", "Simple template string condition (Jinja2-style)."),
                branch("rhai", "Rhai expression for complex conditions."),
                branch("when_rhai", "Alias of `rhai`."),
            ]
        })
    }
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
/// Condition that can be either a simple template string or Rhai code.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum WhenCondition {
    /// Rhai expression for complex conditions.
    Rhai {
        #[serde(alias = "when_rhai")]
        rhai: String,
    },
    /// Simple template string condition (Jinja2-style).
    Simple { when: String },
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Tool {
    Shell {
        /// `command:` (the server's `ToolSpec` field, the canonical form):
        /// ONE process. A multi-line value is one script, so a variable set
        /// on line 1 is visible on line 2 (noetl/tools#126).
        #[serde(default)]
        command: Option<String>,
        /// `cmds:` (CLI spelling). A string is one process, like `command:`;
        /// a list runs each entry as its own process, in order, stopping at
        /// the first failure. Setting both `command` and `cmds` is an error.
        #[serde(default)]
        cmds: CmdsList,
        /// Working directory of every process (noetl-tools `ShellConfig.cwd`).
        /// Rendered; a relative path resolves against the playbook's
        /// directory (like a DuckDB `db:` or a file sink), `~` expands.
        /// Unset: the CLI's own working directory, as before.
        #[serde(default)]
        cwd: Option<String>,
        /// Extra environment variables (noetl-tools `ShellConfig.env`), set
        /// after the inherited environment.  Keys and values are rendered
        /// and string values typed like the server's renderer types them
        /// (`"null"` or blank is null, `" 3 "` the number 3), keeping
        /// surrounding whitespace while a value stays a string; a string,
        /// number or bool becomes its text, null becomes `""`, an object or
        /// array is an error (`tools_bridge::shell_env`).
        #[serde(default)]
        env: HashMap<String, serde_json::Value>,
        /// Kill each process after this many seconds; the step then fails
        /// with `Command failed with exit code: unknown (Execution timed out
        /// after N seconds)`.  Unset: no limit, as before.  A whole number,
        /// or a template (`"{{ workload.timeout }}"`) the runner renders and
        /// [`option_timeout_seconds`] checks at dispatch; `0` is passed to
        /// noetl-tools as is (a zero-second limit).
        #[serde(default, deserialize_with = "template_timeout")]
        #[cfg_attr(feature = "json-schema", schemars(with = "Option<TemplateOr<u64>>"))]
        timeout_seconds: Option<serde_json::Value>,
        /// Interpreter run as `<shell> -c <command>`.  Unset: `bash` (the
        /// local default since the start; noetl-tools defaults to `sh`).
        #[serde(default)]
        shell: Option<String>,
        /// Capture stdout / stderr (default `true`).  With `false` the process
        /// writes straight to the CLI's own stdout / stderr (not scrubbed),
        /// and the step result is empty.  A boolean or a template
        /// ([`option_bool`] checks the rendered value).
        #[serde(default, deserialize_with = "template_capture")]
        #[cfg_attr(feature = "json-schema", schemars(with = "Option<TemplateOr<bool>>"))]
        capture: Option<serde_json::Value>,
    },
    Http {
        #[serde(default = "default_method")]
        method: String,
        url: String,
        #[serde(default)]
        headers: HashMap<String, String>,
        #[serde(default)]
        params: HashMap<String, String>,
        /// Any JSON shape, as on the server/worker (review r9 #3): an
        /// object, array or scalar is sent as JSON; a string is sent as JSON
        /// when it parses as JSON, else verbatim (see
        /// `tools_bridge::http_body_value`).
        #[serde(default)]
        body: Option<serde_json::Value>,
        /// Any JSON shape, sent as a JSON body (noetl-tools `HttpConfig.json`).
        /// Typed like `body:`, but strings keep their surrounding whitespace
        /// (no trim).  At most one of `body` / `json` / `form`.
        #[serde(default)]
        json: Option<serde_json::Value>,
        /// Form fields, sent `application/x-www-form-urlencoded`
        /// (noetl-tools `HttpConfig.form`).  Keys and string values are
        /// rendered and typed like shell `env:` values (surrounding
        /// whitespace kept while a value stays a string); numbers and bools
        /// are sent as their text, null (also `"null"` or blank) drops the
        /// field.
        #[serde(default)]
        form: Option<HashMap<String, serde_json::Value>>,
        /// Request timeout (default: the client's 30 s).  A whole number or
        /// a template, like the shell `timeout_seconds:`.
        #[serde(default, deserialize_with = "template_timeout")]
        #[cfg_attr(feature = "json-schema", schemars(with = "Option<TemplateOr<u64>>"))]
        timeout_seconds: Option<serde_json::Value>,
        /// Follow 3xx redirects (default `true`).  With `false` the 3xx
        /// response is the step result (`{"status": 302, ...}`).  A boolean
        /// or a template.
        #[serde(default, deserialize_with = "template_follow_redirects")]
        #[cfg_attr(feature = "json-schema", schemars(with = "Option<TemplateOr<bool>>"))]
        follow_redirects: Option<serde_json::Value>,
        /// How the response body is read: `json` (default; a body that is not
        /// JSON stays a string), `text`, or `binary` (`{"base64", "size"}`).
        /// One of those or a template ([`option_response_type`]).
        #[serde(default, deserialize_with = "template_response_type")]
        #[cfg_attr(feature = "json-schema", schemars(with = "Option<TemplateOr<HttpResponseType>>"))]
        response_type: Option<serde_json::Value>,
        /// Deprecated no-op, accepted for backward compatibility: the result
        /// always carries the response `headers` now (noetl/cli#133), names
        /// lowercased, credentials-bearing headers redacted.
        #[serde(default)]
        expose_response_headers: bool,
        /// An auth block, or a bare credential alias (`auth: my_api`) whose
        /// stored value decides the header (`tools_bridge::resolve_http_auth_header_in`).
        #[serde(default, deserialize_with = "http_auth")]
        #[cfg_attr(feature = "json-schema", schemars(with = "Option<HttpAuthSchema>"))]
        auth: Option<AuthConfig>,
    },
    Playbook {
        path: String,
        /// Legacy args field (DSL v1) — deprecated in favor of input.
        #[serde(default)]
        args: HashMap<String, String>,
        /// Canonical input field (DSL v2) — takes precedence over args.
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        input: HashMap<String, serde_yaml::Value>,
        /// When `true`, the step's result is the child playbook's result, so
        /// the parent can read it as `{{ <step>.result }}` and in `vars:`.
        /// Same field and opt-in default as the cluster's `kind: playbook`
        /// (noetl-tools `PlaybookConfig::return_result`, noetl/ai-meta#136),
        /// so one playbook behaves the same on both runtimes.  Default
        /// `false` keeps the historical local behaviour: no result.
        #[serde(default)]
        return_result: bool,
        /// Child step whose result is returned when `return_result` is set.
        /// Unset: the last child step that produced a result (the child
        /// run's `final_result`).  Naming a step the child never ran is an
        /// error, not an empty result.
        #[serde(default)]
        result_step: Option<String>,
    },
    #[serde(rename = "duckdb")]
    DuckDb {
        /// `db_path:` is the worker's spelling (noetl-tools `DuckdbConfig`).
        #[serde(default = "default_duckdb_path", alias = "db_path")]
        db: String,
        /// `command:` (the server's `ToolSpec` field, the canonical form): the
        /// SQL to run.
        #[serde(default)]
        command: Option<String>,
        /// `query:` (CLI spelling, alias of `command`; noetl-tools aliases them
        /// too).  Setting both, or neither, is an error at dispatch.
        #[serde(default)]
        query: Option<String>,
        /// Positional parameters, any JSON value (noetl-tools binds
        /// `Vec<serde_json::Value>`).
        #[serde(default)]
        params: Vec<serde_json::Value>,
    },
    /// `kind: postgres` — run through noetl-tools' `PostgresTool`, the code
    /// the worker runs (noetl/cli#145).  The fields are the tool's
    /// `PostgresConfig` plus the worker's credential slots (`auth` /
    /// `credential`).  The CLI resolves the connection itself (see
    /// `tools_bridge::postgres_connection_string`) and hands the tool one
    /// `connection_string`; `auth` / `credential` never reach the tool.
    ///
    /// Result: the tool's `data`, exactly as the worker exposes it at step
    /// level (`{{ step.rows }}`): `{columns, rows, row_count}` for a statement
    /// that returns rows (`SELECT`, `WITH … SELECT`, and since noetl-tools
    /// 6.2.2 also `INSERT` / `UPDATE` / `DELETE … RETURNING`, which add
    /// `affected_rows`), else `{affected_rows}`. The server's row
    /// description decides, not the statement text.
    Postgres {
        /// `command:` (the server's `ToolSpec` field, the canonical form): the
        /// SQL to run.  Several `;`-separated statements run in order when
        /// `params` is empty (noetl-tools runs the leading ones with the
        /// simple protocol, the last one with `query` / `execute`).
        #[serde(default)]
        command: Option<String>,
        /// `query:` (alias of `command`; noetl-tools aliases them too).
        /// Setting both, or neither, is an error at dispatch.
        #[serde(default)]
        query: Option<String>,
        /// Positional parameters (`$1`, `$2`, ...), bound by the tool, never
        /// spliced into the SQL.  A YAML string binds as text, byte for byte
        /// (rendered, never retyped: see
        /// `tools_bridge::postgres_render_params`); a YAML number / boolean /
        /// null binds with its type; a YAML list or map as its JSON text.
        #[serde(default)]
        params: Vec<serde_json::Value>,
        /// Credential alias (a string), resolved from the local credential
        /// store: a DSN or a JSON object of connection fields.  An `auth:`
        /// block is refused: the worker reads only a string alias here.
        #[serde(default, deserialize_with = "pg_credential_alias")]
        auth: Option<String>,
        /// The v10 spelling of the alias slot; `auth` wins when both keys are
        /// set (as on the worker), even when `auth` is empty (an error then).
        #[serde(default, deserialize_with = "pg_credential_alias")]
        credential: Option<String>,
        /// A full DSN (`postgresql://...` or libpq `key=value`), used as
        /// written, as on the worker (`build_connection_string` returns it
        /// as-is): when it is set, `auth` / `credential` and the explicit
        /// fields below are ignored (`noetl dsl validate` names the ignored
        /// keys).  Rendered without trimming.  `Debug` redacts it.
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "Option<String>"))]
        connection_string: Option<SecretString>,
        #[serde(default)]
        host: Option<String>,
        /// A number or a string holding one (templates render to strings).
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        port: Option<serde_yaml::Value>,
        #[serde(default)]
        database: Option<String>,
        #[serde(default)]
        user: Option<String>,
        /// Used literally (the worker first looks it up as a secret name).
        /// Set, even to `""`, it replaces a credential's password.  Rendered
        /// without trimming.  `Debug` redacts it.
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "Option<String>"))]
        password: Option<SecretString>,
        /// `SET search_path TO <schema>` before the statement (the tool's,
        /// spliced unquoted, so it is checked to be a comma-separated list of
        /// identifiers: `tools_bridge::postgres_check_schema`).
        #[serde(default)]
        schema: Option<String>,
        /// Rows as objects keyed by column (default) or as arrays.  A boolean,
        /// or a template (`"{{ workload.objects }}"`, as the server accepts)
        /// that the runner renders and `tools_bridge::postgres_as_objects`
        /// checks at dispatch.  A literal string other than true / false is
        /// refused at load.
        #[serde(default, deserialize_with = "pg_as_objects")]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        as_objects: Option<serde_json::Value>,
    },
    Auth {
        provider: String,
        #[serde(default)]
        scopes: Vec<String>,
        #[serde(default)]
        project: Option<String>,
    },
    Sink {
        target: SinkTarget,
        #[serde(default)]
        format: SinkFormat,
    },
    Rhai {
        code: String,
        #[serde(default)]
        args: HashMap<String, String>,
    },
    /// `kind: python`: the worker's semantics (noetl-tools 6.4.0
    /// `PythonTool`, whose `PythonConfig` these fields are).  The script runs
    /// in a wrapper that reads `{args, variables, execution_id, step}` from
    /// stdin, binds each arg as a global and the whole map as `input_data`,
    /// accepts a top-level `return`, calls a legacy `main(...)` when the
    /// code sets no `result`, and emits the `result` global as JSON
    /// (`tools_bridge::python_wrapper_script`).
    ///
    /// Result: the captured `result` value, else `{stdout, stderr}`.  A
    /// nonzero exit fails the step with the scrubbed output tail; a
    /// `timeout_seconds` kills the interpreter's whole process group (Unix).
    Python {
        /// The script (flat form).  Rendered verbatim (no trim, no typing);
        /// wins over `script:` when both are set, as on the worker.
        #[serde(default)]
        code: Option<String>,
        /// The richer script block: `{uri, source: {type: inline | file |
        /// gcs | http, code, auth, endpoint, method, timeout}}`.  A `file`
        /// `uri` that is relative resolves against the playbook's directory.
        #[serde(default)]
        script: Option<PythonScript>,
        /// Arguments (`input:` is the DSL's spelling, `args:` the legacy
        /// alias; the worker aliases them the same way).  Values render typed,
        /// structures are kept, and a key or value that stays a string keeps
        /// its surrounding whitespace.  In a loop body the iteration's `<iterator>`,
        /// `_index` and `_total` are added (over authored keys), like the
        /// server's iteration command.  An explicit null is no arguments (the
        /// server omits it and noetl-tools defaults `args` to an empty map).
        #[serde(default, alias = "input", deserialize_with = "python_args")]
        args: HashMap<String, serde_json::Value>,
        /// Interpreter.  Absent: `$PYTHON_PATH`, else `python3` (the worker's
        /// default).  Rendered; a value that is or renders blank / `null` is
        /// refused, as the worker refuses the null the server types it to; an
        /// explicit YAML null (`python: ~`) is refused at load for the same
        /// reason.
        #[serde(default, deserialize_with = "python_interpreter_field")]
        python: Option<String>,
        /// Extra environment variables, set after the filtered inherited
        /// environment.  Rendered and typed like the shell `env:`, but not
        /// coerced: each value must stay a string, since the worker's
        /// `PythonConfig.env` is a string map (`tools_bridge::python_env`).
        #[serde(default)]
        env: HashMap<String, serde_json::Value>,
        /// Kill the interpreter (and its process group, on Unix) after this
        /// many seconds.  A whole number or a template, like the shell
        /// `timeout_seconds:`.
        #[serde(default, deserialize_with = "template_timeout")]
        #[cfg_attr(feature = "json-schema", schemars(with = "Option<TemplateOr<u64>>"))]
        timeout_seconds: Option<serde_json::Value>,
        /// Working directory; rendered, resolved like the shell `cwd:`
        /// (relative to the playbook's directory, `~` expands).
        #[serde(default)]
        cwd: Option<String>,
    },
    /// Cloud provider operation (`kind: provider`) — dispatched through the
    /// noetl-tools `ProviderTool`.  The CLI captures the provider block's
    /// fields loosely (`serde_yaml::Value` for the nested / polymorphic ones)
    /// and hands the assembled, template-rendered config to the tool, which
    /// owns the action grammar, plan/apply, and LRO polling.  Local mode runs
    /// the same tool the distributed worker does — see `tools_bridge`.
    Provider {
        provider: String,
        #[serde(default)]
        runtime: Option<String>,
        action: String,
        #[serde(default)]
        service: Option<String>,
        /// `bool` or a template string (`"{{ ... }}"`) — resolved by the tool.
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        dry_run: Option<serde_yaml::Value>,
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        input: Option<serde_yaml::Value>,
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        poll: Option<serde_yaml::Value>,
        /// Config-level API endpoint override (Round 3) — testing / emulators
        /// only.  A base URL string or `{crm,billing,serviceusage}` object; lets
        /// a playbook be validated offline against wiremock / an emulator.
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        endpoint: Option<serde_yaml::Value>,
        /// Ownership / stack label (Round 3, Fork 1) — scopes the resource
        /// ownership + drift + orphan projection.
        #[serde(default)]
        stack: Option<String>,
        /// Destroy / adopt confirmation digest (Round 3 destroy + Round 4 adopt)
        /// — required to apply a destroy verb or an `adopt`; must equal the
        /// `plan_digest` from a reviewed dry-run.
        #[serde(default)]
        confirm: Option<String>,
        /// Reconciliation policy (Round 4) — `report` (default) / `enforce` /
        /// `adopt`.  Governs how a drifted mutating ensure action is handled.
        #[serde(default)]
        reconcile: Option<String>,
        /// Last-known-desired spec for this resource's URN (Round 4), supplied by
        /// the caller's EHDB raw-eventlog-tier fold.  Used by `report` / `adopt`
        /// to compute the desired-vs-actual diff; absent → untracked / import.
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        known_desired: Option<serde_yaml::Value>,
        /// Multi-org / multi-billing wrong-target guard (Stage-1 safety) —
        /// `{ require_org, require_org_display_name, require_billing_account }`.
        /// Pins the organization + billing account a run may touch; a mismatch
        /// is refused structurally (offline) and, in apply mode, live.
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        guard: Option<serde_yaml::Value>,
        /// Provider auth block (apply mode only).  Captured raw and mapped to
        /// the noetl-tools `AuthConfig` at dispatch; dry-run ignores it.
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        auth: Option<serde_yaml::Value>,
    },
    /// AI agent step (`kind: agent`) — a native Claude tool-use loop run by
    /// the noetl-tools `AgentSession`.  The CLI drives the loop turn by turn
    /// and runs each tool the model calls as a sub-playbook (the tool entry's
    /// `playbook:` binding), so agent tools are ordinary playbooks.
    Agent {
        /// Agent framework: `claude`, `claude-code` or `remote`.
        framework: String,
        /// Required for `claude` / `claude-code`; unused by `remote`.
        #[serde(default)]
        model: String,
        /// Required for `claude` / `claude-code`; `remote`'s default message.
        #[serde(default)]
        prompt: String,
        #[serde(default)]
        system: Option<String>,
        #[serde(default)]
        max_turns: Option<u32>,
        #[serde(default)]
        max_tokens: Option<u32>,
        #[serde(default)]
        temperature: Option<f64>,
        /// API base URL override — tests / API-compatible gateways only.
        #[serde(default)]
        endpoint: Option<String>,
        /// Tool list: `{name, description, input_schema, playbook}` entries.
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        tools: Option<serde_yaml::Value>,
        /// `auth:` block (`type: api_key`, `credential: <alias>`) — required
        /// for `framework: claude`, refused for `framework: claude-code`.
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        auth: Option<serde_yaml::Value>,
        /// `claude-code` only: path to the `claude` CLI (default: `claude` on PATH).
        #[serde(default)]
        claude_bin: Option<String>,
        /// `claude-code` only: tools Claude Code may use.
        #[serde(default)]
        allowed_tools: Option<Vec<String>>,
        /// `claude-code` only: MCP server config files.
        #[serde(default)]
        mcp_config: Option<Vec<String>>,
        /// `claude-code` only: working directory for the CLI.
        #[serde(default)]
        workdir: Option<String>,
        /// `claude` only: `disabled` / `adaptive` thinking.
        #[serde(default)]
        thinking: Option<String>,
        /// `claude` only: `low` / `medium` / `high` effort.
        #[serde(default)]
        effort: Option<String>,
        /// `claude` only: Anthropic prompt caching (tool default: on).
        #[serde(default)]
        prompt_cache: Option<bool>,
        /// `claude` only: MCP servers whose tools the model may call
        /// (`[{name, endpoint, auth?, headers?, tools?}]`).  The noetl-tools
        /// session answers these calls itself.
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        mcp_servers: Option<serde_yaml::Value>,
        /// `claude` only: external agents the model may call
        /// (`[{name, endpoint, protocol: noetl|a2a, agent?, auth?}]`).
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        agents: Option<serde_yaml::Value>,
        /// `remote` only: `{endpoint, protocol: noetl|a2a, agent?, auth?, timeout?}`.
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        remote: Option<serde_yaml::Value>,
        /// `remote` only: the input sent to the remote agent.
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        input: Option<serde_yaml::Value>,
    },
    /// MCP call (`kind: mcp`): `initialize` + one JSON-RPC method against an
    /// MCP server, through the noetl-tools `McpTool` — the same
    /// implementation the cluster worker runs.
    Mcp {
        /// Server URL.  Unset: `NOETL_MCP_<SERVER>_ENDPOINT`, then `NOETL_MCP_URL`.
        #[serde(default, alias = "url")]
        endpoint: Option<String>,
        /// Logical server name (env lookup key; reported in the result).
        #[serde(default, alias = "name")]
        server: Option<String>,
        /// `tools/call` (default), `tools/list`, `health`, or any method.
        #[serde(default, alias = "action")]
        method: Option<String>,
        /// Tool name for `tools/call`.
        #[serde(default, alias = "tool_name")]
        tool: Option<String>,
        #[serde(default, alias = "args")]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        arguments: Option<serde_yaml::Value>,
        /// Params for methods other than `tools/call` / `tools/list`.
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        params: Option<serde_yaml::Value>,
        /// Seconds.
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        timeout: Option<serde_yaml::Value>,
        /// Literal headers.
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        headers: Option<serde_yaml::Value>,
        /// A credential alias (sent as a bearer token) or an `auth:` block
        /// (`type: bearer|basic|api_key`, `credential: <alias>`), resolved from
        /// the local credential store.
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        auth: Option<serde_yaml::Value>,
        /// `fail` | `continue` (default).
        #[serde(default)]
        on_provider_error: Option<String>,
        #[serde(default)]
        protocol_version: Option<String>,
    },
    /// `kind: subscription`: one bounded operation against a message source
    /// (NATS JetStream, Pub/Sub, Kafka, or a `timer`) through the noetl-tools
    /// `SubscriptionTool`, the code the worker runs. Not a listener: a
    /// `poll` returns within its `timeout_ms` (at most 5 s) with
    /// `{count, messages, acked, ack_ids, ...}`. The long-lived listener is
    /// the `kind: Subscription` resource (`noetl subscribe`).
    Subscription {
        /// `nats` | `pubsub` | `kafka` | `timer`.
        source: String,
        /// `poll` (default): a bounded fetch; `ack` / `nack` / `term`: dispose the
        /// `ack_ids` of an earlier `ack: defer` poll. `source: pubsub` also takes
        /// `publish` (`topics:publish`) and `extend` (aliases
        /// `modify_ack_deadline`, `lease_extend`: renew those leases).
        #[serde(default)]
        operation: Option<String>,
        /// Credential alias, resolved from the local credential store (env var,
        /// then the 0600 file): NATS `{url, user?, password?, token?}`, a
        /// Pub/Sub `{token}`.
        #[serde(default)]
        auth: Option<String>,
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        batch: Option<serde_yaml::Value>,
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        timeout_ms: Option<serde_yaml::Value>,
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        ack: Option<serde_yaml::Value>,
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        ack_ids: Option<serde_yaml::Value>,
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        nack_delay_ms: Option<serde_yaml::Value>,
        #[serde(default)]
        url: Option<String>,
        #[serde(default)]
        user: Option<String>,
        /// A credential alias in the local store (as on the worker, looked up
        /// first), else used as written. `Debug` redacts it.
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "Option<String>"))]
        password: Option<SecretString>,
        /// Like `password`.
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "Option<String>"))]
        token: Option<SecretString>,
        #[serde(default)]
        stream: Option<String>,
        #[serde(default)]
        consumer: Option<String>,
        #[serde(default)]
        subscription: Option<String>,
        #[serde(default)]
        endpoint: Option<String>,
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        brokers: Option<serde_yaml::Value>,
        #[serde(default)]
        topic: Option<String>,
        #[serde(default)]
        group: Option<String>,
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        every: Option<serde_yaml::Value>,
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        immediate: Option<serde_yaml::Value>,
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        payload: Option<serde_yaml::Value>,
        /// `source: pubsub`: the GCP project for a short `topic` /
        /// `subscription` name (a full `projects/<p>/topics/<t>` path needs none).
        #[serde(default)]
        project: Option<String>,
        /// `pubsub` `publish`: the message body, encoded per `data_encoding`
        /// (exclusive with `messages`).
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        data: Option<serde_yaml::Value>,
        /// `pubsub` `publish`: `utf8` (default; `text`, `utf-8`), `json` or
        /// `base64`.
        #[serde(default)]
        data_encoding: Option<String>,
        /// `pubsub` `publish`: message attributes (string values, at most 100).
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        attributes: Option<serde_yaml::Value>,
        /// `pubsub` `publish`: the ordering key (delivered in order only to
        /// subscriptions with message ordering enabled).
        #[serde(default)]
        ordering_key: Option<String>,
        /// `pubsub` `publish`: a batch of 1 to 1000 `{data, attributes,
        /// ordering_key, data_encoding}` entries (exclusive with `data`).
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        messages: Option<serde_yaml::Value>,
        /// `pubsub` `extend` / `ack` / `nack` / `term`: one handle, merged
        /// with `ack_ids`.
        #[serde(default)]
        ack_id: Option<String>,
        /// `pubsub` `extend`: the new lease in seconds, `0..=600` (`0` releases
        /// the messages for redelivery).
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        ack_deadline_seconds: Option<serde_yaml::Value>,
    },
    /// `kind: noop`, with the worker's semantics (noetl-tools `NoopTool`):
    /// the step's result is the rendered `result`, else
    /// `{status: "ok", message: <rendered message or "noop">}`.
    Noop {
        #[serde(default)]
        message: Option<String>,
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        result: Option<serde_yaml::Value>,
    },
    /// `kind: wasm`: run a compiled WebAssembly module.
    ///
    /// - Local runtime: `module` is the `.wasm` (or `.wat`) file, relative to
    ///   the playbook. The module's `entry` export (default `run`) is called
    ///   with the rendered `input` as JSON bytes, through the linear-memory
    ///   ABI (`alloc` + `run(ptr, len) -> i64`).
    /// - Distributed runtime: `plugin: {path, version, entry?}` names a module
    ///   in the server's plug-in registry, and the worker runs it.
    ///
    /// No host capabilities are granted locally.
    Wasm {
        #[serde(default)]
        module: Option<String>,
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        plugin: Option<serde_yaml::Value>,
        #[serde(default)]
        entry: Option<String>,
        #[serde(default, alias = "args")]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        input: Option<serde_yaml::Value>,
    },
    /// Buckets and objects on Google Cloud Storage and S3-compatible stores:
    /// noetl-tools' `ObjectStoreTool`.  A CLI-only kind (the server refuses
    /// it).
    ///
    /// The tool owns the field rules, and an explicit blank or null means
    /// something else than an absent key there, so nothing is typed or
    /// dropped here: every key but the two that can hold secrets stays in
    /// `fields` as written, an unknown one included (the tool refuses it).
    #[serde(rename = "object_store")]
    ObjectStore {
        /// A credential alias or a map of literal credentials.  `None` is
        /// absent (ambient credentials); an explicit null is kept, and is an
        /// error in the tool.
        #[serde(default, deserialize_with = "present_redacted")]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        auth: Option<Redacted>,
        /// The inline payload of `object_put`; an explicit null is kept.
        #[serde(default, deserialize_with = "present_redacted")]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        content: Option<Redacted>,
        /// Every other key, as written.
        #[serde(flatten)]
        #[cfg_attr(
            feature = "json-schema",
            schemars(with = "serde_json::Map<String, serde_json::Value>")
        )]
        fields: ObjectStoreFields,
    },
    #[serde(other)]
    Unsupported,
}

/// A value that may hold a secret or a customer payload: `Debug` prints
/// `<redacted>`, so a `{:?}` of a [`Tool`] never shows it.
#[derive(Clone, Default, PartialEq, Deserialize)]
#[serde(transparent)]
pub struct Redacted(serde_json::Value);

impl Redacted {
    pub fn new(value: serde_json::Value) -> Self {
        Self(value)
    }

    /// The value.  Never log it.
    pub fn expose(&self) -> &serde_json::Value {
        &self.0
    }
}

impl std::fmt::Debug for Redacted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

/// A present key as `Some`, its explicit null included (`Option` alone reads
/// null as absent).
fn present_redacted<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Redacted>, D::Error> {
    Redacted::deserialize(d).map(Some)
}

/// The keys of a `kind: object_store` tool besides `auth` and `content`.
/// `Debug` shows the values of the few keys that name the call and only the
/// names of the others: a misspelt credential key or an endpoint with
/// userinfo would otherwise print a secret.
#[derive(Clone, Default, PartialEq, Deserialize)]
#[serde(transparent)]
pub struct ObjectStoreFields(pub serde_json::Map<String, serde_json::Value>);

impl std::fmt::Debug for ObjectStoreFields {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut map = f.debug_map();
        for (key, value) in &self.0 {
            match key.as_str() {
                "provider" | "operation" | "bucket" | "key" => map.entry(key, value),
                _ => map.entry(key, &format_args!("<not shown>")),
            };
        }
        map.finish()
    }
}

/// A string that may hold connection material (a password, a DSN with one).
/// Deserializes as a plain string; `Debug` prints `<redacted>` so a
/// `{:?}` of a [`Tool`] never shows it.
#[derive(Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }

    /// The secret text.  Never log it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl From<String> for SecretString {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<&str> for SecretString {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

/// Whether an option string is left for the runner to render at dispatch
/// rather than checked as a literal now: it holds a template opener (`{{` or
/// `{%`, so a statement-only `{% if %}…{% endif %}` counts like an
/// expression).  An opener without its closer is deferred too, so the
/// renderer refuses it at dispatch as an unclosed tag, like everywhere else.
fn defers_to_template(s: &str) -> bool {
    s.contains("{{") || s.contains("{%")
}

/// A `kind: postgres` `as_objects:`: a boolean, a template string (holding
/// `{{` or `{%`) rendered at dispatch, or a literal `true` / `True` /
/// `false` / `False` string (what the server's renderer types as a boolean).
fn pg_as_objects<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<serde_json::Value>, D::Error> {
    match Option::<serde_yaml::Value>::deserialize(d)? {
        None | Some(serde_yaml::Value::Null) => Ok(None),
        Some(serde_yaml::Value::Bool(b)) => Ok(Some(serde_json::Value::Bool(b))),
        Some(serde_yaml::Value::String(s))
            if defers_to_template(&s) || matches!(s.trim(), "true" | "True" | "false" | "False") =>
        {
            Ok(Some(serde_json::Value::String(s)))
        }
        Some(_) => Err(serde::de::Error::custom(
            "kind: postgres `as_objects:` must be true, false or a template (`\"{{ workload.objects }}\"`)",
        )),
    }
}

/// A `kind: python` `args:` / `input:` map; an explicit null is an empty map,
/// as on the worker (the server omits the null, noetl-tools defaults `args`).
fn python_args<'de, D: serde::Deserializer<'de>>(d: D) -> Result<HashMap<String, serde_json::Value>, D::Error> {
    Ok(Option::<HashMap<String, serde_json::Value>>::deserialize(d)?.unwrap_or_default())
}

/// A present `kind: python` `python:`.  Only called when the key is set (an
/// absent key is `None`, the `$PYTHON_PATH` / `python3` default), so an
/// explicit null is refused: noetl-tools' required `PythonConfig.python`
/// string rejects it on the worker.
fn python_interpreter_field<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    match Option::<String>::deserialize(d)? {
        Some(p) => Ok(Some(p)),
        None => Err(serde::de::Error::custom(
            "kind: python `python:` is null; set an interpreter path, or remove `python:` to use \
             $PYTHON_PATH / python3",
        )),
    }
}

/// A `kind: postgres` credential slot: a string alias, or unset.
fn pg_credential_alias<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    match Option::<serde_yaml::Value>::deserialize(d)? {
        None | Some(serde_yaml::Value::Null) => Ok(None),
        Some(serde_yaml::Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(serde::de::Error::custom(
            "kind: postgres `auth:` / `credential:` is a credential alias string (e.g. `auth: app_db`); \
             an auth block is not read for postgres",
        )),
    }
}

/// A `kind: http` `auth:`: an auth block, or a bare credential alias string
/// (`auth: my_api`), kept as [`AuthConfig::bare_alias`].
fn http_auth<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<AuthConfig>, D::Error> {
    match Option::<serde_yaml::Value>::deserialize(d)? {
        None | Some(serde_yaml::Value::Null) => Ok(None),
        Some(serde_yaml::Value::String(alias)) => Ok(Some(AuthConfig::bare_alias(alias))),
        Some(block @ serde_yaml::Value::Mapping(_)) => match serde_yaml::from_value::<AuthConfig>(block) {
            Ok(auth) => Ok(Some(auth)),
            Err(e) => Err(serde::de::Error::custom(format!("kind: http `auth:`: {e}"))),
        },
        Some(_) => Err(serde::de::Error::custom(
            "kind: http `auth:` is an auth block (`{type: bearer, credential: <alias>}`) or a credential alias \
             string (`auth: <alias>`)",
        )),
    }
}

/// Schema of a `kind: http` `auth:` ([`http_auth`]): a credential alias
/// string or an auth block.
#[cfg(feature = "json-schema")]
#[derive(schemars::JsonSchema)]
#[schemars(untagged)]
#[allow(dead_code)]
pub enum HttpAuthSchema {
    /// A bare credential alias (`auth: my_api`).
    Alias(String),
    /// An auth block (`{type: bearer, credential: <alias>}`).
    Block(AuthConfig),
}

/// Schema of a template-capable scalar option (shell / http
/// `timeout_seconds:`, `capture:`, `follow_redirects:`, `response_type:`):
/// the literal value or a template string.
#[cfg(feature = "json-schema")]
#[derive(schemars::JsonSchema)]
#[schemars(untagged)]
#[allow(dead_code)]
pub enum TemplateOr<T> {
    /// The value itself.
    Value(T),
    /// A template (`"{{ workload.timeout }}"`) rendered at dispatch.
    Template(String),
}

/// A template-capable scalar option as written: unset / null is `None`; a
/// string holding `{{` or `{%` is kept for the runner to render (checked at
/// dispatch); anything else must pass `check` now, so a bad literal fails
/// at load as before.
fn template_scalar<'de, D: serde::Deserializer<'de>>(
    d: D,
    check: &dyn Fn(&serde_json::Value) -> Result<(), String>,
) -> Result<Option<serde_json::Value>, D::Error> {
    let value = match Option::<serde_yaml::Value>::deserialize(d)? {
        None | Some(serde_yaml::Value::Null) => return Ok(None),
        Some(v) => serde_json::to_value(v).map_err(serde::de::Error::custom)?,
    };
    if !matches!(&value, serde_json::Value::String(s) if defers_to_template(s)) {
        check(&value).map_err(serde::de::Error::custom)?;
    }
    Ok(Some(value))
}

fn template_timeout<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<serde_json::Value>, D::Error> {
    template_scalar(d, &|v| option_timeout_seconds(Some(v)).map(drop))
}

fn template_source_timeout<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<serde_json::Value>, D::Error> {
    template_scalar(d, &|v| option_source_timeout(Some(v)).map(drop))
}

fn template_capture<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<serde_json::Value>, D::Error> {
    template_scalar(d, &|v| option_bool(Some(v), "capture").map(drop))
}

fn template_follow_redirects<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<serde_json::Value>, D::Error> {
    template_scalar(d, &|v| option_bool(Some(v), "follow_redirects").map(drop))
}

fn template_response_type<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<serde_json::Value>, D::Error> {
    template_scalar(d, &|v| option_response_type(Some(v)).map(drop))
}

/// A string option typed the way the server's renderer types a rendered
/// value ([`crate::template::typed_value`]); other values as they are.
fn typed_option(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::String(s) => crate::template::typed_value(s),
        other => other.clone(),
    }
}

/// A rendered `timeout_seconds:` (shell or http) as noetl-tools reads it: a
/// whole number of seconds, written as a number or as text (`"30"`, as a
/// template renders).  Null or blank is unset; `0` is kept (noetl-tools
/// applies a zero-second limit).
pub fn option_timeout_seconds(value: Option<&serde_json::Value>) -> Result<Option<u64>, String> {
    whole_seconds(value, "timeout_seconds")
}

/// A rendered `kind: python` `script.source.timeout:` as noetl-tools'
/// `PythonScriptSource.timeout` reads it after the server rendered the
/// config: a whole number of seconds, as a number or as text (`"30"`).  Null
/// or blank is unset (the loader's 30 seconds).
pub fn option_source_timeout(value: Option<&serde_json::Value>) -> Result<Option<u64>, String> {
    whole_seconds(value, "script.source.timeout")
}

fn whole_seconds(value: Option<&serde_json::Value>, key: &str) -> Result<Option<u64>, String> {
    match value.map(typed_option) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Number(n)) if n.as_u64().is_some() => Ok(n.as_u64()),
        Some(other) => Err(format!(
            "`{key}:` must be a whole number of seconds (0 or more) or a template \
             (`\"{{{{ workload.timeout }}}}\"`) rendering to one; got {other}"
        )),
    }
}

/// A rendered boolean option (shell `capture:`, http `follow_redirects:`):
/// `true` / `false`, also as text (`"true"`, `"False"`, as a template
/// renders).  Null or blank is unset (the default applies).  `key` names
/// the option in the error.
pub fn option_bool(value: Option<&serde_json::Value>, key: &str) -> Result<Option<bool>, String> {
    match value.map(typed_option) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Bool(b)) => Ok(Some(b)),
        Some(other) => Err(format!(
            "`{key}:` must be true or false, or a template (`\"{{{{ workload.flag }}}}\"`) rendering to one; \
             got {other}"
        )),
    }
}

/// A rendered http `response_type:`: `json`, `text` or `binary`.  Null or
/// blank is unset (`json`).
pub fn option_response_type(value: Option<&serde_json::Value>) -> Result<Option<HttpResponseType>, String> {
    match value.map(typed_option) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(s)) => match s.trim() {
            "json" => Ok(Some(HttpResponseType::Json)),
            "text" => Ok(Some(HttpResponseType::Text)),
            "binary" => Ok(Some(HttpResponseType::Binary)),
            other => Err(format!(
                "`response_type:` must be json, text or binary, or a template rendering to one; got `{other}`"
            )),
        },
        Some(other) => Err(format!(
            "`response_type:` must be json, text or binary, or a template rendering to one; got {other}"
        )),
    }
}

/// A `kind: python` `script:` block (noetl-tools `PythonScript`): where the
/// script lives.  Serializes to the noetl-tools shape (unset fields omitted).
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Deserialize, serde::Serialize, Clone, Default, PartialEq, Eq)]
pub struct PythonScript {
    /// `inline`, a file path (`source.type: file`), a `gs://` URL (`gcs`), or
    /// the URL an `http` source falls back to without `source.endpoint`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<PythonScriptSource>,
}

/// A `kind: python` `script.source:` block (noetl-tools `PythonScriptSource`).
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Deserialize, serde::Serialize, Clone, Default, PartialEq, Eq)]
pub struct PythonScriptSource {
    /// `inline` (default), `file`, `gcs` or `http`.
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub source_type: Option<String>,
    /// The code of an `inline` source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// Accepted for parity with the worker, which does not read it either
    /// (`gcs` uses Application Default Credentials, `http` sends no auth).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<String>,
    /// The URL an `http` source fetches (falls back to `script.uri`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// HTTP method of an `http` source (default `GET`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    /// Fetch timeout in seconds of an `http` source (default 30; a `gcs`
    /// fetch always has 30, as on the worker).  A whole number or a template
    /// (`"{{ workload.fetch_timeout }}"`): the server renders the python
    /// config before noetl-tools types it, so the runner renders it and the
    /// bridge types and checks it ([`option_source_timeout`]) before the
    /// loader sees it.
    #[serde(default, deserialize_with = "template_source_timeout")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<TemplateOr<u64>>"))]
    pub timeout: Option<serde_json::Value>,
}

/// `kind: http` `response_type:` (noetl-tools `ResponseType`).
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Deserialize, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum HttpResponseType {
    #[default]
    Json,
    Text,
    Binary,
}

impl HttpResponseType {
    /// The noetl-tools spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            HttpResponseType::Json => "json",
            HttpResponseType::Text => "text",
            HttpResponseType::Binary => "binary",
        }
    }
}

pub fn default_method() -> String {
    "GET".to_string()
}

pub fn default_duckdb_path() -> String {
    ".noetl/state.duckdb".to_string()
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Deserialize, Clone, Default)]
pub struct AuthConfig {
    /// Auth provider type: `gcp` / `google` / `adc` (Application Default
    /// Credentials), `bearer`, `api_key`, `basic`, or `google_oauth` (a
    /// stored refresh token, exchanged per run).  `type:` is accepted as an
    /// alias so `http` steps use the same spelling as `agent` steps.
    #[serde(alias = "source", alias = "type")]
    pub provider: String,
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Credential alias for `bearer` / `api_key` / `google_oauth`, resolved
    /// from the local credential store (`noetl_executor::local_credentials`).
    #[serde(default)]
    pub credential: Option<String>,
    /// Header for `api_key` (default `X-API-Key`).
    #[serde(default)]
    pub header: Option<String>,
    /// `basic`: the user name (rendered).  Wins over a username stored in
    /// the `credential:`.
    #[serde(default)]
    pub username: Option<String>,
    /// `basic`: the password (rendered, e.g. `"{{ keychain.api.password }}"`);
    /// the alternative to `credential:`.  `Debug` redacts it.
    #[serde(default)]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<String>"))]
    pub password: Option<SecretString>,
    /// Set for the bare form `auth: <alias>` (`credential` holds the alias,
    /// `provider` is empty): the stored value decides the header.  Never read
    /// from YAML.
    #[serde(skip)]
    pub bare: bool,
}

impl AuthConfig {
    /// The bare form `auth: <alias>`.
    pub fn bare_alias(alias: impl Into<String>) -> Self {
        AuthConfig {
            credential: Some(alias.into()),
            bare: true,
            ..AuthConfig::default()
        }
    }
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum SinkTarget {
    File {
        path: String,
    },
    #[serde(rename = "duckdb")]
    DuckDb {
        db: String,
        table: String,
    },
    Gcs {
        bucket: String,
        path: String,
    },
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SinkFormat {
    #[default]
    Json,
    Yaml,
    Csv,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum CmdsList {
    Single(String),
    Multiple(Vec<String>),
}

impl Default for CmdsList {
    fn default() -> Self {
        CmdsList::Multiple(vec![])
    }
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
/// Next step definition — supports canonical v2 format.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum NextStep {
    /// Canonical v2 format: `{ step: "name", when: "condition", args: {...} }`.
    Canonical {
        step: String,
        #[serde(rename = "when")]
        when_condition: Option<String>,
        #[serde(default)]
        #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
        args: Option<HashMap<String, serde_yaml::Value>>,
    },
    /// Legacy conditional: `{ when: "condition", then: [...] }`.
    Conditional { when: Option<String>, then: Vec<NextStep> },
    /// Legacy next action: `{ next: [...] }`.
    NextAction { next: Vec<NextStep> },
}

#[cfg(test)]
mod then_block_tests {
    use super::*;

    fn then(yaml: &str) -> Result<ThenBlock, serde_yaml::Error> {
        serde_yaml::from_str(yaml)
    }

    fn canonical_step(next: &NextStep) -> &str {
        match next {
            NextStep::Canonical { step, .. } => step,
            other => panic!("expected a canonical route, got {other:?}"),
        }
    }

    #[test]
    fn a_list_is_list() {
        match then("[{step: a}, {step: b, when: '{{ x }}'}]").unwrap() {
            ThenBlock::List(steps) => {
                assert_eq!(steps.len(), 2);
                assert_eq!(canonical_step(&steps[0]), "a");
                assert_eq!(canonical_step(&steps[1]), "b");
            }
            other => panic!("a sequence must be List, got {other:?}"),
        }
    }

    #[test]
    fn next_list_map_is_single() {
        match then("{next: [{step: a}, {step: b}]}").unwrap() {
            ThenBlock::Single(s) => {
                assert!(matches!(s.next, OneOrMany::Many(_)));
                assert_eq!(s.next.as_slice().len(), 2);
                assert!(s.pipe.is_none());
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn next_single_route_map_is_single() {
        match then("{next: {step: a}}").unwrap() {
            ThenBlock::Single(s) => {
                assert!(matches!(s.next, OneOrMany::One(_)));
                assert_eq!(canonical_step(&s.next.as_slice()[0]), "a");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn pipe_is_parsed_so_it_can_be_refused() {
        match then("{next: [{step: a}], pipe: {kind: x}}").unwrap() {
            ThenBlock::Single(s) => assert!(s.pipe.is_some()),
            other => panic!("{other:?}"),
        }
    }

    /// Key presence, not value: `pipe: ~` must not read as "no pipe".
    #[test]
    fn a_null_pipe_is_still_a_pipe() {
        match then("{next: [{step: a}], pipe: ~}").unwrap() {
            ThenBlock::Single(s) => assert!(matches!(s.pipe, Some(serde_yaml::Value::Null))),
            other => panic!("{other:?}"),
        }
        match then("{next: [{step: a}]}").unwrap() {
            ThenBlock::Single(s) => assert!(s.pipe.is_none()),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn empty_forms_parse_for_the_runner_to_refuse() {
        // Types cannot express "non-empty"; the load-time check rejects these.
        assert!(matches!(then("[]").unwrap(), ThenBlock::List(v) if v.is_empty()));
        assert!(matches!(
            then("{next: []}").unwrap(),
            ThenBlock::Single(s) if s.next.as_slice().is_empty()
        ));
    }

    #[test]
    fn malformed_blocks_fail_to_parse() {
        for (yaml, needle) in [
            (
                "done",
                "must be a list of routes or a `{next: ...}` map, got the string \"done\"",
            ),
            ("42", "got the number 42"),
            ("~", "got null"),
            ("{foo: 1}", "missing field `next`"),
            ("{nxt: [{step: a}]}", "missing field `next`"),
            ("{}", "missing field `next`"),
            ("{pipe: {kind: x}}", "missing field `next`"),
            ("[{bogus: 1}]", "`then:` list"),
            ("{next: done}", "`then:` map"),
        ] {
            let err = then(yaml).err().unwrap_or_else(|| panic!("{yaml} should not parse"));
            assert!(err.to_string().contains(needle), "{yaml}: {err}");
        }
    }

    /// Unknown keys inside a case block are ignored by the parser (the CLI's
    /// dialect check reports them, with their path, as warnings; errors
    /// under strict).  The known keys beside them are still read.
    #[test]
    fn unknown_route_keys_are_ignored_at_every_depth() {
        for yaml in [
            "[{step: a, whne: '{{ false }}'}]",
            "{next: {step: a, whne: x}}",
            "{next: [{step: a}], foo: 1}",
            "{next: [{step: a}, {step: b, wen: x}]}",
            "[{next: [{step: a, whne: x}]}]",
            "[{when: x, then: [{step: a, whne: y}]}]",
            "[{when: x, then: [{step: a}], els: []}]",
            "[{next: [{step: a}], pipe: x}]",
        ] {
            then(yaml).unwrap_or_else(|e| panic!("{yaml}: {e}"));
        }
        // The misspelt `when` is dropped, so the route is unconditional: that
        // is what the warning says.
        let ThenBlock::List(routes) = then("[{step: a, whne: x, when: y}]").unwrap() else {
            panic!("a sequence must be List")
        };
        assert!(matches!(
            &routes[0],
            NextStep::Canonical { step, when_condition: Some(w), .. } if step == "a" && w == "y"
        ));
    }

    /// Review r8: a non-string key (number, bool, null, sequence, map,
    /// tagged) on a case entry, a `then:` map or a route at any depth is an
    /// unknown key like a string typo: ignored here (the CLI warns), not a
    /// parse error; the known keys beside it are still read.
    #[test]
    fn non_string_unknown_keys_are_ignored_on_every_wrapper() {
        for yaml in [
            "{next: {step: a}, ? [extension, key] : ignored}",
            "{next: [{step: a}], 42: x, true: y, ~: z, {a: 1}: w, !tag k: v}",
            "[{step: a, 1: x}]",
            "[{step: a, ? [x] : y}]",
            "{next: {step: a, 7: x}}",
            "[{when: x, then: [{step: a}], 3: y}]",
            "[{next: [{step: a, false: x}], ? {k: v} : y}]",
        ] {
            then(yaml).unwrap_or_else(|e| panic!("{yaml}: {e}"));
        }
        let ThenBlock::List(routes) = then("[{step: a, when: y, 1: x}]").unwrap() else {
            panic!("a sequence must be List")
        };
        assert!(matches!(
            &routes[0],
            NextStep::Canonical { step, when_condition: Some(w), .. } if step == "a" && w == "y"
        ));
        for yaml in [
            "when: x\nthen: [{step: a}]\n? [extension, key]\n: ignored\n",
            "when: x\nthen: [{step: a}]\n42: x\ntrue: y\n",
            "rhai: 'true'\nthen: {next: {step: a}, 1: x}\nelse: [{step: b, ? [k] : v}]\n",
        ] {
            serde_yaml::from_str::<CaseCondition>(yaml).unwrap_or_else(|e| panic!("{yaml}: {e}"));
        }
        // A route with only non-string keys still has no classifying key.
        let err = then("[{1: x}]").unwrap_err().to_string();
        assert!(err.contains("a route needs `step`"), "{err}");
    }

    /// Shape errors stay errors at every depth.
    #[test]
    fn malformed_routes_fail_to_parse_at_every_depth() {
        for (yaml, needle) in [
            ("[{then: [{step: a}]}]", "then[0]: missing field `when`"),
            ("[{step: 1}]", "then[0]: invalid type"),
            ("[{step: a, args: [1]}]", "then[0]: invalid type"),
            (
                "[{when: x, then: [{step: a, when: [1]}]}]",
                "then[0].then[0]: invalid type",
            ),
            (
                "[{}]",
                "then[0]: a route needs `step`, `when` + `then`, or `next`; got an empty map",
            ),
            (
                "[{whne: x}]",
                "then[0]: a route needs `step`, `when` + `then`, or `next`; got keys `whne`",
            ),
            (
                "[done]",
                "then[0]: a route must be a map such as `{step: name}`, got the string \"done\"",
            ),
            (
                "[{next: done}]",
                "then[0].next: must be a list of routes, got the string \"done\"",
            ),
        ] {
            let err = then(yaml).err().unwrap_or_else(|| panic!("{yaml} should not parse"));
            assert!(err.to_string().contains(needle), "{yaml}: {err}");
        }
    }

    #[test]
    fn nested_empty_routes_parse_for_the_runner_to_refuse() {
        let ThenBlock::List(routes) = then("[{next: []}]").unwrap() else {
            panic!("a sequence must be List")
        };
        assert!(matches!(&routes[0], NextStep::NextAction { next } if next.is_empty()));
    }

    #[test]
    fn else_is_read_like_then() {
        let ok: CaseCondition =
            serde_yaml::from_str("when: x\nthen: [{step: a}]\nelse: [{step: b, when: y}]\n").unwrap();
        assert!(matches!(ok.else_steps.as_deref(), Some([NextStep::Canonical { .. }])));
        let none: CaseCondition = serde_yaml::from_str("when: x\nthen: [{step: a}]\nelse: ~\n").unwrap();
        assert!(none.else_steps.is_none());
        let typo: CaseCondition =
            serde_yaml::from_str("when: x\nthen: [{step: a}]\nelse: [{step: b, whne: y}]\n").unwrap();
        assert!(matches!(
            typo.else_steps.as_deref(),
            Some([NextStep::Canonical {
                when_condition: None,
                ..
            }])
        ));
        let err = serde_yaml::from_str::<CaseCondition>("when: x\nthen: [{step: a}]\nelse: [done]\n").unwrap_err();
        assert!(err.to_string().contains("else[0]: a route must be a map"), "{err}");
    }

    /// Owner decision (unknown keys warn until 10.0.0): `els:` beside `when` /
    /// `then` parses and is ignored here; the CLI's dialect check reports it.
    /// Shape errors on the entry are still refused.
    #[test]
    fn case_entry_unknown_keys_parse_and_shape_errors_do_not() {
        for yaml in [
            "when: x\nthen: [{step: a}]\nels: [{step: b}]\n",
            "when: x\nthen: [{step: a}]\nfoo: 1\nbar: 2\n",
            "when: x\nthen: [{step: a}]\nelse: [{step: b}]\n",
            "rhai: 'true'\nthen: [{step: a}]\n",
            "when_rhai: 'true'\nthen: [{step: a}]\n",
        ] {
            serde_yaml::from_str::<CaseCondition>(yaml).unwrap_or_else(|e| panic!("{yaml}: {e}"));
        }
        let alias: CaseCondition = serde_yaml::from_str("when_rhai: 'true'\nthen: [{step: a}]\n").unwrap();
        assert!(matches!(alias.when, WhenCondition::Rhai { .. }));

        for (yaml, needle) in [
            (
                "whn: x\nthen: [{step: a}]\n",
                "case entry: needs a condition: `when`, `rhai` or `when_rhai`",
            ),
            (
                "when: x\nrhai: 'true'\nthen: [{step: a}]\n",
                "`when` and `rhai` together",
            ),
            (
                "rhai: x\nwhen_rhai: 'true'\nthen: [{step: a}]\n",
                "`rhai` and `when_rhai` together",
            ),
            ("when: x\n", "missing field `then`"),
            ("when: [1]\nthen: [{step: a}]\n", "case entry"),
            ("- when: x\n", "case entry: must be a map"),
        ] {
            let err = serde_yaml::from_str::<CaseCondition>(yaml)
                .err()
                .unwrap_or_else(|| panic!("{yaml} should not parse"));
            assert!(err.to_string().contains(needle), "{yaml}: {err}");
        }
    }

    /// The key sets the CLI warns against are the ones this parser reads.
    #[test]
    fn route_classification_matches_the_parser() {
        let map = |yaml: &str| serde_yaml::from_str::<serde_yaml::Mapping>(yaml).unwrap();
        assert_eq!(
            case_route_keys(&map("{step: a, then: [], next: []}")),
            Some(CASE_STEP_ROUTE_KEYS)
        );
        assert_eq!(
            case_route_keys(&map("{when: x, then: [], next: []}")),
            Some(CASE_CONDITIONAL_ROUTE_KEYS)
        );
        assert_eq!(case_route_keys(&map("{next: []}")), Some(CASE_NEXT_ROUTE_KEYS));
        assert_eq!(case_route_keys(&map("{whne: x}")), None);
        // A `{step, then}` route is a step route: its `then` is ignored.
        let ThenBlock::List(routes) = then("[{step: a, then: [{step: b}]}]").unwrap() else {
            panic!("a sequence must be List")
        };
        assert!(matches!(&routes[0], NextStep::Canonical { step, .. } if step == "a"));
    }

    /// Review r5: a route holding a higher-priority key is read by that key,
    /// so an invalid `step` / `args` / `then` is refused even when a valid
    /// lower-priority `next` sits beside it.  The schema fixtures in
    /// `tests/schema_guard.rs` refuse the same three shapes.
    #[test]
    fn mixed_route_shapes_are_read_by_the_highest_priority_key() {
        for (yaml, needle) in [
            ("[{step: 1, next: [{step: done}]}]", "then[0]"),
            ("[{step: a, args: [1], next: [{step: done}]}]", "then[0]"),
            (
                "[{then: [{step: a}], next: [{step: done}]}]",
                "then[0]: missing field `when`",
            ),
        ] {
            let err = then(yaml).err().unwrap_or_else(|| panic!("{yaml} should not parse"));
            assert!(err.to_string().contains(needle), "{yaml}: {err}");
        }
    }

    /// Review r5: conditions are counted by key presence, so a second
    /// condition is refused whatever its value (`rhai: ~` included).  The
    /// schema fixtures refuse the same entries.
    #[test]
    fn a_second_condition_is_refused_whatever_its_value() {
        for (yaml, needle) in [
            (
                "when: '{{ true }}'\nrhai: ~\nthen: [{step: a}]\n",
                "`when` and `rhai` together",
            ),
            (
                "when: ~\nrhai: 'true'\nthen: [{step: a}]\n",
                "`when` and `rhai` together",
            ),
            (
                "rhai: 'true'\nwhen_rhai: 1\nthen: [{step: a}]\n",
                "`rhai` and `when_rhai` together",
            ),
            (
                "when: '{{ true }}'\nwhen_rhai: ~\nthen: [{step: a}]\n",
                "`when` and `when_rhai` together",
            ),
        ] {
            let err = serde_yaml::from_str::<CaseCondition>(yaml)
                .err()
                .unwrap_or_else(|| panic!("{yaml} should not parse"));
            assert!(err.to_string().contains(needle), "{yaml}: {err}");
        }
    }

    #[test]
    fn case_condition_carries_a_typed_then() {
        let case: CaseCondition = serde_yaml::from_str("when: '{{ x }}'\nthen:\n  - step: a\n").unwrap();
        assert!(matches!(case.then, ThenBlock::List(_)));
    }
}
