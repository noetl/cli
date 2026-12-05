//! YAML types the CLI's local runtime executes.
//!
//! The playbook document itself (envelope, steps, `next`, loops, `set`) is
//! parsed and validated by the server's `noetl-orchestrate-core` crate since
//! 0.17.0 (plan issue #6, "one playbook language"); this crate's former
//! document model is gone.  What remains is what the local runtime needs on
//! top of the core model:
//!
//! - [`RuntimeCapabilities`] — the tool kinds and features of the local and
//!   distributed profiles.
//! - [`Executor`], [`ExecutorSpec`], [`ExecutorRequires`] — the root
//!   `executor:` block (the core grammar does not have it; the CLI lifts it
//!   out before parsing).
//! - [`Tool`], [`CmdsList`], [`AuthConfig`], [`SinkTarget`], [`SinkFormat`] —
//!   the typed tool specs the local tools take, including the CLI-only kinds
//!   `provider`, `auth` and `sink`.
//! - [`CaseCondition`], [`ThenBlock`], [`SingleThen`], [`OneOrMany`],
//!   [`CaseStepRoute`], [`WhenCondition`], [`NextStep`] — legacy `case:`
//!   routing (read strictly), kept for the deprecation window (removal no
//!   earlier than CLI 6.7.0).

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
    /// per [`Tool`] arm, plus `noop`).  The CLI compares it with the server's
    /// vocabulary to tell local-only kinds (`auth`, `sink`, `provider`) from
    /// shared ones.
    pub fn local() -> Self {
        Self {
            runtime: "local".to_string(),
            version: "noetl-runtime/1".to_string(),
            tools: [
                "shell", "http", "playbook", "duckdb", "auth", "sink", "rhai", "provider", "agent", "mcp", "noop",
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

// `case:` is deprecated and local-only (the server rejects it outright), so
// the server's "unknown keys are warnings" policy does not reach inside it.
// Everything under a case `then:` / `else:` is STRICT: an unknown key, a
// missing required key or a scalar where a route belongs is a parse error that
// names its path, because a typo beside a valid `step` (`{step: deploy, whne:
// ...}`) would otherwise drop the condition and route unconditionally.
//
// The routes are stored as [`NextStep`], which the runner already executes,
// but they are read through the strict shapes below instead of `NextStep`'s
// permissive untagged `Deserialize`, which stays as it is for a step's own
// `next:`.  The `Case*` types are the schema of that strict reading.

/// A case route read strictly: `{step, when?, args?}` and nothing else.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct CaseStepRoute {
    /// The step to route to.
    pub step: String,
    /// Route only when this condition is true; no `when` routes always.
    #[serde(default)]
    pub when: Option<String>,
    /// Arguments handed to the target step.
    #[serde(default)]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<serde_json::Value>"))]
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

/// Schema of a legacy conditional route inside a case block.
#[cfg(feature = "json-schema")]
#[derive(schemars::JsonSchema)]
#[schemars(deny_unknown_fields)]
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
#[schemars(deny_unknown_fields)]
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

/// Read one case route strictly.  `at` is its path inside the case
/// (`then[0]`, `else[1].then[0]`, ...), used in every error.
fn case_route(value: serde_yaml::Value, at: &str) -> Result<NextStep, String> {
    use serde_yaml::Value;

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Conditional {
        when: String,
        then: Value,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Next {
        next: Value,
    }

    let Value::Mapping(map) = &value else {
        return Err(format!(
            "{at}: a route must be a map such as `{{step: name}}`, got {}",
            describe_yaml(&value)
        ));
    };
    let has = |key: &str| map.contains_key(Value::from(key));
    let strict = |e: serde_yaml::Error| format!("{at}: {e}");
    if has("step") {
        let r: CaseStepRoute = serde_yaml::from_value(value).map_err(strict)?;
        Ok(NextStep::Canonical {
            step: r.step,
            when_condition: r.when,
            args: r.args,
        })
    } else if has("then") {
        let r: Conditional = serde_yaml::from_value(value).map_err(strict)?;
        Ok(NextStep::Conditional {
            when: Some(r.when),
            then: case_routes(r.then, &format!("{at}.then"))?,
        })
    } else if has("next") {
        let r: Next = serde_yaml::from_value(value).map_err(strict)?;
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

/// Read a list of case routes strictly (see [`case_route`]).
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

/// `else:` of a case, read strictly; `else: ~` is the same as no `else`.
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
/// `next` is required and unknown keys are refused, here and in every route
/// below it, so a typo or a scalar fails when the playbook loads instead of
/// matching the case and routing nowhere (or everywhere).
#[derive(Debug)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "json-schema", schemars(deny_unknown_fields))]
pub struct SingleThen {
    /// Where the matched case routes: one route or a non-empty list.
    #[cfg_attr(feature = "json-schema", schemars(with = "CaseNext"))]
    pub next: OneOrMany<NextStep>,
    // Parsed so the load-time error can name it.
    /// A distributed-runtime pipeline.  The local runtime refuses it when the
    /// playbook loads.
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<serde_json::Value>"))]
    pub pipe: Option<serde_yaml::Value>,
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
        #[serde(deny_unknown_fields)]
        struct Map {
            next: Value,
            #[serde(default)]
            pipe: Option<Value>,
        }

        let value = Value::deserialize(deserializer)?;
        match value {
            Value::Sequence(_) => case_routes(value, "then")
                .map(ThenBlock::List)
                .map_err(|e| D::Error::custom(format!("`then:` list: {e}"))),
            Value::Mapping(_) => {
                let map_err = |e: String| D::Error::custom(format!("`then:` map: {e}"));
                let map: Map = serde_yaml::from_value(value).map_err(|e| map_err(e.to_string()))?;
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

#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Deserialize)]
pub struct CaseCondition {
    #[serde(flatten)]
    pub when: WhenCondition,
    pub then: ThenBlock,
    /// Routes taken when `when` is false (a non-empty list), read as strictly
    /// as `then:`.
    #[serde(rename = "else")]
    #[serde(default, deserialize_with = "de_case_else")]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<Vec<CaseRoute>>", length(min = 1)))]
    pub else_steps: Option<Vec<NextStep>>,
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
            ("{foo: 1}", "unknown field `foo`"),
            ("{next: [{step: a}], foo: 1}", "unknown field `foo`"),
            ("{}", "missing field `next`"),
            ("{pipe: {kind: x}}", "missing field `next`"),
            ("[{bogus: 1}]", "`then:` list"),
            ("{next: done}", "`then:` map"),
        ] {
            let err = then(yaml).err().unwrap_or_else(|| panic!("{yaml} should not parse"));
            assert!(err.to_string().contains(needle), "{yaml}: {err}");
        }
    }

    /// A typo beside a valid `step` used to be dropped by `NextStep`'s
    /// permissive reading, leaving an unconditional route.
    #[test]
    fn a_typo_beside_a_valid_step_is_refused_at_every_depth() {
        for (yaml, needle) in [
            ("[{step: a, whne: '{{ false }}'}]", "then[0]: unknown field `whne`"),
            ("{next: {step: a, whne: x}}", "then.next: unknown field `whne`"),
            (
                "{next: [{step: a}, {step: b, wen: x}]}",
                "then.next[1]: unknown field `wen`",
            ),
            (
                "[{next: [{step: a, whne: x}]}]",
                "then[0].next[0]: unknown field `whne`",
            ),
            (
                "[{when: x, then: [{step: a, whne: y}]}]",
                "then[0].then[0]: unknown field `whne`",
            ),
            (
                "[{when: x, then: [{step: a}], els: []}]",
                "then[0]: unknown field `els`",
            ),
            ("[{next: [{step: a}], pipe: x}]", "then[0]: unknown field `pipe`"),
            ("[{then: [{step: a}]}]", "then[0]: missing field `when`"),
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
    fn else_is_read_as_strictly_as_then() {
        let ok: CaseCondition =
            serde_yaml::from_str("when: x\nthen: [{step: a}]\nelse: [{step: b, when: y}]\n").unwrap();
        assert!(matches!(ok.else_steps.as_deref(), Some([NextStep::Canonical { .. }])));
        let none: CaseCondition = serde_yaml::from_str("when: x\nthen: [{step: a}]\nelse: ~\n").unwrap();
        assert!(none.else_steps.is_none());
        let err = serde_yaml::from_str::<CaseCondition>("when: x\nthen: [{step: a}]\nelse: [{step: b, whne: y}]\n")
            .unwrap_err();
        assert!(err.to_string().contains("else[0]: unknown field `whne`"), "{err}");
    }

    #[test]
    fn case_condition_carries_a_typed_then() {
        let case: CaseCondition = serde_yaml::from_str("when: '{{ x }}'\nthen:\n  - step: a\n").unwrap();
        assert!(matches!(case.then, ThenBlock::List(_)));
    }
}
