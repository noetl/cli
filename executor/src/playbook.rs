//! Pydantic-like YAML playbook types.
//!
//! Extracted from `repos/cli/src/playbook_runner.rs` lines 15-446 in
//! R-1.1 PR-2a per Appendix H of the global hybrid cloud blueprint.
//! These are the shape of a parsed `Playbook` YAML — the data model
//! that the executor (both CLI local-mode and worker NATS-mode)
//! operates on.
//!
//! ## What lives here
//!
//! - [`RuntimeCapabilities`] — feature/tool advertisement for the
//!   local vs distributed profiles.
//! - [`Playbook`] — top-level parsed playbook envelope.
//! - [`Step`], [`StepSpec`], [`Tool`], [`Loop config`] — workflow
//!   step shape.
//! - [`NextFormat`] + impl — v10 router AND legacy array routing
//!   normalisation.
//! - [`CaseCondition`], [`ThenBlock`], [`SingleThen`], [`OneOrMany`],
//!   [`CaseStepRoute`], [`WhenCondition`] — conditional routing (typed
//!   under `case:`; unknown keys there are ignored and reported by the CLI).
//! - [`SinkTarget`], [`SinkFormat`], [`AuthConfig`] — tool support
//!   types.
//!
//! ## What does NOT live here
//!
//! - `RunOutcome` — the CLI's JSON output envelope.  Stays in
//!   `playbook_runner.rs` because it's not a YAML input shape and
//!   the worker has its own output schema.
//! - `PlaybookRunner` — the orchestration shim.  R-1.1 PR-2d
//!   replaces its body with a call into the executor core; the
//!   public struct stays on the CLI side so `main.rs` continues to
//!   use it unchanged.
//! - `ExecutionContext` (lines 2420+) — a CLI-side per-step
//!   render context that R-1.1 PR-2b folds into
//!   [`crate::runtime::ExecutionContext`].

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
    pub fn local() -> Self {
        Self {
            runtime: "local".to_string(),
            version: "noetl-runtime/1".to_string(),
            tools: vec![
                "shell".to_string(),
                "http".to_string(),
                "duckdb".to_string(),
                "rhai".to_string(),
                "playbook".to_string(),
                "auth".to_string(),
                "sink".to_string(),
                "agent".to_string(),
            ],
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
                "iterator".to_string(),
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
#[derive(Debug, Deserialize)]
pub struct Playbook {
    #[serde(rename = "apiVersion")]
    pub api_version: String,
    #[allow(dead_code)]
    pub kind: String,
    pub metadata: Metadata,
    /// Runtime requirements and capabilities (8-char root key).
    #[serde(default)]
    pub executor: Option<Executor>,
    #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
    #[serde(default)]
    pub workload: Option<HashMap<String, serde_yaml::Value>>,
    /// Credential aliases this playbook resolves.  Entries stay untyped: the
    /// reference schema declares them as open objects, and their contents are
    /// keychain-resolver territory, not document structure.
    #[serde(default)]
    #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
    pub keychain: Option<Vec<serde_yaml::Value>>,
    /// Named reusable tasks referenced by `tool: {kind: workbook}` steps.
    #[serde(default)]
    pub workbook: Option<Vec<WorkbookTask>>,
    pub workflow: Vec<Step>,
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
    pub policy: Option<ExecutorPolicy>,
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

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Deserialize)]
pub struct Metadata {
    pub name: String,
    #[allow(dead_code)]
    #[serde(default)]
    pub path: Option<String>,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Deserialize)]
pub struct Step {
    pub step: String,
    #[serde(default)]
    pub desc: Option<String>,
    /// Step enablement guard — evaluated before step runs (canonical v2).
    #[serde(rename = "when")]
    #[serde(default)]
    pub when_guard: Option<String>,
    /// Step-level input data for cross-boundary propagation (DSL v2).
    #[serde(default)]
    #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
    pub input: Option<HashMap<String, serde_yaml::Value>>,
    /// Deserialized into the execution projection [`Tool`]; DESCRIBED in the
    /// schema by [`ToolSpecDoc`], the document shape.  See `ToolSpec` for why.
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<ToolSpecDoc>"))]
    #[serde(default)]
    pub tool: Option<Tool>,
    /// Next transitions — raw YAML, parsed manually to support both v10
    /// router and legacy formats.
    #[serde(default)]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<NextDoc>"))]
    pub next: Option<serde_yaml::Value>,
    #[serde(rename = "case")]
    #[serde(default)]
    pub case: Option<Vec<CaseCondition>>,
    #[serde(rename = "loop")]
    #[allow(dead_code)]
    #[serde(default)]
    pub loop_config: Option<LoopConfig>,
    #[serde(default)]
    pub vars: Option<HashMap<String, String>>,
    /// Variables bound when the step completes.  Present in 23 real playbooks
    /// and in the previous schema; this model dropped it silently until now.
    #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
    #[serde(default)]
    pub set: Option<HashMap<String, serde_yaml::Value>>,
    /// Step spec for routing mode.
    #[serde(default)]
    pub spec: Option<StepSpec>,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
/// Step specification for routing control.
#[derive(Debug, Deserialize, Default, Clone)]
pub struct StepSpec {
    /// Routing mode: exclusive (default, first match) or inclusive (all matches).
    #[serde(default)]
    pub next_mode: Option<NextMode>,
    /// Step admission / lifecycle / failure / emit policy.
    #[serde(default)]
    pub policy: Option<StepPolicy>,
    /// Open in the reference schema, so it stays open here.
    #[serde(default)]
    #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
    pub timeout: Option<serde_yaml::Value>,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
/// Next routing mode.
#[derive(Debug, Deserialize, Clone, Default)]
#[serde(rename_all = "lowercase")]
pub enum NextMode {
    #[default]
    Exclusive,
    Inclusive,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
/// V10 router spec for next transitions.
#[derive(Debug, Clone)]
pub struct NextRouterSpec {
    pub mode: Option<String>,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
/// V10 arc for router format.
#[derive(Debug, Clone)]
pub struct NextArc {
    pub step: String,
    pub when_condition: Option<String>,
    #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
    pub args: Option<HashMap<String, serde_yaml::Value>>,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
/// Next format — supports the v10 router, the legacy array, and bare step
/// names.
#[derive(Debug)]
pub enum NextFormat {
    /// V10 router format: `{ spec: { mode: ... }, arcs: [...] }`.
    Router {
        spec: Option<NextRouterSpec>,
        arcs: Vec<NextArc>,
    },
    /// Legacy array format: `[{ step: ... }, ...]`.
    Array(Vec<NextStep>),
    /// Bare step names: `next: name` or `next: [a, b]`.  Every name is an
    /// unconditional transition, so a list fans out to all of them.  Same
    /// meaning as the server's `NextSpec::Single` / `NextSpec::List`.
    Steps(Vec<String>),
}

impl NextFormat {
    /// Parse next field from `serde_yaml::Value`.
    ///
    /// Lenient: returns `None` for a value it cannot interpret.  Prefer
    /// [`NextFormat::parse`], which says what is wrong.
    pub fn from_yaml_value(value: &serde_yaml::Value) -> Option<NextFormat> {
        Self::parse(value).ok()
    }

    /// Parse the `next:` field, or explain why it cannot be interpreted.
    ///
    /// Accepted forms:
    /// - a bare step name: `next: done`;
    /// - a list of step names: `next: [a, b]` (all of them run);
    /// - a list of targets: `next: [{step: a, when: ...}, ...]`, including the
    ///   legacy `{when, then}` and `{next}` entries;
    /// - the router map: `next: {spec: {mode: ...}, arcs: [{step, when?, args?}]}`.
    ///
    /// It errors only on shapes the server rejects too (a number, an arc
    /// without `step`, a non-string `when`, ...), rather than silently
    /// dropping the transition.  Shapes the server accepts are accepted here
    /// with the server's meaning, even when they do nothing: a router map
    /// without an `arcs` key routes nowhere, and router-arc `args` that is not
    /// a map is ignored.  The CLI's dialect check warns about those.  As on the
    /// server, `arcs: null` and an arc `set` that is not a map are errors.
    /// `null` (`next:` with no value) is accepted as "no transitions".
    pub fn parse(value: &serde_yaml::Value) -> Result<NextFormat, String> {
        use serde_yaml::Value;
        match value {
            Value::Null => Ok(NextFormat::Steps(Vec::new())),
            Value::String(s) if s.trim().is_empty() => Err("a step name cannot be empty".to_string()),
            Value::String(s) => Ok(NextFormat::Steps(vec![s.clone()])),
            Value::Sequence(items) => {
                if !items.is_empty() && items.iter().all(|i| matches!(i, Value::String(_))) {
                    let names: Vec<String> = items.iter().filter_map(|i| i.as_str().map(str::to_string)).collect();
                    if names.iter().any(|n| n.trim().is_empty()) {
                        return Err("a step name cannot be empty".to_string());
                    }
                    return Ok(NextFormat::Steps(names));
                }
                if items.iter().any(|i| matches!(i, Value::String(_))) {
                    return Err("a list may hold step names or `{step: ...}` targets, not both".to_string());
                }
                // Legacy array format.  Parse each entry on its own so the
                // error can say which one is wrong.
                let mut steps = Vec::with_capacity(items.len());
                for (i, item) in items.iter().enumerate() {
                    let step: NextStep = serde_yaml::from_value(item.clone()).map_err(|_| {
                        format!(
                            "entry {i} is not a next target; expected `{{step: <name>, when: ..., args: ...}}`, \
                             got {}",
                            describe_yaml(item)
                        )
                    })?;
                    steps.push(step);
                }
                Ok(NextFormat::Array(steps))
            }
            Value::Mapping(map) => {
                // V10 router format: { spec: { mode: ... }, arcs: [...] }
                let spec = match map.get("spec") {
                    None | Some(Value::Null) => None,
                    Some(Value::Mapping(spec_map)) => {
                        let mode = match spec_map.get("mode") {
                            None | Some(Value::Null) => None,
                            Some(Value::String(m)) => Some(m.clone()),
                            Some(other) => {
                                return Err(format!("`spec.mode` must be a string, got {}", describe_yaml(other)))
                            }
                        };
                        Some(NextRouterSpec { mode })
                    }
                    Some(other) => return Err(format!("`spec` must be a map, got {}", describe_yaml(other))),
                };

                // A map without `arcs` is a router with no arcs, as on the
                // server (`NextRouter.arcs` defaults to empty): it routes
                // nowhere.  The dialect check warns about it.  `arcs: null` is
                // not "absent": the server's `Vec<NextArc>` rejects it.
                let arcs_arr: &[Value] = match map.get("arcs") {
                    Some(Value::Sequence(a)) => a,
                    None => &[],
                    Some(other) => return Err(format!("`arcs` must be a list, got {}", describe_yaml(other))),
                };

                let mut arcs = Vec::with_capacity(arcs_arr.len());
                for (i, arc_val) in arcs_arr.iter().enumerate() {
                    let Value::Mapping(arc_map) = arc_val else {
                        return Err(format!(
                            "arcs[{i}] must be a map `{{step: <name>, when: ...}}`, got {}",
                            describe_yaml(arc_val)
                        ));
                    };
                    let step = match arc_map.get("step") {
                        Some(Value::String(s)) if !s.trim().is_empty() => s.clone(),
                        Some(other) => {
                            return Err(format!(
                                "arcs[{i}].step must be a step name, got {}",
                                describe_yaml(other)
                            ))
                        }
                        None => return Err(format!("arcs[{i}] has no `step`")),
                    };
                    let when_condition = match arc_map.get("when") {
                        None | Some(Value::Null) => None,
                        Some(Value::String(w)) => Some(w.clone()),
                        Some(other) => {
                            return Err(format!(
                                "arcs[{i}].when must be a string expression, got {}",
                                describe_yaml(other)
                            ))
                        }
                    };
                    // The local runtime does not apply arc `set` yet (the
                    // dialect check warns), but the server requires a map, so
                    // a value of another shape is refused here too.
                    match arc_map.get("set") {
                        None | Some(Value::Null) | Some(Value::Mapping(_)) => {}
                        Some(other) => {
                            return Err(format!(
                                "arcs[{i}].set must be a map of variables, got {}",
                                describe_yaml(other)
                            ))
                        }
                    }
                    // The server ignores router-arc `args` whatever its shape.
                    // A map still applies locally; anything else is ignored
                    // here too (the dialect check warns about both).
                    let args = match arc_map.get("args") {
                        Some(a @ Value::Mapping(_)) => serde_yaml::from_value(a.clone()).ok(),
                        _ => None,
                    };
                    arcs.push(NextArc {
                        step,
                        when_condition,
                        args,
                    });
                }

                Ok(NextFormat::Router { spec, arcs })
            }
            other => Err(format!(
                "expected a step name, a list, or a `{{spec, arcs}}` router map, got {}",
                describe_yaml(other)
            )),
        }
    }

    /// Every step this `next` can transition to, with where it was written
    /// (`next` or `next.arcs`, the server's wording), including the targets
    /// nested in legacy `{when, then}` / `{next}` entries.
    pub fn targets(&self) -> Vec<(&str, &'static str)> {
        fn walk<'a>(steps: &'a [NextStep], out: &mut Vec<(&'a str, &'static str)>) {
            for s in steps {
                match s {
                    NextStep::Canonical { step, .. } => out.push((step.as_str(), "next")),
                    NextStep::Conditional { then, .. } => walk(then, out),
                    NextStep::NextAction { next } => walk(next, out),
                }
            }
        }
        let mut out = Vec::new();
        match self {
            NextFormat::Steps(names) => out.extend(names.iter().map(|n| (n.as_str(), "next"))),
            NextFormat::Array(steps) => walk(steps, &mut out),
            NextFormat::Router { arcs, .. } => out.extend(arcs.iter().map(|a| (a.step.as_str(), "next.arcs"))),
        }
        out
    }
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
// decision: warnings until 9.0.0): the parser ignores them, and the CLI's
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
        #[serde(default)]
        cmds: CmdsList,
    },
    Http {
        #[serde(default = "default_method")]
        method: String,
        url: String,
        #[serde(default)]
        headers: HashMap<String, String>,
        #[serde(default)]
        params: HashMap<String, String>,
        body: Option<String>,
        #[serde(default)]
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
        #[serde(default = "default_duckdb_path")]
        db: String,
        query: Option<String>,
        #[serde(default)]
        params: Vec<String>,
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
    #[serde(other)]
    Unsupported,
}

pub fn default_method() -> String {
    "GET".to_string()
}

pub fn default_duckdb_path() -> String {
    ".noetl/state.duckdb".to_string()
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Deserialize, Clone)]
pub struct AuthConfig {
    /// Auth provider type: `gcp` / `google` / `adc` (Application Default
    /// Credentials), `bearer`, `api_key`, or `google_oauth` (a stored refresh
    /// token, exchanged per run).  `type:` is accepted as an alias so `http`
    /// steps use the same spelling as `agent` steps.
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

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct LoopConfig {
    /// The collection to iterate.  OPTIONAL: a `mode: cursor` loop draws from
    /// `cursor:` instead, and this field being required previously made such a
    /// loop fail to parse.
    #[serde(default, rename = "in")]
    pub in_collection: Option<String>,
    pub iterator: String,
    /// Legacy top-level shorthand for `spec.mode`.
    #[serde(default)]
    pub mode: Option<String>,
    /// Cursor source for `mode: cursor`.
    #[serde(default)]
    pub cursor: Option<CursorSpec>,
    /// Loop mode, concurrency, policy and frame sizing.
    #[serde(default)]
    pub spec: Option<LoopSpec>,
}

// ---------------------------------------------------------------------------
// Playbook document model — the policy / output / loop surface.
//
// Everything below describes parts of a playbook that this crate previously
// accepted only as untyped YAML, or dropped on the floor: `policy:` blocks,
// tool `output:`, cursor loops, the `next:` router, `keychain:` and
// `workbook:`.  They are typed here so there is ONE model of what a playbook
// may contain rather than several partial ones, and so a JSON Schema can be
// derived from it (noetl/ai-meta#201).
//
// Grounded in two sources, not invented:
//   * the v10 Pydantic models this replaces, captured in noetl/ai-meta at
//     playbooks/dsl-schema-rust/python-model-reference/ before they were
//     deleted, and the JSON Schema they generated (draft 2020-12, 24 $defs);
//   * what this crate's parser already accepts, which is why `Step` keeps
//     `when` / `case` / `vars` -- fields the Python spec never described but
//     real playbooks use.
//
// Deliberately PERMISSIVE.  No `deny_unknown_fields` anywhere, matching both
// the previous model and the reference schema, whose `additionalProperties`
// was unset in all 24 definitions.  Adding these types therefore cannot make
// a playbook that parses today stop parsing: every field is optional and
// unknown keys are still ignored.
//
// Free-form regions stay `serde_yaml::Value` on purpose.  `rules`, `limits`,
// `lifecycle`, `failure` and `emit` are open-ended in the reference schema
// too (`Vec<Map>` / `Map`); typing them further would claim a structure the
// specification does not define.
// ---------------------------------------------------------------------------

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
/// Admission control for a step: which rules gate entry, and whether the
/// first match wins (`exclusive`) or all matching rules apply (`inclusive`).
#[derive(Debug, Deserialize, Clone, Default)]
pub struct AdmitPolicy {
    #[serde(default)]
    pub mode: Option<MatchMode>,
    #[serde(default)]
    #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
    pub rules: Vec<serde_yaml::Value>,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
/// Match semantics shared by `AdmitPolicy`, `TaskPolicy` and `NextSpec`.
#[derive(Debug, Deserialize, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MatchMode {
    /// First matching rule wins.
    #[default]
    Exclusive,
    /// Every matching rule applies.
    Inclusive,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
/// Step-level policy block.  Only `admit` has a defined shape in the
/// reference schema; the rest are open maps there and stay open here.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct StepPolicy {
    #[serde(default)]
    pub admit: Option<AdmitPolicy>,
    #[serde(default)]
    #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
    pub lifecycle: Option<serde_yaml::Value>,
    #[serde(default)]
    #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
    pub failure: Option<serde_yaml::Value>,
    #[serde(default)]
    #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
    pub emit: Option<serde_yaml::Value>,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
/// Task-level policy: rule evaluation plus the before/after/finally hooks.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct TaskPolicy {
    #[serde(default)]
    pub mode: Option<MatchMode>,
    #[serde(default)]
    pub on_unmatched: Option<OnUnmatched>,
    #[serde(default)]
    #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
    pub rules: Vec<serde_yaml::Value>,
    #[serde(default)]
    #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
    pub before: Option<Vec<serde_yaml::Value>>,
    #[serde(default)]
    #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
    pub after: Option<Vec<serde_yaml::Value>>,
    /// `finally` is a Rust keyword-adjacent name; the wire key is unchanged.
    #[serde(default, rename = "finally")]
    #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
    pub finally_: Option<Vec<serde_yaml::Value>>,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
/// What to do when no task rule matches.
#[derive(Debug, Deserialize, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OnUnmatched {
    #[default]
    Continue,
    Fail,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
/// Per-task spec carried under `tool.spec`.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct TaskSpec {
    #[serde(default)]
    #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
    pub timeout: Option<serde_yaml::Value>,
    #[serde(default)]
    pub policy: Option<TaskPolicy>,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
/// Executor-level policy block — all three members are open maps in the
/// reference schema.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct ExecutorPolicy {
    #[serde(default)]
    #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
    pub defaults: Option<serde_yaml::Value>,
    #[serde(default)]
    #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
    pub results: Option<serde_yaml::Value>,
    #[serde(default)]
    #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
    pub limits: Option<serde_yaml::Value>,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
/// Where a tool's result is stored.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct OutputStore {
    #[serde(default)]
    pub kind: Option<OutputStoreKind>,
    #[serde(default)]
    pub driver: Option<String>,
    #[serde(default)]
    pub bucket: Option<String>,
    #[serde(default)]
    pub prefix: Option<String>,
    #[serde(default)]
    pub ttl: Option<String>,
    #[serde(default)]
    pub compression: Option<Compression>,
    /// Keychain alias, never an inline secret.
    #[serde(default)]
    pub credential: Option<String>,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Deserialize, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OutputStoreKind {
    #[default]
    Auto,
    Memory,
    Kv,
    Disk,
    Object,
    S3,
    Gcs,
    Db,
    #[serde(rename = "duckdb")]
    DuckDb,
    #[serde(rename = "eventlog")]
    EventLog,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Deserialize, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Compression {
    #[default]
    None,
    Gzip,
    Lz4,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
/// Extract one value out of a tool result and bind it to a name.
#[derive(Debug, Deserialize, Clone)]
pub struct OutputSelect {
    /// JSONPath into the result, e.g. `$.data.next`.
    pub path: String,
    /// Variable the extracted value is bound to.
    #[serde(rename = "as")]
    pub as_: String,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
/// Result accumulation across loop iterations.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct OutputAccumulate {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub strategy: Option<AccumulateStrategy>,
    #[serde(default)]
    pub merge_path: Option<String>,
    #[serde(default)]
    pub manifest_as: Option<String>,
    #[serde(default)]
    pub on_success: Option<bool>,
    #[serde(default)]
    pub on_error: Option<bool>,
    #[serde(default)]
    pub max_items: Option<i64>,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Deserialize, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AccumulateStrategy {
    #[default]
    Append,
    Replace,
    Merge,
    Concat,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
/// Lifetime of a stored tool result.
#[derive(Debug, Deserialize, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OutputScope {
    Step,
    #[default]
    Execution,
    Workflow,
    Permanent,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
/// A tool's `output:` block.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct ToolOutput {
    #[serde(default)]
    pub store: Option<OutputStore>,
    #[serde(default)]
    pub select: Option<Vec<OutputSelect>>,
    #[serde(default)]
    pub accumulate: Option<OutputAccumulate>,
    #[serde(default)]
    pub inline_max_bytes: Option<i64>,
    #[serde(default)]
    pub preview_max_bytes: Option<i64>,
    #[serde(default)]
    pub scope: Option<OutputScope>,
    #[serde(default, rename = "as")]
    pub as_: Option<String>,
}

/// An integer that may be written literally or as a template expression.
///
/// Any numeric field in the DSL can carry `{{ ... }}` instead of a literal —
/// `lease_seconds: '{{ frame_lease_seconds }}'` is real and appears in the e2e
/// fixtures. Typing those fields as plain `i64`/`f64` makes the playbook fail
/// to parse AND makes the schema reject it; both happened here before this
/// existed.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum TemplatableI64 {
    /// A literal integer.
    Literal(i64),
    /// A template expression resolved at render time.
    Template(String),
}

/// A number that may be written literally or as a template expression.
/// See [`TemplatableI64`].
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum TemplatableF64 {
    /// A literal number.
    Literal(f64),
    /// A template expression resolved at render time.
    Template(String),
}

/// Frame sizing and leasing for a `mode: cursor` loop.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Deserialize, Clone, Default)]
pub struct FramePolicy {
    #[serde(default)]
    pub max_rows: Option<TemplatableI64>,
    #[serde(default)]
    pub max_seconds: Option<TemplatableF64>,
    #[serde(default)]
    pub max_bytes: Option<TemplatableI64>,
    #[serde(default)]
    pub lease_seconds: Option<TemplatableF64>,
    #[serde(default)]
    pub heartbeat_seconds: Option<TemplatableF64>,
    #[serde(default)]
    pub row_concurrency: Option<TemplatableI64>,
    #[serde(default)]
    pub process: Option<FrameProcess>,
    #[serde(default)]
    pub verify_ipc: Option<bool>,
    #[serde(default)]
    pub retry_mode: Option<String>,
    #[serde(default)]
    pub max_attempts: Option<TemplatableI64>,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Deserialize, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum FrameProcess {
    #[default]
    Row,
    Frame,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
/// Where loop iterations execute.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct LoopPolicy {
    #[serde(default)]
    pub exec: Option<LoopExec>,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Deserialize, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LoopExec {
    Distributed,
    #[default]
    Local,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Deserialize, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LoopMode {
    #[default]
    Sequential,
    Parallel,
    Cursor,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
/// A cursor source for `mode: cursor` loops.
#[derive(Debug, Deserialize, Clone)]
pub struct CursorSpec {
    pub kind: String,
    /// Keychain alias.
    pub auth: String,
    pub claim: String,
    #[serde(default)]
    #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
    pub options: Option<serde_yaml::Value>,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
/// The `spec:` block of a loop.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct LoopSpec {
    #[serde(default)]
    pub mode: Option<LoopMode>,
    /// Either a number or a template string, so it stays loose.
    #[serde(default)]
    #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
    pub max_in_flight: Option<serde_yaml::Value>,
    #[serde(default)]
    pub policy: Option<LoopPolicy>,
    #[serde(default)]
    pub frame: Option<FramePolicy>,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
/// One `next:` arc.
#[derive(Debug, Deserialize, Clone)]
pub struct Arc {
    pub step: String,
    #[serde(default)]
    pub when: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
    pub set: Option<serde_yaml::Value>,
    #[serde(default)]
    #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
    pub spec: Option<serde_yaml::Value>,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
/// Routing behaviour for a `next:` block.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct NextSpec {
    #[serde(default)]
    pub mode: Option<MatchMode>,
    #[serde(default)]
    pub on_no_match: Option<OnNoMatch>,
    #[serde(default)]
    #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
    pub policy: Option<serde_yaml::Value>,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Deserialize, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OnNoMatch {
    #[default]
    Complete,
    Quiet,
}

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
/// The v10 `next:` router form.  `Step::next` stays `serde_yaml::Value`
/// because the legacy shorthand forms are still accepted; this type
/// describes the structured form for the schema and for callers that want
/// it typed.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct NextRouter {
    #[serde(default)]
    pub spec: Option<NextSpec>,
    #[serde(default)]
    pub arcs: Vec<Arc>,
}

/// The **document** shape of `next:`.
///
/// `Step::next` deserializes as free-form YAML because the legacy shorthand
/// forms are still accepted, and constraining it would reject playbooks that
/// run. This union keeps that permissiveness — the `Other` arm accepts
/// anything — while making [`NextRouter`], [`NextSpec`] and [`Arc`] reachable
/// from the schema, so editors can complete the structured form.
///
/// ⚠ It therefore DOCUMENTS the router; it does not CONSTRAIN it.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum NextDoc {
    /// The v10 structured router.
    Router(NextRouter),
    /// Any legacy shorthand form.
    Other(serde_json::Value),
}

/// A named, reusable task in the `workbook:` list.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Deserialize, Clone)]
pub struct WorkbookTask {
    pub name: String,
    #[cfg_attr(feature = "json-schema", schemars(with = "serde_json::Value"))]
    pub tool: serde_yaml::Value,
}

// ---------------------------------------------------------------------------
// JSON Schema generation (noetl/ai-meta#201).
// ---------------------------------------------------------------------------

/// Generate the JSON Schema for a playbook document.
///
/// Emits **draft 2020-12**, matching the schema this replaces — the one the
/// retired Python `_generate_schema` produced from the v10 Pydantic models.
///
/// The schema is deliberately **permissive**: `additionalProperties` is left
/// unset, exactly as the reference schema had it in all 24 of its definitions.
/// It describes and completes a playbook; it does not reject unknown keys,
/// because the parser does not either. Claiming otherwise would make the
/// schema stricter than the runtime and fail valid playbooks.
///
/// ⚠ `Step::next` is typed `serde_yaml::Value`, so the schema describes it as
/// free-form. The structured router form is available as the `NextRouter`
/// definition, but it is **documentation, not a constraint** — the legacy
/// shorthand `next:` forms are still accepted by the parser, and constraining
/// the field would reject them.
#[cfg(feature = "json-schema")]
pub fn playbook_json_schema() -> serde_json::Value {
    let mut schema = serde_json::to_value(schemars::schema_for!(Playbook)).expect("schemars emits valid JSON");

    if let Some(obj) = schema.as_object_mut() {
        obj.insert(
            "$schema".to_string(),
            serde_json::Value::String("https://json-schema.org/draft/2020-12/schema".into()),
        );
        obj.insert(
            "$id".to_string(),
            serde_json::Value::String("https://noetl.io/schema/playbook.schema.json".into()),
        );
        obj.insert("title".to_string(), serde_json::Value::String("NoETL Playbook".into()));
        obj.insert(
            "description".to_string(),
            serde_json::Value::String(
                "JSON Schema for NoETL playbooks, generated from the Rust document \
                 model in noetl-executor (`noetl schema`). Permissive by design: it \
                 describes and completes, it does not reject unknown keys, because \
                 the parser does not either."
                    .into(),
            ),
        );
    }
    schema
}

/// The **document** shape of a step's `tool:` block.
///
/// [`Tool`] above is an execution projection: an internally-tagged enum with
/// one variant per tool kind, carrying exactly the fields the dispatcher needs.
/// That is the right model for running a step and the wrong one for describing
/// a playbook, because real playbooks carry per-kind fields the dispatcher does
/// not read (`name`, `libs`, `pool`, `auth`, …) and kinds the enum has no
/// variant for.
///
/// Generating the schema from [`Tool`] produced a `oneOf` that rejected **268
/// of 279** real playbooks. The reference schema this replaces described the
/// same field as `ToolSpec | [object] | null`, requiring only `kind` — so this
/// reproduces that, and only that.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Deserialize)]
pub struct ToolSpec {
    /// Tool kind — `python`, `postgres`, `http`, `noop`, …
    pub kind: String,
    /// Per-task timeout and policy.
    #[serde(default)]
    pub spec: Option<TaskSpec>,
    /// Where the result goes and how it is shaped.
    #[serde(default)]
    pub output: Option<ToolOutput>,
}

/// `tool:` accepts either one tool or a list of them.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ToolSpecDoc {
    /// A single tool.
    One(ToolSpec),
    /// A sequence of tools run in order.
    Many(Vec<ToolSpec>),
}

#[cfg(test)]
mod next_format_tests {
    use super::*;

    fn parse(yaml: &str) -> Result<NextFormat, String> {
        NextFormat::parse(&serde_yaml::from_str(yaml).unwrap())
    }

    #[test]
    fn bare_name_is_one_unconditional_step() {
        match parse("done").unwrap() {
            NextFormat::Steps(names) => assert_eq!(names, vec!["done".to_string()]),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn list_of_names_fans_out() {
        match parse("[a, b]").unwrap() {
            NextFormat::Steps(names) => assert_eq!(names, vec!["a".to_string(), "b".to_string()]),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn null_means_no_transitions() {
        assert!(matches!(parse("~").unwrap(), NextFormat::Steps(n) if n.is_empty()));
    }

    #[test]
    fn target_list_and_router_still_parse() {
        assert!(matches!(
            parse("[{step: a, when: '{{ x }}'}]").unwrap(),
            NextFormat::Array(v) if v.len() == 1
        ));
        match parse("{spec: {mode: inclusive}, arcs: [{step: a}, {step: b, when: x, args: {k: 1}}]}").unwrap() {
            NextFormat::Router { spec, arcs } => {
                assert_eq!(spec.unwrap().mode.as_deref(), Some("inclusive"));
                assert_eq!(arcs.len(), 2);
                assert_eq!(arcs[1].when_condition.as_deref(), Some("x"));
                assert!(arcs[1].args.is_some());
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn malformed_values_are_errors_not_drops() {
        for (yaml, needle) in [
            ("42", "the number 42"),
            ("true", "the boolean true"),
            ("''", "empty"),
            ("[a, {step: b}]", "not both"),
            ("[{when: x}]", "entry 0"),
            ("{arcs: a}", "`arcs` must be a list"),
            ("{arcs: [a]}", "arcs[0] must be a map"),
            ("{arcs: [{when: x}]}", "arcs[0] has no `step`"),
            ("{arcs: [{step: a, when: 1}]}", "arcs[0].when"),
            ("{spec: x, arcs: []}", "`spec` must be a map"),
            ("{arcs: ~}", "`arcs` must be a list, got null"),
            ("{arcs: [{step: a, set: 1}]}", "arcs[0].set must be a map"),
            ("{arcs: [{step: a, set: [x]}]}", "arcs[0].set must be a map"),
        ] {
            let err = parse(yaml).err().unwrap_or_else(|| panic!("{yaml} should not parse"));
            assert!(err.contains(needle), "{yaml}: {err}");
        }
    }

    /// Router shapes the server accepts (with a warning, or as a no-op) are
    /// not errors here either.
    #[test]
    fn server_valid_router_shapes_parse() {
        for yaml in ["{step: a}", "{spec: {mode: inclusive}}", "{spec: ~}"] {
            match parse(yaml).unwrap_or_else(|e| panic!("{yaml}: {e}")) {
                NextFormat::Router { arcs, .. } => assert!(arcs.is_empty(), "{yaml}"),
                other => panic!("{yaml}: {other:?}"),
            }
        }
        for yaml in [
            "{arcs: [{step: a, args: [1]}]}",
            "{arcs: [{step: a, args: x}]}",
            "{arcs: [{step: a, args: ~}]}",
            "{arcs: [{step: a, condition: x, set: {k: 1}}]}",
            "{arcs: [{step: a, set: ~}]}",
        ] {
            match parse(yaml).unwrap_or_else(|e| panic!("{yaml}: {e}")) {
                NextFormat::Router { arcs, .. } => {
                    assert_eq!(arcs.len(), 1, "{yaml}");
                    assert!(arcs[0].args.is_none(), "{yaml}");
                    assert!(arcs[0].when_condition.is_none(), "{yaml}");
                }
                other => panic!("{yaml}: {other:?}"),
            }
        }
    }

    #[test]
    fn targets_cover_every_form() {
        let t = |yaml: &str| -> Vec<(String, &'static str)> {
            parse(yaml)
                .unwrap()
                .targets()
                .into_iter()
                .map(|(n, w)| (n.to_string(), w))
                .collect()
        };
        assert_eq!(t("a"), vec![("a".into(), "next")]);
        assert_eq!(t("[a, b]"), vec![("a".into(), "next"), ("b".into(), "next")]);
        assert_eq!(
            t("[{step: a}, {when: x, then: [{step: b}]}, {next: [{step: c}]}]"),
            vec![("a".into(), "next"), ("b".into(), "next"), ("c".into(), "next")]
        );
        assert_eq!(t("{arcs: [{step: r}]}"), vec![("r".into(), "next.arcs")]);
        assert!(t("~").is_empty());
    }

    #[test]
    fn from_yaml_value_routes_bare_names() {
        let v: serde_yaml::Value = serde_yaml::from_str("done").unwrap();
        assert!(matches!(NextFormat::from_yaml_value(&v), Some(NextFormat::Steps(_))));
    }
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

    /// Owner decision (unknown keys warn until 9.0.0): `els:` beside `when` /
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
