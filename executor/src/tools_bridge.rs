//! Bridge from the CLI's YAML-parsed [`crate::playbook::Tool`] enum
//! onto the [`noetl_tools`] registry's dispatch API.
//!
//! Added in R-1.1 PR-2c-1 per § H.10.4 of Appendix H of the global
//! hybrid cloud blueprint; fleshed out with adapter helpers in
//! R-1.1 PR-2c-2.  This module is the integration surface between
//! the CLI's parsed playbook and the shared tool registry the
//! worker (R-1.3) also uses.
//!
//! ## Strategy B rollout
//!
//! Replacement of the CLI's inline tool implementations happens
//! incrementally — one tool kind per sub-PR (PR-2c-3 rhai, PR-2c-4
//! shell, PR-2c-5 http, PR-2c-6 duckdb, PR-2c-7 playbook, PR-2c-8
//! auth + sink).  This module ships the adapter layer in PR-2c-2;
//! each subsequent sub-PR fills in one [`dispatch_via_registry`]
//! match arm and replaces the matching CLI call site in
//! `repos/cli/src/playbook_runner.rs`.
//!
//! ## Why a bridge instead of converting the Tool enum directly
//!
//! The CLI's [`crate::playbook::Tool`] enum and the registry's
//! [`noetl_tools::registry::ToolConfig`] carry different invariants:
//!
//! - The CLI's `Tool::Auth { provider, scopes, project }` resolves
//!   credentials inline during dispatch.  The worker resolves them at
//!   credential-resolution time (before tool dispatch).  The bridge
//!   needs to know which mode to use; it's not a trivial enum cast.
//! - The CLI's `Tool::Sink { target, format }` writes outputs through
//!   the runner's filesystem helpers.  The registry would dispatch
//!   sinks through the same `noetl-tools` registry, but the tool kind
//!   doesn't exist on the worker side yet (PR-2c-8 may add it).
//! - The CLI's `Tool::DuckDb { db, command, query, params }` opens a fresh
//!   DuckDB connection per call.  `noetl-tools::tools::duckdb`
//!   manages a pool.  Semantic difference; needs careful migration.
//!
//! Keeping the bridge explicit forces these decisions into one place
//! instead of scattering them across each tool-kind sub-PR.
//!
//! ## GCS upload helper (R-3, noetl/ai-meta#31)
//!
//! [`gcs_upload`] wraps `object_store::gcp::GoogleCloudStorageBuilder`
//! so the CLI's `SinkTarget::Gcs` arm no longer shells out to `gsutil`.
//! Auth flows through the same provider chain as
//! [`resolve_auth_to_bearer`]: workload identity on GKE, Application
//! Default Credentials on dev hosts.  The helper accepts a pluggable
//! `Arc<dyn ObjectStore>` so integration tests substitute an
//! `object_store::memory::InMemory` store without real GCS.  See
//! [`gcs_upload`] for the full credential-chain and error-shape notes.

#![allow(dead_code)] // until PR-2c-4 onwards wires the call sites in.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use bytes::Bytes;
use noetl_tools::auth::GcpAuth;
use noetl_tools::context::ExecutionContext as ToolsExecutionContext;
use noetl_tools::error::ToolError;
/// noetl-tools' retry policy type, re-exported so the CLI parses a tool's
/// `retry:` block into exactly what [`dispatch_with_retry`] hands over.
pub use noetl_tools::registry::RetryConfig;
use noetl_tools::registry::{AuthConfig as ToolsAuthConfig, Tool as ToolsRegistryTool, ToolConfig, ToolRegistry};
use noetl_tools::result::{ToolResult, ToolStatus};
use noetl_tools::tools::object_store as object_store_tool;
use noetl_tools::tools::{
    AgentSession, DuckdbTool, HttpTool, McpTool, ObjectStoreTool, ProviderTool, RhaiTool, ShellTool, SubscriptionTool,
};
use object_store::path::Path as StorePath;
use object_store::ObjectStore;
use object_store::PutPayload;
use tracing::{info_span, Instrument};

use crate::playbook::{
    option_bool, option_response_type, option_timeout_seconds, AuthConfig as CliAuthConfig, CmdsList, HttpResponseType,
    PythonScript, SinkFormat, Tool,
};

// ---------------------------------------------------------------------------
// Bridge outcome — what the dispatch returns back to the caller.
// ---------------------------------------------------------------------------

/// Outcome of a bridged tool dispatch.
///
/// The shape matches the existing CLI surface where
/// `PlaybookRunner::execute_tool` returns `Result<Option<String>>`:
/// `result == Some(s)` for a successful tool execution that produced
/// output the runner stores in `step_results[step].result`; `None`
/// for tools that do not produce a per-step string result (e.g.
/// fire-and-forget sinks).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeOutcome {
    pub result: Option<String>,
    /// The worker's serialized `ToolResult` of this call, deterministic
    /// fields only ([`worker_tool_result`]): what the server's
    /// `steps.<name>` envelope carries as `context.result.context`
    /// (noetl/cli#131).  `None` when the call produced no `ToolResult`.
    pub worker_result: Option<serde_json::Value>,
}

impl BridgeOutcome {
    pub fn empty() -> Self {
        Self {
            result: None,
            worker_result: None,
        }
    }
}

/// A successful call's `ToolResult` as the worker serializes it into its
/// `call.done` event (noetl-tools `ToolResult`, `skip_serializing_if` on the
/// optional fields), with the deterministic fields only: `status`
/// (`"success"`), `data` (here the given value, absent when `None`), and the
/// top-level `stdout` / `stderr` / `exit_code` the tool sets (shell, python,
/// a pipeline).  `duration_ms` is left out (it differs on every run), and so
/// are `error` / `pending_callback` / `child_execution_id`, which a
/// successful local call does not carry.
pub fn worker_tool_result(result: &ToolResult, data: Option<serde_json::Value>) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    map.insert("status".to_string(), serde_json::json!("success"));
    if let Some(data) = data {
        map.insert("data".to_string(), data);
    }
    if let Some(stdout) = &result.stdout {
        map.insert("stdout".to_string(), serde_json::json!(stdout));
    }
    if let Some(stderr) = &result.stderr {
        map.insert("stderr".to_string(), serde_json::json!(stderr));
    }
    if let Some(exit_code) = result.exit_code {
        map.insert("exit_code".to_string(), serde_json::json!(exit_code));
    }
    serde_json::Value::Object(map)
}

// ---------------------------------------------------------------------------
// Bridge context — what the dispatch needs from the caller.
// ---------------------------------------------------------------------------

/// Per-call context for the bridge.  Groups together what would
/// otherwise be many parameters threaded through every dispatch site.
///
/// The CLI's `ExecutionContext` (`repos/cli/src/playbook_runner.rs`)
/// has a different shape than [`ToolsExecutionContext`] — the CLI
/// uses `HashMap<String, String>` for variables and tracks step
/// results separately; `noetl-tools` uses `HashMap<String,
/// serde_json::Value>` and bundles many more execution-level fields
/// (server_url, worker_id, command_id, etc.).
///
/// `BridgeContext` is the narrow view the CLI hands to the bridge;
/// [`to_tools_context`] expands it into the full
/// [`ToolsExecutionContext`] shape.
pub struct BridgeContext<'a> {
    /// Execution id — required by [`ToolsExecutionContext`].  CLI
    /// local mode synthesises this from the start time / playbook
    /// path; the worker uses the snowflake id from `noetl.command`.
    pub execution_id: i64,

    /// Step name the bridged tool is running under.
    pub step: &'a str,

    /// CLI variables map (workload.*, vars.*, <step>.result, etc.).
    pub variables: &'a HashMap<String, String>,

    /// Control-plane server URL.  Empty string when running in
    /// CLI local mode without a server backend.
    pub server_url: String,

    /// Worker id / command id — `None` in CLI local mode.
    pub worker_id: Option<String>,
    pub command_id: Option<String>,

    /// Credential aliases the current playbook's own root `keychain:`
    /// resolved for this tool (alias -> value), the only source of the
    /// keychain fallback of an `auth:` / `credential:` alias
    /// ([`resolve_credential_alias`], noetl/cli#186).  Kept apart from
    /// `variables` so an inherited or workload `keychain.<alias>` variable is
    /// never sent as a credential.  `None` (no fallback) outside the CLI local
    /// runtime.
    pub keychain_auth: Option<&'a HashMap<String, String>>,
}

// ---------------------------------------------------------------------------
// Adapters
// ---------------------------------------------------------------------------

/// Convert a [`BridgeContext`] into the [`ToolsExecutionContext`]
/// shape `noetl-tools` tools expect.  String variables become
/// [`serde_json::Value::String`] entries; secrets stay empty (CLI
/// local mode resolves credentials at the credential-resolver layer,
/// not at tool dispatch).
///
/// Variable shape: **flat**.  Each CLI variable `workload.region`
/// becomes a JSON value at the same flat key in the resulting map.
/// This matches what most `noetl-tools` tools (http / postgres / etc.)
/// expect from their template engine.  The rhai tool needs a
/// *nested* shape so `workload.region` is reachable as a Rhai field
/// access on a `workload` map; see [`to_tools_context_for_rhai`] for
/// the restructured variant used inside the rhai dispatch arm.
pub fn to_tools_context(bridge: &BridgeContext) -> ToolsExecutionContext {
    let variables: HashMap<String, serde_json::Value> = bridge
        .variables
        .iter()
        .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
        .collect();

    ToolsExecutionContext {
        execution_id: bridge.execution_id,
        step: bridge.step.to_string(),
        variables,
        server_url: bridge.server_url.clone(),
        worker_id: bridge.worker_id.clone(),
        command_id: bridge.command_id.clone(),
        ..ToolsExecutionContext::default()
    }
}

/// Build a [`ToolsExecutionContext`] whose `variables` map matches the
/// scope shape the CLI's inline `execute_rhai_script` produced — flat
/// `workload.region` / `vars.x` / `<step>.<field>` keys grouped into
/// nested objects so Rhai's `workload.region` / `vars.x` / `<step>.<field>`
/// field-access syntax works.
///
/// PR-2c-3 introduces this for the rhai dispatch arm.  Other tool
/// kinds (http, postgres, duckdb, etc.) continue to consume the flat
/// shape from [`to_tools_context`] because their template engines
/// expect the `{{workload.region}}` lookup style, not Rhai-style
/// field navigation.
pub fn to_tools_context_for_rhai(bridge: &BridgeContext) -> ToolsExecutionContext {
    let mut variables: HashMap<String, serde_json::Value> = HashMap::new();
    let mut workload_map: serde_json::Map<String, serde_json::Value> = serde_json::Map::new();
    let mut vars_map: serde_json::Map<String, serde_json::Value> = serde_json::Map::new();
    let mut step_maps: HashMap<String, serde_json::Map<String, serde_json::Value>> = HashMap::new();

    for (key, value) in bridge.variables {
        let val = serde_json::Value::String(value.clone());
        if let Some(suffix) = key.strip_prefix("workload.") {
            workload_map.insert(suffix.to_string(), val);
        } else if let Some(suffix) = key.strip_prefix("vars.") {
            vars_map.insert(suffix.to_string(), val);
        } else if let Some((step, field)) = key.split_once('.') {
            step_maps
                .entry(step.to_string())
                .or_default()
                .insert(field.to_string(), val);
        } else {
            // Unprefixed keys land at the top level — same shape as
            // [`to_tools_context`].
            variables.insert(key.clone(), val);
        }
    }

    if !workload_map.is_empty() {
        variables.insert("workload".to_string(), serde_json::Value::Object(workload_map));
    }
    if !vars_map.is_empty() {
        variables.insert("vars".to_string(), serde_json::Value::Object(vars_map));
    }
    for (step, map) in step_maps {
        variables.insert(step, serde_json::Value::Object(map));
    }

    ToolsExecutionContext {
        execution_id: bridge.execution_id,
        step: bridge.step.to_string(),
        variables,
        server_url: bridge.server_url.clone(),
        worker_id: bridge.worker_id.clone(),
        command_id: bridge.command_id.clone(),
        ..ToolsExecutionContext::default()
    }
}

/// Build a [`ToolConfig`] from a CLI [`Tool`] enum variant.
///
/// The `kind` string matches what [`noetl_tools::registry::ToolRegistry`]
/// uses for dispatch.  The `config` payload is the variant's fields
/// serialized as JSON; the receiving tool deserializes its own
/// expected schema from this value (e.g. `noetl_tools::tools::shell`
/// expects `{"cmds": [...]}`).
///
/// `Tool::Unsupported` returns a `ToolConfig` with `kind: "unsupported"`
/// — dispatch will fail at registry lookup, which matches the CLI's
/// current behaviour of emitting an error.
pub fn to_tools_config(tool: &Tool) -> ToolConfig {
    let (kind, config) = match tool {
        Tool::Shell {
            command,
            cmds,
            cwd,
            env,
            timeout_seconds,
            shell,
            capture,
        } => {
            // The noetl/tools#126 shape, never joined and never split:
            // `command` (or a `cmds` string) is ONE process; a `cmds` list
            // stays a list, each entry its own process. With both set, both
            // keys are emitted so ShellConfig refuses the config instead of
            // picking one.
            //
            // The Tool::Shell arm of `dispatch_via_registry` does not use
            // this helper: it resolves the processes with
            // [`shell_processes`] and runs each through
            // [`shell_command_config`].
            // `timeout_seconds` / `capture` as noetl-tools would read them;
            // an invalid value goes through as written for it to refuse.
            let mut cfg = serde_json::json!({
                "shell": shell.as_deref().unwrap_or(DEFAULT_LOCAL_SHELL),
                "capture": match option_bool(capture.as_ref(), "capture") {
                    Ok(b) => serde_json::json!(b.unwrap_or(true)),
                    Err(_) => capture.clone().unwrap_or_default(),
                },
            });
            if let Some(dir) = cwd {
                cfg["cwd"] = serde_json::json!(dir);
            }
            if !env.is_empty() {
                // Raw values: noetl-tools' `deserialize_env` coerces them
                // (and refuses an object / array) the way `shell_env` does.
                cfg["env"] = serde_json::json!(env);
            }
            match option_timeout_seconds(timeout_seconds.as_ref()) {
                Ok(Some(t)) => cfg["timeout_seconds"] = serde_json::json!(t),
                Ok(None) => {}
                Err(_) => cfg["timeout_seconds"] = timeout_seconds.clone().unwrap_or_default(),
            }
            match (command, cmds) {
                (Some(c), CmdsList::Multiple(v)) if v.is_empty() => cfg["command"] = serde_json::json!(c),
                (Some(c), other) => {
                    cfg["command"] = serde_json::json!(c);
                    cfg["cmds"] = cmds_json(other);
                }
                (None, CmdsList::Single(s)) => cfg["command"] = serde_json::json!(s),
                (None, CmdsList::Multiple(v)) => cfg["cmds"] = serde_json::json!(v),
            }
            ("shell", cfg)
        }
        Tool::Http {
            method,
            url,
            headers,
            params,
            body,
            json,
            form,
            timeout_seconds,
            follow_redirects,
            response_type,
            expose_response_headers: _, // deprecated no-op (noetl/cli#133): headers are always in the result
            auth: _, // resolved at dispatch time into a Bearer header; not threaded through ToolConfig.auth (see PR-2c-5)
        } => {
            // noetl-tools' HttpConfig deserializes the method via
            // `#[serde(rename_all = "UPPERCASE")]`, so we emit the
            // uppercased CLI string here.  The body is wrapped as a
            // JSON Value: if the CLI's body parses as JSON we pass the
            // parsed Value (so reqwest serialises it as JSON with the
            // right Content-Type); otherwise we pass it as a JSON
            // string which noetl-tools sends verbatim as the body.
            let mut cfg = serde_json::json!({
                "method": method.to_uppercase(),
                "url": url,
                "headers": headers,
                "params": params,
                "body": body.as_ref().map(http_body_json),
            });
            match HttpOptions::of(tool) {
                Ok(opts) => apply_http_options(&mut cfg, &opts),
                // An invalid option goes through as written for noetl-tools
                // to refuse (dispatch refuses it before this point).
                Err(_) => {
                    if let Some(json) = json {
                        cfg["json"] = json.clone();
                    }
                    if let Some(form) = form {
                        cfg["form"] = serde_json::json!(form);
                    }
                    for (key, value) in [
                        ("timeout_seconds", timeout_seconds),
                        ("follow_redirects", follow_redirects),
                        ("response_type", response_type),
                    ] {
                        if let Some(v) = value {
                            cfg[key] = v.clone();
                        }
                    }
                }
            }
            ("http", cfg)
        }
        Tool::Playbook {
            path,
            args,
            input,
            return_result,
            result_step,
        } => (
            "playbook",
            serde_json::json!({
                "path": path,
                "args": args,
                "input": input,
                "return_result": return_result,
                "result_step": result_step,
            }),
        ),
        Tool::DuckDb {
            db,
            command,
            query,
            params,
        } => (
            // noetl-tools' DuckdbConfig schema uses `db_path` (not
            // `db`) and `query` (alias `command`); `command` wins here
            // and a missing one becomes an empty string (the dispatch
            // arm refuses both cases via `duckdb_sql`).  Params pass
            // through as the JSON values they are.
            "duckdb",
            serde_json::json!({
                "db_path": db,
                "query": command.clone().or_else(|| query.clone()).unwrap_or_default(),
                "params": params,
                "as_objects": true,
            }),
        ),
        Tool::Postgres {
            command,
            query,
            params,
            host,
            port,
            database,
            user,
            schema,
            as_objects,
            // Connection material and credential slots: resolved only by
            // `postgres_tool_config`, never copied into this view (it may be
            // logged or compared in tests).
            connection_string: _,
            password: _,
            auth: _,
            credential: _,
        } => {
            // The step as written, in noetl-tools' `PostgresConfig` shape
            // (no credential resolution, no password or DSN).  The dispatch
            // arm does not use this: it builds its config with
            // `postgres_tool_config`.
            let mut cfg = serde_json::json!({
                "query": command.clone().or_else(|| query.clone()).unwrap_or_default(),
                "params": params,
                "as_objects": as_objects.clone().unwrap_or(serde_json::Value::Bool(true)),
            });
            let fields = [
                ("host", host),
                ("database", database),
                ("user", user),
                ("schema", schema),
            ];
            for (k, v) in fields {
                if let Some(v) = v {
                    cfg[k] = serde_json::json!(v);
                }
            }
            if let Some(p) = port {
                cfg["port"] = yaml_to_json(p);
            }
            ("postgres", cfg)
        }
        Tool::Python {
            code,
            script,
            args,
            python,
            env,
            timeout_seconds,
            cwd,
        } => {
            // noetl-tools' `PythonConfig`.  The bridge's own dispatch does not
            // use this (see `run_python_process`); invalid `env` /
            // `timeout_seconds` values go through as written.
            let mut cfg = serde_json::json!({
                "args": args,
                "python": python.clone().unwrap_or_else(default_python),
            });
            if let Some(c) = code {
                cfg["code"] = serde_json::json!(c);
            }
            if let Some(s) = script {
                cfg["script"] = serde_json::json!(s);
            }
            if !env.is_empty() {
                cfg["env"] = match python_env(env) {
                    Ok(env) => serde_json::json!(env),
                    Err(_) => serde_json::json!(env),
                };
            }
            match option_timeout_seconds(timeout_seconds.as_ref()) {
                Ok(Some(t)) => cfg["timeout_seconds"] = serde_json::json!(t),
                Ok(None) => {}
                Err(_) => cfg["timeout_seconds"] = timeout_seconds.clone().unwrap_or_default(),
            }
            if let Some(dir) = cwd {
                cfg["cwd"] = serde_json::json!(dir);
            }
            ("python", cfg)
        }
        Tool::Rhai { code, args } => (
            "rhai",
            serde_json::json!({
                "code": code,
                "args": args,
            }),
        ),
        Tool::Auth {
            provider,
            scopes,
            project,
        } => (
            "auth",
            serde_json::json!({
                "provider": provider,
                "scopes": scopes,
                "project": project,
            }),
        ),
        Tool::Sink { target, format } => (
            "sink",
            serde_json::json!({
                "target": target_to_value(target),
                "format": format!("{:?}", format).to_lowercase(),
            }),
        ),
        Tool::Provider {
            provider,
            runtime,
            action,
            service,
            dry_run,
            input,
            poll,
            endpoint,
            stack,
            confirm,
            reconcile,
            known_desired,
            guard,
            // `auth` is mapped to ToolConfig.auth in the dispatch arm, not into
            // the config body (the ProviderSpec ignores an `auth` config key).
            auth: _,
        } => {
            // Assemble the provider config body the noetl-tools ProviderSpec
            // deserializes.  Optional fields are omitted when absent so the
            // tool's own serde defaults (e.g. runtime=rest, dry_run=true) apply.
            let mut cfg = serde_json::Map::new();
            cfg.insert("provider".into(), serde_json::json!(provider));
            cfg.insert("action".into(), serde_json::json!(action));
            if let Some(r) = runtime {
                cfg.insert("runtime".into(), serde_json::json!(r));
            }
            if let Some(s) = service {
                cfg.insert("service".into(), serde_json::json!(s));
            }
            if let Some(d) = dry_run {
                cfg.insert("dry_run".into(), yaml_to_json(d));
            }
            if let Some(i) = input {
                cfg.insert("input".into(), yaml_to_json(i));
            }
            if let Some(p) = poll {
                cfg.insert("poll".into(), yaml_to_json(p));
            }
            if let Some(e) = endpoint {
                cfg.insert("endpoint".into(), yaml_to_json(e));
            }
            if let Some(s) = stack {
                cfg.insert("stack".into(), serde_json::json!(s));
            }
            if let Some(c) = confirm {
                cfg.insert("confirm".into(), serde_json::json!(c));
            }
            if let Some(r) = reconcile {
                cfg.insert("reconcile".into(), serde_json::json!(r));
            }
            if let Some(k) = known_desired {
                cfg.insert("known_desired".into(), yaml_to_json(k));
            }
            if let Some(g) = guard {
                cfg.insert("guard".into(), yaml_to_json(g));
            }
            ("provider", serde_json::Value::Object(cfg))
        }
        Tool::Agent {
            framework,
            model,
            prompt,
            system,
            max_turns,
            max_tokens,
            temperature,
            endpoint,
            tools,
            // Mapped to ToolConfig.auth by `start_agent_session`.
            auth: _,
            claude_bin,
            allowed_tools,
            mcp_config,
            workdir,
            thinking,
            effort,
            prompt_cache,
            mcp_servers,
            agents,
            remote,
            input,
        } => {
            // Optional fields are omitted when absent so the noetl-tools
            // AgentConfig serde defaults (max_turns=8, max_tokens=4096) apply.
            let mut cfg = serde_json::Map::new();
            cfg.insert("framework".into(), serde_json::json!(framework));
            cfg.insert("model".into(), serde_json::json!(model));
            cfg.insert("prompt".into(), serde_json::json!(prompt));
            if let Some(s) = system {
                cfg.insert("system".into(), serde_json::json!(s));
            }
            if let Some(n) = max_turns {
                cfg.insert("max_turns".into(), serde_json::json!(n));
            }
            if let Some(n) = max_tokens {
                cfg.insert("max_tokens".into(), serde_json::json!(n));
            }
            if let Some(t) = temperature {
                cfg.insert("temperature".into(), serde_json::json!(t));
            }
            if let Some(e) = endpoint {
                cfg.insert("endpoint".into(), serde_json::json!(e));
            }
            if let Some(t) = tools {
                cfg.insert("tools".into(), yaml_to_json(t));
            }
            if let Some(b) = claude_bin {
                cfg.insert("claude_bin".into(), serde_json::json!(b));
            }
            if let Some(t) = allowed_tools {
                cfg.insert("allowed_tools".into(), serde_json::json!(t));
            }
            if let Some(m) = mcp_config {
                cfg.insert("mcp_config".into(), serde_json::json!(m));
            }
            if let Some(w) = workdir {
                cfg.insert("workdir".into(), serde_json::json!(w));
            }
            if let Some(t) = thinking {
                cfg.insert("thinking".into(), serde_json::json!(t));
            }
            if let Some(e) = effort {
                cfg.insert("effort".into(), serde_json::json!(e));
            }
            if let Some(p) = prompt_cache {
                cfg.insert("prompt_cache".into(), serde_json::json!(p));
            }
            for (key, value) in [
                ("mcp_servers", mcp_servers),
                ("agents", agents),
                ("remote", remote),
                ("input", input),
            ] {
                if let Some(v) = value {
                    cfg.insert(key.into(), yaml_to_json(v));
                }
            }
            ("agent", serde_json::Value::Object(cfg))
        }
        Tool::Mcp {
            endpoint,
            server,
            method,
            tool,
            arguments,
            params,
            timeout,
            headers,
            // Mapped to ToolConfig.auth by `mcp_tool_config`.
            auth: _,
            on_provider_error,
            protocol_version,
        } => {
            let mut cfg = serde_json::Map::new();
            let mut put = |k: &str, v: Option<serde_json::Value>| {
                if let Some(v) = v {
                    cfg.insert(k.into(), v);
                }
            };
            put("endpoint", endpoint.as_ref().map(|v| serde_json::json!(v)));
            put("server", server.as_ref().map(|v| serde_json::json!(v)));
            put("method", method.as_ref().map(|v| serde_json::json!(v)));
            put("tool", tool.as_ref().map(|v| serde_json::json!(v)));
            put("arguments", arguments.as_ref().map(yaml_to_json));
            put("params", params.as_ref().map(yaml_to_json));
            put("timeout", timeout.as_ref().map(yaml_to_json));
            put("headers", headers.as_ref().map(yaml_to_json));
            put(
                "on_provider_error",
                on_provider_error.as_ref().map(|v| serde_json::json!(v)),
            );
            put(
                "protocol_version",
                protocol_version.as_ref().map(|v| serde_json::json!(v)),
            );
            put("client_name", Some(serde_json::json!("noetl-cli")));
            ("mcp", serde_json::Value::Object(cfg))
        }
        Tool::Subscription {
            source,
            operation,
            auth,
            batch,
            timeout_ms,
            ack,
            ack_ids,
            nack_delay_ms,
            url,
            user,
            password,
            token,
            stream,
            consumer,
            subscription,
            endpoint,
            brokers,
            topic,
            group,
            every,
            immediate,
            payload,
            project,
            data,
            data_encoding,
            attributes,
            ordering_key,
            messages,
            ack_id,
            ack_deadline_seconds,
        } => {
            let mut cfg = serde_json::Map::new();
            let mut put = |k: &str, v: Option<serde_json::Value>| {
                if let Some(v) = v {
                    cfg.insert(k.into(), v);
                }
            };
            put("source", Some(serde_json::json!(source)));
            put("operation", operation.as_ref().map(|v| serde_json::json!(v)));
            put("auth", auth.as_ref().map(|v| serde_json::json!(v)));
            put("batch", batch.as_ref().map(yaml_to_json));
            put("timeout_ms", timeout_ms.as_ref().map(yaml_to_json));
            put("ack", ack.as_ref().map(yaml_to_json));
            put("ack_ids", ack_ids.as_ref().map(yaml_to_json));
            put("nack_delay_ms", nack_delay_ms.as_ref().map(yaml_to_json));
            put("url", url.as_ref().map(|v| serde_json::json!(v)));
            put("user", user.as_ref().map(|v| serde_json::json!(v)));
            put("password", password.as_ref().map(|v| serde_json::json!(v.expose())));
            put("token", token.as_ref().map(|v| serde_json::json!(v.expose())));
            put("stream", stream.as_ref().map(|v| serde_json::json!(v)));
            put("consumer", consumer.as_ref().map(|v| serde_json::json!(v)));
            put("subscription", subscription.as_ref().map(|v| serde_json::json!(v)));
            put("endpoint", endpoint.as_ref().map(|v| serde_json::json!(v)));
            put("brokers", brokers.as_ref().map(yaml_to_json));
            put("topic", topic.as_ref().map(|v| serde_json::json!(v)));
            put("group", group.as_ref().map(|v| serde_json::json!(v)));
            put("every", every.as_ref().map(yaml_to_json));
            put("immediate", immediate.as_ref().map(yaml_to_json));
            put("payload", payload.as_ref().map(yaml_to_json));
            put("project", project.as_ref().map(|v| serde_json::json!(v)));
            put("data", data.as_ref().map(yaml_to_json));
            put("data_encoding", data_encoding.as_ref().map(|v| serde_json::json!(v)));
            put("attributes", attributes.as_ref().map(yaml_to_json));
            put("ordering_key", ordering_key.as_ref().map(|v| serde_json::json!(v)));
            put("messages", messages.as_ref().map(yaml_to_json));
            put("ack_id", ack_id.as_ref().map(|v| serde_json::json!(v)));
            put("ack_deadline_seconds", ack_deadline_seconds.as_ref().map(yaml_to_json));
            ("subscription", serde_json::Value::Object(cfg))
        }
        Tool::Noop { message, result } => (
            "noop",
            serde_json::json!({"message": message, "result": result.as_ref().map(yaml_to_json)}),
        ),
        Tool::ObjectStore { auth, content, fields } => {
            // Only what the tool itself reads: `kind`, `name`, `args`,
            // `input` and `retry` belong to the step.  An unknown key goes
            // along, so the tool refuses it.
            let mut map: serde_json::Map<String, serde_json::Value> = fields
                .0
                .iter()
                .filter(|(k, _)| *k == "timeout" || !object_store_tool::FRAMEWORK_KEYS.contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            for (key, value) in [("auth", auth), ("content", content)] {
                if let Some(value) = value {
                    map.insert(key.to_string(), value.expose().clone());
                }
            }
            (OBJECT_STORE_KIND, serde_json::Value::Object(map))
        }
        Tool::Wasm {
            module,
            plugin,
            entry,
            input,
        } => (
            "wasm",
            serde_json::json!({
                "module": module,
                "plugin": plugin.as_ref().map(yaml_to_json),
                "entry": entry,
                "input": input.as_ref().map(yaml_to_json),
            }),
        ),
        Tool::Unsupported => ("unsupported", serde_json::json!({})),
    };

    ToolConfig {
        kind: kind.to_string(),
        config,
        timeout: None,
        // The tool's `retry:` block is set at dispatch (`dispatch_with_retry`).
        retry: None,
        auth: None,
    }
}

fn cmds_json(cmds: &CmdsList) -> serde_json::Value {
    match cmds {
        CmdsList::Single(s) => serde_json::json!(s),
        CmdsList::Multiple(v) => serde_json::json!(v),
    }
}

/// The processes a `kind: shell` tool runs, in order (the noetl/tools#126
/// contract):
///
/// - `command: <string>`: one process. A multi-line value is one script.
/// - `cmds: <string>`: one process, like `command:`.
/// - `cmds: [a, b, ...]`: one process per entry.
/// - both `command` and a non-empty `cmds`: an error.
///
/// Nothing is split on newlines. Blank entries are skipped, and an empty tool
/// runs nothing.
pub fn shell_processes(command: Option<&str>, cmds: &CmdsList) -> Result<Vec<String>> {
    let cmds_set = match cmds {
        CmdsList::Single(_) => true,
        CmdsList::Multiple(v) => !v.is_empty(),
    };
    let all: Vec<String> = match (command, cmds_set) {
        (Some(_), true) => anyhow::bail!(
            "shell tool: set either `command` (one process) or `cmds` (a list, one process per entry), not both"
        ),
        (Some(c), false) => vec![c.to_string()],
        (None, _) => match cmds {
            CmdsList::Single(s) => vec![s.clone()],
            CmdsList::Multiple(v) => v.clone(),
        },
    };
    Ok(all.into_iter().filter(|c| !c.trim().is_empty()).collect())
}

/// The interpreter a local `kind: shell` step runs when it sets no `shell:`.
/// The local runtime has always used `bash`; noetl-tools defaults to `sh`.
pub const DEFAULT_LOCAL_SHELL: &str = "bash";

/// The per-process settings of a `kind: shell` step besides the command
/// (noetl-tools `ShellConfig`), already rendered.  `Debug` is not derived:
/// `env` may hold a resolved secret.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ShellOptions {
    /// Working directory (`ShellConfig.cwd`); `None` inherits the CLI's.
    pub cwd: Option<String>,
    /// Extra environment, already coerced to strings ([`shell_env`]).
    pub env: HashMap<String, String>,
    /// Per-process timeout (`ShellConfig.timeout_seconds`).
    pub timeout_seconds: Option<u64>,
    /// Interpreter; `None` is [`DEFAULT_LOCAL_SHELL`].
    pub shell: Option<String>,
    /// Capture stdout / stderr; `None` is `true`.
    pub capture: Option<bool>,
}

/// A `kind: shell` `env:` as process environment, the way noetl-tools'
/// `ShellConfig` coerces it: a string as is, a number or bool as its text,
/// null as `""`; an object or array is an error naming the variable (never
/// its value).
pub fn shell_env(env: &HashMap<String, serde_json::Value>) -> Result<HashMap<String, String>> {
    tool_env("shell", env)
}

/// A `kind: python` `env:` as process environment.  Unlike [`shell_env`]
/// nothing is coerced: noetl-tools 6.4.0 deserializes `PythonConfig.env` as
/// a plain string map, so the worker refuses a number, bool or null, and so
/// does this, naming the variable (never its value).  The value is checked
/// after rendering and typing, so a quoted `"8080"`, a blank value or a
/// template that renders to one is refused too, as it is on the worker.
pub fn python_env(env: &HashMap<String, serde_json::Value>) -> Result<HashMap<String, String>> {
    let mut out = HashMap::with_capacity(env.len());
    for (key, value) in env {
        let got = match value {
            serde_json::Value::String(s) => {
                out.insert(key.clone(), s.clone());
                continue;
            }
            serde_json::Value::Null => "null (a blank value renders as null)",
            serde_json::Value::Number(_) => "a number",
            serde_json::Value::Bool(_) => "a bool",
            serde_json::Value::Array(_) => "an array",
            serde_json::Value::Object(_) => "an object",
        };
        anyhow::bail!(
            "python tool: env.{key} must be a string; got {got}. The worker's python `env:` is a string map and \
             refuses it too (values are typed after rendering, so a quoted number is a number); pass it in `args:`, \
             or give the variable non-numeric text"
        );
    }
    Ok(out)
}

/// [`shell_env`]; `kind` names the tool in the error.
fn tool_env(kind: &str, env: &HashMap<String, serde_json::Value>) -> Result<HashMap<String, String>> {
    let mut out = HashMap::with_capacity(env.len());
    for (key, value) in env {
        let text = match value {
            serde_json::Value::Null => String::new(),
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Number(n) => n.to_string(),
            serde_json::Value::Bool(b) => b.to_string(),
            serde_json::Value::Array(_) => {
                anyhow::bail!("{kind} tool: env.{key} must be a string, number, bool or null; got an array")
            }
            serde_json::Value::Object(_) => {
                anyhow::bail!("{kind} tool: env.{key} must be a string, number, bool or null; got an object")
            }
        };
        out.insert(key.clone(), text);
    }
    Ok(out)
}

/// Build a single-process ToolConfig for the shell tool. The `Tool::Shell`
/// dispatch arm runs one of these per entry of [`shell_processes`], each with
/// the step's `opts` (so a `timeout_seconds` limits each process).
fn shell_command_config(command: &str, opts: &ShellOptions) -> ToolConfig {
    let mut config = serde_json::json!({
        "command": command,
        "shell": opts.shell.as_deref().unwrap_or(DEFAULT_LOCAL_SHELL),
        "capture": opts.capture.unwrap_or(true),
    });
    if let Some(dir) = &opts.cwd {
        config["cwd"] = serde_json::json!(dir);
    }
    if !opts.env.is_empty() {
        config["env"] = serde_json::json!(opts.env);
    }
    if let Some(t) = opts.timeout_seconds {
        config["timeout_seconds"] = serde_json::json!(t);
    }
    ToolConfig {
        kind: "shell".to_string(),
        config,
        timeout: None,
        retry: None,
        auth: None,
    }
}

/// One shell process of a step with `timeout_seconds:`, run so that a timeout
/// kills every descendant (Codex r5 #2).
///
/// noetl-tools 6.4.0's `ShellTool` kills only its direct child on timeout, so
/// `sleep 60 & wait` (or a pipeline) leaves the rest running.  This tool
/// spawns the process the same way (`<shell> -c <command>`, `cwd`, the
/// filtered inherited environment then the step `env:`, `capture`) and
/// returns the same results (`ToolResult::from_shell` /
/// `ToolResult::timeout`), but the shell leads a new process group and the
/// whole group gets `SIGKILL` when the limit passes.  The limit also covers
/// reading captured output after the shell exits, so a background process
/// holding the pipes open cannot keep the step running past it.  It is
/// registered like any noetl-tools tool, so a `retry:` block applies as
/// before.  The command is not rendered as a template: the bridge passes
/// rendered values.
#[cfg(unix)]
struct ProcessGroupShellTool {
    command: String,
    opts: ShellOptions,
    limit: std::time::Duration,
}

#[cfg(unix)]
#[async_trait::async_trait]
impl ToolsRegistryTool for ProcessGroupShellTool {
    fn name(&self) -> &'static str {
        "shell"
    }

    async fn execute(
        &self,
        _config: &ToolConfig,
        _ctx: &ToolsExecutionContext,
    ) -> std::result::Result<ToolResult, ToolError> {
        run_shell_in_process_group(&self.command, &self.opts, self.limit).await
    }
}

/// A one-tool registry running `command` with a [`ProcessGroupShellTool`]
/// when `opts` sets a timeout; `None` (use noetl-tools' `ShellTool`)
/// otherwise.
#[cfg(unix)]
fn process_group_shell_registry(command: &str, opts: &ShellOptions) -> Option<ToolRegistry> {
    let tool = ProcessGroupShellTool {
        command: command.to_string(),
        opts: opts.clone(),
        limit: std::time::Duration::from_secs(opts.timeout_seconds?),
    };
    Some(single_tool_registry(tool).0)
}

/// Not unix: no process groups; every process runs through `ShellTool`.
#[cfg(not(unix))]
fn process_group_shell_registry(_command: &str, _opts: &ShellOptions) -> Option<ToolRegistry> {
    None
}

/// Run `command` per `opts` in its own process group, killing the group if it
/// has not finished (and closed its output) within `limit`.
#[cfg(unix)]
async fn run_shell_in_process_group(
    command: &str,
    opts: &ShellOptions,
    limit: std::time::Duration,
) -> std::result::Result<ToolResult, ToolError> {
    // As `ShellTool`: no time left means a timeout without spawning.
    if limit.is_zero() {
        return Ok(ToolResult::timeout(0).with_duration(0));
    }
    let start = Instant::now();
    let capture = opts.capture.unwrap_or(true);
    let mut cmd = tokio::process::Command::new(opts.shell.as_deref().unwrap_or(DEFAULT_LOCAL_SHELL));
    cmd.arg("-c").arg(command);
    if let Some(dir) = &opts.cwd {
        cmd.current_dir(dir);
    }
    // As noetl-tools: the filtered environment first (env_clear must come
    // before any other env call), the step `env:` last.
    cmd.env_clear();
    cmd.envs(noetl_tools::subprocess_env::filtered_process_env());
    cmd.envs(&opts.env);
    if capture {
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
    }
    // pgid = the shell's pid, inherited by every descendant that does not
    // move itself to another group or session.
    cmd.process_group(0);
    cmd.kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| ToolError::Process(format!("Failed to spawn process: {e}")))?;
    let pgid = child.id().and_then(|id| i32::try_from(id).ok());
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let finished = tokio::time::timeout(limit, async {
        tokio::join!(child.wait(), read_shell_stream(stdout), read_shell_stream(stderr))
    })
    .await;
    match finished {
        Ok((status, stdout, stderr)) => {
            let status = status.map_err(|e| ToolError::Process(format!("Failed to wait for process: {e}")))?;
            let exit_code = status.code().unwrap_or(-1);
            let duration_ms = start.elapsed().as_millis() as u64;
            Ok(ToolResult::from_shell(exit_code, stdout, stderr).with_duration(duration_ms))
        }
        Err(_) => {
            if let Some(pgid) = pgid {
                use nix::sys::signal::{killpg, Signal};
                // ESRCH (the group is already gone) is fine.
                let _ = killpg(nix::unistd::Pid::from_raw(pgid), Signal::SIGKILL);
            }
            // Reaps the shell (and kills it, had it left the group).
            let _ = child.kill().await;
            let duration_ms = start.elapsed().as_millis() as u64;
            Ok(ToolResult::timeout(limit.as_secs()).with_duration(duration_ms))
        }
    }
}

/// A captured stream read the way noetl-tools' `ShellTool` reads it: line by
/// line, each line followed by `\n`; empty when not captured.
#[cfg(unix)]
async fn read_shell_stream<R: tokio::io::AsyncRead + Unpin>(stream: Option<R>) -> String {
    use tokio::io::AsyncBufReadExt;
    let mut output = String::new();
    if let Some(stream) = stream {
        let mut lines = tokio::io::BufReader::new(stream).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            output.push_str(&line);
            output.push('\n');
        }
    }
    output
}

/// Most bytes of each captured stream a failed shell step's error shows.
const SHELL_ERROR_TAIL_BYTES: usize = 4096;
/// Most lines of each captured stream a failed shell step's error shows.
const SHELL_ERROR_TAIL_LINES: usize = 40;

/// The error of a shell process that did not succeed (noetl/cli#185):
/// `Command failed with exit code: <N>`, then the captured `stderr:` and
/// `stdout:`, in that order, each omitted when empty.
///
/// Each stream is scrubbed of the run's registered secrets
/// ([`crate::secret_scrubber`]) first, then trimmed of trailing whitespace
/// and cut to its tail ([`shell_output_tail`]).  `exit_code` is `None` when
/// the tool reported none (a timeout); `reason` (the tool's error) is then
/// shown with it.  noetl-tools reports a process killed by a signal as `-1`.
pub fn shell_failure_message(exit_code: Option<i64>, reason: Option<&str>, stdout: &str, stderr: &str) -> String {
    let code = match (exit_code, reason.map(str::trim).filter(|r| !r.is_empty())) {
        (Some(-1), _) => "-1 (terminated by a signal)".to_string(),
        (Some(c), _) => c.to_string(),
        (None, Some(r)) => format!("unknown ({})", crate::secret_scrubber::scrub_str(r)),
        (None, None) => "unknown".to_string(),
    };
    with_output_tails(format!("Command failed with exit code: {code}"), stdout, stderr)
}

/// `head`, then the captured `stderr:` and `stdout:` of a failed process, in
/// that order, each scrubbed of the run's registered secrets, trimmed of
/// trailing whitespace, cut to its tail ([`shell_output_tail`]) and omitted
/// when empty (noetl/cli#185).
fn with_output_tails(head: String, stdout: &str, stderr: &str) -> String {
    let mut msg = head;
    for (label, text) in [("stderr", stderr), ("stdout", stdout)] {
        let scrubbed = crate::secret_scrubber::scrub_str(text);
        let tail = shell_output_tail(scrubbed.trim_end());
        if !tail.is_empty() {
            msg.push_str(&format!("\n{label}:\n{tail}"));
        }
    }
    msg
}

/// The tail of `text`: at most [`SHELL_ERROR_TAIL_LINES`] lines and
/// [`SHELL_ERROR_TAIL_BYTES`] bytes (cut on a char boundary), after a
/// `... (N bytes truncated)` line when anything was cut.
fn shell_output_tail(text: &str) -> String {
    let mut start = text
        .rmatch_indices('\n')
        .nth(SHELL_ERROR_TAIL_LINES - 1)
        .map_or(0, |(i, _)| i + 1);
    if text.len() - start > SHELL_ERROR_TAIL_BYTES {
        start = text.len() - SHELL_ERROR_TAIL_BYTES;
        while !text.is_char_boundary(start) {
            start += 1;
        }
    }
    if start == 0 {
        text.to_string()
    } else {
        format!("... ({start} bytes truncated)\n{}", &text[start..])
    }
}

/// One shell process's outcome (noetl/cli#133).  noetl-tools' shell tool
/// packs the result into `ToolResult.data` as a typed JSON object,
/// `{"exit_code": i32, "stdout": String, "stderr": String}`, which is the
/// step result as is: the worker's shape ([`shell_result_data`]).  The run's
/// secrets are scrubbed from it wherever a result leaves the run (the
/// outcome, sinks, printed previews), like any other step result.
///
/// A process that did not succeed is an error carrying the captured output,
/// scrubbed and cut to its tail, not just the exit code (noetl/cli#185,
/// [`shell_failure_message`]).
fn shell_step_result(result: ToolResult) -> Result<BridgeOutcome> {
    if result.status != ToolStatus::Success {
        let data = result.data.as_ref();
        let field = |k: &str| data.and_then(|d| d.get(k)?.as_str()).unwrap_or_default();
        let exit_code = data.and_then(|d| d.get("exit_code")?.as_i64());
        anyhow::bail!(
            "{}",
            shell_failure_message(exit_code, result.error.as_deref(), field("stdout"), field("stderr"))
        );
    }
    let data = shell_result_data(&result);
    Ok(BridgeOutcome {
        result: Some(data.to_string()),
        worker_result: Some(worker_tool_result(&result, Some(data))),
    })
}

/// A successful shell process's step result (noetl/cli#133): the tool's
/// `data` object `{"exit_code", "stdout", "stderr"}` as the worker binds it,
/// or, should a tool ever return no object, the same three fields built
/// from the result's own `exit_code` / `stdout` / `stderr`.
fn shell_result_data(result: &ToolResult) -> serde_json::Value {
    match &result.data {
        Some(data @ serde_json::Value::Object(_)) => data.clone(),
        _ => serde_json::json!({
            "exit_code": result.exit_code.unwrap_or(0),
            "stdout": result.stdout.clone().unwrap_or_default(),
            "stderr": result.stderr.clone().unwrap_or_default(),
        }),
    }
}

// ---------------------------------------------------------------------------
// kind: python (the worker's noetl-tools 6.4.0 `PythonTool`, run locally).
// ---------------------------------------------------------------------------

/// The line prefix the wrapper writes the `result` global after
/// (noetl-tools' `NOETL_RESULT_MARKER`).
pub const PYTHON_RESULT_MARKER: &str = "@@__NOETL_RESULT__@@";

/// The interpreter of a `kind: python` step that sets no `python:`: the
/// worker's default, `$PYTHON_PATH`, else `python3`.
pub fn default_python() -> String {
    std::env::var("PYTHON_PATH").unwrap_or_else(|_| "python3".to_string())
}

/// Where a `kind: python` step's code comes from (noetl-tools
/// `PythonConfig::resolve_source`, which is not public): the flat `code:`
/// (it wins), else `script.source` by its `type` (default `inline`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PythonSourceKind {
    /// `code:`, or `script.source.code` with `type: inline`.
    Inline(String),
    /// `type: file`: the path in `script.uri`.
    File(String),
    /// `type: gcs`: the `gs://` URL in `script.uri`.
    Gcs(String),
    /// `type: http`: the URL in `source.endpoint`, else `script.uri`.
    Http(String),
}

/// Classify a `kind: python` step's code source the way noetl-tools does,
/// with its error texts (prefixed `python tool:`).  No I/O.
pub fn python_source_kind(code: Option<&str>, script: Option<&PythonScript>) -> Result<PythonSourceKind> {
    if let Some(code) = code {
        return Ok(PythonSourceKind::Inline(code.to_string()));
    }
    let Some(script) = script else {
        anyhow::bail!("python tool: python config has no code: set `code:` or `script.source.code`");
    };
    let source = script.source.clone().unwrap_or_default();
    let uri = script.uri.clone();
    let kind = source.source_type.as_deref().unwrap_or("inline");
    let missing = |what: &str| anyhow::anyhow!("python tool: python script `source.type: {kind}` {what}");
    match kind {
        "inline" => match source.code {
            Some(code) => Ok(PythonSourceKind::Inline(code)),
            None => Err(missing("has no `code`")),
        },
        "file" => match uri {
            Some(path) => Ok(PythonSourceKind::File(path)),
            None => Err(missing("requires `script.uri` (the file path)")),
        },
        "gcs" => match uri {
            Some(uri) => Ok(PythonSourceKind::Gcs(uri)),
            None => Err(missing("requires `script.uri` (a gs:// URL)")),
        },
        "http" => match source.endpoint.or(uri) {
            Some(endpoint) => Ok(PythonSourceKind::Http(endpoint)),
            None => Err(missing("requires `source.endpoint` (the URL to GET) or a `script.uri`")),
        },
        other => anyhow::bail!(
            "python tool: python script `source.type: {other}` is unknown; expected one of inline | file | gcs | http"
        ),
    }
}

/// `script` with its `source.timeout` typed the way noetl-tools reads it
/// after the server rendered the config ([`option_source_timeout`]): a
/// number, or unset when it rendered null / blank.  A value that is not a
/// whole number of seconds fails here, before the step runs, as the worker
/// fails to deserialize its `PythonConfig`.
pub fn python_script_typed(script: &PythonScript) -> Result<PythonScript> {
    use crate::playbook::option_source_timeout;
    let mut script = script.clone();
    if let Some(source) = script.source.as_mut() {
        let secs = tool_option("python", option_source_timeout(source.timeout.as_ref()))?;
        source.timeout = secs.map(serde_json::Value::from);
    }
    Ok(script)
}

/// The interpreter of a `kind: python` step: [`default_python`] only when
/// `python:` is absent.  An explicit value that is blank (or rendered blank)
/// is refused, as on the worker: the server types a blank rendering as null
/// and noetl-tools' required `PythonConfig.python` string refuses it, so the
/// code never runs under an interpreter the author did not pick.
pub fn python_interpreter(python: Option<&str>) -> Result<String> {
    match python {
        None => Ok(default_python()),
        Some(p) if p.trim().is_empty() => anyhow::bail!(
            "python tool: `python:` is blank; set an interpreter path, or remove `python:` to use \
             $PYTHON_PATH / python3"
        ),
        Some(p) => Ok(p.trim().to_string()),
    }
}

/// The code of a `kind: python` step.  Inline code is returned as is; a
/// `file` / `gcs` / `http` source is loaded by noetl-tools'
/// `PythonTool::load_script_code`, the worker's loaders (a `gcs` fetch uses
/// Application Default Credentials; an `http` fetch sends no credentials).
/// The runner has already resolved a relative `file` path against the
/// playbook's directory.
///
/// It runs inside each attempt of the step ([`LocalPythonTool`]), as the
/// worker loads the code inside `PythonTool::execute`, so a `retry:` block
/// retries a transient load failure too.  An error keeps its noetl-tools
/// class (`Http` / `Io` are retryable, `Configuration` / `Auth` are not) with
/// its message scrubbed ([`scrub_tool_error`]); a source that does not
/// classify ([`python_source_kind`]) is a `Configuration` error.
pub async fn python_load_code(
    code: Option<&str>,
    script: Option<&PythonScript>,
) -> std::result::Result<String, ToolError> {
    match python_source_kind(code, script) {
        Ok(PythonSourceKind::Inline(code)) => return Ok(code),
        Ok(_) => {}
        Err(e) => return Err(ToolError::Configuration(e.to_string())),
    }
    // `source.timeout` as a number, as noetl-tools' `PythonScriptSource`
    // reads it (dispatch typed it already; a direct caller may not have).
    let script = script
        .map(python_script_typed)
        .transpose()
        .map_err(|e| ToolError::Configuration(e.to_string()))?;
    // noetl-tools' `PythonConfig` is not nameable from here (its module is
    // private): the loader's parameter type decides what `from_value` builds.
    let config = serde_json::json!({ "script": script });
    let invalid = |e: serde_json::Error| ToolError::Configuration(format!("python tool: invalid `script:` block: {e}"));
    let config = serde_json::from_value(config).map_err(invalid)?;
    let tool = noetl_tools::tools::PythonTool::new();
    tool.load_script_code(&config).await.map_err(scrub_tool_error)
}

/// `err` with its message scrubbed of secrets, in the same [`ToolError`]
/// class, so the retry engine classifies it as before
/// ([`ToolError::is_retryable`], `retry_on:` categories).
fn scrub_tool_error(err: ToolError) -> ToolError {
    let scrub = |m: String| crate::secret_scrubber::scrub_str(&m).into_owned();
    match err {
        ToolError::NotFound(m) => ToolError::NotFound(scrub(m)),
        ToolError::ExecutionFailed(m) => ToolError::ExecutionFailed(scrub(m)),
        ToolError::Timeout(secs) => ToolError::Timeout(secs),
        ToolError::Configuration(m) => ToolError::Configuration(scrub(m)),
        ToolError::Template(m) => ToolError::Template(scrub(m)),
        ToolError::Http(m) => ToolError::Http(scrub(m)),
        ToolError::Database(m) => ToolError::Database(scrub(m)),
        ToolError::Auth(m) => ToolError::Auth(scrub(m)),
        ToolError::Process(m) => ToolError::Process(scrub(m)),
        ToolError::Json(m) => ToolError::Json(scrub(m)),
        ToolError::Io(m) => ToolError::Io(scrub(m)),
        ToolError::Script(m) => ToolError::Script(scrub(m)),
        ToolError::AmbiguousSideEffect(m) => ToolError::AmbiguousSideEffect(scrub(m)),
    }
}

/// The settings of a `kind: python` step besides the code (noetl-tools
/// `PythonConfig`), already rendered.  `Debug` is not derived: `env` and
/// `args` may hold a resolved secret.
#[derive(Clone, Default, PartialEq)]
pub struct PythonOptions {
    /// `args:` / `input:`: globals of the script, and its `input_data`.
    pub args: HashMap<String, serde_json::Value>,
    /// Extra environment ([`python_env`]), set after the filtered inherited
    /// environment.
    pub env: HashMap<String, String>,
    /// Interpreter; blank is [`default_python`].
    pub python: String,
    /// Working directory; `None` inherits the CLI's.
    pub cwd: Option<String>,
    /// Kill the interpreter's process group after this many seconds.
    pub timeout_seconds: Option<u64>,
}

/// Detect a top-level `return` (before any unindented `def` / `class`) and
/// wrap the code in a function whose return value becomes `result`
/// (noetl-tools' `wrap_top_level_return`, noetl/ai-meta#71, reproduced
/// exactly).
fn python_wrap_top_level_return(code: &str) -> String {
    let mut found_return = false;
    for line in code.lines() {
        if line.starts_with(' ') || line.starts_with('\t') {
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with("def ") || trimmed.starts_with("async def ") || trimmed.starts_with("class ") {
            break;
        }
        if trimmed.starts_with("return ") || trimmed == "return" {
            found_return = true;
            break;
        }
    }
    if !found_return {
        return code.to_string();
    }
    let indented: Vec<String> = code.lines().map(|l| format!("    {l}")).collect();
    let indented = indented.join("\n");
    format!("def __noetl_step__(args, input_data, **kw):\n{indented}\n\nresult = __noetl_step__(args, input_data)")
}

/// The script a `kind: python` step runs: noetl-tools 6.4.0's wrapper around
/// the user code, byte for byte (`PythonTool::execute_code`).  It reads
/// `{args, variables, execution_id, step}` from stdin, binds each arg as a
/// global and the map as `input_data`, runs the code (wrapped when it has a
/// top-level `return`), calls a legacy `main(...)` when no `result` was set,
/// and writes `result` as JSON after [`PYTHON_RESULT_MARKER`].
pub fn python_wrapper_script(code: &str) -> String {
    let effective_code = python_wrap_top_level_return(code);
    format!(
        r#"
import sys
import json

# Read context from stdin
context = json.loads(sys.stdin.read())
args = context.get('args', {{}})
variables = context.get('variables', {{}})
execution_id = context.get('execution_id')
step = context.get('step')

# Make args available as globals for convenience
globals().update(args)

# Expose args as `input_data` for fixture parity (noetl/ai-meta#71).
# Legacy Python executor injected args under both the individual
# key names AND as the dict `input_data` so fixtures that call
# `input_data.get('foo')` work regardless of which style they use.
input_data = dict(args)

# User code (possibly wrapped by wrap_top_level_return for Style C)
{}

# Legacy `main()` convention (noetl/ai-meta#65): the
# script_execution/* fixtures + the Python (legacy) tool support
# function-based scripts that define a `main(...)` callable instead
# of setting the `result` global directly.  When the user code
# didn't set a non-None `result` AND defines a callable `main`,
# call it with the matching args and capture its return value.
# Mirrors noetl/tools/python/executor.py:_invoke_main — binds
# main's named params from `args` by name, forwards all args when
# main accepts `**kwargs`, and awaits async `main` via asyncio.run.
if globals().get('result', None) is None:
    __noetl_main = globals().get('main', None)
    if callable(__noetl_main):
        import inspect as __noetl_inspect
        __noetl_sig = __noetl_inspect.signature(__noetl_main)
        __noetl_kwargs = {{}}
        __noetl_var_kw = any(
            __p.kind == __p.VAR_KEYWORD
            for __p in __noetl_sig.parameters.values()
        )
        for __pname, __p in __noetl_sig.parameters.items():
            if __p.kind in (__p.VAR_POSITIONAL, __p.VAR_KEYWORD):
                continue
            if __pname in args:
                __noetl_kwargs[__pname] = args[__pname]
        if __noetl_var_kw:
            for __k, __v in args.items():
                __noetl_kwargs.setdefault(__k, __v)
        if __noetl_inspect.iscoroutinefunction(__noetl_main):
            import asyncio as __noetl_asyncio
            result = __noetl_asyncio.run(__noetl_main(**__noetl_kwargs))
        else:
            result = __noetl_main(**__noetl_kwargs)

# Emit the user-set `result` global as JSON on a single line
# prefixed with the noetl marker.  Missing / non-JSON-serializable
# results fall back to `null` so the tool can still complete
# successfully.
try:
    __noetl_captured = globals().get('result', None)
    sys.stdout.write('{marker}' + json.dumps(__noetl_captured, default=str) + '\n')
    sys.stdout.flush()
except Exception as __noetl_err:
    sys.stdout.write('{marker}null\n')
    sys.stderr.write('noetl result capture failed: ' + repr(__noetl_err) + '\n')
"#,
        effective_code,
        marker = PYTHON_RESULT_MARKER
    )
}

/// The wrapper's result line, and stdout without it (noetl-tools'
/// `extract_result_from_stdout`): the last marker line wins; the trailing
/// newline of stdout is kept.
fn python_extract_result(stdout: &str) -> (Option<serde_json::Value>, String) {
    let mut kept_lines = Vec::new();
    let mut captured: Option<serde_json::Value> = None;
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix(PYTHON_RESULT_MARKER) {
            captured = serde_json::from_str(rest).ok();
            continue;
        }
        kept_lines.push(line);
    }
    let mut cleaned = kept_lines.join("\n");
    if stdout.ends_with('\n') && !cleaned.is_empty() {
        cleaned.push('\n');
    }
    (captured, cleaned)
}

/// A finished script's `ToolResult.data`, as noetl-tools builds it: the
/// captured `result` (a `null` one gives `{stdout, stderr}`); with no marker
/// line at all, stdout parsed as JSON when it is, else `{stdout, stderr}`.
fn python_result_data(captured: Option<serde_json::Value>, stdout: &str, stderr: &str) -> serde_json::Value {
    let streams = || serde_json::json!({ "stdout": stdout, "stderr": stderr });
    match captured {
        Some(serde_json::Value::Null) => streams(),
        Some(value) => value,
        None if stdout.trim().is_empty() => streams(),
        None => serde_json::from_str(stdout).unwrap_or_else(|_| streams()),
    }
}

/// The context the wrapper reads on stdin, as noetl-tools writes it.  The
/// local runtime's variables are flat strings (`workload.x`, `<step>.field`);
/// root `keychain:` values are left out, as the worker keeps keychain values
/// out of its variables (they reach a script through `env:` or `args:`).
fn python_stdin(args: &HashMap<String, serde_json::Value>, ctx: &ToolsExecutionContext) -> serde_json::Value {
    let variables: serde_json::Map<String, serde_json::Value> = ctx
        .variables
        .iter()
        .filter(|(k, _)| !k.starts_with("keychain."))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    serde_json::json!({
        "args": args,
        "variables": variables,
        "execution_id": ctx.execution_id,
        "step": ctx.step,
        "server_url": ctx.server_url,
    })
}

/// The wrapper script on disk for one run, deleted on drop.  Created `0600`
/// with a fresh name in the temp directory (as noetl-tools' `NamedTempFile`,
/// without the extra dependency).
struct PythonScriptFile {
    path: std::path::PathBuf,
}

impl PythonScriptFile {
    fn create(contents: &str) -> std::io::Result<Self> {
        use std::io::Write as _;
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        for _ in 0..16 {
            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let name = format!(".noetl-python-{}-{nanos:09}-{seq}.py", std::process::id());
            let path = std::env::temp_dir().join(name);
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(0o600);
            }
            match options.open(&path) {
                Ok(mut file) => {
                    // From here on the guard removes the file, even if the
                    // write fails.
                    let guard = Self { path };
                    file.write_all(contents.as_bytes())?;
                    return Ok(guard);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "no free temporary file name for the python wrapper",
        ))
    }
}

impl Drop for PythonScriptFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// A captured stream read to its end (noetl-tools' `wait_with_output` reads
/// raw bytes too); empty when not piped.
async fn read_all_stream<R: tokio::io::AsyncRead + Unpin>(stream: Option<R>) -> Vec<u8> {
    use tokio::io::AsyncReadExt as _;
    let mut buf = Vec::new();
    if let Some(mut stream) = stream {
        let _ = stream.read_to_end(&mut buf).await;
    }
    buf
}

/// Write the stdin context and close the pipe (errors ignored, as
/// noetl-tools ignores them: a script that never reads stdin still runs).
async fn feed_stdin(stdin: Option<tokio::process::ChildStdin>, context: String) {
    use tokio::io::AsyncWriteExt as _;
    if let Some(mut stdin) = stdin {
        let _ = stdin.write_all(context.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }
}

/// Run `code` the way noetl-tools' `PythonTool::execute_code` does (same
/// wrapper, stdin context, filtered environment then the step `env:`, `cwd`,
/// result and status), with one difference: on Unix the interpreter leads a
/// new process group, and a timeout `SIGKILL`s the whole group (noetl-tools
/// kills only the interpreter, so a subprocess it started keeps running).
/// The limit also covers reading the output after the interpreter exits, so
/// a background child holding the pipes open cannot keep the step running.
async fn run_python_process(
    code: &str,
    opts: &PythonOptions,
    ctx: &ToolsExecutionContext,
) -> std::result::Result<ToolResult, ToolError> {
    let limit = opts.timeout_seconds.map(std::time::Duration::from_secs);
    // As the shell runner: no time left is a timeout without spawning.
    if limit.is_some_and(|l| l.is_zero()) {
        return Ok(ToolResult::timeout(0).with_duration(0));
    }
    let start = Instant::now();
    let script = PythonScriptFile::create(&python_wrapper_script(code))
        .map_err(|e| ToolError::Process(format!("Failed to write script: {e}")))?;
    let python = if opts.python.trim().is_empty() {
        default_python()
    } else {
        opts.python.clone()
    };
    let mut cmd = tokio::process::Command::new(&python);
    cmd.arg(&script.path);
    if let Some(dir) = &opts.cwd {
        cmd.current_dir(dir);
    }
    // As noetl-tools: the filtered environment first (env_clear must come
    // before any other env call), the step `env:` last.
    cmd.env_clear();
    cmd.envs(noetl_tools::subprocess_env::filtered_process_env());
    cmd.envs(&opts.env);
    cmd.stdin(std::process::Stdio::piped());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    // pgid = the interpreter's pid, inherited by every descendant that does
    // not move itself to another group or session.
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
    cmd.kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| ToolError::Process(format!("Failed to spawn Python process `{python}`: {e}")))?;
    let pid = child.id();
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let context = python_stdin(&opts.args, ctx).to_string();

    let run = async {
        let feed = feed_stdin(stdin, context);
        let wait = child.wait();
        let (_, status, out, err) = tokio::join!(feed, wait, read_all_stream(stdout), read_all_stream(stderr));
        (status, out, err)
    };
    let finished = match limit {
        Some(limit) => tokio::time::timeout(limit, run).await.ok(),
        None => Some(run.await),
    };
    let Some((status, out, err)) = finished else {
        #[cfg(unix)]
        {
            if let Some(pgid) = pid.and_then(|id| i32::try_from(id).ok()) {
                use nix::sys::signal::{killpg, Signal};
                // ESRCH (the group is already gone) is fine.
                let _ = killpg(nix::unistd::Pid::from_raw(pgid), Signal::SIGKILL);
            }
        }
        #[cfg(not(unix))]
        let _ = pid;
        // Reaps the interpreter (and kills it, had it left the group).
        let _ = child.kill().await;
        let secs = limit.map_or(0, |l| l.as_secs());
        let duration_ms = start.elapsed().as_millis() as u64;
        return Ok(ToolResult::timeout(secs).with_duration(duration_ms));
    };
    drop(script);
    let status = status.map_err(|e| ToolError::Process(format!("Failed to wait for process: {e}")))?;
    let exit_code = status.code().unwrap_or(-1);
    let raw_stdout = String::from_utf8_lossy(&out).to_string();
    let stderr = String::from_utf8_lossy(&err).to_string();
    let (captured, stdout) = python_extract_result(&raw_stdout);
    let data = python_result_data(captured, &stdout, &stderr);
    let mut result = if exit_code == 0 {
        ToolResult::success(data)
    } else {
        let message = format!("Python script exited with code {exit_code}");
        ToolResult::error(message).with_data(data)
    };
    result.stdout = Some(stdout);
    result.stderr = Some(stderr);
    let duration_ms = start.elapsed().as_millis() as u64;
    Ok(result.with_exit_code(exit_code).with_duration(duration_ms))
}

/// A `kind: python` step's script as a registry tool, so a `retry:` block
/// applies through noetl-tools' retry engine like every other bridged kind.
/// Each attempt loads the code ([`python_load_code`]; a `file` / `gcs` /
/// `http` source is fetched again, as on the worker) and runs it
/// ([`run_python_process`]).  Everything is already rendered; the
/// `ToolConfig` it is handed carries nothing.
struct LocalPythonTool {
    /// The flat `code:` (it wins over `script`).
    code: Option<String>,
    script: Option<PythonScript>,
    opts: PythonOptions,
}

#[async_trait::async_trait]
impl ToolsRegistryTool for LocalPythonTool {
    fn name(&self) -> &'static str {
        "python"
    }

    async fn execute(
        &self,
        _config: &ToolConfig,
        ctx: &ToolsExecutionContext,
    ) -> std::result::Result<ToolResult, ToolError> {
        let code = python_load_code(self.code.as_deref(), self.script.as_ref()).await?;
        run_python_process(&code, &self.opts, ctx).await
    }
}

/// The error of a `kind: python` step that did not succeed: `Python script
/// exited with code <N>` (noetl-tools' error text), or `Python script timed
/// out (Execution timed out after N seconds)`, then the scrubbed `stderr:` /
/// `stdout:` tails, like a failed shell process (noetl/cli#185).
pub fn python_failure_message(
    exit_code: Option<i64>,
    timed_out: bool,
    reason: Option<&str>,
    stdout: &str,
    stderr: &str,
) -> String {
    let reason = reason.map(|r| crate::secret_scrubber::scrub_str(r.trim()).into_owned());
    let reason = reason.filter(|r| !r.is_empty());
    let head = match (exit_code, timed_out, reason) {
        (_, true, Some(r)) => format!("Python script timed out ({r})"),
        (_, true, None) => "Python script timed out".to_string(),
        (Some(-1), _, _) => "Python script exited with code -1 (terminated by a signal)".to_string(),
        (Some(c), _, _) => format!("Python script exited with code {c}"),
        (None, _, Some(r)) => format!("Python script failed: {r}"),
        (None, _, None) => "Python script failed".to_string(),
    };
    with_output_tails(head, stdout, stderr)
}

/// A `kind: python` step's outcome: the tool's `data` (the captured
/// `result`, else `{stdout, stderr}`) on success, a string result stored as
/// is ([`from_tools_result`]); a failure or timeout is an error
/// ([`python_failure_message`]).
fn python_step_result(result: ToolResult) -> Result<BridgeOutcome> {
    if result.status == ToolStatus::Success {
        return from_tools_result(result);
    }
    let message = python_failure_message(
        result.exit_code.map(i64::from),
        result.status == ToolStatus::Timeout,
        result.error.as_deref(),
        result.stdout.as_deref().unwrap_or_default(),
        result.stderr.as_deref().unwrap_or_default(),
    );
    anyhow::bail!("{message}")
}

/// Convert a CLI HTTP body string into a JSON [`serde_json::Value`]
/// suitable for noetl-tools' `HttpConfig.body` field.  If the body
/// parses as JSON, the parsed value is returned (and `reqwest` sends
/// it with `Content-Type: application/json`).  Otherwise the body
/// is wrapped as a [`Value::String`] which `reqwest` writes
/// verbatim as the request body.
fn http_body_value(body: &str) -> serde_json::Value {
    serde_json::from_str(body).unwrap_or_else(|_| serde_json::Value::String(body.to_string()))
}

/// A rendered `body:` for noetl-tools: a string goes through
/// [`http_body_value`] (quoted-JSON bodies keep working); an object, array
/// or scalar is already JSON and is sent as is (review r9 #3).
fn http_body_json(body: &serde_json::Value) -> serde_json::Value {
    match body {
        serde_json::Value::String(s) => http_body_value(s),
        other => other.clone(),
    }
}

/// Resolve a CLI [`AuthConfig`] to a Bearer token using noetl-tools'
/// [`GcpAuth`] provider.
///
/// CLI providers `"gcp"`, `"google"`, and `"adc"` all map to GCP
/// Application Default Credentials.  Any other provider value
/// returns an error matching the CLI's pre-PR-2c-5 behaviour.
///
/// This replaces the CLI's inline `get_auth_token` (which shelled
/// out to `gcloud auth print-access-token`).  See semantic
/// divergence row on the executor-crate-architecture wiki page.
pub async fn resolve_auth_to_bearer(cfg: &CliAuthConfig) -> Result<String> {
    match cfg.provider.as_str() {
        "gcp" | "google" | "adc" => {
            let gcp = GcpAuth::new();
            let scopes: Vec<&str> = cfg.scopes.iter().map(|s| s.as_str()).collect();
            let token = if scopes.is_empty() {
                gcp.get_default_token()
                    .await
                    .map_err(|e| anyhow::anyhow!("failed to get GCP access token: {}", e))?
            } else {
                gcp.get_token(&scopes)
                    .await
                    .map_err(|e| anyhow::anyhow!("failed to get GCP access token: {}", e))?
            };
            // A minted access token: scrubbed from this run's output.
            crate::secret_scrubber::register(&token);
            Ok(token)
        }
        other => anyhow::bail!("unsupported auth provider: {}. Supported: gcp, google, adc", other),
    }
}

/// Resolve the credential alias a tool's `auth:` / `credential:` names, in
/// the order of noetl/cli#186:
///
/// 1. the local credential store ([`crate::local_credentials::resolve`]), as
///    before, whenever the alias is set there;
/// 2. otherwise the current playbook's root `keychain:` entry of the same
///    name, which the runner resolved (once per run, through
///    [`crate::keychain`]) and handed over in `keychain_auth`
///    ([`BridgeContext::keychain_auth`]) before the tool dispatched (see
///    [`keychain_fallback_aliases`]).  Variables are never consulted: a
///    `keychain.<alias>` variable inherited from a parent playbook or set by
///    the workload is not a credential.
///
/// An alias found in neither is an error naming both places, never a value.
/// The returned value is registered with the run's scrubber.
pub fn resolve_credential_alias(alias: &str, keychain_auth: Option<&HashMap<String, String>>) -> Result<String> {
    if crate::local_credentials::is_set(alias) {
        return crate::local_credentials::resolve(alias);
    }
    if let Some(value) = keychain_auth
        .and_then(|m| m.get(alias))
        .filter(|v| !v.trim().is_empty())
    {
        // Registered when the keychain entry resolved; registered again here
        // (idempotent) so the value is masked however it was handed over.
        crate::local_credentials::register_credential_value(value);
        return Ok(value.clone());
    }
    crate::local_credentials::resolve(alias).map_err(|e| {
        anyhow::anyhow!(
            "{e:#}; the playbook has no root `keychain:` entry named `{alias}` to fall back to either (add one, \
             e.g. `- name: {alias}` with `credential: <stored alias>`)"
        )
    })
}

/// The credential aliases a (rendered) tool names through `auth:` /
/// `credential:` that [`resolve_credential_alias`] may resolve from a root
/// `keychain:` entry: an http `bearer` / `api_key` / `basic` `credential:` or
/// bare `auth: <alias>`, the
/// postgres alias [`postgres_connection_source`] picks (none with
/// `connection_string:`), an mcp bare alias or block `credential:`, a
/// subscription `auth:`, and an object_store `auth:` alias or `{credential}`
/// (none when `STORAGE_EMULATOR_HOST` applies).  The runner resolves those that are not in the local
/// store and match an entry before it dispatches the tool.
pub fn keychain_fallback_aliases(tool: &Tool) -> Vec<String> {
    let alias = match tool {
        Tool::Http { auth: Some(a), .. } if a.bare || http_alias_auth_type(&a.provider) => a.credential.clone(),
        Tool::Postgres {
            auth,
            credential,
            connection_string: None,
            ..
        } => auth.clone().or_else(|| credential.clone()),
        Tool::Mcp { auth: Some(a), .. } => match a {
            serde_yaml::Value::String(s) => Some(s.clone()),
            block => block.get("credential").and_then(|c| c.as_str()).map(str::to_string),
        },
        Tool::Subscription { auth, .. } => auth.clone(),
        // A malformed config names none: its dispatch reports the error.
        Tool::ObjectStore { .. } => object_store_alias(tool, &process_env),
        _ => None,
    };
    alias
        .map(|a| a.trim().to_string())
        .filter(|a| !a.is_empty())
        .into_iter()
        .collect()
}

/// The http auth types whose `credential:` is a store alias the root
/// `keychain:` may stand in for ([`keychain_fallback_aliases`]).
fn http_alias_auth_type(provider: &str) -> bool {
    matches!(provider, "bearer" | "api_key" | "basic")
}

/// Resolve an `http` step's `auth:` block to the header it adds.
///
/// | `type` / `provider` | header | credential |
/// |---|---|---|
/// | `gcp` / `google` / `adc` | `Authorization: Bearer <ADC token>` | none (ambient ADC, as before) |
/// | `bearer` | `Authorization: Bearer <value>` | required |
/// | `api_key` | `<header, default X-API-Key>: <value>` | required |
/// | `basic` | `Authorization: Basic <base64>` | `username` + `password`, or `credential` ([`basic_credentials`]) |
/// | `google_oauth` | `Authorization: Bearer <access token>` | required; a refresh-token document |
/// | bare `auth: <alias>` | decided by the stored value ([`bare_alias_header`]) | the alias |
///
/// Credential aliases resolve through
/// [`crate::local_credentials::resolve`].  A `google_oauth` document is
/// refused as a `bearer` / `api_key` / `basic` value, so a refresh token can
/// never be sent verbatim to whatever host the step names.
pub async fn resolve_http_auth_header(cfg: &CliAuthConfig) -> Result<(String, String)> {
    resolve_http_auth_header_in(cfg, None).await
}

/// [`resolve_http_auth_header`] with the aliases the playbook's root
/// `keychain:` resolved ([`BridgeContext::keychain_auth`]), so a `bearer` /
/// `api_key` / `basic` alias (or a bare `auth: <alias>`) falls back to the
/// entry of the same name ([`resolve_credential_alias`]).
///
/// Every secret the header carries is registered with the run's scrubber
/// (for `basic` also the base64 token and the whole `Basic <token>` value);
/// no error names a secret.
pub async fn resolve_http_auth_header_in(
    cfg: &CliAuthConfig,
    keychain_auth: Option<&HashMap<String, String>>,
) -> Result<(String, String)> {
    let alias = cfg.credential.as_deref().map(str::trim).filter(|c| !c.is_empty());
    if cfg.bare {
        let alias = alias.ok_or_else(|| anyhow::anyhow!("http `auth:` is an empty credential alias"))?;
        let value = resolve_credential_alias(alias, keychain_auth)?;
        return bare_alias_header(alias, &value);
    }
    let credential = || -> Result<&str> {
        alias.ok_or_else(|| anyhow::anyhow!("http auth type `{}` needs `credential: <alias>`", cfg.provider))
    };
    let secret = |alias: &str| -> Result<String> {
        let value = resolve_credential_alias(alias, keychain_auth)?;
        if crate::local_credentials::is_google_oauth(&value) {
            anyhow::bail!(
                "credential `{}` is a google_oauth refresh token; use `type: google_oauth`, not `{}`",
                alias,
                cfg.provider
            );
        }
        Ok(value)
    };
    match cfg.provider.as_str() {
        "gcp" | "google" | "adc" => Ok((
            "Authorization".to_string(),
            format!("Bearer {}", resolve_auth_to_bearer(cfg).await?),
        )),
        "bearer" => Ok((
            "Authorization".to_string(),
            format!("Bearer {}", secret(credential()?)?),
        )),
        "api_key" => Ok((
            cfg.header.clone().unwrap_or_else(|| "X-API-Key".to_string()),
            secret(credential()?)?,
        )),
        "basic" => {
            let username = cfg.username.as_deref().filter(|u| !u.is_empty());
            let (user, password) = match (alias, cfg.password.as_ref()) {
                (Some(_), Some(_)) => {
                    anyhow::bail!("http auth type `basic`: set `password:` or `credential: <alias>`, not both")
                }
                (Some(alias), None) => basic_credentials(alias, &secret(alias)?, username)?,
                (None, Some(password)) => {
                    let Some(user) = username else {
                        anyhow::bail!("http auth type `basic` needs `username:` with its `password:`");
                    };
                    (user.to_string(), password.expose().to_string())
                }
                (None, None) => anyhow::bail!(
                    "http auth type `basic` needs `username:` + `password:`, or `credential: <alias>` (a stored \
                     `{{\"username\": .., \"password\": ..}}`, `user:password`, or the password with `username:`)"
                ),
            };
            basic_auth_header(&user, &password)
        }
        "google_oauth" => Ok((
            "Authorization".to_string(),
            format!(
                "Bearer {}",
                crate::local_credentials::google_access_token(credential()?).await?
            ),
        )),
        other => anyhow::bail!(
            "unsupported http auth type: {}. Supported: gcp, google, adc, bearer, api_key, basic, google_oauth",
            other
        ),
    }
}

/// `Authorization: Basic base64(user:password)`.  The password, the base64
/// token and the whole header value are registered with the run's scrubber.
/// An empty user name or a user name with `:` (RFC 7617) is an error that
/// names neither value; an empty password is allowed (`user:`, RFC 7617).
pub fn basic_auth_header(user: &str, password: &str) -> Result<(String, String)> {
    use base64::Engine as _;
    if user.is_empty() {
        anyhow::bail!("http basic auth: the username is empty");
    }
    if user.contains(':') {
        anyhow::bail!("http basic auth: the username must not contain `:`");
    }
    let token = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
    let value = format!("Basic {token}");
    crate::secret_scrubber::register_basic_auth(user, password);
    crate::secret_scrubber::register(&token);
    crate::secret_scrubber::register(&value);
    Ok(("Authorization".to_string(), value))
}

/// A stored credential as a JSON object: the object itself, or for the
/// `{"type": .., "data": {..}}` envelope the `data` object with the outer
/// `type` (unless `data` has its own).  `None` for anything else.
fn credential_object(value: &str) -> Option<serde_json::Map<String, serde_json::Value>> {
    let trimmed = value.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let serde_json::Value::Object(mut obj) = serde_json::from_str::<serde_json::Value>(trimmed).ok()? else {
        return None;
    };
    if let Some(serde_json::Value::Object(mut data)) = obj.remove("data") {
        if let Some(kind) = obj.remove("type") {
            data.entry("type").or_insert(kind);
        }
        return Some(data);
    }
    Some(obj)
}

/// A string (or number) field of a credential object.
fn credential_field(obj: &serde_json::Map<String, serde_json::Value>, key: &str) -> Option<String> {
    match obj.get(key)? {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// The `(username, password)` of an http `basic` credential `alias` whose
/// resolved value is `value`:
///
/// - a JSON object `{"username": .., "password": ..}` (or that object under
///   `data`);
/// - with `username` set: the whole string is the password (a password may
///   hold `:`);
/// - otherwise a `user:password` string, split at the first `:`.
///
/// `username` (the step's `username:`) wins over a stored one.  Each password
/// is registered with the scrubber; no error names a value.
pub fn basic_credentials(alias: &str, value: &str, username: Option<&str>) -> Result<(String, String)> {
    let (user, password) = if let Some(obj) = credential_object(value) {
        let Some(password) = credential_field(&obj, "password") else {
            anyhow::bail!("credential `{alias}` has no `password` field for http basic auth");
        };
        let stored_user = credential_field(&obj, "username");
        let Some(user) = username.map(str::to_string).or(stored_user) else {
            anyhow::bail!("credential `{alias}` has no `username` field; set `username:` on the auth block");
        };
        (user, password)
    } else if let Some(user) = username {
        (user.to_string(), value.to_string())
    } else {
        let Some((user, password)) = value.split_once(':') else {
            anyhow::bail!(
                "credential `{alias}` is not `user:password` or a {{\"username\", \"password\"}} object; set \
                 `username:` on the auth block to use it as the password"
            );
        };
        (user.to_string(), password.to_string())
    };
    crate::secret_scrubber::register(&password);
    Ok((user, password))
}

/// The header of a bare `auth: <alias>` on `kind: http`, from the alias's
/// resolved `value`:
///
/// - a `google_oauth` document: refused (use `type: google_oauth`);
/// - a JSON object (or `{"type", "data": {..}}` envelope) with `type`:
///   `bearer` (`token`), `basic` (`username` + `password`), or `api_key`
///   (`value` or `key`, optional `header`, default `X-API-Key`);
/// - a JSON object without `type`: `username` + `password` is basic, `token`
///   is bearer; anything else is refused;
/// - anything else starting with `{` or `[` (an array, or object-looking
///   text that does not parse, e.g. a truncated document): refused;
/// - any other string: `Authorization: Bearer <value>`.
///
/// Secrets are registered with the scrubber; no error names a value.
pub fn bare_alias_header(alias: &str, value: &str) -> Result<(String, String)> {
    if crate::local_credentials::is_google_oauth(value) {
        anyhow::bail!(
            "credential `{alias}` is a google_oauth refresh token; use `auth: {{type: google_oauth, credential: \
             {alias}}}`, not a bare `auth: {alias}`"
        );
    }
    let bearer = |token: String| -> Result<(String, String)> {
        if token.trim().is_empty() {
            anyhow::bail!("credential `{alias}` has an empty token");
        }
        crate::secret_scrubber::register(&token);
        let value = format!("Bearer {token}");
        crate::secret_scrubber::register(&value);
        Ok(("Authorization".to_string(), value))
    };
    let Some(obj) = credential_object(value) else {
        // A value that looks like a JSON document (`{` / `[`) but did not
        // parse as a credential object, such as a truncated google_oauth
        // document or an array, is refused: sending it as a bearer token
        // would put a client secret or refresh token on the wire.  The
        // value is neither registered nor named.
        let trimmed = value.trim_start();
        if trimmed.starts_with('{') || trimmed.starts_with('[') {
            anyhow::bail!(
                "credential `{alias}` looks like a JSON document but is not a valid credential object (a JSON \
                 object with `type` bearer / basic / api_key, `token`, or `username` + `password`); a bare http \
                 `auth: {alias}` will not send it as a bearer token"
            );
        }
        return bearer(value.trim().to_string());
    };
    let kind = credential_field(&obj, "type").map(|t| t.to_ascii_lowercase());
    match kind.as_deref() {
        Some("bearer") => {
            let Some(token) = credential_field(&obj, "token") else {
                anyhow::bail!("credential `{alias}` (type bearer) has no `token` field");
            };
            bearer(token)
        }
        Some("basic") => {
            let (user, password) = basic_credentials(alias, value, None)?;
            basic_auth_header(&user, &password)
        }
        Some("api_key") => {
            let value_field = credential_field(&obj, "value");
            let Some(key) = value_field.or_else(|| credential_field(&obj, "key")) else {
                anyhow::bail!("credential `{alias}` (type api_key) has no `value` (or `key`) field");
            };
            if key.trim().is_empty() {
                anyhow::bail!("credential `{alias}` (type api_key) has an empty key");
            }
            crate::secret_scrubber::register(&key);
            let header = credential_field(&obj, "header")
                .filter(|h| !h.trim().is_empty())
                .unwrap_or_else(|| "X-API-Key".to_string());
            Ok((header, key))
        }
        Some(other) => anyhow::bail!(
            "credential `{alias}` has type `{other}`, which a bare http `auth: {alias}` cannot send (supported: \
             bearer, basic, api_key); use an auth block instead"
        ),
        None if obj.contains_key("username") && obj.contains_key("password") => {
            let (user, password) = basic_credentials(alias, value, None)?;
            basic_auth_header(&user, &password)
        }
        None if obj.contains_key("token") => {
            let Some(token) = credential_field(&obj, "token") else {
                anyhow::bail!("credential `{alias}` has a non-string `token` field");
            };
            bearer(token)
        }
        None => anyhow::bail!(
            "credential `{alias}` is a JSON object without a `type` (bearer / basic / api_key), `token`, or \
             `username` + `password`; a bare http `auth: {alias}` cannot tell which header to send"
        ),
    }
}

/// Build the noetl-tools [`ToolConfig`] for an HTTP request.
///
/// Identical to the [`to_tools_config`] `Tool::Http` arm but pulled
/// out so the dispatch arm can also inject an `Authorization:
/// Bearer <token>` header when a CLI `AuthConfig` is present
/// (resolved via [`resolve_auth_to_bearer`]).
///
/// CLI's `auth` is intentionally NOT mapped to noetl-tools'
/// `ToolConfig.auth` field: that field expects an `AuthConfig` with
/// `credential` / `token` lookup against `ExecutionContext.secrets`,
/// which CLI local mode does not populate.  Pre-resolving the
/// token and injecting it as a header keeps the CLI's existing
/// authority semantics (the CLI process's gcloud / ADC chain) and
/// avoids reshaping the credential resolver path.
fn http_tool_config(
    method: &str,
    url: &str,
    headers: &HashMap<String, String>,
    params: &HashMap<String, String>,
    body: Option<&serde_json::Value>,
    auth_header: Option<(String, String)>,
) -> ToolConfig {
    let mut merged_headers = headers.clone();
    if let Some((name, value)) = auth_header {
        merged_headers.insert(name, value);
    }
    ToolConfig {
        kind: "http".to_string(),
        config: serde_json::json!({
            "method": method.to_uppercase(),
            "url": url,
            "headers": merged_headers,
            "params": params,
            "body": body.map(http_body_json),
        }),
        timeout: None,
        retry: None,
        auth: None,
    }
}

/// The step result of a `kind: http` request (noetl/cli#133): the worker's
/// shape, noetl-tools' `HttpTool::build_response_data`, as the server binds
/// it at step level:
///
/// ```text
/// {"status_code": <u16>, "headers": {...}, "data": <body>, "body": <body>,
///  "status": <same as status_code>}
/// ```
///
/// - `headers` are always present, through [`redact_response_headers`]
///   (names lowercased, a sensitive value `[REDACTED]`, other values
///   scrubbed): the one difference from the worker, which passes the values
///   on as received.
/// - `status` is a local compatibility alias of `status_code` (the CLI's
///   former `{status, body}` envelope); the server has no such field, and
///   `noetl validate` reports references to it.
/// - A non-2xx response is noetl-tools' `ToolStatus::Error`: the step fails
///   through the normal error path, as on the worker, with the tool's error
///   (`HTTP <code> response`) and the scrubbed tail of the response body
///   ([`http_failure_message`]).  Transport errors and timeouts stay errors.
fn http_step_result(result: ToolResult) -> Result<BridgeOutcome> {
    let Some(data) = result.data.as_ref().filter(|d| d.get("status_code").is_some()) else {
        // No response envelope (an error without a response, a timeout):
        // the generic path surfaces whatever error the tool emitted.
        return from_tools_result(result);
    };
    match result.status {
        ToolStatus::Success => {
            let local = http_result_value(data);
            // The worker's `data` has no `status` alias (its headers are not
            // redacted either; the local values stay redacted).
            let mut worker = local.clone();
            if let Some(map) = worker.as_object_mut() {
                map.remove("status");
            }
            Ok(BridgeOutcome {
                result: Some(local.to_string()),
                worker_result: Some(worker_tool_result(&result, Some(worker))),
            })
        }
        ToolStatus::Error => {
            let status_code = data.get("status_code").and_then(|v| v.as_u64()).unwrap_or(0);
            let reason = result
                .error
                .clone()
                .unwrap_or_else(|| format!("HTTP {status_code} response"));
            anyhow::bail!("{}", http_failure_message(&reason, data.get("body")))
        }
        ToolStatus::Timeout => from_tools_result(result),
    }
}

/// noetl-tools' HTTP `data` envelope as the local step result (see
/// [`http_step_result`]): `status_code`, redacted `headers`, `data` and
/// `body` (the parsed response, `data` falling back to `body`), and the
/// `status` alias.
fn http_result_value(data: &serde_json::Value) -> serde_json::Value {
    let status_code = data.get("status_code").cloned().unwrap_or(serde_json::Value::Null);
    let body = data.get("body").cloned().unwrap_or(serde_json::Value::Null);
    let payload = data.get("data").cloned().unwrap_or_else(|| body.clone());
    serde_json::json!({
        "status_code": status_code,
        "headers": redact_response_headers(data.get("headers")),
        "data": payload,
        "body": body,
        "status": status_code,
    })
}

/// The error of an HTTP response that is not 2xx: the tool's `reason`
/// (`HTTP 404 response`), then the response `body:`, scrubbed of the run's
/// registered secrets ([`crate::secret_scrubber`]), trimmed and cut to its
/// tail like a failed shell step's output ([`shell_output_tail`]); omitted
/// when empty.  Response headers are never included.
pub fn http_failure_message(reason: &str, body: Option<&serde_json::Value>) -> String {
    let mut msg = crate::secret_scrubber::scrub_str(reason.trim()).into_owned();
    let text = match body {
        None | Some(serde_json::Value::Null) => String::new(),
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    };
    let scrubbed = crate::secret_scrubber::scrub_str(&text);
    let tail = shell_output_tail(scrubbed.trim());
    if !tail.is_empty() {
        msg.push_str(&format!("\nbody:\n{tail}"));
    }
    msg
}

/// The `kind: http` request settings besides method / url / headers / params
/// / body, already rendered (noetl-tools `HttpConfig`).
#[derive(Clone, Copy)]
struct HttpOptions<'a> {
    json: Option<&'a serde_json::Value>,
    form: Option<&'a HashMap<String, serde_json::Value>>,
    timeout_seconds: Option<u64>,
    follow_redirects: bool,
    response_type: HttpResponseType,
}

impl<'a> HttpOptions<'a> {
    /// The options of a `Tool::Http`, the rendered scalar options checked
    /// (`timeout_seconds` / `follow_redirects` / `response_type` may have
    /// been templates).  An error for any other tool.
    fn of(tool: &'a Tool) -> Result<Self> {
        let Tool::Http {
            json,
            form,
            timeout_seconds,
            follow_redirects,
            response_type,
            ..
        } = tool
        else {
            anyhow::bail!("HttpOptions::of called with a non-http tool");
        };
        Ok(HttpOptions {
            json: json.as_ref(),
            form: form.as_ref(),
            timeout_seconds: tool_option("http", option_timeout_seconds(timeout_seconds.as_ref()))?,
            follow_redirects: tool_option("http", option_bool(follow_redirects.as_ref(), "follow_redirects"))?
                .unwrap_or(true),
            response_type: tool_option("http", option_response_type(response_type.as_ref()))?.unwrap_or_default(),
        })
    }
}

/// A checked template-capable option ([`option_timeout_seconds`] and
/// friends), its error prefixed with the tool kind (`shell tool: ...`).
fn tool_option<T>(kind: &str, checked: std::result::Result<T, String>) -> Result<T> {
    checked.map_err(|e| anyhow::anyhow!("{kind} tool: {e}"))
}

/// Add `opts` to a noetl-tools http config object.  `json` / `form` /
/// `timeout_seconds` only when set; `follow_redirects` and `response_type`
/// always (noetl-tools' defaults are `true` / `json` too).  The bridge honours
/// `follow_redirects: false` with a client that does not follow redirects
/// ([`shared_http_registry_for`], [`NoRedirectHttpTool`]).
///
/// A `json:` that is set but renders to `null` (a quoted `"null"`, a blank
/// string, a template typing to null) is a JSON `null` body, which
/// noetl-tools' `json: Option<Value>` would read as unset.  It goes as the
/// body string `null`, sent verbatim, with `Content-Type: application/json`
/// unless the step sets a content type: the same request on the wire.
fn apply_http_options(config: &mut serde_json::Value, opts: &HttpOptions<'_>) {
    match opts.json {
        Some(serde_json::Value::Null) => {
            config["body"] = serde_json::json!("null");
            if !config["headers"].is_object() {
                config["headers"] = serde_json::json!({});
            }
            if let Some(headers) = config["headers"].as_object_mut() {
                if !headers.keys().any(|k| k.eq_ignore_ascii_case("content-type")) {
                    headers.insert("Content-Type".to_string(), serde_json::json!("application/json"));
                }
            }
        }
        Some(json) => config["json"] = json.clone(),
        None => {}
    }
    if let Some(form) = opts.form {
        config["form"] = serde_json::json!(form);
    }
    if let Some(t) = opts.timeout_seconds {
        config["timeout_seconds"] = serde_json::json!(t);
    }
    config["follow_redirects"] = serde_json::json!(opts.follow_redirects);
    config["response_type"] = serde_json::json!(opts.response_type.as_str());
}

/// A `kind: http` step sets at most one request body: `body`, `json` or
/// `form` (noetl-tools would silently pick `json`, then `form`, then `body`).
pub fn http_check_body_fields(body: bool, json: bool, form: bool) -> Result<()> {
    let set: Vec<&str> = [("body", body), ("json", json), ("form", form)]
        .into_iter()
        .filter_map(|(name, on)| on.then_some(name))
        .collect();
    if set.len() > 1 {
        anyhow::bail!(
            "http tool: set only one request body, `body`, `json` or `form`; this step sets {}",
            set.iter().map(|k| format!("`{k}`")).collect::<Vec<_>>().join(" and ")
        );
    }
    Ok(())
}

/// Response headers whose value is always shown as `[REDACTED]` in an http
/// step result's `headers` (noetl/cli#133, audit F17): session cookies,
/// credentials, auth challenges / continuations, API keys, security and
/// upload-session tokens, and session ids.  The names are compared after
/// [`normalize_response_header_name`] (lowercase, `_` as `-`).  The list is a
/// superset of noetl-tools' F17 policy (noetl/tools#142, noetl-tools 6.4.1+),
/// which this crate does not get from the pinned noetl-tools 6.4.0.
const SENSITIVE_RESPONSE_HEADERS: &[&str] = &[
    "set-cookie",
    "set-cookie2",
    "cookie",
    "authorization",
    "proxy-authorization",
    "www-authenticate",
    "proxy-authenticate",
    "authentication-info",
    "proxy-authentication-info",
    "x-auth-token",
    "x-access-token",
    "x-refresh-token",
    "x-session-token",
    "x-csrf-token",
    "x-xsrf-token",
    "x-api-key",
    "apikey",
    "x-apikey",
    "x-amz-security-token",
    // A resumable-upload session URL: whoever holds it can write the upload.
    "x-goog-upload-url",
    "mcp-session-id",
    "session-id",
    "sessionid",
    "x-session-id",
    "x-sessionid",
];

/// Suffixes that make a (normalised) response header name sensitive when
/// something precedes them (`x-db-password`, `x-partner-api-key`,
/// `x-upstream-session-id`, `x-amzn-remapped-authorization`), as in
/// noetl-tools' F17 policy.  A bare `-password` is not caught by this rule.
const SENSITIVE_RESPONSE_HEADER_SUFFIXES: &[&str] = &[
    "-token",
    "-secret",
    "-password",
    "-api-key",
    "-session-id",
    "-authorization",
];

/// A response header name as [`is_sensitive_response_header`] compares it:
/// ASCII-lowercased, `_` turned into `-` (`Set_Cookie` is `set-cookie`).
/// Only for the check: the result keeps the lowercased name as its key.
fn normalize_response_header_name(name: &str) -> String {
    name.chars()
        .map(|c| if c == '_' { '-' } else { c.to_ascii_lowercase() })
        .collect()
}

/// Whether a response header's value is never shown: after
/// [`normalize_response_header_name`], an exact
/// [`SENSITIVE_RESPONSE_HEADERS`] name, a name ending in one of
/// [`SENSITIVE_RESPONSE_HEADER_SUFFIXES`] after a non-empty prefix, or any
/// name containing `token` or `secret` (the CLI's own, broader rule since
/// noetl/cli#133, kept: it also catches `token`, `tokens-x` or
/// `x-secret-hint`).  Near misses stay visible (`set-cookies`,
/// `x-session-idle`, `apikeys`, `authorization-hint`, `location`).
fn is_sensitive_response_header(name: &str) -> bool {
    let name = normalize_response_header_name(name);
    SENSITIVE_RESPONSE_HEADERS.contains(&name.as_str())
        || SENSITIVE_RESPONSE_HEADER_SUFFIXES
            .iter()
            .any(|suffix| name.len() > suffix.len() && name.ends_with(suffix))
        || name.contains("token")
        || name.contains("secret")
}

/// noetl-tools' response `headers` map as the result's `headers` object:
/// names lowercased (the keys; `_` is kept), a sensitive header's value
/// `[REDACTED]` ([`is_sensitive_response_header`], the audit F17 policy),
/// every other value (`location`, `link`, ...) scrubbed of the run's
/// registered secrets.  Missing or malformed headers are `{}`.  The local
/// result and the worker-shaped `steps.<name>` view both come from this one
/// value ([`http_step_result`]).
fn redact_response_headers(headers: Option<&serde_json::Value>) -> serde_json::Value {
    let mut out = serde_json::Map::new();
    if let Some(map) = headers.and_then(|h| h.as_object()) {
        for (name, value) in map {
            let name = name.to_ascii_lowercase();
            let shown = if is_sensitive_response_header(&name) {
                "[REDACTED]".to_string()
            } else {
                let text = match value {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                crate::secret_scrubber::scrub_str(&text).into_owned()
            };
            out.insert(name, serde_json::Value::String(shown));
        }
    }
    serde_json::Value::Object(out)
}

/// Build a [`ToolConfig`] for a DuckDB query.
///
/// Used by the `Tool::DuckDb` dispatch arm.  Path resolution
/// (playbook-relative vs absolute) and `mkdir -p` of the parent
/// directory are handled at the CLI call site BEFORE the bridge is
/// invoked, so this helper receives an already-resolved absolute
/// path string (or `:memory:` for in-memory mode).
fn duckdb_tool_config(db_path: &str, query: &str, params: &[serde_json::Value]) -> ToolConfig {
    ToolConfig {
        kind: "duckdb".to_string(),
        config: serde_json::json!({
            "db_path": db_path,
            "query": query,
            "params": params,
            // Rows as JSON objects keyed by column name, noetl-tools'
            // default (the worker's shape); the step result is the
            // tool's `data` unreshaped (noetl/cli#133).
            "as_objects": true,
        }),
        timeout: None,
        retry: None,
        auth: None,
    }
}

/// The SQL of a `kind: duckdb` step: `command:` (canonical, the server's
/// spelling) or `query:` (the CLI alias), exactly one of them, non-blank.
/// A step with neither used to succeed without running anything; the worker
/// refuses it (`DuckdbConfig.query` is required), and so does the CLI now.
pub fn duckdb_sql<'a>(command: Option<&'a str>, query: Option<&'a str>) -> Result<&'a str> {
    sql_field("duckdb", command, query)
}

/// `command:` or its alias `query:`, exactly one, non-blank; `kind` names the
/// tool in the error.
fn sql_field<'a>(kind: &str, command: Option<&'a str>, query: Option<&'a str>) -> Result<&'a str> {
    let sql = match (command, query) {
        (Some(_), Some(_)) => {
            anyhow::bail!("{kind}: set `command:` or its alias `query:`, not both")
        }
        (Some(s), None) | (None, Some(s)) => s,
        (None, None) => anyhow::bail!("{kind}: the step has no SQL; set `command:` (or its alias `query:`)"),
    };
    if sql.trim().is_empty() {
        anyhow::bail!("{kind}: `command:` is empty");
    }
    Ok(sql)
}

// ---------------------------------------------------------------------------
// kind: postgres (noetl/cli#145)
// ---------------------------------------------------------------------------

/// The SQL of a `kind: postgres` step: `command:` (canonical) or its alias
/// `query:`, exactly one, non-blank (the same rule as [`duckdb_sql`]).
pub fn postgres_sql<'a>(command: Option<&'a str>, query: Option<&'a str>) -> Result<&'a str> {
    sql_field("postgres", command, query)
}

/// Connection fields of a `kind: postgres` step, a JSON credential or the
/// libpq environment.  `Debug` never prints the password.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct PgConnFields {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub user: Option<String>,
    pub password: Option<String>,
    pub database: Option<String>,
    /// libpq `sslmode`: `disable`, `allow`, `prefer`, `require`,
    /// `verify-ca` or `verify-full` (noetl-tools' rustls connector).  Unset
    /// means plaintext, as before TLS support.
    pub sslmode: Option<String>,
    /// libpq `sslrootcert`: PEM file of trusted roots (or `system`).  A path,
    /// not a secret.
    pub sslrootcert: Option<String>,
    /// libpq `sslcert`: PEM client certificate (with `sslkey`).  A path.
    pub sslcert: Option<String>,
    /// libpq `sslkey`: PEM client key file.  A path, not the key itself.
    pub sslkey: Option<String>,
}

impl std::fmt::Debug for PgConnFields {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgConnFields")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("database", &self.database)
            .field("sslmode", &self.sslmode)
            .field("sslrootcert", &self.sslrootcert)
            .field("sslcert", &self.sslcert)
            .field("sslkey", &self.sslkey)
            .finish()
    }
}

impl PgConnFields {
    /// `self` over `base`: a field set here wins.  This is the worker's
    /// don't-clobber rule (explicit playbook fields beat the credential's).
    fn over(&self, base: PgConnFields) -> PgConnFields {
        PgConnFields {
            host: self.host.clone().or(base.host),
            port: self.port.or(base.port),
            user: self.user.clone().or(base.user),
            password: self.password.clone().or(base.password),
            database: self.database.clone().or(base.database),
            sslmode: self.sslmode.clone().or(base.sslmode),
            sslrootcert: self.sslrootcert.clone().or(base.sslrootcert),
            sslcert: self.sslcert.clone().or(base.sslcert),
            sslkey: self.sslkey.clone().or(base.sslkey),
        }
    }

    /// Whether any of host, port, user, password or database is set (the
    /// TLS fields aside).
    fn has_connection_fields(&self) -> bool {
        self.host.is_some()
            || self.port.is_some()
            || self.user.is_some()
            || self.password.is_some()
            || self.database.is_some()
    }

    /// Only the TLS fields of `self`.
    fn tls(&self) -> PgConnFields {
        PgConnFields {
            sslmode: self.sslmode.clone(),
            sslrootcert: self.sslrootcert.clone(),
            sslcert: self.sslcert.clone(),
            sslkey: self.sslkey.clone(),
            ..PgConnFields::default()
        }
    }

    /// The field for libpq TLS key `key` ([`PG_TLS_KEYS`]).
    fn tls_slot(&mut self, key: &str) -> Option<&mut Option<String>> {
        match key {
            "sslmode" => Some(&mut self.sslmode),
            "sslrootcert" => Some(&mut self.sslrootcert),
            "sslcert" => Some(&mut self.sslcert),
            "sslkey" => Some(&mut self.sslkey),
            _ => None,
        }
    }

    /// The TLS fields as libpq `(key, value)` pairs, set ones only, in
    /// [`PG_TLS_KEYS`] order.
    fn tls_pairs(&self) -> Vec<(&'static str, &str)> {
        [
            ("sslmode", &self.sslmode),
            ("sslrootcert", &self.sslrootcert),
            ("sslcert", &self.sslcert),
            ("sslkey", &self.sslkey),
        ]
        .into_iter()
        .filter_map(|(k, v)| v.as_deref().map(|v| (k, v)))
        .collect()
    }
}

/// The libpq TLS parameters the local runtime understands (noetl-tools'
/// `postgres_tls`).  In a DSN they are read here and stripped before
/// tokio-postgres parses it (it refuses `verify-ca` / `verify-full` and does
/// not know the file keys); noetl-tools strips them again before connecting.
/// File paths are not secrets and are never registered with the scrubber.
const PG_TLS_KEYS: &[&str] = &["sslmode", "sslrootcert", "sslcert", "sslkey"];

/// JSON credential field → connection field.  The worker's
/// `POSTGRES_FIELD_MAP` (noetl/worker `executor/auth_alias.rs`: prefixed
/// `db_*` names, then the unprefixed ones), plus libpq's `dbname` and the
/// TLS keys `sslmode`, `sslrootcert`, `sslcert`, `sslkey`.  The first entry
/// present wins, as on the worker.
const PG_CREDENTIAL_FIELDS: &[(&str, &str)] = &[
    ("db_host", "host"),
    ("db_port", "port"),
    ("db_user", "user"),
    ("db_password", "password"),
    ("db_name", "database"),
    ("host", "host"),
    ("port", "port"),
    ("user", "user"),
    ("password", "password"),
    ("database", "database"),
    ("dbname", "database"),
    ("sslmode", "sslmode"),
    ("sslrootcert", "sslrootcert"),
    ("sslcert", "sslcert"),
    ("sslkey", "sslkey"),
];

/// A port given as a number or a string holding one.  `what` names the
/// source in the error; the value itself is never shown (it may come from a
/// credential, and a malformed one can hold anything).
fn coerce_pg_port(value: &serde_json::Value, what: &str) -> Result<u16> {
    let parsed = match value {
        serde_json::Value::Number(n) => n.as_u64().and_then(|n| u16::try_from(n).ok()),
        serde_json::Value::String(s) => s.trim().parse::<u16>().ok(),
        _ => None,
    };
    match parsed {
        Some(p) if p > 0 => Ok(p),
        _ => anyhow::bail!("postgres: {what} is not a port number (1-65535)"),
    }
}

/// Keys of a JSON credential that hold a whole DSN instead of separate
/// fields (a CLI convenience; the worker's keychain record holds fields).
const PG_CREDENTIAL_DSN_KEYS: &[&str] = &["connection_string", "dsn", "url"];

/// What a JSON credential object holds: connection fields, or a DSN under
/// one of [`PG_CREDENTIAL_DSN_KEYS`].
enum PgJsonCredential {
    Fields(PgConnFields),
    /// A DSN plus the object's TLS fields (`sslmode`, `sslrootcert`,
    /// `sslcert`, `sslkey`), which override the DSN's own.
    Dsn(String, PgConnFields),
}

/// Read a JSON credential object.  Two shapes: the flat object
/// (`{"db_host": ..}`) and the server keychain record
/// `{"type": "postgres", "data": {"db_host": ..}}`, whose fields are the
/// nested `data` object.  A `type` (top level or inside `data`), when given,
/// must be `postgres` / `postgresql`.  Inside, either one DSN key
/// (`connection_string` / `dsn` / `url`, a string) or some of the
/// [`PG_CREDENTIAL_FIELDS`]; an object with neither is refused (never a
/// silent `postgres@localhost`), and so is one with both.  The TLS keys
/// ([`PG_TLS_KEYS`]) are not connection fields: they may sit next to a DSN
/// key and then override its TLS options.  Errors name the
/// (validated) alias and keys, never a value.
fn pg_json_credential(alias: &str, obj: &serde_json::Map<String, serde_json::Value>) -> Result<PgJsonCredential> {
    let check_type = |o: &serde_json::Map<String, serde_json::Value>| -> Result<()> {
        if let Some(kind) = o.get("type").filter(|v| !v.is_null()) {
            let ok = kind
                .as_str()
                .is_some_and(|k| k.eq_ignore_ascii_case("postgres") || k.eq_ignore_ascii_case("postgresql"));
            if !ok {
                anyhow::bail!("postgres: credential `{alias}` has a `type` that is not `postgres`");
            }
        }
        Ok(())
    };
    check_type(obj)?;
    let obj = match obj.get("data") {
        Some(serde_json::Value::Object(data)) => {
            check_type(data)?;
            data
        }
        Some(_) => {
            anyhow::bail!("postgres: credential `{alias}` field `data` must be an object of connection fields")
        }
        None => obj,
    };
    let set = |k: &str| obj.get(k).is_some_and(|v| !v.is_null());
    let dsn_keys: Vec<&str> = PG_CREDENTIAL_DSN_KEYS.iter().copied().filter(|k| set(k)).collect();
    let has_fields = PG_CREDENTIAL_FIELDS
        .iter()
        .any(|(src, _)| !PG_TLS_KEYS.contains(src) && set(src));
    match dsn_keys.as_slice() {
        [] if !has_fields => anyhow::bail!(
            "postgres: credential `{alias}` is a JSON object with no postgres connection field; expected \
             `connection_string` / `dsn` / `url`, or some of db_host/host, db_port/port, db_user/user, \
             db_password/password, db_name/database/dbname (flat, or nested under `data` as in \
             {{\"type\": \"postgres\", \"data\": {{...}}}})"
        ),
        [] => Ok(PgJsonCredential::Fields(pg_fields_from_json(alias, obj)?)),
        [key] if !has_fields => match &obj[*key] {
            serde_json::Value::String(dsn) => Ok(PgJsonCredential::Dsn(
                dsn.clone(),
                pg_fields_from_json(alias, obj)?.tls(),
            )),
            _ => anyhow::bail!("postgres: credential `{alias}` field `{key}` must be a string"),
        },
        _ => anyhow::bail!(
            "postgres: credential `{alias}` mixes a whole connection string (`connection_string` / `dsn` / \
             `url`, one of them) with separate connection fields; keep one or the other"
        ),
    }
}

/// Connection fields from a JSON credential object (already unwrapped by
/// [`pg_json_credential`]).  Values may be strings or numbers; `null` counts
/// as unset.  Errors name the (validated) alias and the field, never a value.
fn pg_fields_from_json(alias: &str, obj: &serde_json::Map<String, serde_json::Value>) -> Result<PgConnFields> {
    let mut out = PgConnFields::default();
    for (src, dst) in PG_CREDENTIAL_FIELDS {
        let Some(value) = obj.get(*src).filter(|v| !v.is_null()) else {
            continue;
        };
        if *dst == "port" {
            if out.port.is_none() {
                out.port = Some(coerce_pg_port(value, &format!("credential `{alias}` field `{src}`"))?);
            }
            continue;
        }
        let text = match value {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Number(n) => n.to_string(),
            _ => anyhow::bail!("postgres: credential `{alias}` field `{src}` must be a string"),
        };
        // A blank TLS field counts as unset (as in noetl-tools).
        if PG_TLS_KEYS.contains(dst) && text.trim().is_empty() {
            continue;
        }
        let slot = match *dst {
            "host" => &mut out.host,
            "user" => &mut out.user,
            "password" => &mut out.password,
            "database" => &mut out.database,
            tls => out.tls_slot(tls).expect("PG_CREDENTIAL_FIELDS maps only known keys"),
        };
        if slot.is_none() {
            *slot = Some(text);
        }
    }
    Ok(out)
}

/// Connection fields from the libpq environment (`PGHOST`, `PGPORT`,
/// `PGUSER`, `PGPASSWORD`, `PGDATABASE`, `PGSSLMODE`, `PGSSLROOTCERT`,
/// `PGSSLCERT`, `PGSSLKEY`); blank counts as unset.
/// Read only when the step names neither a credential alias nor a
/// `connection_string:`.
fn pg_fields_from_env(env: &dyn Fn(&str) -> Option<String>) -> Result<PgConnFields> {
    let get = |k: &str| env(k).filter(|v| !v.trim().is_empty());
    let password = env("PGPASSWORD").filter(|v| !v.is_empty());
    if let Some(p) = &password {
        crate::secret_scrubber::register(p);
    }
    Ok(PgConnFields {
        host: get("PGHOST"),
        port: get("PGPORT")
            .map(|p| coerce_pg_port(&serde_json::Value::String(p), "`PGPORT`"))
            .transpose()?,
        user: get("PGUSER"),
        password,
        database: get("PGDATABASE"),
        sslmode: get("PGSSLMODE"),
        sslrootcert: get("PGSSLROOTCERT"),
        sslcert: get("PGSSLCERT"),
        sslkey: get("PGSSLKEY"),
    })
}

/// A libpq `sslmode` in its canonical spelling: `disable`, `allow`, `prefer`,
/// `require`, `verify-ca` or `verify-full` (case-insensitive, surrounding
/// whitespace ignored, as in noetl-tools).  Anything else is refused without
/// echoing the value (it may come from a credential).
fn pg_sslmode(mode: &str, what: &str) -> Result<&'static str> {
    match mode.trim().to_ascii_lowercase().as_str() {
        "disable" => Ok("disable"),
        "allow" => Ok("allow"),
        "prefer" => Ok("prefer"),
        "require" => Ok("require"),
        "verify-ca" => Ok("verify-ca"),
        "verify-full" => Ok("verify-full"),
        _ => anyhow::bail!(
            "postgres: {what} has an unknown sslmode (use disable, allow, prefer, require, verify-ca or \
             verify-full; the value is not shown)"
        ),
    }
}

/// Check the TLS fields of `f` before connecting: a known `sslmode`, and
/// `sslcert` / `sslkey` both or neither.  Errors name the parameters only.
fn pg_check_tls(f: &PgConnFields, what: &str) -> Result<()> {
    if let Some(mode) = f.sslmode.as_deref() {
        pg_sslmode(mode, what)?;
    }
    if f.sslcert.is_some() != f.sslkey.is_some() {
        anyhow::bail!("postgres: {what} sets only one of sslcert / sslkey; give both (a client certificate and its key) or neither");
    }
    Ok(())
}

/// `s` as a single-quoted libpq key=value value: `\` and `'` are
/// backslash-escaped, everything else is literal.
fn pg_kv_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if c == '\\' || c == '\'' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('\'');
    out
}

/// Render `f` as a libpq key=value connection string, filling the
/// noetl-tools defaults (`localhost`, `5432`, user and database `postgres`)
/// for anything unset.  Every text value is quoted, so a password with
/// `@ / : ? # ' \` or spaces needs no URL encoding.  The TLS fields follow
/// (`sslmode` canonical, file paths quoted); noetl-tools strips them before
/// tokio-postgres parses the rest.
fn pg_key_value(f: &PgConnFields, what: &str) -> Result<String> {
    pg_check_tls(f, what)?;
    let mut parts = vec![
        format!("host={}", pg_kv_quote(f.host.as_deref().unwrap_or("localhost"))),
        format!("port={}", f.port.unwrap_or(5432)),
        format!("user={}", pg_kv_quote(f.user.as_deref().unwrap_or("postgres"))),
    ];
    if let Some(pw) = f.password.as_deref().filter(|p| !p.is_empty()) {
        parts.push(format!("password={}", pg_kv_quote(pw)));
    }
    parts.push(format!(
        "dbname={}",
        pg_kv_quote(f.database.as_deref().unwrap_or("postgres"))
    ));
    for (key, value) in f.tls_pairs() {
        parts.push(pg_tls_word(key, value, what)?);
    }
    Ok(parts.join(" "))
}

/// Whether `s` looks like a postgres DSN: a `postgres://` / `postgresql://`
/// URL or something with `=` (libpq key=value).  A string that only looks
/// like one (base64 padding, say) is then refused as malformed by
/// [`pg_dsn_connection`], without its text.
fn is_pg_dsn(s: &str) -> bool {
    pg_url_rest(s).is_some() || s.contains('=')
}

/// The password of a postgres DSN (`postgres://user:pass@host/db`, or libpq
/// key=value naming a `password`), for the secret scrubber.  `None` when `s`
/// is not such a DSN or carries no password.
pub(crate) fn pg_dsn_password(s: &str) -> Option<zeroize::Zeroizing<String>> {
    let s = s.trim();
    if pg_url_rest(s).is_none() && !(s.contains("password") && s.contains('=')) {
        return None;
    }
    // The TLS keys go first: tokio-postgres refuses `verify-*` and the file keys.
    let stripped = zeroize::Zeroizing::new(pg_strip_tls(s)?);
    let cfg = <tokio_postgres::Config as std::str::FromStr>::from_str(&stripped).ok()?;
    let password = cfg.get_password()?;
    std::str::from_utf8(password)
        .ok()
        .map(|p| zeroize::Zeroizing::new(p.to_string()))
}

/// The part after the scheme of a `postgres://` / `postgresql://` URL.
fn pg_url_rest(s: &str) -> Option<&str> {
    s.strip_prefix("postgresql://")
        .or_else(|| s.strip_prefix("postgres://"))
}

/// `%XX`-decode `s` (as tokio-postgres decodes URL parts); `None` for a
/// result that is not UTF-8.
fn pg_percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| (b as char).to_digit(16);
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

/// The `key=value` options of a DSN, in order, tokenized the way
/// tokio-postgres reads them (so a quoted value such as
/// `password='sslmode=disable'` is a value, never a key):
///
/// - URL: the `?a=b&c=d` query after the host / path, keys and values
///   `%`-decoded (credentials, up to the first `@`, are skipped);
/// - libpq: whitespace-separated `key = value`, a value either
///   single-quoted (with `\` escapes) or bare (with `\` escapes).
///
/// `None` for a string the parser would refuse.  Only option names are ever
/// compared; the values are never put into an error.
fn pg_dsn_options(dsn: &str) -> Option<Vec<(String, String)>> {
    if let Some(rest) = pg_url_rest(dsn) {
        let after_creds = match rest.find('@') {
            Some(i) => &rest[i + 1..],
            None => rest,
        };
        let Some(q) = after_creds.find('?') else {
            return Some(Vec::new());
        };
        let mut out = Vec::new();
        // Empty pairs (`?a=b&`, `&&`) carry nothing and are skipped.
        for pair in after_creds[q + 1..].split('&').filter(|p| !p.is_empty()) {
            let (k, v) = pair.split_once('=')?;
            out.push((pg_percent_decode(k)?, pg_percent_decode(v)?));
        }
        return Some(out);
    }
    let mut out = Vec::new();
    let mut it = dsn.chars().peekable();
    loop {
        while it.peek().is_some_and(|c| c.is_whitespace()) {
            it.next();
        }
        if it.peek().is_none() {
            return Some(out);
        }
        let mut key = String::new();
        while let Some(&c) = it.peek() {
            if c.is_whitespace() || c == '=' {
                break;
            }
            key.push(c);
            it.next();
        }
        if key.is_empty() {
            return None;
        }
        while it.peek().is_some_and(|c| c.is_whitespace()) {
            it.next();
        }
        if it.next() != Some('=') {
            return None;
        }
        while it.peek().is_some_and(|c| c.is_whitespace()) {
            it.next();
        }
        let mut value = String::new();
        if it.peek() == Some(&'\'') {
            it.next();
            loop {
                match it.next()? {
                    '\'' => break,
                    '\\' => value.push(it.next()?),
                    c => value.push(c),
                }
            }
        } else {
            while let Some(&c) = it.peek() {
                if c.is_whitespace() {
                    break;
                }
                it.next();
                if c == '\\' {
                    if let Some(c2) = it.next() {
                        value.push(c2);
                    }
                } else {
                    value.push(c);
                }
            }
            if value.is_empty() {
                return None;
            }
        }
        out.push((key, value));
    }
}

/// The error for a DSN that does not parse.  Fixed text: the parser's own
/// message can echo an option name or value, which may be secret material.
fn pg_malformed(what: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "postgres: {what} is a malformed key=value or URL connection string \
         (expected postgresql://user:pass@host:5432/db?sslmode=verify-full&sslrootcert=/ca.pem or libpq \
         `host=... user=... sslmode=...`)"
    )
}

/// The query of a `postgres://` URL DSN: `(byte index of '?', query)`, found
/// after the credentials (up to the first `@`) as in [`pg_dsn_options`].
fn pg_url_query(dsn: &str) -> Option<(usize, &str)> {
    let rest = pg_url_rest(dsn)?;
    let prefix = dsn.len() - rest.len();
    let after_creds = rest.find('@').map(|i| i + 1).unwrap_or(0);
    let q = prefix + after_creds + rest[after_creds..].find('?')?;
    Some((q, &dsn[q + 1..]))
}

/// `dsn` without its [`PG_TLS_KEYS`] options, for tokio-postgres' parser.  A
/// URL keeps its other query pairs as written; a key=value DSN is rebuilt
/// with every value quoted (same meaning).  `None` for a DSN
/// [`pg_dsn_options`] cannot tokenize.
fn pg_strip_tls(dsn: &str) -> Option<String> {
    if pg_url_rest(dsn).is_some() {
        let Some((q, query)) = pg_url_query(dsn) else {
            return Some(dsn.to_string());
        };
        let mut kept = Vec::new();
        // Empty pairs (a trailing `&`, `&&`) are dropped, not malformed.
        for pair in query.split('&').filter(|p| !p.is_empty()) {
            let (k, _) = pair.split_once('=')?;
            if !PG_TLS_KEYS.contains(&pg_percent_decode(k)?.as_str()) {
                kept.push(pair);
            }
        }
        let mut out = dsn[..q].to_string();
        if !kept.is_empty() {
            out.push('?');
            out.push_str(&kept.join("&"));
        }
        return Some(out);
    }
    let words: Vec<String> = pg_dsn_options(dsn)?
        .into_iter()
        .filter(|(k, _)| !PG_TLS_KEYS.contains(&k.as_str()))
        .map(|(k, v)| format!("{k}={}", pg_kv_quote(&v)))
        .collect();
    Some(words.join(" "))
}

/// A URL DSN without its empty query pairs (a trailing `&`, `&&`, a bare
/// `?`); `None` when it is not a URL or has none to drop.
fn pg_url_without_empty_pairs(dsn: &str) -> Option<zeroize::Zeroizing<String>> {
    let (q, query) = pg_url_query(dsn)?;
    if !query.split('&').any(str::is_empty) {
        return None;
    }
    let kept: Vec<&str> = query.split('&').filter(|p| !p.is_empty()).collect();
    let mut out = zeroize::Zeroizing::new(dsn[..q].to_string());
    if !kept.is_empty() {
        out.push('?');
        out.push_str(&kept.join("&"));
    }
    Some(out)
}

/// `%XX`-encode a URL query value (RFC 3986 unreserved characters kept).
fn pg_url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// One libpq key=value word for a TLS option: `sslmode` bare and canonical,
/// a file path quoted.
fn pg_tls_word(key: &str, value: &str, what: &str) -> Result<String> {
    Ok(if key == "sslmode" {
        format!("sslmode={}", pg_sslmode(value, what)?)
    } else {
        format!("{key}={}", pg_kv_quote(value))
    })
}

/// `dsn` with the TLS fields of `tls` appended (URL query pairs or quoted
/// key=value words).  `sslmode` must already be checked ([`pg_check_tls`]).
///
/// Contract relied on: noetl-tools (>= 6.2, its `split_ssl_params`)
/// documents and tests that when a TLS key occurs more than once in a
/// connection string, the later occurrence wins.  Appending is therefore
/// enough for these fields to override the DSN's own (e.g. a URL with
/// `sslmode=disable` plus a credential field `sslmode: verify-full` connects
/// with `verify-full`); the DSN's earlier occurrence is left in place.  The
/// live test `json_tls_fields_override_the_url_sslmode` in
/// `tests/postgres_tls_live.rs` checks this end to end.
fn pg_append_tls(dsn: &str, tls: &PgConnFields, what: &str) -> Result<String> {
    let mut out = dsn.to_string();
    let url = pg_url_rest(dsn).is_some();
    let mut has_query = url && pg_url_query(dsn).is_some();
    for (key, value) in tls.tls_pairs() {
        let value = if key == "sslmode" {
            pg_sslmode(value, what)?
        } else {
            value
        };
        if url {
            out.push(if has_query { '&' } else { '?' });
            has_query = true;
            out.push_str(&format!("{key}={}", pg_url_encode(value)));
        } else {
            if !out.trim().is_empty() {
                out.push(' ');
            }
            out.push_str(&pg_tls_word(key, value, what)?);
        }
    }
    Ok(out)
}

/// A DSN (credential or `connection_string:`) as the connection string.
///
/// Its options are read key-aware ([`pg_dsn_options`]), so a quoted value
/// such as `password='sslmode=disable'` never counts as an option.  The TLS
/// options ([`PG_TLS_KEYS`], a later occurrence winning) are overridden by
/// the TLS fields of `explicit` and checked ([`pg_check_tls`]: an unknown
/// `sslmode` is refused without echoing it).  The rest is parsed the way the
/// tool will parse it (`tokio_postgres::Config`, TLS keys stripped first:
/// the driver itself refuses `verify-ca` / `verify-full`).  A malformed DSN
/// fails with a fixed message naming only `what`.
///
/// With no explicit connection field (host, port, user, password, database)
/// the DSN is passed through as written, keeping any other libpq options,
/// with `explicit`'s TLS fields appended when there are any; otherwise it is
/// decomposed, the explicit fields win, and the result is rebuilt as
/// key=value (only host, port, user, password, dbname and the TLS keys
/// survive).
fn pg_dsn_connection(dsn: &str, what: &str, explicit: &PgConnFields) -> Result<String> {
    // Empty URL query pairs (a trailing `&`) are dropped up front, so the
    // pass-through below never hands them on.
    let normalized = pg_url_without_empty_pairs(dsn);
    let dsn = normalized.as_deref().map(String::as_str).unwrap_or(dsn);
    let options = pg_dsn_options(dsn).ok_or_else(|| pg_malformed(what))?;
    let mut dsn_tls = PgConnFields::default();
    for (k, v) in options {
        if let Some(slot) = dsn_tls.tls_slot(&k) {
            *slot = Some(v);
        }
    }
    let tls = explicit.tls().over(dsn_tls);
    pg_check_tls(&tls, what)?;
    let stripped = zeroize::Zeroizing::new(pg_strip_tls(dsn).ok_or_else(|| pg_malformed(what))?);
    let cfg = <tokio_postgres::Config as std::str::FromStr>::from_str(&stripped).map_err(|_| pg_malformed(what))?;
    if !explicit.has_connection_fields() {
        let explicit_tls = explicit.tls();
        if explicit_tls.tls_pairs().is_empty() {
            return Ok(dsn.to_string());
        }
        return pg_append_tls(dsn, &explicit_tls, what);
    }
    let hosts: Vec<String> = cfg
        .get_hosts()
        .iter()
        .map(|h| match h {
            tokio_postgres::config::Host::Tcp(s) => s.clone(),
            #[cfg(unix)]
            tokio_postgres::config::Host::Unix(p) => p.display().to_string(),
        })
        .collect();
    if hosts.len() > 1 || cfg.get_ports().len() > 1 {
        anyhow::bail!(
            "postgres: {what} names several hosts, which cannot be combined with explicit connection fields \
             (host, port, user, password, database) on the step; drop those fields or use one host"
        );
    }
    let password = match cfg.get_password() {
        Some(b) => Some(
            String::from_utf8(b.to_vec())
                .map_err(|_| anyhow::anyhow!("postgres: {what} has a password that is not UTF-8"))?,
        ),
        None => None,
    };
    let base = PgConnFields {
        host: hosts.into_iter().next(),
        port: cfg.get_ports().first().copied(),
        user: cfg.get_user().map(str::to_string),
        password,
        database: cfg.get_dbname().map(str::to_string),
        // The TLS options, never dropped: a rebuilt string keeps them.
        ..tls
    };
    pg_key_value(&explicit.over(base), what)
}

/// The connection string a `kind: postgres` step hands noetl-tools'
/// `PostgresTool` as `connection_string`.
///
/// Sources, exactly one is used:
///
/// 1. the step's `connection_string:` (a DSN), used as written, exactly as
///    the worker's `build_connection_string` returns it: `explicit` is
///    ignored (`noetl dsl validate` warns about those keys, see
///    [`postgres_ignored_keys`]).  It is not trimmed; an empty one is refused;
/// 2. the step's credential (`auth:` / `credential:` alias), already resolved
///    from the local credential store by the caller as `(alias, raw value)`:
///    - a JSON object, flat or the server keychain record
///      `{"type": "postgres", "data": {...}}`: fields mapped like the
///      worker's `POSTGRES_FIELD_MAP` (`db_host` / `host`, `db_port` /
///      `port`, `db_user` / `user`, `db_password` / `password`, `db_name` /
///      `database` / `dbname`, `sslmode`); a step field that is SET (even to
///      `""`) wins, as on the worker (key presence, no clobber).  A JSON
///      object may instead hold a whole DSN under `connection_string` /
///      `dsn` / `url`; with no recognised key at all it is refused;
///    - a DSN (`postgresql://`, `postgres://` or libpq key=value): passed
///      through as written, or, when the step also sets explicit fields,
///      decomposed, overridden by them and rebuilt.  A DSN credential is a
///      CLI-only shape (the worker's keychain record is always the JSON
///      fields), so it follows the JSON-credential rule (the credential is
///      the base, step fields win) rather than the step-`connection_string`
///      rule;
/// 3. neither: the libpq environment (`PGHOST`, `PGPORT`, `PGUSER`,
///    `PGPASSWORD`, `PGDATABASE`, `PGSSLMODE`, read through `env`), with
///    explicit step fields winning.  `PG*` is not read at all when 1 or 2
///    applies.
///
/// Anything still unset takes noetl-tools' defaults (`localhost:5432`, user
/// and database `postgres`), so a step with no connection settings at all
/// behaves as on the worker.  Built strings are libpq key=value with every
/// value quoted.  TLS (`sslmode`, `sslrootcert`, `sslcert`, `sslkey`) comes
/// from the same source as the rest: DSN options, JSON credential fields
/// (which also override a DSN held under `connection_string` / `dsn` /
/// `url`) or `PGSSLMODE` / `PGSSLROOTCERT` / `PGSSLCERT` / `PGSSLKEY`; it is
/// checked here (an unknown `sslmode` is refused) and enforced by
/// noetl-tools.  No `sslmode` anywhere = plaintext, as before.  No error
/// message contains a password, a DSN or any other credential text.
pub fn postgres_connection_string(
    explicit: &PgConnFields,
    connection_string: Option<&str>,
    credential: Option<(&str, &str)>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<String> {
    if let Some(dsn) = connection_string {
        if dsn.trim().is_empty() {
            anyhow::bail!("postgres: `connection_string:` is empty");
        }
        return pg_dsn_connection(dsn, "`connection_string`", &PgConnFields::default());
    }
    let (base, what) = match credential {
        Some((alias, raw)) => {
            let raw = raw.trim();
            let what = format!("credential `{alias}`");
            if raw.starts_with('{') {
                match serde_json::from_str::<serde_json::Value>(raw) {
                    Ok(serde_json::Value::Object(m)) => match pg_json_credential(alias, &m)? {
                        PgJsonCredential::Fields(f) => (f, what),
                        PgJsonCredential::Dsn(dsn, tls) => {
                            if dsn.trim().is_empty() {
                                anyhow::bail!("postgres: {what} holds an empty connection string");
                            }
                            return pg_dsn_connection(dsn.trim(), &what, &explicit.over(tls));
                        }
                    },
                    _ => anyhow::bail!("postgres: {what} starts with `{{` but is not a JSON object"),
                }
            } else if is_pg_dsn(raw) {
                return pg_dsn_connection(raw, &what, explicit);
            } else {
                anyhow::bail!(
                    "postgres: {what} is neither a connection string (postgresql://user:pass@host:5432/db or libpq \
                     `host=... user=...`) nor a JSON object of connection fields \
                     ({{\"host\", \"port\", \"user\", \"password\", \"database\"}}, flat or under `data`)"
                );
            }
        }
        None => (pg_fields_from_env(env)?, "the PG* environment".to_string()),
    };
    pg_key_value(&explicit.over(base), &what)
}

/// Where a `kind: postgres` step's connection comes from (see
/// [`postgres_connection_source`]).  `Display` is safe to print: an alias is
/// shown only after it validated as an alias.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PgConnSource<'a> {
    /// The step's `connection_string:`.
    ConnectionString,
    /// A credential alias; `field` is `auth` or `credential`.
    Credential { field: &'static str, alias: &'a str },
    /// Explicit step fields over the `PG*` environment.
    FieldsAndEnv,
}

impl std::fmt::Display for PgConnSource<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PgConnSource::ConnectionString => f.write_str("connection_string"),
            PgConnSource::Credential { alias, .. } => write!(f, "credential `{alias}`"),
            PgConnSource::FieldsAndEnv => f.write_str("step fields / PG* environment"),
        }
    }
}

/// Pick the connection source of a (rendered) `kind: postgres` step and
/// validate it before anything is printed or resolved.  Presence is by key,
/// as on the worker (`contains_key`), never by value:
///
/// - `connection_string:` set wins, as in the worker's
///   `build_connection_string`; any alias is then ignored entirely: not
///   validated, not resolved, not shown (see [`postgres_ignored_keys`]);
/// - else the alias is `auth:` if that key is set, else `credential:` (the
///   worker reads `auth` first).  The selected value must be a valid alias:
///   an empty one is refused (it does NOT fall through to `credential:`), and
///   an invalid one is refused naming only the field, never its value (a DSN
///   pasted into `auth:` must not be echoed).
pub fn postgres_connection_source<'a>(
    auth: Option<&'a str>,
    credential: Option<&'a str>,
    connection_string: Option<&str>,
) -> Result<PgConnSource<'a>> {
    if connection_string.is_some() {
        return Ok(PgConnSource::ConnectionString);
    }
    let (field, alias) = match (auth, credential) {
        (Some(a), _) => ("auth", a),
        (None, Some(c)) => ("credential", c),
        (None, None) => return Ok(PgConnSource::FieldsAndEnv),
    };
    if alias.trim().is_empty() {
        anyhow::bail!(
            "postgres: `{field}:` is set but empty; name a credential alias or drop the key \
             (an empty `{field}:` does not fall back to another source)"
        );
    }
    crate::local_credentials::validate_alias(alias).map_err(|_| {
        anyhow::anyhow!(
            "postgres: `{field}:` is not a valid credential alias (letters, digits, `-`, `_`, `.`, not \
             leading `.`); the value is not shown. Store a DSN with `noetl credential set <alias>` and \
             name the alias here, or use `connection_string:`"
        )
    })?;
    Ok(PgConnSource::Credential { field, alias })
}

/// The keys of a `kind: postgres` step that are set but not used for the
/// connection, for a warning (key names only, never values):
///
/// - with `connection_string:`: whichever of `auth`, `credential`, `host`,
///   `port`, `user`, `password`, `database` are set (the worker returns the
///   connection string as-is);
/// - otherwise, with both `auth:` and `credential:`: `credential` (the worker
///   reads `auth` first).
///
/// `set` says whether a key is present (non-null) on the step.
pub fn postgres_ignored_keys(set: &dyn Fn(&str) -> bool) -> Vec<&'static str> {
    if set("connection_string") {
        ["auth", "credential", "host", "port", "user", "password", "database"]
            .into_iter()
            .filter(|k| set(k))
            .collect()
    } else if set("auth") && set("credential") {
        vec!["credential"]
    } else {
        Vec::new()
    }
}

/// `schema:` as noetl-tools splices it, unquoted, into
/// `SET search_path TO {schema}`: only a comma-separated list of plain
/// identifiers (`[A-Za-z_][A-Za-z0-9_$]*`) or double-quoted identifiers (no
/// embedded `"` or NUL, not empty) is accepted, with optional spaces or tabs
/// around each.  The error never shows the value.
pub fn postgres_check_schema(schema: &str) -> Result<()> {
    let ok = schema.split(',').all(|part| {
        let p = part.trim_matches(|c: char| c == ' ' || c == '\t');
        if let Some(inner) = p.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
            !inner.is_empty() && !inner.contains('"') && !inner.contains('\0')
        } else {
            let mut chars = p.chars();
            chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
        }
    });
    if !ok {
        anyhow::bail!(
            "postgres: `schema:` must be a comma-separated list of identifiers (letters, digits, `_`, `$`, not \
             starting with a digit) or double-quoted identifiers without `\"`; it is spliced into \
             `SET search_path TO ...` (the value is not shown)"
        );
    }
    Ok(())
}

/// `as_objects:` after rendering: absent means `true`; a boolean, or the
/// strings the server's renderer types as booleans (`true` / `True` /
/// `false` / `False`, surrounding whitespace ignored), which is what a
/// `{{ ... }}` template renders to.  Anything else is an error.
pub fn postgres_as_objects(value: Option<&serde_json::Value>) -> Result<bool> {
    match value {
        None | Some(serde_json::Value::Null) => Ok(true),
        Some(serde_json::Value::Bool(b)) => Ok(*b),
        Some(serde_json::Value::String(s)) => match s.trim() {
            "true" | "True" => Ok(true),
            "false" | "False" => Ok(false),
            _ => anyhow::bail!(
                "postgres: `as_objects:` must render to true or false (a template such as \
                 `{{{{ workload.objects }}}}` must resolve to a boolean)"
            ),
        },
        Some(_) => anyhow::bail!("postgres: `as_objects:` must be true or false"),
    }
}

/// Render the `params:` of a `kind: postgres` step once, without retyping.
///
/// Every YAML string element (and every string inside a YAML list / map
/// element) is rendered as text by the server's minijinja renderer
/// ([`crate::template::render_template_as_text`], noetl/cli#130): one pass,
/// a substituted value is never re-scanned, and the result is kept byte for
/// byte, untrimmed and never parsed.  Every template variable is its text
/// there, so `"007"`, `""`, `"null"`, `"True"`, `"false"`, `"1.50"`, a
/// number wider than 64 bits and a JSON text all bind as the exact text,
/// whether written literally, substituted alone (`"{{ v }}"`) or inside other
/// text (`"<{{ v }}>"`), also a key with dotted children (an object result
/// `fetch.data` next to `fetch.data.id`: `"prefix={{ fetch.data }}"` is the
/// exact JSON text, `"{{ fetch.data.id }}"` the field).  Filters and
/// expressions work (`"{{ code | upper }}"`, `"{{ a ~ '-' ~ b }}"`; parse a
/// JSON text with `| fromjson`); an undefined name renders empty and a
/// malformed template is an error.  A string without template
/// syntax is not touched.
///
/// Types come only from the YAML itself: a native number / boolean / null
/// element binds with that type (`params: [42, true, null]`).  The template
/// variables are strings, so a `{{ n }}` param is text even when the
/// workload value was written as a number; cast it in SQL
/// (`$1::text::int`) or write the number literally.  This is deliberately
/// narrower than the duckdb / server command builder (`typed_value`), which
/// would turn `"007"` into 7 and re-serialize a JSON text.
pub fn postgres_render_params(
    params: &[serde_json::Value],
    variables: &HashMap<String, String>,
    step_results: &HashMap<String, String>,
) -> Result<Vec<serde_json::Value>> {
    fn walk(
        v: &serde_json::Value,
        variables: &HashMap<String, String>,
        step_results: &HashMap<String, String>,
    ) -> Result<serde_json::Value> {
        use serde_json::Value as J;
        let text = |s: &str| crate::template::render_template_as_text(s, variables, step_results);
        Ok(match v {
            J::String(s) => J::String(text(s)?),
            J::Array(items) => J::Array(
                items
                    .iter()
                    .map(|i| walk(i, variables, step_results))
                    .collect::<Result<_>>()?,
            ),
            J::Object(map) => {
                let mut out = serde_json::Map::new();
                for (k, v) in map {
                    out.insert(text(k)?, walk(v, variables, step_results)?);
                }
                J::Object(out)
            }
            other => other.clone(),
        })
    }
    params.iter().map(|p| walk(p, variables, step_results)).collect()
}

/// Hand `value` to noetl-tools verbatim through its own template pass.
///
/// `PostgresTool` renders its whole config again (minijinja).  For a string
/// with `{{` / `{%` that pass is not a no-op even after
/// [`escape_template_markers`]: noetl-tools JSON-parses a rendered
/// marker-bearing string, so a JSON text param holding `{{` would reach the
/// database as a re-serialized object (keys reordered, whitespace changed).
/// Instead the value goes into the tool's context under a private name and the
/// config holds the single interpolation `{{ _noetl_pg_<name> }}`, which
/// noetl-tools evaluates as a typed expression: the exact string comes back.
fn pg_pass_through(ctx: &mut ToolsExecutionContext, name: &str, value: &str) -> serde_json::Value {
    let var = format!("_noetl_pg_{name}");
    ctx.variables
        .insert(var.clone(), serde_json::Value::String(value.to_string()));
    serde_json::Value::String(format!("{{{{ {var} }}}}"))
}

/// The noetl-tools config and context for a (template-rendered)
/// `Tool::Postgres`, reading the real process environment and local
/// credential store, then the root `keychain:` entry of the alias's name
/// ([`resolve_credential_alias`]).  See [`postgres_tool_config_with`].
pub fn postgres_tool_config(tool: &Tool, bridge: &BridgeContext<'_>) -> Result<(ToolConfig, ToolsExecutionContext)> {
    postgres_tool_config_with(tool, bridge, &|k| std::env::var(k).ok(), &|alias| {
        resolve_credential_alias(alias, bridge.keychain_auth)
    })
}

/// The noetl-tools config and context for a (template-rendered)
/// `Tool::Postgres`, with the `PG*` environment lookup (`env`) and the
/// credential resolver (`resolve`, alias -> raw value) injected.
///
/// The source is picked by [`postgres_connection_source`] (`connection_string:`
/// wins and the aliases are then ignored; an empty or invalid selected alias
/// is refused without echoing it), then the connection comes from
/// [`postgres_connection_string`].  `schema:` is checked by
/// [`postgres_check_schema`], `as_objects:` by [`postgres_as_objects`].
/// The config holds `query`, `params`, `connection_string`, `schema` and
/// `as_objects`; never `auth` / `credential` or the separate connection
/// fields.
///
/// Params: strings go through [`pg_pass_through`]; an object or array is
/// serialized to its JSON text first, exactly as the tool would bind it
/// (`value.to_string()`), and passed the same way; numbers, booleans and
/// `null` pass as they are (the tool binds `i64` / `f64` / `bool` / NULL).
pub fn postgres_tool_config_with(
    tool: &Tool,
    bridge: &BridgeContext<'_>,
    env: &dyn Fn(&str) -> Option<String>,
    resolve: &dyn Fn(&str) -> Result<String>,
) -> Result<(ToolConfig, ToolsExecutionContext)> {
    let Tool::Postgres {
        command,
        query,
        params,
        auth,
        credential,
        connection_string,
        host,
        port,
        database,
        user,
        password,
        schema,
        as_objects,
    } = tool
    else {
        anyhow::bail!("postgres_tool_config called with a non-postgres tool");
    };
    let sql = postgres_sql(command.as_deref(), query.as_deref())?;
    // Presence by key, values verbatim (never trimmed): as on the worker, an
    // explicit `password: ""` replaces a credential's password.
    let explicit = PgConnFields {
        host: host.clone(),
        port: match port {
            None | Some(serde_yaml::Value::Null) => None,
            Some(p) => Some(coerce_pg_port(&yaml_to_json(p), "`port`")?),
        },
        user: user.clone(),
        password: password.as_ref().map(|p| p.expose().to_string()),
        database: database.clone(),
        ..PgConnFields::default()
    };
    // Step-level secrets (already rendered): scrubbed from this run's output.
    if let Some(p) = &explicit.password {
        crate::secret_scrubber::register(p);
    }
    let as_objects = postgres_as_objects(as_objects.as_ref())?;
    if let Some(s) = schema {
        postgres_check_schema(s)?;
    }
    let connection_string = connection_string.as_ref().map(|s| s.expose());
    if let Some(dsn) = connection_string {
        crate::local_credentials::register_credential_value(dsn);
    }
    let source = postgres_connection_source(auth.as_deref(), credential.as_deref(), connection_string)?;
    let dsn = match source {
        PgConnSource::Credential { alias, .. } => {
            let raw = resolve(alias)?;
            postgres_connection_string(&explicit, None, Some((alias, raw.as_str())), env)?
        }
        PgConnSource::ConnectionString => postgres_connection_string(&explicit, connection_string, None, env)?,
        PgConnSource::FieldsAndEnv => postgres_connection_string(&explicit, None, None, env)?,
    };
    // The final connection string embeds the password (quoted / merged).
    if let Some(p) = pg_dsn_password(&dsn) {
        crate::secret_scrubber::register(&dsn);
        crate::secret_scrubber::register(&p);
    }

    let mut ctx = to_tools_context(bridge);
    let mut cfg = serde_json::Map::new();
    cfg.insert("query".into(), pg_pass_through(&mut ctx, "query", sql));
    cfg.insert(
        "connection_string".into(),
        pg_pass_through(&mut ctx, "connection_string", &dsn),
    );
    if let Some(s) = schema {
        cfg.insert("schema".into(), pg_pass_through(&mut ctx, "schema", s));
    }
    let params: Vec<serde_json::Value> = params
        .iter()
        .enumerate()
        .map(|(i, p)| match p {
            serde_json::Value::String(s) => pg_pass_through(&mut ctx, &format!("param_{i}"), s),
            serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
                pg_pass_through(&mut ctx, &format!("param_{i}"), &p.to_string())
            }
            other => other.clone(),
        })
        .collect();
    cfg.insert("params".into(), serde_json::Value::Array(params));
    cfg.insert("as_objects".into(), serde_json::Value::Bool(as_objects));
    Ok((
        ToolConfig {
            kind: "postgres".to_string(),
            config: serde_json::Value::Object(cfg),
            timeout: None,
            retry: None,
            auth: None,
        },
        ctx,
    ))
}

/// A sub-playbook's workload overrides: its `input:` (DSL v2) or, when that is
/// empty, its `args:` (DSL v1 legacy), each value rendered against the parent
/// context by the caller-supplied `render` closure (the CLI passes
/// `|t| self.render_template(t, context)`).
///
/// Used by the CLI's `Tool::Playbook` arm (which keeps owning the tree-walker
/// recursion per § H.10). The child merges the returned map over its own
/// `workload:` defaults into ONE effective workload and binds every key as
/// `k`, `workload.k` and `ctx.k` from it, so an override can never be visible
/// under one alias and the default under another (0.19.0; this replaces
/// `prepare_sub_playbook_vars`, which wrote only `workload.k` into a copy of
/// the parent's variables).
///
/// Scalars become strings, as rendered. A nested map or list is rendered as
/// YAML text and read back, so its fields stay addressable
/// (`{{ k.field }}`); if the rendered text is not YAML it stays a string.
pub fn sub_playbook_workload<F>(
    args: &HashMap<String, String>,
    input: &HashMap<String, serde_yaml::Value>,
    mut render: F,
) -> Result<serde_json::Map<String, serde_json::Value>>
where
    F: FnMut(&str) -> Result<String>,
{
    let mut out = serde_json::Map::new();
    if !input.is_empty() {
        for (key, value_yaml) in input {
            let value = match value_yaml {
                serde_yaml::Value::String(s) => serde_json::Value::String(render(s)?),
                serde_yaml::Value::Number(n) => serde_json::Value::String(render(&n.to_string())?),
                serde_yaml::Value::Bool(b) => serde_json::Value::String(render(&b.to_string())?),
                other => {
                    let text = render(serde_yaml::to_string(other)?.trim())?;
                    serde_yaml::from_str::<serde_json::Value>(&text).unwrap_or(serde_json::Value::String(text))
                }
            };
            out.insert(key.clone(), value);
        }
    } else {
        for (key, template) in args {
            out.insert(key.clone(), serde_json::Value::String(render(template)?));
        }
    }
    Ok(out)
}

/// Apply post-resolution `Tool::Auth` side-effects to the CLI's
/// execution context.
///
/// Returns the (key, value) pairs the caller should
/// `set_variable` on its `ExecutionContext` so subsequent steps
/// can reference `{{ auth.token }}` etc.  Wrapping this in a
/// helper means future call sites (the worker, integration tests)
/// don't have to re-derive which keys to set.
///
/// `project` is the **already-rendered** project string (the CLI
/// renders templates against its own context before calling this
/// helper), or `None` if the playbook didn't supply one.
///
/// Output order:
///  - `auth.project` (only if `project` is `Some` and non-empty)
///  - `auth.token`
///  - `auth.provider`
///
/// Matching the CLI's pre-PR-2c-8 ordering — `auth.project` set
/// first by the inline arm, then the token + provider after the
/// `resolve_auth_to_bearer` call.
pub fn auth_context_updates(provider: &str, token: &str, project: Option<&str>) -> Vec<(String, String)> {
    let mut updates: Vec<(String, String)> = Vec::with_capacity(3);
    if let Some(p) = project {
        if !p.is_empty() {
            updates.push(("auth.project".to_string(), p.to_string()));
        }
    }
    updates.push(("auth.token".to_string(), token.to_string()));
    updates.push(("auth.provider".to_string(), provider.to_string()));
    updates
}

/// Format the payload a `Tool::Sink` writes to its target.
///
/// Pure transformation lifted from the CLI's inline
/// `Tool::Sink` arm.  The CLI passes the last step's result
/// (already a JSON-serialized string in `ExecutionContext`) and
/// the playbook's declared `format:` field; the helper returns
/// the formatted string ready to write to file / DuckDB / GCS.
///
/// Format rules:
/// - [`SinkFormat::Json`]: pass-through.  Same as CLI's
///   pre-PR-2c-8 behaviour (the raw step-result string).
/// - [`SinkFormat::Yaml`]: parse the input as JSON, then dump as
///   YAML.  Falls back to pass-through if the input doesn't parse.
/// - [`SinkFormat::Csv`]: see [`json_to_csv`] for the rules.
pub fn format_sink_payload(format: &SinkFormat, raw: &str) -> Result<String> {
    match format {
        SinkFormat::Json => Ok(raw.to_string()),
        SinkFormat::Yaml => {
            if let Ok(json_val) = serde_json::from_str::<serde_json::Value>(raw) {
                Ok(serde_yaml::to_string(&json_val).unwrap_or_else(|_| raw.to_string()))
            } else {
                Ok(raw.to_string())
            }
        }
        SinkFormat::Csv => json_to_csv(raw),
    }
}

/// The rows of a table-shaped step result: a duckdb / postgres
/// `{"columns": [...], "rows": [...], "row_count": N}` object's `rows`
/// (noetl/cli#133); `None` for anything else.  Sinks write these rows, as
/// they wrote the rows array the duckdb step used to return.
pub fn table_rows(value: &serde_json::Value) -> Option<&Vec<serde_json::Value>> {
    let obj = value.as_object()?;
    if !obj.get("columns").is_some_and(serde_json::Value::is_array) {
        return None;
    }
    obj.get("rows")?.as_array()
}

/// Convert a JSON-array-of-objects string into CSV.
///
/// Pure helper lifted from the CLI's inline `json_to_csv`.  A table-shaped
/// result ([`table_rows`]) is its rows; one without rows is the header line
/// of its `columns`.  Returns the input unchanged if:
/// - it doesn't parse as JSON,
/// - it parses as a non-array value, or
/// - it's an empty array, or
/// - the first element isn't a JSON object.
///
/// Otherwise: emits a header row from the first object's keys
/// followed by one row per array element.  Values are converted
/// via `Display`; strings that contain `,` or `"` are
/// double-quoted with embedded `"` doubled — minimal RFC 4180
/// quoting, matching the CLI's pre-PR-2c-8 implementation.
pub fn json_to_csv(json_str: &str) -> Result<String> {
    let mut value: serde_json::Value =
        serde_json::from_str(json_str).unwrap_or(serde_json::Value::String(json_str.to_string()));
    if let Some(rows) = table_rows(&value).cloned() {
        if rows.is_empty() {
            let columns: Vec<String> = value["columns"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|c| c.as_str().map_or_else(|| c.to_string(), str::to_string))
                .collect();
            return Ok(columns.join(",") + "\n");
        }
        value = serde_json::Value::Array(rows);
    }

    match value {
        serde_json::Value::Array(arr) if !arr.is_empty() => {
            let headers: Vec<String> = if let Some(serde_json::Value::Object(obj)) = arr.first() {
                obj.keys().cloned().collect()
            } else {
                return Ok(json_str.to_string());
            };

            let mut csv = headers.join(",") + "\n";

            for item in &arr {
                if let serde_json::Value::Object(obj) = item {
                    let row: Vec<String> = headers
                        .iter()
                        .map(|h| {
                            obj.get(h)
                                .map(|v| match v {
                                    serde_json::Value::String(s) => {
                                        if s.contains(',') || s.contains('"') {
                                            format!("\"{}\"", s.replace('"', "\"\""))
                                        } else {
                                            s.clone()
                                        }
                                    }
                                    _ => v.to_string(),
                                })
                                .unwrap_or_default()
                        })
                        .collect();
                    csv.push_str(&row.join(","));
                    csv.push('\n');
                }
            }
            Ok(csv)
        }
        _ => Ok(json_str.to_string()),
    }
}

// ---------------------------------------------------------------------------
// GCS upload helper (R-3, noetl/ai-meta#31)
// ---------------------------------------------------------------------------

/// Upload `data` to `gs://<bucket>/<key>` using the `object_store` crate.
///
/// # Credential chain
///
/// Authentication defaults to the same Application Default Credentials
/// (ADC) / workload-identity chain that [`resolve_auth_to_bearer`] uses
/// via `gcp_auth`.  Concretely: `GoogleCloudStorageBuilder::from_env()`
/// reads (in priority order):
///
/// 1. `GOOGLE_SERVICE_ACCOUNT_KEY` env var (JSON service-account key
///    inline — useful for CI / test containers).
/// 2. `GOOGLE_SERVICE_ACCOUNT` env var (path to a JSON key file).
/// 3. The ambient Application Default Credentials
///    (`~/.config/gcloud/application_default_credentials.json` on dev
///    hosts; the GKE metadata server on cluster pods).
///
/// This matches GKE workload-identity on cluster and `gcloud auth
/// application-default login` on dev hosts — the same two paths the
/// former `gsutil cp` subprocess relied on.
///
/// # Error shape
///
/// Returns `anyhow::Error` with a human-readable message on failure
/// (instead of a gsutil exit-code string).  The CLI's `sink_to_gcs`
/// wrapper maps this through the usual `?` chain.
///
/// # Observability
///
/// Wraps the upload in a `gcs.upload` tracing span that carries
/// `bucket`, `key`, and `bytes` fields so the span is grep-able in
/// structured logs.  Upload duration is emitted as a debug-level event
/// (`gcs.upload.duration_ms`) so tooling can aggregate latency without
/// a Prometheus registry in the executor crate.  A future PR can
/// promote this to a proper histogram once the executor crate grows a
/// metrics registry.
///
/// # Pluggable store (testing)
///
/// The `store` parameter is `Arc<dyn ObjectStore>`.  Production callers
/// pass `None` (the default GCS store is built from env); integration
/// tests inject `Arc<object_store::memory::InMemory::new()>` to avoid
/// real GCS calls.  See `gcs_upload_with_store` for the inner
/// implementation that both paths share.
pub async fn gcs_upload(bucket: &str, key: &str, data: &str) -> Result<()> {
    use object_store::gcp::GoogleCloudStorageBuilder;

    let store = GoogleCloudStorageBuilder::from_env()
        .with_bucket_name(bucket)
        .build()
        .map_err(|e| anyhow::anyhow!("failed to build GCS store for bucket {:?}: {}", bucket, e))?;

    gcs_upload_with_store(Arc::new(store), key, data).await
}

/// Inner upload path shared by production and test callers.
///
/// Production: called by [`gcs_upload`] with a real
/// `GoogleCloudStorage` store.
/// Tests: called directly with `Arc<InMemory>` — no GCS dependency.
pub async fn gcs_upload_with_store(store: Arc<dyn ObjectStore>, key: &str, data: &str) -> Result<()> {
    let bytes = Bytes::from(data.to_string());
    let byte_len = bytes.len();
    let path = StorePath::from(key);

    let span = info_span!("gcs.upload", key = key, bytes = byte_len,);

    async move {
        let start = Instant::now();

        store
            .put(&path, PutPayload::from_bytes(bytes))
            .await
            .map_err(|e| anyhow::anyhow!("GCS upload failed for key {:?}: {}", key, e))?;

        let elapsed_ms = start.elapsed().as_millis();
        tracing::debug!(
            target: "noetl::gcs",
            duration_ms = elapsed_ms,
            key = key,
            bytes = byte_len,
            "gcs.upload complete"
        );

        Ok(())
    }
    .instrument(span)
    .await
}

fn target_to_value(target: &crate::playbook::SinkTarget) -> serde_json::Value {
    match target {
        crate::playbook::SinkTarget::File { path } => {
            serde_json::json!({"type": "file", "path": path})
        }
        crate::playbook::SinkTarget::DuckDb { db, table } => {
            serde_json::json!({"type": "duckdb", "db": db, "table": table})
        }
        crate::playbook::SinkTarget::Gcs { bucket, path } => {
            serde_json::json!({"type": "gcs", "bucket": bucket, "path": path})
        }
    }
}

/// Convert a [`ToolResult`] back into the bridge outcome shape the
/// CLI consumes.  Success results carry `data` (or `stdout` if no
/// `data` was populated) as the result string; failures bubble up
/// as `anyhow::Error` so the CLI's existing error-handling chain
/// continues to work.
pub fn from_tools_result(result: ToolResult) -> Result<BridgeOutcome> {
    match result.status {
        ToolStatus::Success => {
            let worker_result = Some(worker_tool_result(&result, result.data.clone()));
            let payload = result
                .data
                .map(|v| match v {
                    serde_json::Value::String(s) => s,
                    other => other.to_string(),
                })
                .or(result.stdout);
            Ok(BridgeOutcome {
                result: payload,
                worker_result,
            })
        }
        ToolStatus::Error => Err(anyhow::anyhow!(
            "tool execution failed: {}",
            result.error.unwrap_or_else(|| "unknown error".to_string())
        )),
        ToolStatus::Timeout => Err(anyhow::anyhow!(
            "tool execution timed out after {} ms",
            result.duration_ms.unwrap_or(0)
        )),
    }
}

// ---------------------------------------------------------------------------
// Single-render guard (noetl/ai-meta#477).
// ---------------------------------------------------------------------------

/// Make the noetl-tools render pass a no-op for a config the CLI has
/// already rendered.
///
/// Every bridged tool (shell / http / duckdb / rhai / provider) runs its
/// config through `TemplateEngine::render_value` (minijinja) inside
/// `execute`.  The CLI hands it config that `render_template` has
/// already expanded, so any `{{ … }}` still present is *data* — a
/// workload value, a prior step's output — and a second render would
/// evaluate it: as `""` against the flat context, or for real against
/// rhai's nested context (`{{ workload.secret }}` → the secret).
///
/// Each string that would be rendered (it holds `{{` or `{%`) is
/// rewritten so minijinja prints it back verbatim; strings without
/// markers are left alone, exactly as the tools leave them.  The tools
/// still JSON-parse a rendered marker-bearing string, as they did
/// before this guard.
fn escape_prerendered(mut config: ToolConfig) -> ToolConfig {
    escape_template_value(&mut config.config);
    config
}

fn escape_template_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(s) => {
            if s.contains("{{") || s.contains("{%") {
                *s = escape_template_markers(s);
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(escape_template_value),
        serde_json::Value::Object(map) => map.values_mut().for_each(escape_template_value),
        _ => {}
    }
}

/// Rewrite `s` as a minijinja template whose output is `s`.
///
/// Every `{`, and every `}` / `%` / `#` that would close a tag (`}}` / `%}` /
/// `#}`), becomes a one-character literal (`{{ '{' }}`). A `{` is escaped
/// whatever follows it: before an escaped character (`{` + `}}`, or a final
/// `{` + newline) it would join the inserted `{{` as `{{{`, which minijinja
/// reads as a map literal. One left-to-right pass, so the
/// inserted expressions are never rescanned. The closer has to be escaped
/// too: leaving it in place makes a value that is exactly `{{ … }}` look
/// like one interpolation whose source still contains `}}`. noetl-tools
/// 6.1.1 evaluates that shape with `compile_expression`, and minijinja
/// 2.24 panics (`empty lexer stack`) instead of returning an error.
///
/// A trailing newline becomes `{{ '\n' }}` because minijinja drops a
/// template's final newline.
fn escape_template_markers(s: &str) -> String {
    let (body, trailing_newline) = match s.strip_suffix('\n') {
        Some(body) => (body, true),
        None => (s, false),
    };
    let mut out = String::with_capacity(s.len() + 16);
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        let opens = c == '{';
        let closes = matches!(c, '}' | '%' | '#') && matches!(chars.peek(), Some('}'));
        if opens || closes {
            out.push_str("{{ '");
            out.push(c);
            out.push_str("' }}");
        } else {
            out.push(c);
        }
    }
    if trailing_newline {
        out.push_str("{{ '\\n' }}");
    }
    out
}

// ---------------------------------------------------------------------------
// Dispatch — per-tool-kind match scaffold.
// ---------------------------------------------------------------------------

/// Bridge dispatch entry point.  Each tool kind is replaced
/// incrementally in subsequent sub-PRs (PR-2c-3 onwards).
///
/// The function is async because every concrete `noetl-tools` tool
/// implementation is async (`Tool::execute` is `async`).  The CLI
/// adapts via `tokio::runtime::Handle::current().block_on(...)` if
/// the call site is sync — see PR-2c-3's wiring for the pattern.
pub async fn dispatch_via_registry(tool: &Tool, bridge: &BridgeContext<'_>) -> Result<BridgeOutcome> {
    dispatch_with_retry(tool, bridge, None).await
}

/// Run one noetl-tools tool through a one-entry [`ToolRegistry`], with
/// `retry` set as `ToolConfig.retry` (noetl/tools#127).
///
/// There is one retry engine. `ToolRegistry::execute` applies `retry` exactly
/// as it does for the worker, and the bridge never loops itself, so a
/// retryable failure is never retried twice. Calling the tool's own `execute`
/// directly, as the bridge used to, would bypass that engine.
async fn run_registered<T: ToolsRegistryTool + 'static>(
    tool: T,
    config: ToolConfig,
    retry: Option<&RetryConfig>,
    ctx: &ToolsExecutionContext,
) -> std::result::Result<ToolResult, ToolError> {
    let (registry, name) = single_tool_registry(tool);
    run_in_registry(&registry, name, config, retry, ctx).await
}

/// A registry holding just `tool`, and the name it is registered under.
fn single_tool_registry<T: ToolsRegistryTool + 'static>(tool: T) -> (ToolRegistry, &'static str) {
    let name = tool.name();
    let mut registry = ToolRegistry::new();
    registry.register(tool);
    (registry, name)
}

/// The process's `kind: http` registry for the current tokio runtime.
///
/// `HttpTool` holds a reqwest client whose pooled connections are driven by
/// tasks on the runtime that opened them, so the cache is keyed by runtime
/// id: each runtime gets its own tool, and a tool is never used from another
/// runtime.  (tokio documents ids as unique among running runtimes; today
/// they come from a process-wide counter and are never reused.)  The cache
/// holds at most
/// [`HTTP_TOOL_CACHE_MAX`] runtimes and starts over when full (dispatches
/// already holding a tool keep it).  Outside any runtime nothing is cached.
///
/// The tool carries no per-run state: `HttpTool` builds its client without a
/// cookie store, the bridge resolves auth itself and passes it as headers
/// (`auth: None` in the config, so the tool's own token cache is never used),
/// and every request has the client's 30 s timeout, as before.  Idle pooled connections are dropped
/// after [`HTTP_POOL_IDLE`], shorter than common server keep-alive timeouts,
/// so a step rarely writes to a connection the server is closing.
fn shared_http_registry() -> (Arc<ToolRegistry>, &'static str) {
    shared_http_registry_for(true)
}

/// [`shared_http_registry`] for a step's `follow_redirects`: `false` gets a
/// second shared tool, cached the same way, whose client does not follow
/// redirects ([`NoRedirectHttpTool`]), so the 3xx response is the result.
fn shared_http_registry_for(follow_redirects: bool) -> (Arc<ToolRegistry>, &'static str) {
    static CACHE: RegistryCache<bool> = RegistryCache::new();
    CACHE.get(follow_redirects, || {
        if follow_redirects {
            return single_tool_registry(shared_http_tool());
        }
        match http_client_builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
        {
            Ok(client) => single_tool_registry(NoRedirectHttpTool(HttpTool::with_client(client))),
            // Not wrapped: `HttpTool::new` honours `follow_redirects: false`
            // itself, so it must see the key.
            Err(_) => single_tool_registry(HttpTool::new()),
        }
    })
}

/// One-tool registries kept per tokio runtime and `variant` (see
/// [`shared_http_registry`] for why per runtime, and for the bound).
struct RegistryCache<V>(std::sync::OnceLock<std::sync::Mutex<RegistryMap<V>>>);

type RegistryMap<V> = HashMap<(tokio::runtime::Id, V), (Arc<ToolRegistry>, &'static str)>;

impl<V: Eq + std::hash::Hash> RegistryCache<V> {
    const fn new() -> Self {
        Self(std::sync::OnceLock::new())
    }

    fn get(
        &self,
        variant: V,
        build: impl FnOnce() -> (ToolRegistry, &'static str),
    ) -> (Arc<ToolRegistry>, &'static str) {
        let build = || {
            let (registry, name) = build();
            (Arc::new(registry), name)
        };
        let Some(runtime) = tokio::runtime::Handle::try_current().ok().map(|h| h.id()) else {
            return build();
        };
        let key = (runtime, variant);
        let mut cache = self
            .0
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((registry, name)) = cache.get(&key) {
            return (registry.clone(), name);
        }
        if cache.len() >= HTTP_TOOL_CACHE_MAX {
            cache.clear();
        }
        let (registry, name) = build();
        cache.insert(key, (registry.clone(), name));
        (registry, name)
    }
}

/// The process's `kind: object_store` registry for the current tokio runtime,
/// cached like [`shared_http_registry`].  The instance holds the HTTP client
/// (no redirects, idle connections dropped after [`HTTP_POOL_IDLE`]) and the
/// Google token cache, which is keyed by credential, so runs with different
/// tenants can share it.
fn shared_object_store_registry() -> (Arc<ToolRegistry>, &'static str) {
    static CACHE: RegistryCache<()> = RegistryCache::new();
    CACHE.get((), || {
        // `ObjectStoreClient` itself turns redirects off, and keeps them off.
        let client = object_store_tool::ObjectStoreClient::new(|b| b.pool_idle_timeout(HTTP_POOL_IDLE));
        single_tool_registry(match client {
            Ok(client) => ObjectStoreTool::with_client(client),
            // Built on first use instead, where the error is reported.
            Err(_) => ObjectStoreTool::new(),
        })
    })
}

/// Most entries a [`RegistryCache`] keeps.
const HTTP_TOOL_CACHE_MAX: usize = 64;
/// How long an idle pooled HTTP connection is kept (reqwest's default is
/// 90 s; uvicorn and Node close idle keep-alive connections after 5 s).
const HTTP_POOL_IDLE: std::time::Duration = std::time::Duration::from_secs(4);

/// The client settings of the shared http tools: the same 30 s timeout as
/// `HttpTool::new`, and [`HTTP_POOL_IDLE`].
fn http_client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .pool_idle_timeout(HTTP_POOL_IDLE)
}

/// The shared `HttpTool` for steps that follow redirects.
fn shared_http_tool() -> HttpTool {
    match http_client_builder().build() {
        Ok(client) => HttpTool::with_client(client),
        Err(_) => HttpTool::new(),
    }
}

/// The `kind: http` tool for `follow_redirects: false` steps.  The inner tool
/// must be built with a `reqwest::redirect::Policy::none()` client.
///
/// Since noetl-tools 6.7.0 a tool built with `HttpTool::with_client` refuses
/// `follow_redirects: false`, because it cannot inspect the injected client's
/// redirect policy; with the key unset it applies that policy as-is, so a
/// `Policy::none()` client returns the 3xx.  The policy is known here, so the
/// key is dropped on the way in.  (`HttpTool::new` honours the key, but its
/// clients do not have [`HTTP_POOL_IDLE`].)
struct NoRedirectHttpTool(HttpTool);

#[async_trait::async_trait]
impl ToolsRegistryTool for NoRedirectHttpTool {
    fn name(&self) -> &'static str {
        self.0.name()
    }

    async fn execute(
        &self,
        config: &ToolConfig,
        ctx: &ToolsExecutionContext,
    ) -> std::result::Result<ToolResult, ToolError> {
        let mut config = config.clone();
        if let Some(fields) = config.config.as_object_mut() {
            fields.remove("follow_redirects");
        }
        self.0.execute(&config, ctx).await
    }
}

/// See [`run_registered`].
async fn run_in_registry(
    registry: &ToolRegistry,
    name: &str,
    mut config: ToolConfig,
    retry: Option<&RetryConfig>,
    ctx: &ToolsExecutionContext,
) -> std::result::Result<ToolResult, ToolError> {
    config.retry = retry.cloned();
    let _profile = crate::profile::span(crate::profile::Phase::ToolIo);
    registry.execute(name, &config, ctx).await
}

/// [`dispatch_via_registry`] with the tool's own `retry:` block, parsed as
/// noetl-tools' [`RetryConfig`]. It is passed to noetl-tools as
/// `ToolConfig.retry` for every kind the bridge dispatches (shell, http,
/// duckdb, rhai, provider, mcp). For a shell `cmds:` list it applies to each
/// process.
pub async fn dispatch_with_retry(
    tool: &Tool,
    bridge: &BridgeContext<'_>,
    retry: Option<&RetryConfig>,
) -> Result<BridgeOutcome> {
    match tool {
        Tool::Rhai { .. } => {
            // PR-2c-3: first real tool replacement.  Builds a
            // RhaiTool from noetl-tools, dispatches against the
            // adapter-converted config + context, and converts the
            // result back through `from_tools_result`.
            //
            // Semantic note documented in the PR body: noetl-tools'
            // `timestamp()` returns the Unix epoch as a string
            // (e.g. "1716847425"), whereas the CLI's inline
            // implementation returned `chrono::Local::now()
            // .format("%H:%M:%S")` (e.g. "14:23:45").  Other
            // helpers (log, print, parse_json, contains, http_*,
            // get_gcp_token, sleep, sleep_ms) match.
            let rhai_tool = RhaiTool::new();
            let config = escape_prerendered(to_tools_config(tool));
            // rhai needs a nested variable shape so
            // `workload.region` is a Rhai field-access expression.
            let ctx = to_tools_context_for_rhai(bridge);
            let result = run_registered(rhai_tool, config, retry, &ctx)
                .await
                .map_err(|e| anyhow::anyhow!("rhai dispatch failed: {}", e))?;
            from_tools_result(result)
        }
        Tool::Shell {
            command,
            cmds,
            cwd,
            env,
            timeout_seconds,
            shell,
            capture,
        } => {
            // PR-2c-4: dispatch through noetl_tools::ShellTool.
            //
            // Processes per the noetl/tools#126 contract (see
            // [`shell_processes`]):
            // - `command:` or a `cmds:` string is ONE bash invocation;
            //   a multi-line value runs as one script.
            // - A `cmds:` list runs each element in its own bash
            //   invocation, in order.
            // - Bails on first non-zero exit (CLI's existing
            //   `anyhow::bail!("Command failed ...")`).
            // - Returns the last process's result as the step result:
            //   the tool's `data`, unreshaped, as the worker binds it at
            //   step level (noetl/cli#133):
            //     {"exit_code": i32, "stdout": String, "stderr": String}
            //   stdout / stderr exactly as captured (not trimmed), `""`
            //   with `capture: false`.
            //
            // Note vs CLI: noetl-tools' ShellTool collects stdout +
            // stderr and returns them in the ToolResult at the end
            // of execution.  The CLI's inline implementation
            // streamed output to the terminal line-by-line as the
            // command ran.  For long-running shell steps users no
            // longer see real-time output.  Documented in the PR
            // body and on the executor-crate-architecture wiki
            // page's semantic-divergence table.
            let commands = shell_processes(command.as_deref(), cmds)?;
            // `cwd` / `env` / `timeout_seconds` / `shell` / `capture` apply
            // to each process (the runner rendered them and resolved a
            // relative `cwd`).
            let opts = ShellOptions {
                cwd: cwd.clone(),
                env: shell_env(env)?,
                timeout_seconds: tool_option("shell", option_timeout_seconds(timeout_seconds.as_ref()))?,
                shell: shell.clone().filter(|s| !s.trim().is_empty()),
                capture: tool_option("shell", option_bool(capture.as_ref(), "capture"))?,
            };

            let (registry, name) = single_tool_registry(ShellTool::new());
            let ctx = to_tools_context(bridge);
            let mut last_outcome = BridgeOutcome::empty();
            for command in commands {
                let config = escape_prerendered(shell_command_config(&command, &opts));
                // With a timeout (unix), the process runs in its own process
                // group so the timeout kills its descendants too.
                let group = process_group_shell_registry(&command, &opts);
                let result = run_in_registry(group.as_ref().unwrap_or(&registry), name, config, retry, &ctx)
                    .await
                    .map_err(|e| anyhow::anyhow!("shell dispatch failed: {}", e))?;

                last_outcome = shell_step_result(result)?;
            }
            Ok(last_outcome)
        }
        Tool::Python {
            code,
            script,
            args,
            python,
            env,
            timeout_seconds,
            cwd,
        } => {
            // The worker's semantics (noetl-tools 6.4.0 `PythonTool`): the
            // code (inline, or loaded by the tool's own `file` / `gcs` /
            // `http` loaders) runs in the same wrapper with the same stdin
            // context, environment and result; the process runs in its own
            // process group so a timeout kills what it started
            // ([`run_python_process`]).  The runner rendered every field and
            // resolved a relative `cwd` / `file` path.
            //
            // A source that does not classify fails now; loading an external
            // source happens inside each attempt ([`LocalPythonTool`]), so
            // `retry:` covers a transient fetch failure like on the worker.
            python_source_kind(code.as_deref(), script.as_ref())?;
            let script = script.as_ref().map(python_script_typed).transpose()?;
            let opts = PythonOptions {
                args: args.clone(),
                env: python_env(env)?,
                python: python_interpreter(python.as_deref())?,
                cwd: cwd.clone(),
                timeout_seconds: tool_option("python", option_timeout_seconds(timeout_seconds.as_ref()))?,
            };
            let config = ToolConfig {
                kind: "python".to_string(),
                config: serde_json::json!({}),
                timeout: None,
                retry: None,
                auth: None,
            };
            let ctx = to_tools_context(bridge);
            let tool = LocalPythonTool {
                code: code.clone(),
                script,
                opts,
            };
            let result = run_registered(tool, config, retry, &ctx)
                .await
                .map_err(|e| anyhow::anyhow!("python dispatch failed: {}", e))?;
            python_step_result(result)
        }
        Tool::Http {
            method,
            url,
            headers,
            params,
            body,
            json,
            form,
            auth,
            ..
        } => {
            // PR-2c-5: dispatch through noetl_tools::HttpTool.
            //
            // - Auth resolution via GCP ADC (gcp / google / adc), bearer /
            //   api_key / basic / bare credential aliases.
            // - Step result (noetl/cli#133, see `http_step_result`): the
            //   worker's `{status_code, headers, data, body}` plus the local
            //   `status` alias; headers always present and redacted.  A
            //   non-2xx response fails the step like the worker
            //   (noetl-tools' `ToolStatus::Error`).  `expose_response_headers`
            //   is a deprecated no-op.
            //
            // Semantic divergences (documented on the executor-crate-
            // architecture wiki page):
            // - HTTP transport: curl subprocess → reqwest direct.
            // - GCP token: `gcloud auth print-access-token` shellout
            //   → `gcp_auth` crate (workload-identity aware on GKE).
            // - Body bytes: CLI sent the body string verbatim via
            //   `curl -d`.  noetl-tools serializes the body as JSON
            //   when the string parses as JSON (adding Content-Type:
            //   application/json automatically), otherwise sends it
            //   verbatim.  See `http_body_value`.
            http_check_body_fields(body.is_some(), json.is_some(), form.is_some())?;
            let opts = HttpOptions::of(tool)?;
            let auth_header = match auth {
                Some(auth_cfg) => Some(resolve_http_auth_header_in(auth_cfg, bridge.keychain_auth).await?),
                None => None,
            };
            let mut config = http_tool_config(method, url, headers, params, body.as_ref(), auth_header);
            apply_http_options(&mut config.config, &opts);
            let config = escape_prerendered(config);
            let ctx = to_tools_context(bridge);
            // One HttpTool (one reqwest client and connection pool) per
            // tokio runtime, not one per step: building it costs about 1 ms,
            // and a fresh client cannot reuse a kept-alive connection.  A
            // `follow_redirects: false` step uses a second one whose client
            // does not follow redirects (`NoRedirectHttpTool`).
            let (registry, name) = shared_http_registry_for(opts.follow_redirects);
            let result = run_in_registry(&registry, name, config, retry, &ctx)
                .await
                .map_err(|e| anyhow::anyhow!("http dispatch failed: {}", e))?;
            http_step_result(result)
        }
        Tool::DuckDb {
            db,
            command,
            query,
            params,
        } => {
            // PR-2c-6: dispatch through noetl_tools::DuckdbTool.
            //
            // CLI semantics preserved:
            // - The CLI's call site already resolved playbook-
            //   relative paths (`resolve_duckdb_path`) and ran
            //   `mkdir -p` on the parent directory before invoking
            //   the bridge, so `db` here is an absolute path
            //   string ready to hand to DuckDB.
            // - Result shape = the tool's `data`, unreshaped, as the
            //   worker binds it at step level (noetl/cli#133, like
            //   postgres):
            //     SELECT / WITH: {"columns": [..], "rows": [{..}], "row_count": N}
            //     otherwise:     {"affected_rows": N}
            // - A missing, doubled or blank `command:` / `query:` is an
            //   error (`duckdb_sql`), never a successful no-op.
            // - Params are bound as the JSON values they are (numbers,
            //   booleans, null, strings) at `?` placeholders.
            let query = duckdb_sql(command.as_deref(), query.as_deref())?;
            let config = escape_prerendered(duckdb_tool_config(db, query, params));
            let ctx = to_tools_context(bridge);
            let result = run_registered(DuckdbTool::new(), config, retry, &ctx)
                .await
                .map_err(|e| anyhow::anyhow!("duckdb dispatch failed: {}", e))?;
            from_tools_result(result)
        }
        Tool::Postgres { .. } => {
            // noetl/cli#145: noetl-tools' PostgresTool, the code the worker
            // runs for `kind: postgres`.  The CLI owns only the connection
            // (credential alias / explicit fields / PG* env → one quoted
            // key=value `connection_string`, see `postgres_tool_config`).
            // The tool owns everything else: param binding, multi-statement
            // `command:` (leading statements via `batch_execute`, only when
            // `params` is empty), deciding rows vs. a count and the result.
            //
            // Result shape = the tool's `data`, unreshaped, as the worker
            // binds it at step level (noetl-tools 6.2.2: the statement's row
            // description decides, not its text):
            //   returns rows:  {"columns": [..], "rows": [{..}], "row_count": N}
            //                  (+ "affected_rows" for INSERT/UPDATE/DELETE … RETURNING)
            //   otherwise:     {"affected_rows": N}
            // A failure is the tool's `Database` error, which carries the
            // server's `severity: message (SQLSTATE code)` (+ DETAIL / HINT).
            //
            // The tool is a clone of the process-wide one
            // (`postgres_pools`), so pools are reused across steps (and,
            // under `noetl serve`, across runs); noetl-tools keys them by a
            // hash of the resolved parameters, password and TLS included.
            let (config, ctx) = postgres_tool_config(tool, bridge)?;
            let result = run_registered(crate::postgres_pools::shared().tool(), config, retry, &ctx)
                .await
                .map_err(|e| anyhow::anyhow!("postgres dispatch failed: {}", e))?;
            from_tools_result(result)
        }
        Tool::Playbook { .. } => {
            // PR-2c-7: encodes the § H.10 architectural finding.
            //
            // `Tool::Playbook` is the recursion case of the CLI's
            // tree walker — it loads a sub-playbook YAML and
            // dispatches it through the same `PlaybookRunner` the
            // top-level invocation uses.  `PlaybookRunner` lives in
            // the CLI binary, not in `noetl-executor` or
            // `noetl-tools`, so routing this tool through the
            // bridge would require either:
            //   - dragging the tree walker into `noetl-executor`,
            //     re-opening the § H.10 question that re-scoped
            //     the crate to a utilities-and-types crate; or
            //   - adding a callback trait to `noetl-tools` that
            //     delegates back to the CLI binary, an
            //     infrastructure layer nothing else in the
            //     registry uses.
            //
            // The architecturally honest answer is that this tool
            // kind is NOT bridgeable.  The CLI's `Tool::Playbook`
            // arm stays inline by design.  Bailing loudly here
            // ensures any future code that tries to dispatch
            // `Tool::Playbook` through the bridge gets an
            // immediate, descriptive error instead of a silent
            // empty outcome.
            //
            // Sub-playbook variable preparation (the input + args
            // merging logic the CLI's call site performs before
            // recursing) DOES move into the executor as
            // [`sub_playbook_workload`] — that part is reusable
            // and testable independent of the tree walker.
            anyhow::bail!(
                "Tool::Playbook is not bridgeable: sub-playbook \
                 execution stays in the CLI's tree walker per \
                 § H.10 of the Rust migration roadmap. Use \
                 `PlaybookRunner::new(path).run()` directly from \
                 the CLI."
            );
        }
        Tool::Auth { .. } => {
            // PR-2c-8: `Tool::Auth` does not dispatch through the
            // registry.  Token resolution lives in
            // [`resolve_auth_to_bearer`] (added in PR-2c-5);
            // applying the resulting token to the CLI's
            // `ExecutionContext` lives in [`auth_context_updates`]
            // (added in PR-2c-8).  Both are sync helpers the CLI
            // calls directly without going through dispatch.  The
            // arm bails so any future code path that tries to
            // route a `Tool::Auth` through the registry gets a
            // clear, descriptive error instead of silently
            // returning an empty outcome.
            anyhow::bail!(
                "Tool::Auth is not bridge-dispatched: use \
                 `resolve_auth_to_bearer` for token resolution and \
                 `auth_context_updates` for applying the token to \
                 the caller's execution context. See § H.10 of the \
                 Rust migration roadmap."
            );
        }
        Tool::Sink { .. } => {
            // PR-2c-8: `Tool::Sink` does not dispatch through the
            // registry either.  noetl-tools' `TransferTool` is
            // database-to-database only (snowflake / postgres /
            // duckdb / http source → snowflake / postgres /
            // duckdb target); it has no file / GCS / object-store
            // target.  The CLI's three sink targets (File,
            // DuckDb, Gcs) each stay inline:
            //
            // - **File**: `fs::write` is a one-liner; the format
            //   conversion (json / yaml / csv) DID extract into
            //   [`format_sink_payload`] so it's reusable and
            //   testable.
            // - **DuckDb**: complex `INSERT INTO ... SELECT FROM
            //   read_json_auto(...)` with a single-object fallback;
            //   no `noetl-tools` equivalent.  Stays inline by
            //   design (§ H.10-style finding).
            // - **Gcs**: gsutil shellout.  A follow-up sub-PR
            //   (tracked separately) will migrate this to the
            //   `object_store` crate per § H.4 of Appendix H.
            //
            // The arm bails so misuse is loud.
            anyhow::bail!(
                "Tool::Sink is not bridge-dispatched: noetl-tools \
                 has no file / GCS / object-store target. Use \
                 `format_sink_payload` for format conversion; the \
                 CLI's sink targets (file / duckdb / gcs) stay \
                 inline per § H.10. GCS migration to `object_store` \
                 is tracked as a separate follow-up."
            );
        }
        Tool::Provider { auth, .. } => {
            // Dispatch through noetl-tools' ProviderTool — the SAME tool the
            // distributed worker runs.  Local mode therefore executes the cloud
            // provider action grammar, plan/apply, and LRO polling identically;
            // there is no CLI-side reimplementation.
            //
            // Dry-run (the default, and the credential-free plan path) needs no
            // auth.  For an apply-mode call the provider's `auth:` block is
            // mapped into the noetl-tools AuthConfig here; the ProviderTool
            // refuses an apply with no auth (no ambient ADC fallback).
            let mut config = escape_prerendered(to_tools_config(tool));
            config.auth = match auth {
                Some(a) => Some(provider_auth_to_tools(a)?),
                None => None,
            };
            let ctx = to_tools_context(bridge);
            // Register the inline token / password (and a basic pair built
            // from them).  Nothing else to register: provider `credential:`
            // aliases are NOT resolved from the local store (the tool context's
            // secrets are empty locally, see README "Provider tools do not use
            // the local store at all"), so a credential-backed provider auth
            // fails inside the tool before any secret value exists.
            if let Some(a) = config.auth.as_ref() {
                register_tools_auth(a, None);
            }
            let result = run_registered(ProviderTool::new(), config, retry, &ctx)
                .await
                .map_err(|e| anyhow::anyhow!("provider dispatch failed: {}", e))?;
            from_tools_result(result)
        }
        Tool::Mcp { .. } => {
            // Same noetl-tools McpTool as the worker: one implementation of
            // the MCP client, so a `kind: mcp` step behaves the same locally
            // and on the cluster.  `auth:` resolves from the local
            // credential store (env var, then the 0600 file).
            let (config, ctx) = mcp_tool_config(tool, bridge)?;
            let result = run_registered(McpTool::new(), escape_prerendered(config), retry, &ctx)
                .await
                .map_err(|e| anyhow::anyhow!("mcp dispatch failed: {}", e))?;
            from_tools_result(result)
        }
        Tool::Agent { .. } => {
            // The agent loop runs tools between model turns, and in the CLI
            // those tools are sub-playbooks — so the runner drives the loop
            // itself via `start_agent_session`.  Routing an agent step here
            // would answer its tool calls with nothing; fail loudly instead.
            anyhow::bail!("agent steps are driven by the runner via start_agent_session")
        }
        Tool::Subscription { .. } => {
            // Same noetl-tools SubscriptionTool as the worker. `auth:`
            // resolves from the local credential store (env var, then the
            // 0600 file; the value is registered with the scrubber).
            let (config, ctx) = subscription_tool_config(tool, bridge)?;
            let result = run_registered(SubscriptionTool::new(), escape_prerendered(config), retry, &ctx)
                .await
                .map_err(|e| anyhow::anyhow!("subscription dispatch failed: {}", e))?;
            from_tools_result(result)
        }
        Tool::Noop { message, result } => from_tools_result(ToolResult::success(noop_result(
            message.as_deref(),
            result.as_ref().map(yaml_to_json),
        ))),
        Tool::ObjectStore { .. } => {
            // No playbook directory here: a relative path in a credential
            // document stays relative to the process.
            let call = ObjectStoreCall::resolve(tool, bridge, &|path| Ok(path.to_string()))?;
            dispatch_object_store(call, retry).await
        }
        Tool::Wasm { .. } => {
            anyhow::bail!("kind: wasm runs in the noetl CLI's runner (noetl-wasm-host), not through the tools bridge");
        }
        Tool::Unsupported => {
            anyhow::bail!("unsupported tool kind");
        }
    }
}

/// The result of a `kind: noop` step from its rendered `message` / `result`,
/// as the worker's `NoopTool` builds it: the explicit `result` (a `null` one
/// counts as unset), else `{status: "ok", message: <message or "noop">}`.
pub fn noop_result(message: Option<&str>, result: Option<serde_json::Value>) -> serde_json::Value {
    match result {
        Some(v) if !v.is_null() => v,
        _ => serde_json::json!({"status": "ok", "message": message.unwrap_or("noop")}),
    }
}

/// Environment variable that backs keychain alias `alias` in the CLI local
/// runtime: `NOETL_CREDENTIAL_` + the alias upper-cased, with every
/// non-alphanumeric character replaced by `_` (`anthropic` →
/// `NOETL_CREDENTIAL_ANTHROPIC`, `gmail-work` → `NOETL_CREDENTIAL_GMAIL_WORK`).
///
/// The playbook still names the alias explicitly; this is only where local
/// mode looks it up, because local mode has no server-side keychain.
pub fn local_credential_env_var(alias: &str) -> String {
    crate::local_credentials::env_var(alias)
}

/// Start a noetl-tools [`AgentSession`] for a (template-rendered)
/// `Tool::Agent` step in the CLI local runtime.
///
/// The step's `auth:` block is required.  Its `credential:` alias resolves
/// from [`local_credential_env_var`]; an alias with no value set is an error
/// naming the variable to set — there is no other fallback.
pub async fn start_agent_session(tool: &Tool, bridge: &BridgeContext<'_>) -> Result<AgentSession> {
    let auth = match tool {
        Tool::Agent { auth, .. } => auth.as_ref(),
        _ => anyhow::bail!("start_agent_session called with a non-agent tool"),
    };
    // Whether `auth:` is required depends on the framework (`claude` needs it,
    // `claude-code` refuses it); the noetl-tools AgentSession enforces that.
    let auth = auth.map(|a| yaml_auth_to_tools(a, "agent")).transpose()?;

    let mut ctx = to_tools_context(bridge);
    if let Some(a) = auth.as_ref() {
        let value = match a.credential.as_deref() {
            // Env var first, then the 600 file; blank values count as unset.
            Some(alias) => Some((alias, crate::local_credentials::resolve(alias)?)),
            None => None,
        };
        register_tools_auth(a, value.as_ref().map(|(_, v)| v.as_str()));
        if let Some((alias, value)) = value {
            ctx.set_secret(alias, value);
        }
    }

    let mut config = to_tools_config(tool);
    // The tool sources (`mcp_servers:`, `agents:`, `remote:`) each carry their
    // own `auth:` block; resolve every alias they name from the same local
    // store, so the session finds them in its context.
    for alias in source_credential_aliases(&config.config) {
        let value = crate::local_credentials::resolve(&alias)?;
        ctx.set_secret(&alias, value);
    }
    register_source_auth(&config.config, &ctx);
    config.auth = auth;
    AgentSession::start(&config, &ctx)
        .await
        .map_err(|e| anyhow::anyhow!("agent start failed: {}", e))
}

/// Every `auth.credential` alias named by an agent's tool sources.
fn source_credential_aliases(cfg: &serde_json::Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |v: &serde_json::Value| {
        if let Some(a) = v.pointer("/auth/credential").and_then(|c| c.as_str()) {
            if !out.iter().any(|x| x == a) {
                out.push(a.to_string());
            }
        }
    };
    for key in ["mcp_servers", "agents"] {
        for entry in cfg.get(key).and_then(|v| v.as_array()).into_iter().flatten() {
            push(entry);
        }
    }
    if let Some(r) = cfg.get("remote") {
        push(r);
    }
    out
}

/// The `kind:` of the object-store tool (noetl-tools does not export it).
const OBJECT_STORE_KIND: &str = "object_store";

/// The process environment, as [`ObjectStoreTool`] reads it by default.
fn process_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// The noetl-tools config for a (template-rendered) `Tool::ObjectStore`,
/// escaped so the tool's own render reproduces every value
/// ([`escape_prerendered`]).  `auth` stays inside the config, where the tool
/// reads it; `ToolConfig.auth` is never set.
pub fn object_store_tool_config(tool: &Tool) -> Result<ToolConfig> {
    match tool {
        Tool::ObjectStore { .. } => Ok(escape_prerendered(to_tools_config(tool))),
        _ => anyhow::bail!("object_store_tool_config called with a non-object_store tool"),
    }
}

/// The alias a rendered object_store tool needs resolved: `None` for literal
/// or ambient credentials, when `STORAGE_EMULATOR_HOST` applies, and for a
/// config the tool refuses.
fn object_store_alias(tool: &Tool, env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let config = object_store_tool_config(tool).ok()?;
    object_store_tool::credential_alias(&config, &ToolsExecutionContext::default(), env)
        .ok()
        .flatten()
}

/// A `kind: object_store` call with its credential resolved, ready to be
/// checked ([`Self::plan`]) and run ([`dispatch_object_store`]).  Both see
/// the same config and credential, which is looked up once.
pub struct ObjectStoreCall {
    config: ToolConfig,
    ctx: ToolsExecutionContext,
}

impl ObjectStoreCall {
    /// Build the call for a (template-rendered) tool.  An alias is resolved
    /// through [`resolve_credential_alias`]; literal maps and emulator mode
    /// look nothing up.  Every secret is registered with the run's scrubber.
    ///
    /// `local_file` resolves the `service_account_file` a credential document
    /// names, the way the caller resolved the tool's own local files, so
    /// [`Self::plan`] and the dispatch see the same path.
    pub fn resolve(
        tool: &Tool,
        bridge: &BridgeContext<'_>,
        local_file: &dyn Fn(&str) -> Result<String>,
    ) -> Result<Self> {
        Self::resolve_with(tool, bridge, local_file, &process_env)
    }

    fn resolve_with(
        tool: &Tool,
        bridge: &BridgeContext<'_>,
        local_file: &dyn Fn(&str) -> Result<String>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self> {
        if let Tool::ObjectStore { auth, fields, .. } = tool {
            register_object_store_secrets(auth.as_ref().map(|a| a.expose()), &fields.0, env);
        }
        let config = object_store_tool_config(tool)?;
        let mut ctx = to_tools_context(bridge);
        if let Some(alias) = object_store_tool::credential_alias(&config, &ctx, env)? {
            let known = crate::local_credentials::is_set(&alias)
                || bridge
                    .keychain_auth
                    .and_then(|m| m.get(&alias))
                    .is_some_and(|v| !v.trim().is_empty());
            if !known {
                // Not echoed: a token pasted (or rendered) as `auth:` text
                // reads as an alias.
                anyhow::bail!(
                    "object_store: 'auth' names a credential that is neither in the local credential store nor a \
                     root `keychain:` entry (its name is not echoed). Store it with `noetl credential set <alias>`, \
                     set NOETL_CREDENTIAL_<ALIAS>, or add a `keychain:` entry; to pass a token directly use \
                     `auth: {{token: ...}}`"
                );
            }
            let secret = resolve_credential_alias(&alias, bridge.keychain_auth)?;
            ctx.set_secret(&alias, resolve_document_file(secret, local_file)?);
        }
        Ok(Self { config, ctx })
    }

    /// The host and local files the call would use, without any I/O.
    pub fn plan(&self) -> Result<object_store_tool::Plan> {
        Ok(object_store_tool::plan(&self.config, &self.ctx, &process_env)?)
    }
}

/// `document` with its `service_account_file` resolved by `local_file`.  The
/// key is read where noetl-tools reads it: in the JSON object, or in the
/// `data` object of a `{type, data}` envelope.  Any other document, and a
/// blank or non-string path (which the tool refuses), is returned unchanged.
fn resolve_document_file(document: String, local_file: &dyn Fn(&str) -> Result<String>) -> Result<String> {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(document.trim()) else {
        return Ok(document);
    };
    let fields = match value.get("data") {
        Some(_) => value.get_mut("data"),
        None => Some(&mut value),
    };
    let Some(serde_json::Value::String(file)) = fields.and_then(|f| f.get_mut("service_account_file")) else {
        return Ok(document);
    };
    if file.trim().is_empty() {
        return Ok(document);
    }
    *file = local_file(file)?;
    Ok(value.to_string())
}

/// Register the credentials an object_store tool holds itself: the literal
/// `auth:` map's secrets, and for S3 the ambient environment keys.
fn register_object_store_secrets(
    auth: Option<&serde_json::Value>,
    fields: &serde_json::Map<String, serde_json::Value>,
    env: &dyn Fn(&str) -> Option<String>,
) {
    if let Some(serde_json::Value::Object(map)) = auth {
        for (key, value) in map {
            match (key.as_str(), value) {
                (
                    "token"
                    | "access_token"
                    | "secret_access_key"
                    | "aws_secret_access_key"
                    | "session_token"
                    | "aws_session_token"
                    | "service_account_json"
                    | "private_key",
                    serde_json::Value::String(s),
                ) => crate::local_credentials::register_credential_value(s),
                ("service_account_json", json) => {
                    crate::local_credentials::register_credential_value(&json.to_string());
                }
                _ => {}
            }
        }
    }
    if fields.get("provider").and_then(|p| p.as_str()) == Some("s3") {
        for name in ["AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN"] {
            if let Some(value) = env(name) {
                crate::secret_scrubber::register(&value);
            }
        }
    }
}

/// Run a resolved object_store call through the shared per-runtime tool, with
/// the tool's own `retry:` block (the tool marks a write that may have
/// reached the server as never retryable).
pub async fn dispatch_object_store(call: ObjectStoreCall, retry: Option<&RetryConfig>) -> Result<BridgeOutcome> {
    let (registry, name) = shared_object_store_registry();
    let result = run_in_registry(&registry, name, call.config, retry, &call.ctx)
        .await
        .map_err(|e| anyhow::anyhow!("object_store dispatch failed: {}", e))?;
    from_tools_result(result)
}

/// The noetl-tools config and context for a (template-rendered)
/// `Tool::Subscription`: the `auth` alias resolved from the local credential
/// store, else the root `keychain:` entry of its name
/// ([`resolve_credential_alias`]), into the context (an alias with no value is
/// an error naming the variable to set); `password` / `token` naming a stored secret resolved
/// too (the worker's lookup), else registered as written; a password in
/// `url` / `endpoint` / `brokers` registered with the scrubber.
pub fn subscription_tool_config(
    tool: &Tool,
    bridge: &BridgeContext<'_>,
) -> Result<(ToolConfig, ToolsExecutionContext)> {
    let (auth, password, token, url, endpoint, brokers) = match tool {
        Tool::Subscription {
            auth,
            password,
            token,
            url,
            endpoint,
            brokers,
            ..
        } => (auth, password, token, url, endpoint, brokers),
        _ => anyhow::bail!("subscription_tool_config called with a non-subscription tool"),
    };
    let mut ctx = to_tools_context(bridge);
    // As on the worker, `password` / `token` may name a secret: one found
    // in the local credential store is used (and registered by `resolve`);
    // otherwise the value is used as written, and registered here.
    for inline in [password, token].into_iter().flatten() {
        let v = inline.expose();
        let named = crate::local_credentials::validate_alias(v.trim())
            .ok()
            .and_then(|()| crate::local_credentials::resolve(v.trim()).ok());
        match named {
            Some(secret) => ctx.set_secret(v, secret),
            None => crate::secret_scrubber::register(v),
        }
    }
    // A password in a connection URL (`nats://user:pass@host`) is echoed by
    // connect errors: register it like a DSN's.
    for conn in [url, endpoint].into_iter().flatten() {
        crate::local_credentials::register_credential_value(conn);
    }
    match brokers.as_ref().map(yaml_to_json) {
        Some(serde_json::Value::String(s)) => crate::local_credentials::register_credential_value(&s),
        Some(serde_json::Value::Array(a)) => a
            .iter()
            .filter_map(|b| b.as_str())
            .for_each(crate::local_credentials::register_credential_value),
        _ => {}
    }
    if let Some(alias) = auth.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
        ctx.set_secret(alias, resolve_credential_alias(alias, bridge.keychain_auth)?);
    }
    Ok((to_tools_config(tool), ctx))
}

/// The noetl-tools config and context for a (template-rendered) `Tool::Mcp`.
///
/// `auth:` accepts a bare alias (sent as a bearer token) or an `auth:` block;
/// the alias resolves from the local credential store, then the root
/// `keychain:` entry of its name ([`resolve_credential_alias`]), and an alias
/// with no value is an error naming the variable to set.
pub fn mcp_tool_config(tool: &Tool, bridge: &BridgeContext<'_>) -> Result<(ToolConfig, ToolsExecutionContext)> {
    let auth = match tool {
        Tool::Mcp { auth, .. } => auth.as_ref(),
        _ => anyhow::bail!("mcp_tool_config called with a non-mcp tool"),
    };
    let auth = match auth {
        None => None,
        Some(serde_yaml::Value::String(alias)) if alias.trim().is_empty() => None,
        Some(serde_yaml::Value::String(alias)) => Some(ToolsAuthConfig {
            auth_type: noetl_tools::registry::AuthType::Bearer,
            credential: Some(alias.trim().to_string()),
            token: None,
            username: None,
            password: None,
            header: None,
            scopes: None,
        }),
        Some(block) => Some(yaml_auth_to_tools(block, "mcp")?),
    };
    let mut ctx = to_tools_context(bridge);
    if let Some(a) = auth.as_ref() {
        let value = match a.credential.as_deref() {
            Some(alias) => Some((alias, resolve_credential_alias(alias, bridge.keychain_auth)?)),
            None => None,
        };
        register_tools_auth(a, value.as_ref().map(|(_, v)| v.as_str()));
        if let Some((alias, value)) = value {
            ctx.set_secret(alias, value);
        }
    }
    let mut config = to_tools_config(tool);
    config.auth = auth;
    Ok((config, ctx))
}

/// Register the secrets of a noetl-tools `auth:` block with the run's
/// [`crate::secret_scrubber`]: an inline `token` / `password`, and for
/// `type: basic` the base64 `user:password` pair noetl-tools puts in the
/// `Basic` header (the password is the resolved credential when one is named,
/// as in noetl-tools' resolver).  `secret` is the resolved credential value.
fn register_tools_auth(auth: &ToolsAuthConfig, secret: Option<&str>) {
    for inline in [auth.token.as_deref(), auth.password.as_deref()].into_iter().flatten() {
        crate::secret_scrubber::register(inline);
    }
    if auth.auth_type == noetl_tools::registry::AuthType::Basic {
        if let (Some(user), Some(password)) = (auth.username.as_deref(), secret.or(auth.password.as_deref())) {
            crate::secret_scrubber::register_basic_auth(user, password);
        }
    }
}

/// [`register_tools_auth`] for every `auth:` block of an agent's tool sources
/// (`mcp_servers:`, `agents:`, `remote:`), with their credentials already
/// resolved into `ctx`.
fn register_source_auth(cfg: &serde_json::Value, ctx: &ToolsExecutionContext) {
    let mut blocks: Vec<&serde_json::Value> = Vec::new();
    for key in ["mcp_servers", "agents"] {
        blocks.extend(cfg.get(key).and_then(|v| v.as_array()).into_iter().flatten());
    }
    blocks.extend(cfg.get("remote"));
    for auth in blocks.into_iter().filter_map(|b| b.get("auth")) {
        if let Ok(a) = serde_json::from_value::<ToolsAuthConfig>(auth.clone()) {
            let secret = a.credential.as_deref().and_then(|c| ctx.get_secret(c));
            register_tools_auth(&a, secret);
        }
    }
}

/// Convert a `serde_yaml::Value` to a `serde_json::Value` for the noetl-tools
/// config body.  Provider config sub-blocks (`input`, `poll`, `dry_run`) arrive
/// as YAML values from the CLI playbook parse; the tool consumes JSON.
fn yaml_to_json(v: &serde_yaml::Value) -> serde_json::Value {
    serde_json::to_value(v).unwrap_or(serde_json::Value::Null)
}

/// Map a provider `auth:` block (raw YAML) into the noetl-tools `AuthConfig`.
///
/// The provider auth shape (`type: gcp_adc`, `credential:`, `scopes:`) maps
/// directly onto the noetl-tools `AuthConfig` serde surface, so this is a
/// convert-through-JSON.  A malformed block is reported rather than silently
/// dropped — an apply-mode step with a broken `auth:` should fail loudly.
fn provider_auth_to_tools(auth: &serde_yaml::Value) -> Result<ToolsAuthConfig> {
    yaml_auth_to_tools(auth, "provider")
}

/// Map a step's raw `auth:` block onto the noetl-tools `AuthConfig`.  `what`
/// names the tool kind in the error.
fn yaml_auth_to_tools(auth: &serde_yaml::Value, what: &str) -> Result<ToolsAuthConfig> {
    let json = yaml_to_json(auth);
    serde_json::from_value::<ToolsAuthConfig>(json).map_err(|e| {
        anyhow::anyhow!(
            "invalid {} `auth:` block (expected e.g. `type: gcp_adc` or `type: api_key`, \
             `credential: <alias>`): {}",
            what,
            e
        )
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// A successful shell step's result (noetl/cli#133), checked to be the
/// worker's `{"exit_code": 0, "stdout": .., "stderr": ..}` object and
/// nothing else; returns its `stdout`, untrimmed.
#[cfg(test)]
fn shell_test_stdout(outcome: &BridgeOutcome) -> String {
    let text = outcome.result.as_deref().expect("a shell step has a result");
    let value: serde_json::Value = serde_json::from_str(text).expect("the shell result is JSON");
    let obj = value.as_object().expect("the shell result is an object");
    let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["exit_code", "stderr", "stdout"], "{text}");
    assert_eq!(obj["exit_code"], 0, "{text}");
    assert!(obj["stderr"].is_string(), "{text}");
    obj["stdout"].as_str().expect("stdout is a string").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playbook::{AuthConfig as CliAuthConfig, SinkFormat, SinkTarget};

    fn empty_vars() -> HashMap<String, String> {
        HashMap::new()
    }

    fn bridge_ctx<'a>(vars: &'a HashMap<String, String>) -> BridgeContext<'a> {
        BridgeContext {
            execution_id: 12345,
            step: "test_step",
            variables: vars,
            server_url: String::new(),
            worker_id: None,
            command_id: None,
            keychain_auth: None,
        }
    }

    #[test]
    fn to_tools_context_wraps_string_variables_as_json_value() {
        let vars: HashMap<String, String> = [("workload.region".into(), "us-west-1".into())].into();
        let ctx = to_tools_context(&bridge_ctx(&vars));
        assert_eq!(ctx.execution_id, 12345);
        assert_eq!(ctx.step, "test_step");
        assert_eq!(
            ctx.variables.get("workload.region"),
            Some(&serde_json::Value::String("us-west-1".into()))
        );
        assert!(ctx.secrets.is_empty(), "secrets stay empty by default");
    }

    #[test]
    fn to_tools_config_shell_single_cmd() {
        let tool = Tool::Shell {
            command: None,
            cmds: CmdsList::Single("ls -la".into()),
            cwd: None,
            env: HashMap::new(),
            timeout_seconds: None,
            shell: None,
            capture: None,
        };
        let cfg = to_tools_config(&tool);
        assert_eq!(cfg.kind, "shell");
        assert_eq!(cfg.config["command"], "ls -la");
        assert!(cfg.config.get("cmds").is_none());
        assert_eq!(cfg.config["shell"], "bash");
        assert_eq!(cfg.config["capture"], true);
        assert!(cfg.timeout.is_none());
    }

    #[test]
    fn to_tools_config_provider_assembles_config_body() {
        let tool = Tool::Provider {
            provider: "google".into(),
            runtime: Some("rest".into()),
            action: "google.cloudresourcemanager.folders.list".into(),
            service: None,
            dry_run: Some(serde_yaml::Value::Bool(true)),
            input: Some(
                serde_yaml::to_value(serde_json::json!({
                    "parent": "organizations/1"
                }))
                .unwrap(),
            ),
            poll: Some(
                serde_yaml::to_value(serde_json::json!({
                    "max_attempts": 5
                }))
                .unwrap(),
            ),
            endpoint: None,
            stack: None,
            confirm: None,
            reconcile: None,
            known_desired: None,
            guard: None,
            auth: None,
        };
        let cfg = to_tools_config(&tool);
        assert_eq!(cfg.kind, "provider");
        assert_eq!(cfg.config["provider"], "google");
        assert_eq!(cfg.config["action"], "google.cloudresourcemanager.folders.list");
        assert_eq!(cfg.config["runtime"], "rest");
        assert_eq!(cfg.config["dry_run"], true);
        assert_eq!(cfg.config["input"]["parent"], "organizations/1");
        assert_eq!(cfg.config["poll"]["max_attempts"], 5);
        // Absent optionals are omitted so the tool's serde defaults apply.
        assert!(cfg.config.get("service").is_none());
        // Auth is threaded through ToolConfig.auth by the dispatch arm, never
        // into the config body.
        assert!(cfg.config.get("auth").is_none());
    }

    #[test]
    fn provider_auth_to_tools_maps_gcp_adc_block() {
        let auth = serde_yaml::to_value(serde_json::json!({
            "type": "gcp_adc",
            "credential": "gcp_org_admin",
            "scopes": ["https://www.googleapis.com/auth/cloud-platform"],
        }))
        .unwrap();
        let mapped = provider_auth_to_tools(&auth).unwrap();
        assert_eq!(mapped.credential.as_deref(), Some("gcp_org_admin"));
        assert_eq!(
            mapped.scopes.as_deref(),
            Some(&["https://www.googleapis.com/auth/cloud-platform".to_string()][..])
        );

        // A malformed block is reported, not silently dropped.
        let bad = serde_yaml::to_value(serde_json::json!({ "type": "not_a_real_type" })).unwrap();
        assert!(provider_auth_to_tools(&bad).is_err());
    }

    fn agent_tool(auth: Option<serde_json::Value>) -> Tool {
        Tool::Agent {
            framework: "claude".into(),
            model: "claude-test".into(),
            prompt: "hi".into(),
            system: Some("be brief".into()),
            max_turns: Some(3),
            max_tokens: None,
            temperature: None,
            endpoint: None,
            tools: Some(
                serde_yaml::to_value(serde_json::json!([
                    { "name": "list_unread", "playbook": "gmail/list.yaml" }
                ]))
                .unwrap(),
            ),
            auth: auth.map(|a| serde_yaml::to_value(a).unwrap()),
            claude_bin: None,
            allowed_tools: None,
            mcp_config: None,
            workdir: None,
            thinking: None,
            effort: None,
            prompt_cache: None,
            mcp_servers: None,
            agents: None,
            remote: None,
            input: None,
        }
    }

    #[test]
    fn to_tools_config_agent_carries_tool_sources_and_remote() {
        let mut tool = agent_tool(None);
        if let Tool::Agent {
            mcp_servers, remote, ..
        } = &mut tool
        {
            *mcp_servers = Some(
                serde_yaml::to_value(serde_json::json!([
                    {"name": "ehg", "endpoint": "http://x/mcp", "auth": {"type": "bearer", "credential": "ehg_token"}}
                ]))
                .unwrap(),
            );
            *remote = Some(serde_yaml::to_value(serde_json::json!({"endpoint": "http://y", "agent": "a/b"})).unwrap());
        }
        let cfg = to_tools_config(&tool);
        assert_eq!(cfg.config["mcp_servers"][0]["name"], "ehg");
        assert_eq!(cfg.config["remote"]["agent"], "a/b");
        assert_eq!(source_credential_aliases(&cfg.config), vec!["ehg_token".to_string()]);
    }

    #[test]
    fn mcp_tool_config_maps_fields_and_a_bare_alias_to_bearer() {
        let tool: Tool = serde_yaml::from_str(
            "kind: mcp\nurl: http://x/mcp\nmethod: tools/call\ntool: t\nargs: {a: 1}\nauth: no_such_alias_for_test\non_provider_error: fail\n",
        )
        .unwrap();
        let cfg = to_tools_config(&tool);
        assert_eq!(cfg.kind, "mcp");
        assert_eq!(cfg.config["endpoint"], "http://x/mcp");
        assert_eq!(cfg.config["arguments"]["a"], 1);
        assert_eq!(cfg.config["on_provider_error"], "fail");
        let vars = std::collections::HashMap::new();
        let bridge = BridgeContext {
            execution_id: 0,
            step: "s",
            variables: &vars,
            server_url: String::new(),
            worker_id: None,
            command_id: None,
            keychain_auth: None,
        };
        // The alias has no value: the error names the variable to set.
        let err = mcp_tool_config(&tool, &bridge).unwrap_err().to_string();
        assert!(err.contains("NOETL_CREDENTIAL_NO_SUCH_ALIAS_FOR_TEST"), "{err}");
    }

    #[test]
    fn to_tools_config_agent_omits_absent_fields() {
        let cfg = to_tools_config(&agent_tool(None));
        assert_eq!(cfg.kind, "agent");
        assert_eq!(cfg.config["framework"], "claude");
        assert_eq!(cfg.config["system"], "be brief");
        assert_eq!(cfg.config["max_turns"], 3);
        assert!(cfg.config.get("max_tokens").is_none());
        assert_eq!(cfg.config["tools"][0]["playbook"], "gmail/list.yaml");
        assert!(cfg.auth.is_none(), "auth is mapped by start_agent_session");
    }

    #[test]
    fn local_credential_env_var_normalises_alias() {
        assert_eq!(local_credential_env_var("anthropic"), "NOETL_CREDENTIAL_ANTHROPIC");
        assert_eq!(
            local_credential_env_var("gmail-work.2"),
            "NOETL_CREDENTIAL_GMAIL_WORK_2"
        );
    }

    #[tokio::test]
    async fn start_agent_session_requires_auth_block() {
        let vars = empty_vars();
        let err = start_agent_session(&agent_tool(None), &bridge_ctx(&vars))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("auth:"), "{err}");
    }

    #[tokio::test]
    async fn start_agent_session_names_the_missing_env_var() {
        let vars = empty_vars();
        let tool = agent_tool(Some(serde_json::json!({
            "type": "api_key",
            "credential": "agent-test-unset-alias",
        })));
        let err = start_agent_session(&tool, &bridge_ctx(&vars))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("NOETL_CREDENTIAL_AGENT_TEST_UNSET_ALIAS"), "{err}");
    }

    #[tokio::test]
    async fn start_agent_session_treats_empty_credential_as_unset() {
        // Only this test touches this variable.
        std::env::set_var("NOETL_CREDENTIAL_AGENT_TEST_EMPTY_ALIAS", "  \n");
        let vars = empty_vars();
        let tool = agent_tool(Some(serde_json::json!({
            "type": "api_key",
            "credential": "agent-test-empty-alias",
        })));
        let err = start_agent_session(&tool, &bridge_ctx(&vars))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("not set or empty"), "{err}");
    }

    #[tokio::test]
    async fn dispatch_agent_through_registry_is_refused() {
        let vars = empty_vars();
        let err = dispatch_via_registry(&agent_tool(None), &bridge_ctx(&vars))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("start_agent_session"), "{err}");
    }

    #[tokio::test]
    async fn dispatch_provider_dry_run_returns_would_call_no_auth() {
        // Dry-run provider dispatch through the bridge: no auth needed, no
        // network, returns the plan the tool would send.
        let tool = Tool::Provider {
            provider: "google".into(),
            runtime: None,
            action: "google.cloudresourcemanager.folders.list".into(),
            service: None,
            dry_run: Some(serde_yaml::Value::Bool(true)),
            input: Some(serde_yaml::to_value(serde_json::json!({ "parent": "organizations/42" })).unwrap()),
            poll: None,
            endpoint: None,
            stack: None,
            confirm: None,
            reconcile: None,
            known_desired: None,
            guard: None,
            auth: None,
        };
        let vars = empty_vars();
        let outcome = dispatch_via_registry(&tool, &bridge_ctx(&vars)).await.unwrap();
        let result = outcome.result.expect("provider dry-run returns a result");
        let json: serde_json::Value = serde_json::from_str(&result).unwrap();
        assert_eq!(json["dry_run"], serde_json::json!(true));
        assert_eq!(json["would_call"]["method"], serde_json::json!("GET"));
        // noetl-tools >= 6.3 redacts the query string of a shown URL (it can
        // carry keys or tokens); the dry-run plan keeps the path.
        assert_eq!(
            json["would_call"]["url"],
            serde_json::json!("https://cloudresourcemanager.googleapis.com/v3/folders?REDACTED")
        );
    }

    /// Build a `Tool::Provider` for `serviceusage.services.enable` with no
    /// `auth:` and `dry_run: false`, varying only `reconcile`.  The two tests
    /// below differ in exactly that one field, which is the point.
    fn provider_enable_without_auth(reconcile: Option<&str>) -> Tool {
        Tool::Provider {
            provider: "google".into(),
            runtime: None,
            action: "google.serviceusage.services.enable".into(),
            service: None,
            dry_run: Some(serde_yaml::Value::Bool(false)),
            input: Some(
                serde_yaml::to_value(serde_json::json!({
                    "project_id": "p", "service_name": "youtube.googleapis.com"
                }))
                .unwrap(),
            ),
            poll: None,
            endpoint: None,
            stack: None,
            confirm: None,
            reconcile: reconcile.map(|r| r.to_string()),
            known_desired: None,
            guard: None,
            auth: None,
        }
    }

    #[tokio::test]
    async fn dispatch_provider_without_reconcile_reports_and_does_not_mutate() {
        // ⚠ THIS TEST USED TO ASSERT THE OPPOSITE, AND WAS RED ON main FOR
        // EIGHT DAYS WITHOUT ANYONE SEEING IT — CI never selected this package
        // (fixed in the same change set; see .github/workflows/test.yml).
        //
        // It asserted that `dry_run: false` + no `auth:` errors.  noetl-tools
        // 3.24.0 (#89) changed the contract deliberately: `reconcile` defaults
        // to `report`, and a mutating action under `report` reads only — it
        // makes no cloud mutation and writes no ownership fact.  Mutating is
        // now an explicit opt-in (`reconcile: enforce`).  Without `auth:` the
        // live actual cannot be read, so the verdict is `undetermined` rather
        // than an error: a plain run never fails.
        //
        // So the honest assertion is not "it errors" but "it reports, and it
        // changed nothing" — the safety property is `changed: false`, and that
        // is what this now pins.
        let vars = empty_vars();
        let outcome = dispatch_via_registry(&provider_enable_without_auth(None), &bridge_ctx(&vars))
            .await
            .expect("a default (report) run never fails");
        let parsed: serde_json::Value = serde_json::from_str(outcome.result.as_deref().expect("report body")).unwrap();
        assert_eq!(parsed["reconcile"], "report", "default policy is report");
        assert_eq!(parsed["changed"], false, "a report must not mutate");
        assert_eq!(
            parsed["drift"], "undetermined",
            "no auth: means the live actual could not be read"
        );
    }

    #[tokio::test]
    async fn dispatch_provider_enforce_without_auth_still_errors_no_network() {
        // The property the test above was written to protect, restored against
        // the path that still has it: apply mode REQUIRES `auth:`.  Under
        // `reconcile: enforce` the tool is asked to actually converge, and with
        // no credentials it must refuse rather than make a network call.
        //
        // Without this, the rewrite above would have quietly retired the
        // guard instead of relocating it.
        let vars = empty_vars();
        let err = dispatch_via_registry(&provider_enable_without_auth(Some("enforce")), &bridge_ctx(&vars))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("apply mode") || err.to_string().contains("auth"),
            "error names the missing auth: {err}"
        );
    }

    #[test]
    fn to_tools_config_shell_cmds_list_stays_a_list() {
        // noetl/tools#126: a `cmds` list is one process per entry, so it is
        // never joined into one multi-line `command`.
        let tool = Tool::Shell {
            command: None,
            cmds: CmdsList::Multiple(vec!["echo one".into(), "echo two".into()]),
            cwd: None,
            env: HashMap::new(),
            timeout_seconds: None,
            shell: None,
            capture: None,
        };
        let cfg = to_tools_config(&tool);
        assert_eq!(cfg.kind, "shell");
        assert_eq!(cfg.config["cmds"], serde_json::json!(["echo one", "echo two"]));
        assert!(cfg.config.get("command").is_none());
    }

    #[test]
    fn to_tools_config_shell_multiline_command_is_verbatim() {
        let tool = Tool::Shell {
            command: Some("X=1\necho \"$X\"".into()),
            cmds: CmdsList::default(),
            cwd: None,
            env: HashMap::new(),
            timeout_seconds: None,
            shell: None,
            capture: None,
        };
        let cfg = to_tools_config(&tool);
        assert_eq!(cfg.config["command"], "X=1\necho \"$X\"");
        assert!(cfg.config.get("cmds").is_none());
    }

    #[test]
    fn to_tools_config_shell_both_keys_are_kept_for_the_tool_to_refuse() {
        let tool = Tool::Shell {
            command: Some("echo a".into()),
            cmds: CmdsList::Multiple(vec!["echo b".into()]),
            cwd: None,
            env: HashMap::new(),
            timeout_seconds: None,
            shell: None,
            capture: None,
        };
        let cfg = to_tools_config(&tool);
        assert_eq!(cfg.config["command"], "echo a");
        assert_eq!(cfg.config["cmds"], serde_json::json!(["echo b"]));
    }

    #[test]
    fn shell_processes_follows_the_tools_126_contract() {
        let multi = "X=1\necho \"$X\"";
        // `command`: one process, never split.
        assert_eq!(
            shell_processes(Some(multi), &CmdsList::default()).unwrap(),
            vec![multi.to_string()]
        );
        // `cmds` string: one process too.
        assert_eq!(
            shell_processes(None, &CmdsList::Single(multi.into())).unwrap(),
            vec![multi.to_string()]
        );
        // `cmds` list: one process per entry; blank entries skipped.
        assert_eq!(
            shell_processes(None, &CmdsList::Multiple(vec!["a".into(), " ".into(), "b".into()])).unwrap(),
            vec!["a".to_string(), "b".to_string()]
        );
        // Empty tool: nothing to run.
        assert!(shell_processes(None, &CmdsList::default()).unwrap().is_empty());
        // Both: refused.
        let err = shell_processes(Some("a"), &CmdsList::Single("b".into())).unwrap_err();
        assert!(err.to_string().contains("not both"), "{err}");
        let err = shell_processes(Some("a"), &CmdsList::Multiple(vec!["b".into()])).unwrap_err();
        assert!(err.to_string().contains("not both"), "{err}");
    }

    #[test]
    fn shell_command_config_emits_per_cmd_shape() {
        let cfg = shell_command_config("echo hi", &ShellOptions::default());
        assert_eq!(cfg.kind, "shell");
        assert_eq!(cfg.config["command"], "echo hi");
        assert_eq!(cfg.config["shell"], "bash");
        assert_eq!(cfg.config["capture"], true);
    }

    #[test]
    fn to_tools_config_http_round_trips_essentials() {
        let tool = Tool::Http {
            method: "post".into(), // lowercase to verify uppercasing
            url: "https://example.com/api".into(),
            headers: HashMap::new(),
            params: HashMap::new(),
            body: Some(r#"{"k":"v"}"#.into()),
            json: None,
            form: None,
            timeout_seconds: None,
            follow_redirects: None,
            response_type: None,
            expose_response_headers: false,
            auth: None,
        };
        let cfg = to_tools_config(&tool);
        assert_eq!(cfg.kind, "http");
        // noetl-tools' HttpConfig.method deserializes via
        // #[serde(rename_all = "UPPERCASE")] so the bridge always
        // uppercases the CLI's method string.
        assert_eq!(cfg.config["method"], "POST");
        assert_eq!(cfg.config["url"], "https://example.com/api");
        // JSON bodies are parsed into a JSON Value so reqwest
        // serialises them with Content-Type: application/json.
        assert_eq!(cfg.config["body"], serde_json::json!({"k": "v"}));
    }

    #[test]
    fn to_tools_config_http_keeps_non_json_body_as_string() {
        let tool = Tool::Http {
            method: "POST".into(),
            url: "https://example.com".into(),
            headers: HashMap::new(),
            params: HashMap::new(),
            body: Some("not json at all".into()),
            json: None,
            form: None,
            timeout_seconds: None,
            follow_redirects: None,
            response_type: None,
            expose_response_headers: false,
            auth: None,
        };
        let cfg = to_tools_config(&tool);
        assert_eq!(cfg.config["body"], "not json at all");
    }

    /// Review r9 #3: structured bodies are JSON as written, never reparsed.
    #[test]
    fn to_tools_config_http_sends_structured_bodies_as_json() {
        for body in [
            serde_json::json!({"k": "v", "n": [1, 2]}),
            serde_json::json!(["a", 1]),
            serde_json::json!(42),
            serde_json::json!(true),
        ] {
            let tool = Tool::Http {
                method: "POST".into(),
                url: "https://example.com".into(),
                headers: HashMap::new(),
                params: HashMap::new(),
                body: Some(body.clone()),
                json: None,
                form: None,
                timeout_seconds: None,
                follow_redirects: None,
                response_type: None,
                expose_response_headers: false,
                auth: None,
            };
            assert_eq!(to_tools_config(&tool).config["body"], body);
        }
    }

    #[test]
    fn http_body_value_parses_json_strings() {
        let v = http_body_value(r#"{"a":1}"#);
        assert_eq!(v, serde_json::json!({"a": 1}));
    }

    #[test]
    fn http_body_value_falls_back_to_string() {
        let v = http_body_value("plain text body");
        assert_eq!(v, serde_json::Value::String("plain text body".into()));
    }

    #[test]
    fn http_tool_config_injects_bearer_header() {
        let cfg = http_tool_config(
            "GET",
            "https://example.com",
            &HashMap::new(),
            &HashMap::new(),
            None,
            Some(("Authorization".to_string(), "Bearer test-token-123".to_string())),
        );
        assert_eq!(cfg.kind, "http");
        assert_eq!(cfg.config["headers"]["Authorization"], "Bearer test-token-123");
    }

    #[test]
    fn http_tool_config_preserves_caller_headers_with_bearer() {
        let mut hdrs = HashMap::new();
        hdrs.insert("X-Trace-Id".into(), "abc123".into());
        let cfg = http_tool_config(
            "POST",
            "https://example.com",
            &hdrs,
            &HashMap::new(),
            None,
            Some(("Authorization".to_string(), "Bearer token".to_string())),
        );
        assert_eq!(cfg.config["headers"]["X-Trace-Id"], "abc123");
        assert_eq!(cfg.config["headers"]["Authorization"], "Bearer token");
    }

    #[test]
    fn http_tool_config_no_auth_omits_authorization_header() {
        let cfg = http_tool_config(
            "GET",
            "https://example.com",
            &HashMap::new(),
            &HashMap::new(),
            None,
            None,
        );
        let hdrs = cfg.config["headers"].as_object().unwrap();
        assert!(!hdrs.contains_key("Authorization"));
    }

    #[test]
    fn http_step_result_is_the_worker_envelope_plus_the_status_alias() {
        let mut result = ToolResult::success(serde_json::json!({
            "status_code": 200,
            "headers": {"Content-Type": "application/json"},
            "data": {"ok": true},
            "body": {"ok": true},
        }));
        result.exit_code = Some(0);
        let outcome = http_step_result(result).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(outcome.result.as_deref().unwrap()).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!({
                "status_code": 200,
                "headers": {"content-type": "application/json"},
                "data": {"ok": true},
                "body": {"ok": true},
                "status": 200,
            })
        );
    }

    #[test]
    fn http_step_result_fails_a_4xx_like_the_worker() {
        // noetl/cli#133: noetl-tools reports a non-2xx response as
        // `ToolStatus::Error`; the worker fails the step, and so does the
        // local runtime now (it used to return the envelope as a success).
        let result = ToolResult::error("HTTP 404 response")
            .with_data(serde_json::json!({
                "status_code": 404,
                "headers": {"set-cookie": "never-shown-77"},
                "data": {"error": "not found"},
                "body": {"error": "not found"},
            }))
            .with_exit_code(1)
            .with_duration(5);
        assert_eq!(result.status, ToolStatus::Error);
        let err = http_step_result(result).unwrap_err().to_string();
        assert!(err.starts_with("HTTP 404 response"), "{err}");
        assert!(err.contains("body:\n{\"error\":\"not found\"}"), "{err}");
        assert!(!err.contains("never-shown-77"), "headers are never in the error: {err}");
    }

    #[test]
    fn http_failure_message_scrubs_and_tails_the_body() {
        let _l = crate::secret_scrubber::test_lock();
        let _g = crate::secret_scrubber::begin_run();
        crate::secret_scrubber::register("http-body-secret-5d1e");
        let body = serde_json::json!(format!("{}token=http-body-secret-5d1e\n", "x\n".repeat(100)));
        let msg = http_failure_message("HTTP 500 response", Some(&body));
        assert!(msg.starts_with("HTTP 500 response\nbody:\n"), "{msg}");
        assert!(msg.contains("token=[REDACTED]"), "{msg}");
        assert!(!msg.contains("http-body-secret-5d1e"), "{msg}");
        assert!(msg.contains("bytes truncated"), "only the tail: {msg}");
        assert_eq!(http_failure_message("HTTP 502 response", None), "HTTP 502 response");
        assert_eq!(
            http_failure_message("HTTP 502 response", Some(&serde_json::json!(""))),
            "HTTP 502 response"
        );
    }

    #[test]
    fn http_step_result_without_a_response_keeps_the_tool_error() {
        let err = http_step_result(ToolResult::error("connection refused"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("connection refused"), "{err}");
        let err = http_step_result(ToolResult::timeout(3)).unwrap_err().to_string();
        assert!(err.contains("timed out"), "{err}");
    }

    #[tokio::test]
    async fn resolve_auth_to_bearer_rejects_unknown_provider() {
        let cfg = CliAuthConfig {
            provider: "azure".into(),
            scopes: vec![],
            credential: None,
            header: None,
            ..Default::default()
        };
        let err = resolve_auth_to_bearer(&cfg).await.unwrap_err();
        assert!(err.to_string().contains("unsupported auth provider"));
    }

    fn http_auth(kind: &str, credential: Option<&str>, header: Option<&str>) -> CliAuthConfig {
        CliAuthConfig {
            provider: kind.into(),
            scopes: vec![],
            credential: credential.map(Into::into),
            header: header.map(Into::into),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn http_auth_bearer_and_api_key_read_the_credential_store() {
        std::env::set_var("NOETL_CREDENTIAL_HTTP_TEST_TOKEN", "tok-1");
        let bearer = resolve_http_auth_header(&http_auth("bearer", Some("http-test-token"), None))
            .await
            .unwrap();
        let api_key = resolve_http_auth_header(&http_auth("api_key", Some("http-test-token"), Some("x-key")))
            .await
            .unwrap();
        std::env::remove_var("NOETL_CREDENTIAL_HTTP_TEST_TOKEN");
        assert_eq!(bearer, ("Authorization".to_string(), "Bearer tok-1".to_string()));
        assert_eq!(api_key, ("x-key".to_string(), "tok-1".to_string()));
    }

    #[tokio::test]
    async fn http_auth_requires_a_credential_alias() {
        let err = resolve_http_auth_header(&http_auth("bearer", None, None))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("credential: <alias>"), "{err}");
    }

    #[tokio::test]
    async fn http_auth_refuses_to_send_a_refresh_token_as_bearer() {
        std::env::set_var(
            "NOETL_CREDENTIAL_HTTP_TEST_GOOGLE_AS_BEARER",
            r#"{"type":"google_oauth","client_id":"c","client_secret":"s","refresh_token":"rt"}"#,
        );
        let err = resolve_http_auth_header(&http_auth("bearer", Some("http-test-google-as-bearer"), None))
            .await
            .unwrap_err()
            .to_string();
        std::env::remove_var("NOETL_CREDENTIAL_HTTP_TEST_GOOGLE_AS_BEARER");
        assert!(err.contains("use `type: google_oauth`"), "{err}");
        assert!(!err.contains("rt"), "refresh token leaked: {err}");
    }

    #[tokio::test]
    async fn http_google_oauth_refreshes_then_calls_with_bearer() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "gm-at", "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/profile"))
            .and(header("authorization", "Bearer gm-at"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"emailAddress": "me@example.com"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        std::env::set_var(
            "NOETL_CREDENTIAL_HTTP_TEST_GMAIL",
            serde_json::json!({
                "type": "google_oauth", "client_id": "c", "client_secret": "s",
                "refresh_token": "rt", "token_uri": format!("{}/token", server.uri()),
            })
            .to_string(),
        );
        let tool = Tool::Http {
            method: "GET".into(),
            url: format!("{}/gmail/v1/users/me/profile", server.uri()),
            headers: HashMap::new(),
            params: HashMap::new(),
            body: None,
            json: None,
            form: None,
            timeout_seconds: None,
            follow_redirects: None,
            response_type: None,
            expose_response_headers: false,
            auth: Some(http_auth("google_oauth", Some("http-test-gmail"), None)),
        };
        let vars = empty_vars();
        let outcome = dispatch_via_registry(&tool, &bridge_ctx(&vars)).await.unwrap();
        std::env::remove_var("NOETL_CREDENTIAL_HTTP_TEST_GMAIL");
        let parsed: serde_json::Value = serde_json::from_str(&outcome.result.unwrap()).unwrap();
        assert_eq!(parsed["status_code"], 200);
        assert_eq!(parsed["status"], 200, "the local alias");
        assert_eq!(parsed["data"]["emailAddress"], "me@example.com");
        assert_eq!(parsed["body"]["emailAddress"], "me@example.com");
    }

    /// Steps on one runtime share one HttpTool, so a kept-alive connection
    /// is reused: three requests, one TCP connection.
    #[tokio::test]
    async fn http_steps_reuse_one_client_and_connection() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let counter = accepts.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let mut pending: Vec<u8> = Vec::new();
                    loop {
                        // Requests here are bodiless GETs: one request ends
                        // at the blank line after its headers.
                        while !pending.windows(4).any(|w| w == b"\r\n\r\n") {
                            match sock.read(&mut buf).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => pending.extend_from_slice(&buf[..n]),
                            }
                        }
                        let end = pending.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
                        pending.drain(..end);
                        let body = "{\"ok\":true}";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        if sock.write_all(resp.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        let vars = empty_vars();
        for _ in 0..3 {
            let tool = Tool::Http {
                method: "GET".into(),
                url: format!("http://{addr}/ping"),
                headers: HashMap::new(),
                params: HashMap::new(),
                body: None,
                json: None,
                form: None,
                timeout_seconds: None,
                follow_redirects: None,
                response_type: None,
                expose_response_headers: false,
                auth: None,
            };
            let outcome = dispatch_via_registry(&tool, &bridge_ctx(&vars)).await.unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&outcome.result.unwrap()).unwrap();
            assert_eq!(parsed["status_code"], 200);
            // Let hyper return the connection to the idle pool first.
            tokio::task::yield_now().await;
        }
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            1,
            "one kept-alive connection for three steps"
        );
    }

    /// The cached tool is per runtime: the same runtime gets the same tool,
    /// another runtime a fresh one (its connections must not cross runtimes).
    #[test]
    fn http_registry_is_cached_per_runtime() {
        let rt_a = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let rt_b = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let a1 = rt_a.block_on(async { shared_http_registry().0 });
        let a2 = rt_a.block_on(async { shared_http_registry().0 });
        assert!(Arc::ptr_eq(&a1, &a2), "same runtime, same tool");
        let b = rt_b.block_on(async { shared_http_registry().0 });
        assert!(!Arc::ptr_eq(&a1, &b), "another runtime, a fresh tool");
    }

    // ---- noetl/cli#133 — result-shape parity table ---------------------

    /// What the local runtime makes of a tool's [`ToolResult`]: the step
    /// result (parsed) or the step's error.
    fn local_step_result(kind: &str, result: ToolResult) -> std::result::Result<serde_json::Value, String> {
        let outcome = match kind {
            "shell" => shell_step_result(result),
            "http" => http_step_result(result),
            "duckdb" | "postgres" => from_tools_result(result),
            other => panic!("no result-shape rule for kind {other}"),
        };
        match outcome {
            Ok(o) => Ok(serde_json::from_str(o.result.as_deref().expect("a result")).expect("JSON")),
            Err(e) => Err(e.to_string()),
        }
    }

    /// `(case, tool kind, the tool's result, the local step result)`.
    type ShapeCase = (
        &'static str,
        &'static str,
        ToolResult,
        std::result::Result<serde_json::Value, &'static str>,
    );

    /// The shared table of result shapes (noetl/cli#133): for each tool kind,
    /// a `ToolResult` as noetl-tools 6.4.0 builds it (shell
    /// `ToolResult::from_shell`, http `HttpTool::build_response_data` with
    /// `ToolStatus::Error` for a non-2xx, duckdb / postgres
    /// `{columns, rows, row_count}` / `{affected_rows}`) and the local step
    /// result: the worker's `data` as the server binds it at step level, plus
    /// the documented local aliases (http `status`) and redactions (http
    /// sensitive header values).  `Err` holds a substring of the error.
    fn result_shape_table() -> Vec<ShapeCase> {
        let http = |status: ToolStatus, code: u16, body: serde_json::Value| {
            let data = serde_json::json!({
                "status_code": code,
                "headers": {"Content-Type": "application/json", "Set-Cookie": "sid=1"},
                "data": body,
                "body": body,
            });
            match status {
                ToolStatus::Success => ToolResult::success(data),
                _ => ToolResult::error(format!("HTTP {code} response")).with_data(data),
            }
        };
        vec![
            (
                "shell success keeps stdout and stderr untrimmed",
                "shell",
                ToolResult::from_shell(0, "out\n".into(), "warn\n".into()),
                Ok(serde_json::json!({"exit_code": 0, "stdout": "out\n", "stderr": "warn\n"})),
            ),
            (
                "shell without capture",
                "shell",
                ToolResult::from_shell(0, String::new(), String::new()),
                Ok(serde_json::json!({"exit_code": 0, "stdout": "", "stderr": ""})),
            ),
            (
                "shell non-zero exit fails the step",
                "shell",
                ToolResult::from_shell(3, String::new(), "boom\n".into()),
                Err("Command failed with exit code: 3\nstderr:\nboom"),
            ),
            (
                "http 200",
                "http",
                http(ToolStatus::Success, 200, serde_json::json!({"id": 7})),
                Ok(serde_json::json!({
                    "status_code": 200,
                    "headers": {"content-type": "application/json", "set-cookie": "[REDACTED]"},
                    "data": {"id": 7},
                    "body": {"id": 7},
                    "status": 200,
                })),
            ),
            (
                "http text body",
                "http",
                http(ToolStatus::Success, 201, serde_json::json!("created")),
                Ok(serde_json::json!({
                    "status_code": 201,
                    "headers": {"content-type": "application/json", "set-cookie": "[REDACTED]"},
                    "data": "created",
                    "body": "created",
                    "status": 201,
                })),
            ),
            (
                "http 404 fails the step",
                "http",
                http(ToolStatus::Error, 404, serde_json::json!({"error": "missing"})),
                Err("HTTP 404 response\nbody:\n{\"error\":\"missing\"}"),
            ),
            (
                "http 503 fails the step",
                "http",
                http(ToolStatus::Error, 503, serde_json::json!("down")),
                Err("HTTP 503 response\nbody:\ndown"),
            ),
            (
                "duckdb select",
                "duckdb",
                ToolResult::success(serde_json::json!({
                    "columns": ["n"], "rows": [{"n": 1}, {"n": 2}], "row_count": 2
                })),
                Ok(serde_json::json!({"columns": ["n"], "rows": [{"n": 1}, {"n": 2}], "row_count": 2})),
            ),
            (
                "duckdb non-select",
                "duckdb",
                ToolResult::success(serde_json::json!({"affected_rows": 4})),
                Ok(serde_json::json!({"affected_rows": 4})),
            ),
            (
                "postgres select",
                "postgres",
                ToolResult::success(serde_json::json!({"columns": ["a"], "rows": [{"a": "x"}], "row_count": 1})),
                Ok(serde_json::json!({"columns": ["a"], "rows": [{"a": "x"}], "row_count": 1})),
            ),
        ]
    }

    #[test]
    fn local_results_carry_the_worker_shapes() {
        for (name, kind, result, expected) in result_shape_table() {
            match (local_step_result(kind, result), expected) {
                (Ok(got), Ok(want)) => assert_eq!(got, want, "{name}"),
                (Err(got), Err(want)) => assert!(got.contains(want), "{name}: {got}"),
                (got, want) => panic!("{name}: got {got:?}, want {want:?}"),
            }
        }
    }

    // ---- PR-2c-6 — Tool::DuckDb bridge integration -------------------

    #[test]
    fn duckdb_tool_config_emits_noetl_tools_schema() {
        let params = serde_json::json!(["arg1", 42, true, null]);
        let cfg = duckdb_tool_config(":memory:", "SELECT 1", params.as_array().unwrap());
        assert_eq!(cfg.kind, "duckdb");
        assert_eq!(cfg.config["db_path"], ":memory:");
        assert_eq!(cfg.config["query"], "SELECT 1");
        assert_eq!(cfg.config["as_objects"], true);
        assert_eq!(cfg.config["params"], params, "typed params pass through as typed");
    }

    #[test]
    fn duckdb_sql_takes_command_or_query_exactly_once() {
        assert_eq!(duckdb_sql(Some("select 1"), None).unwrap(), "select 1");
        assert_eq!(duckdb_sql(None, Some("select 2")).unwrap(), "select 2");
        let both = duckdb_sql(Some("a"), Some("b")).unwrap_err().to_string();
        assert!(both.contains("not both"), "{both}");
        let none = duckdb_sql(None, None).unwrap_err().to_string();
        assert!(none.contains("no SQL") && none.contains("command:"), "{none}");
        assert!(duckdb_sql(Some("  "), None).is_err());
    }

    #[test]
    fn duckdb_decodes_the_server_grammar() {
        let tool: Tool =
            serde_yaml::from_str("kind: duckdb\ndb_path: x.duckdb\ncommand: select ?\nparams: [42, true, null, s]\n")
                .unwrap();
        match tool {
            Tool::DuckDb {
                db,
                command,
                query,
                params,
            } => {
                assert_eq!(db, "x.duckdb");
                assert_eq!(command.as_deref(), Some("select ?"));
                assert!(query.is_none());
                assert_eq!(
                    serde_json::Value::Array(params),
                    serde_json::json!([42, true, null, "s"])
                );
            }
            other => panic!("expected duckdb, got {other:?}"),
        }
    }

    #[test]
    fn to_tools_config_duckdb_carries_path_and_query() {
        let tool = Tool::DuckDb {
            db: "warehouse.db".into(),
            command: None,
            query: Some("SELECT count(*) FROM orders".into()),
            params: vec![],
        };
        let cfg = to_tools_config(&tool);
        assert_eq!(cfg.kind, "duckdb");
        assert_eq!(cfg.config["db_path"], "warehouse.db");
        assert_eq!(cfg.config["query"], "SELECT count(*) FROM orders");
        assert_eq!(cfg.config["as_objects"], true);
    }

    #[test]
    fn to_tools_config_duckdb_missing_query_becomes_empty_string() {
        let tool = Tool::DuckDb {
            db: ":memory:".into(),
            command: None,
            query: None,
            params: vec![],
        };
        let cfg = to_tools_config(&tool);
        assert_eq!(cfg.config["query"], "");
    }

    #[test]
    fn to_tools_config_duckdb_prefers_command() {
        let tool = Tool::DuckDb {
            db: ":memory:".into(),
            command: Some("SELECT 1".into()),
            query: None,
            params: vec![serde_json::json!(7)],
        };
        let cfg = to_tools_config(&tool);
        assert_eq!(cfg.config["query"], "SELECT 1");
        assert_eq!(cfg.config["params"], serde_json::json!([7]));
    }

    #[test]
    fn duckdb_result_is_the_tool_data_unreshaped() {
        // noetl/cli#133: like postgres, the step result is the tool's `data`
        // as the worker binds it (no rows array, no `{"status": "ok"}`).
        for data in [
            serde_json::json!({
                "columns": ["id", "name"],
                "rows": [{"id": 1, "name": "alice"}, {"id": 2, "name": "bob"}],
                "row_count": 2
            }),
            serde_json::json!({"columns": ["id"], "rows": [], "row_count": 0}),
            serde_json::json!({"affected_rows": 3}),
        ] {
            let outcome = from_tools_result(ToolResult::success(data.clone())).unwrap();
            let parsed: serde_json::Value = serde_json::from_str(outcome.result.as_deref().unwrap()).unwrap();
            assert_eq!(parsed, data);
        }
    }

    #[test]
    fn from_tools_result_preserves_data_and_drops_bridge_less_fields() {
        // What survives: the payload. What does not: `child_execution_id` and
        // `pending_callback`, because `BridgeOutcome` is `{ result:
        // Option<String> }` and has nowhere to put them. This asserts the drop
        // rather than hiding it, so anyone who later gives `BridgeOutcome` a
        // home for them (noetl/cli#88) is told by a failing test that this is
        // the place that changes.
        let result = ToolResult::success(serde_json::json!({"unknown": "shape"}))
            .with_child_execution_id("11111111-2222-3333-4444-555555555555")
            .with_pending_callback(true);
        let outcome = from_tools_result(result).unwrap();
        let body = outcome.result.as_deref().expect("payload survives");
        let parsed: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(parsed["unknown"], "shape", "the data payload is preserved");
        assert!(
            !body.contains("11111111-2222-3333-4444-555555555555"),
            "documented limitation: the child execution id cannot reach a \
             BridgeOutcome, and this test exists so that is visible"
        );
    }

    // Requires the real DuckDB engine — noetl-tools >= 3.20.0 gates it behind
    // `duckdb-integration`, so without the feature this dispatch hits the stub.
    // The cli enables the feature by default; run
    // `cargo test -p noetl-executor --features duckdb-integration` for this test.
    #[cfg(feature = "duckdb-integration")]
    #[tokio::test]
    async fn dispatch_duckdb_select_returns_the_tool_data() {
        let vars = empty_vars();
        let bridge = bridge_ctx(&vars);
        let tool = Tool::DuckDb {
            db: ":memory:".into(),
            command: None,
            query: Some("SELECT 1 AS num, 'hello' AS msg".into()),
            params: vec![],
        };
        let outcome = dispatch_via_registry(&tool, &bridge).await.unwrap();
        let parsed: serde_json::Value = serde_json::from_str(outcome.result.as_deref().unwrap()).unwrap();
        assert_eq!(parsed["row_count"], 1);
        assert_eq!(parsed["columns"], serde_json::json!(["num", "msg"]));
        let rows = parsed["rows"].as_array().expect("rows is an array");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["num"], 1);
        assert_eq!(rows[0]["msg"], "hello");
    }

    #[tokio::test]
    async fn dispatch_duckdb_missing_sql_is_an_error() {
        // r10 #1: a step with neither `command:` nor `query:` used to
        // succeed without running anything.
        let vars = empty_vars();
        let bridge = bridge_ctx(&vars);
        let tool = Tool::DuckDb {
            db: ":memory:".into(),
            command: None,
            query: None,
            params: vec![],
        };
        let err = dispatch_via_registry(&tool, &bridge).await.unwrap_err().to_string();
        assert!(err.contains("no SQL"), "{err}");
    }

    #[tokio::test]
    async fn dispatch_duckdb_blank_query_is_an_error() {
        let vars = empty_vars();
        let bridge = bridge_ctx(&vars);
        let tool = Tool::DuckDb {
            db: ":memory:".into(),
            command: None,
            query: Some("   ".into()), // whitespace only
            params: vec![],
        };
        assert!(dispatch_via_registry(&tool, &bridge).await.is_err());
    }

    // ---- sub-playbook workload overrides (0.19.0) ------------------------

    fn id(t: &str) -> Result<String> {
        Ok(t.to_string())
    }

    #[test]
    fn sub_playbook_workload_v2_input_takes_precedence_over_v1_args() {
        let mut input = HashMap::new();
        input.insert("region".into(), serde_yaml::Value::String("us-east-1".into()));
        let mut args = HashMap::new();
        args.insert("region".into(), "us-west-1".into());
        let w = sub_playbook_workload(&args, &input, id).unwrap();
        // input wins; args ignored when input is non-empty.  Keys are bare
        // workload keys: the child derives every alias from them.
        assert_eq!(w.get("region"), Some(&serde_json::json!("us-east-1")));
        assert_eq!(w.len(), 1);
    }

    #[test]
    fn sub_playbook_workload_v1_args_used_when_input_empty() {
        let mut args = HashMap::new();
        args.insert("tier".into(), "prod".into());
        let w = sub_playbook_workload(&args, &HashMap::new(), id).unwrap();
        assert_eq!(w.get("tier"), Some(&serde_json::json!("prod")));
    }

    #[test]
    fn sub_playbook_workload_renders_input_templates() {
        let mut input = HashMap::new();
        input.insert("url".into(), serde_yaml::Value::String("{{base}}/api".into()));
        let w = sub_playbook_workload(&HashMap::new(), &input, |t| {
            Ok(t.replace("{{base}}", "https://example.com"))
        })
        .unwrap();
        assert_eq!(w.get("url"), Some(&serde_json::json!("https://example.com/api")));
    }

    #[test]
    fn sub_playbook_workload_coerces_scalars_and_keeps_nested_maps() {
        let mut input = HashMap::new();
        input.insert(
            "timeout".into(),
            serde_yaml::Value::Number(serde_yaml::Number::from(30)),
        );
        input.insert("verbose".into(), serde_yaml::Value::Bool(true));
        input.insert("db".into(), serde_yaml::from_str("{host: h, port: 5}").unwrap());
        let w = sub_playbook_workload(&HashMap::new(), &input, id).unwrap();
        assert_eq!(w.get("timeout"), Some(&serde_json::json!("30")));
        assert_eq!(w.get("verbose"), Some(&serde_json::json!("true")));
        assert_eq!(w.get("db"), Some(&serde_json::json!({"host": "h", "port": 5})));
    }

    #[test]
    fn sub_playbook_workload_is_empty_without_input_or_args() {
        assert!(sub_playbook_workload(&HashMap::new(), &HashMap::new(), id)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn sub_playbook_workload_render_error_propagates() {
        let mut input = HashMap::new();
        input.insert("bad".into(), serde_yaml::Value::String("{{nope}}".into()));
        let result = sub_playbook_workload(&HashMap::new(), &input, |_| Err(anyhow::anyhow!("render exploded")));
        assert!(result.unwrap_err().to_string().contains("render exploded"));
    }

    // ---- PR-2c-8 — Tool::Auth context updates -------------------------

    #[test]
    fn auth_context_updates_includes_token_and_provider() {
        let updates = auth_context_updates("gcp", "tok-123", None);
        let map: HashMap<String, String> = updates.into_iter().collect();
        assert_eq!(map.get("auth.token"), Some(&"tok-123".to_string()));
        assert_eq!(map.get("auth.provider"), Some(&"gcp".to_string()));
        assert!(!map.contains_key("auth.project"));
    }

    #[test]
    fn auth_context_updates_includes_project_when_set() {
        let updates = auth_context_updates("adc", "t", Some("my-project"));
        let map: HashMap<String, String> = updates.into_iter().collect();
        assert_eq!(map.get("auth.project"), Some(&"my-project".to_string()));
        assert_eq!(map.get("auth.token"), Some(&"t".to_string()));
        assert_eq!(map.get("auth.provider"), Some(&"adc".to_string()));
    }

    #[test]
    fn auth_context_updates_skips_empty_project() {
        let updates = auth_context_updates("gcp", "t", Some(""));
        let map: HashMap<String, String> = updates.into_iter().collect();
        assert!(!map.contains_key("auth.project"));
    }

    #[test]
    fn auth_context_updates_orders_project_before_token() {
        // The CLI's pre-PR-2c-8 inline arm set `auth.project` first,
        // then the token + provider after the auth call.  Preserve
        // that ordering so observable side-effects (logs, traces)
        // match.
        let updates = auth_context_updates("gcp", "t", Some("p"));
        assert_eq!(updates[0].0, "auth.project");
        assert_eq!(updates[1].0, "auth.token");
        assert_eq!(updates[2].0, "auth.provider");
    }

    // ---- PR-2c-8 — Sink payload formatting + CSV ----------------------

    #[test]
    fn format_sink_payload_json_passthrough() {
        let raw = r#"{"k": "v"}"#;
        let out = format_sink_payload(&SinkFormat::Json, raw).unwrap();
        assert_eq!(out, raw);
    }

    #[test]
    fn format_sink_payload_yaml_converts_json_object() {
        let raw = r#"{"k": "v"}"#;
        let out = format_sink_payload(&SinkFormat::Yaml, raw).unwrap();
        let reparsed: serde_yaml::Value = serde_yaml::from_str(&out).unwrap();
        assert_eq!(reparsed["k"].as_str(), Some("v"));
    }

    #[test]
    fn format_sink_payload_yaml_falls_back_when_not_json() {
        let raw = "not even close to json";
        let out = format_sink_payload(&SinkFormat::Yaml, raw).unwrap();
        assert_eq!(out, raw);
    }

    #[test]
    fn format_sink_payload_csv_uses_json_to_csv() {
        let raw = r#"[{"a":1,"b":2},{"a":3,"b":4}]"#;
        let out = format_sink_payload(&SinkFormat::Csv, raw).unwrap();
        assert!(out.contains("a,b\n") || out.contains("b,a\n"));
        // Two data rows + header.
        assert_eq!(out.lines().count(), 3);
    }

    #[test]
    fn json_to_csv_returns_input_for_non_array() {
        assert_eq!(json_to_csv("not json").unwrap(), "not json");
        assert_eq!(json_to_csv(r#"{"k":"v"}"#).unwrap(), r#"{"k":"v"}"#);
    }

    #[test]
    fn json_to_csv_returns_input_for_empty_array() {
        assert_eq!(json_to_csv("[]").unwrap(), "[]");
    }

    #[test]
    fn json_to_csv_writes_the_rows_of_a_table_result() {
        // noetl/cli#133: a duckdb / postgres step result is
        // `{columns, rows, row_count}`; a CSV sink writes its rows.
        let raw = r#"{"columns":["n"],"rows":[{"n":1},{"n":2}],"row_count":2}"#;
        assert_eq!(json_to_csv(raw).unwrap(), "n\n1\n2\n");
        let empty = r#"{"columns":["a","b"],"rows":[],"row_count":0}"#;
        assert_eq!(json_to_csv(empty).unwrap(), "a,b\n");
        assert_eq!(
            table_rows(&serde_json::json!({"rows": []})),
            None,
            "no columns: not a table"
        );
        assert_eq!(table_rows(&serde_json::json!({"affected_rows": 1})), None);
    }

    #[test]
    fn json_to_csv_emits_header_and_rows_for_object_array() {
        let raw = r#"[{"name":"alice","age":30},{"name":"bob","age":25}]"#;
        let csv = json_to_csv(raw).unwrap();
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(lines.len(), 3);
        // Header derived from first object's keys (order
        // preserved by serde_json::Map).
        assert!(lines[0] == "name,age" || lines[0] == "age,name");
        // Each subsequent line should contain both values.
        assert!(lines[1].contains("alice") && lines[1].contains("30"));
        assert!(lines[2].contains("bob") && lines[2].contains("25"));
    }

    #[test]
    fn json_to_csv_quotes_strings_with_commas() {
        let raw = r#"[{"label":"a, b","n":1}]"#;
        let csv = json_to_csv(raw).unwrap();
        // Quoted field with the comma preserved inside.
        assert!(csv.contains("\"a, b\""), "csv: {csv}");
    }

    #[test]
    fn json_to_csv_doubles_embedded_quotes() {
        let raw = r#"[{"q":"she said \"hi\""}]"#;
        let csv = json_to_csv(raw).unwrap();
        // RFC-4180-style: embedded `"` doubled, whole field quoted.
        assert!(csv.contains("\"she said \"\"hi\"\"\""), "csv: {csv}");
    }

    #[test]
    fn json_to_csv_missing_field_emits_empty() {
        let raw = r#"[{"a":1,"b":2},{"a":3}]"#; // second row missing `b`
        let csv = json_to_csv(raw).unwrap();
        let lines: Vec<&str> = csv.lines().collect();
        // The second data row should end with a trailing comma or
        // have an empty field for `b`.
        assert!(lines[2].ends_with(",") || lines[2].contains(",,"), "csv: {csv}");
    }

    #[test]
    fn to_tools_config_rhai_carries_code() {
        let tool = Tool::Rhai {
            code: "let x = 1; x + 1".into(),
            args: HashMap::new(),
        };
        let cfg = to_tools_config(&tool);
        assert_eq!(cfg.kind, "rhai");
        assert_eq!(cfg.config["code"], "let x = 1; x + 1");
    }

    #[test]
    fn to_tools_config_sink_emits_typed_target() {
        let tool = Tool::Sink {
            target: SinkTarget::File {
                path: "/tmp/out.json".into(),
            },
            format: SinkFormat::Json,
        };
        let cfg = to_tools_config(&tool);
        assert_eq!(cfg.kind, "sink");
        assert_eq!(cfg.config["target"]["type"], "file");
        assert_eq!(cfg.config["target"]["path"], "/tmp/out.json");
        assert_eq!(cfg.config["format"], "json");
    }

    #[test]
    fn from_tools_result_success_returns_data_string() {
        let result = ToolResult::success(serde_json::Value::String("hello".into()));
        let outcome = from_tools_result(result).unwrap();
        assert_eq!(outcome.result, Some("hello".into()));
    }

    /// noetl/cli#131: the outcome carries the worker's serialized
    /// `ToolResult` (deterministic fields): `status`, the raw `data` (a
    /// string stays a JSON string), and the top-level streams / exit code
    /// only where the tool set them; never `duration_ms`.
    #[test]
    fn outcomes_carry_the_worker_tool_result() {
        let outcome = from_tools_result(ToolResult::success(serde_json::json!("42")).with_duration(9)).unwrap();
        assert_eq!(outcome.result.as_deref(), Some("42"));
        assert_eq!(
            outcome.worker_result,
            Some(serde_json::json!({"status": "success", "data": "42"}))
        );

        let mut python = ToolResult::success(serde_json::json!({"n": 1}));
        python.stdout = Some("printed\n".into());
        python.stderr = Some(String::new());
        let python = python.with_exit_code(0).with_duration(3);
        assert_eq!(
            from_tools_result(python).unwrap().worker_result,
            Some(serde_json::json!({
                "status": "success", "data": {"n": 1}, "stdout": "printed\n", "stderr": "", "exit_code": 0
            }))
        );

        let shell = shell_step_result(ToolResult::from_shell(0, "out\n".into(), "warn\n".into())).unwrap();
        let streams = serde_json::json!({"exit_code": 0, "stdout": "out\n", "stderr": "warn\n"});
        assert_eq!(
            shell.worker_result,
            Some(serde_json::json!({
                "status": "success", "data": streams, "stdout": "out\n", "stderr": "warn\n", "exit_code": 0
            }))
        );

        let mut http = ToolResult::success(serde_json::json!({
            "status_code": 200,
            "headers": {"Content-Type": "application/json"},
            "data": {"ok": true},
            "body": {"ok": true},
        }));
        http.exit_code = Some(0);
        let http = http_step_result(http).unwrap();
        assert_eq!(
            http.worker_result,
            Some(serde_json::json!({
                "status": "success",
                "data": {
                    "status_code": 200,
                    "headers": {"content-type": "application/json"},
                    "data": {"ok": true},
                    "body": {"ok": true},
                },
                "exit_code": 0,
            })),
            "no local `status` alias in the worker's data"
        );
        assert_eq!(BridgeOutcome::empty().worker_result, None);
    }

    #[test]
    fn from_tools_result_success_serialises_non_string_data() {
        let result = ToolResult::success(serde_json::json!({"k": "v"}));
        let outcome = from_tools_result(result).unwrap();
        assert_eq!(outcome.result, Some(r#"{"k":"v"}"#.into()));
    }

    #[test]
    fn from_tools_result_success_falls_back_to_stdout() {
        let mut result = ToolResult::success(serde_json::Value::Null);
        result.data = None;
        result.stdout = Some("script output".into());
        let outcome = from_tools_result(result).unwrap();
        assert_eq!(outcome.result, Some("script output".into()));
    }

    #[test]
    fn from_tools_result_error_propagates_message() {
        let result = ToolResult::error("connection refused");
        let err = from_tools_result(result).unwrap_err();
        assert!(err.to_string().contains("connection refused"));
    }

    // PR-2c-8 removed the
    // `dispatch_via_registry_returns_empty_for_unwired_kind` test:
    // every Tool variant now either dispatches through the registry
    // (Rhai/Shell/Http/DuckDb), bails with a § H.10 finding
    // (Playbook/Auth/Sink), or bails as unsupported.  See the
    // per-variant dispatch tests for the wired kinds and the bail
    // tests for Playbook/Auth/Sink/Unsupported.

    #[tokio::test]
    async fn dispatch_auth_bails_pointing_at_helper() {
        // PR-2c-8: Tool::Auth has no bridge dispatch path.  The
        // bridge bails with a message pointing at
        // `resolve_auth_to_bearer` + `auth_context_updates` so
        // misuse is loud rather than silent.
        let vars = empty_vars();
        let bridge = bridge_ctx(&vars);
        let tool = Tool::Auth {
            provider: "adc".into(),
            scopes: vec![],
            project: None,
        };
        let err = dispatch_via_registry(&tool, &bridge).await.unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("Tool::Auth")
                && msg.contains("resolve_auth_to_bearer")
                && msg.contains("auth_context_updates"),
            "error should point at the helpers: {msg}"
        );
    }

    #[tokio::test]
    async fn dispatch_sink_bails_pointing_at_helper() {
        // PR-2c-8: Tool::Sink has no bridge dispatch path either —
        // noetl-tools' TransferTool is database-to-database only.
        // The bridge bails with a message pointing at
        // `format_sink_payload` for format conversion.
        let vars = empty_vars();
        let bridge = bridge_ctx(&vars);
        let tool = Tool::Sink {
            target: crate::playbook::SinkTarget::File {
                path: "/tmp/out.json".into(),
            },
            format: SinkFormat::Json,
        };
        let err = dispatch_via_registry(&tool, &bridge).await.unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("Tool::Sink") && msg.contains("format_sink_payload"),
            "error should point at the helper: {msg}"
        );
    }

    #[tokio::test]
    async fn dispatch_playbook_bails_with_h10_finding() {
        // PR-2c-7: `Tool::Playbook` is not bridgeable.  Make sure
        // the dispatch arm bails with a descriptive error rather
        // than silently returning an empty outcome.
        let vars = empty_vars();
        let bridge = bridge_ctx(&vars);
        let tool = Tool::Playbook {
            path: "sub.yaml".into(),
            args: HashMap::new(),
            input: HashMap::new(),
            return_result: false,
            result_step: None,
        };
        let err = dispatch_via_registry(&tool, &bridge).await.unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("Tool::Playbook") && msg.contains("not bridgeable") && msg.contains("§ H.10"),
            "error message should explain the § H.10 finding: {msg}"
        );
    }

    // ---- PR-2c-4 — Tool::Shell bridge integration --------------------

    #[tokio::test]
    async fn dispatch_shell_single_command_returns_the_worker_object() {
        let vars = empty_vars();
        let bridge = bridge_ctx(&vars);
        let tool = Tool::Shell {
            command: None,
            cmds: CmdsList::Single("echo bridged".into()),
            cwd: None,
            env: HashMap::new(),
            timeout_seconds: None,
            shell: None,
            capture: None,
        };
        let outcome = dispatch_via_registry(&tool, &bridge).await.unwrap();
        // noetl/cli#133: the worker's `{exit_code, stdout, stderr}`, stdout
        // as captured (the trailing newline `echo` adds is kept).
        let parsed: serde_json::Value = serde_json::from_str(outcome.result.as_deref().unwrap()).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!({"exit_code": 0, "stdout": "bridged\n", "stderr": ""})
        );
    }

    #[tokio::test]
    async fn dispatch_shell_multiple_returns_last_command_result() {
        // CLI semantic: with CmdsList::Multiple, each command runs
        // in its own bash invocation; the step result is the last
        // command's `{exit_code, stdout, stderr}`.
        let vars = empty_vars();
        let bridge = bridge_ctx(&vars);
        let tool = Tool::Shell {
            command: None,
            cmds: CmdsList::Multiple(vec!["echo first".into(), "echo second".into(), "echo third".into()]),
            cwd: None,
            env: HashMap::new(),
            timeout_seconds: None,
            shell: None,
            capture: None,
        };
        let outcome = dispatch_via_registry(&tool, &bridge).await.unwrap();
        assert_eq!(shell_test_stdout(&outcome), "third\n");
    }

    #[tokio::test]
    async fn dispatch_shell_failure_propagates_error() {
        let vars = empty_vars();
        let bridge = bridge_ctx(&vars);
        let tool = Tool::Shell {
            command: None,
            cmds: CmdsList::Single("exit 7".into()),
            cwd: None,
            env: HashMap::new(),
            timeout_seconds: None,
            shell: None,
            capture: None,
        };
        let err = dispatch_via_registry(&tool, &bridge).await.unwrap_err();
        // noetl-tools' shell tool reports non-zero exit codes by
        // surfacing ToolResult.status == Error or by returning
        // result with exit_code set; either way the bridge's
        // from_tools_result converts that into an anyhow::Error.
        assert!(
            err.to_string().contains("shell") || err.to_string().contains("exit") || err.to_string().contains("failed"),
            "error message: {}",
            err
        );
    }

    #[tokio::test]
    async fn dispatch_shell_multiline_command_is_one_process() {
        // noetl/tools#126: `command` is ONE process. A variable set on
        // line 1 is visible on line 2, and the step result is the whole
        // script's stdout. (Before, the CLI split on newlines and ran each
        // line in its own bash, so `$X` was empty on line 2.)
        let vars = empty_vars();
        let bridge = bridge_ctx(&vars);
        let tool = Tool::Shell {
            command: Some("X=from_line_one\necho \"x=$X\"".into()),
            cmds: CmdsList::default(),
            cwd: None,
            env: HashMap::new(),
            timeout_seconds: None,
            shell: None,
            capture: None,
        };
        let outcome = dispatch_via_registry(&tool, &bridge).await.unwrap();
        assert_eq!(shell_test_stdout(&outcome), "x=from_line_one\n");
    }

    #[tokio::test]
    async fn dispatch_shell_multiline_command_shares_cwd_and_pid() {
        // One process: `cd` on line 1 holds on line 2, and `$$` is the same
        // shell on every line.
        let vars = empty_vars();
        let bridge = bridge_ctx(&vars);
        let tool = Tool::Shell {
            command: Some("cd /\nA=$$\npwd\n[ \"$A\" = \"$$\" ] && echo same_shell".into()),
            cmds: CmdsList::default(),
            cwd: None,
            env: HashMap::new(),
            timeout_seconds: None,
            shell: None,
            capture: None,
        };
        let outcome = dispatch_via_registry(&tool, &bridge).await.unwrap();
        assert_eq!(shell_test_stdout(&outcome), "/\nsame_shell\n");
    }

    #[tokio::test]
    async fn dispatch_shell_multiline_cmds_string_is_one_process() {
        // A `cmds:` string follows the same contract as `command:`.
        let vars = empty_vars();
        let bridge = bridge_ctx(&vars);
        let tool = Tool::Shell {
            command: None,
            cmds: CmdsList::Single("X=from_line_one\necho \"x=$X\"".into()),
            cwd: None,
            env: HashMap::new(),
            timeout_seconds: None,
            shell: None,
            capture: None,
        };
        let outcome = dispatch_via_registry(&tool, &bridge).await.unwrap();
        assert_eq!(shell_test_stdout(&outcome), "x=from_line_one\n");
    }

    #[tokio::test]
    async fn dispatch_shell_cmds_list_runs_separate_processes() {
        // A `cmds:` list stays one process per entry: state does not carry.
        let vars = empty_vars();
        let bridge = bridge_ctx(&vars);
        let tool = Tool::Shell {
            command: None,
            cmds: CmdsList::Multiple(vec!["X=from_entry_one".into(), "echo \"x=[$X]\"".into()]),
            cwd: None,
            env: HashMap::new(),
            timeout_seconds: None,
            shell: None,
            capture: None,
        };
        let outcome = dispatch_via_registry(&tool, &bridge).await.unwrap();
        assert_eq!(shell_test_stdout(&outcome), "x=[]\n");
    }

    #[tokio::test]
    async fn dispatch_shell_command_and_cmds_together_errors() {
        let vars = empty_vars();
        let bridge = bridge_ctx(&vars);
        let tool = Tool::Shell {
            command: Some("echo a".into()),
            cmds: CmdsList::Multiple(vec!["echo b".into()]),
            cwd: None,
            env: HashMap::new(),
            timeout_seconds: None,
            shell: None,
            capture: None,
        };
        let err = dispatch_via_registry(&tool, &bridge).await.unwrap_err();
        assert!(err.to_string().contains("not both"), "{err}");
    }

    // ---- noetl/tools#127 — one retry engine ---------------------------

    /// Records the `ToolConfig.retry` it is called with, and fails with a
    /// retryable error when `fail` is set.
    struct RecordingTool {
        seen: Arc<std::sync::Mutex<Vec<Option<serde_json::Value>>>>,
        fail: bool,
    }

    #[async_trait::async_trait]
    impl ToolsRegistryTool for RecordingTool {
        fn name(&self) -> &'static str {
            "recording"
        }

        async fn execute(
            &self,
            config: &ToolConfig,
            _ctx: &ToolsExecutionContext,
        ) -> std::result::Result<ToolResult, ToolError> {
            self.seen
                .lock()
                .unwrap()
                .push(config.retry.as_ref().map(|r| serde_json::to_value(r).unwrap()));
            if self.fail {
                Err(ToolError::Http("connection reset".into()))
            } else {
                Ok(ToolResult::success(serde_json::json!("ok")))
            }
        }
    }

    fn retry_policy(v: serde_json::Value) -> RetryConfig {
        serde_json::from_value(v).expect("a valid retry block")
    }

    fn recording_config() -> ToolConfig {
        ToolConfig {
            kind: "recording".into(),
            config: serde_json::json!({}),
            timeout: None,
            retry: None,
            auth: None,
        }
    }

    #[tokio::test]
    async fn run_registered_passes_the_retry_block_as_tool_config_retry() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let ctx = ToolsExecutionContext::default();
        let policy = retry_policy(serde_json::json!({"max_retries": 2, "initial_delay_ms": 7}));
        let tool = || RecordingTool {
            seen: seen.clone(),
            fail: false,
        };
        run_registered(tool(), recording_config(), Some(&policy), &ctx)
            .await
            .unwrap();
        run_registered(tool(), recording_config(), None, &ctx).await.unwrap();

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "a success runs once");
        let passed = seen[0].as_ref().expect("retry reached ToolConfig.retry");
        assert_eq!(passed["max_retries"], 2);
        assert_eq!(passed["initial_delay_ms"], 7);
        assert!(seen[1].is_none(), "no retry block: ToolConfig.retry stays None");
    }

    #[tokio::test]
    async fn retryable_failure_is_never_retried_by_the_bridge_itself() {
        // The retry engine is noetl-tools' (tools#127, in ToolRegistry::execute,
        // shipped in noetl-tools 5+). The bridge adds no loop of its own: a
        // retryable failure runs exactly `max_retries + 1` times (a second loop
        // would make it `(max_retries + 1)^2`), and exactly once without a
        // retry block.
        let ctx = ToolsExecutionContext::default();
        let policy = retry_policy(serde_json::json!({"max_retries": 2, "initial_delay_ms": 1, "max_delay_ms": 1}));

        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let failing = RecordingTool {
            seen: seen.clone(),
            fail: true,
        };
        let err = run_registered(failing, recording_config(), Some(&policy), &ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::Http(_)), "{err}");
        let runs = seen.lock().unwrap().len();
        assert_eq!(runs, 3, "ran {runs} times for max_retries 2");

        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let failing = RecordingTool {
            seen: seen.clone(),
            fail: true,
        };
        run_registered(failing, recording_config(), None, &ctx)
            .await
            .unwrap_err();
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    /// A tool whose failure is [`ToolError::AmbiguousSideEffect`] (noetl-tools
    /// 6.4.0: a Pub/Sub `publish` that timed out or got a 5xx may already have
    /// been committed), counting its runs.
    struct AmbiguousTool {
        runs: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl ToolsRegistryTool for AmbiguousTool {
        fn name(&self) -> &'static str {
            "recording"
        }

        async fn execute(
            &self,
            _config: &ToolConfig,
            _ctx: &ToolsExecutionContext,
        ) -> std::result::Result<ToolResult, ToolError> {
            self.runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(ToolError::AmbiguousSideEffect(
                "publish timed out; it may have been committed".into(),
            ))
        }
    }

    #[tokio::test]
    async fn an_ambiguous_side_effect_is_never_retried_whatever_the_retry_block_says() {
        // The registry's retry engine (noetl-tools) owns the loop and
        // classifies the error; the bridge must not add one of its own that
        // would retry what the engine refused to.
        assert!(
            !ToolError::AmbiguousSideEffect("x".into()).is_retryable(),
            "AmbiguousSideEffect is not retryable"
        );
        let ctx = ToolsExecutionContext::default();
        for policy in [
            serde_json::json!({"max_retries": 5, "initial_delay_ms": 1, "max_delay_ms": 1}),
            // Even a policy that names its category (`execution`, the one an
            // ordinary `ExecutionFailed` shares) and every transient one.
            serde_json::json!({"max_retries": 5, "initial_delay_ms": 1, "max_delay_ms": 1,
                "retry_on": ["execution", "http", "timeout", "io"]}),
        ] {
            let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let err = run_registered(
                AmbiguousTool { runs: runs.clone() },
                recording_config(),
                Some(&retry_policy(policy.clone())),
                &ctx,
            )
            .await
            .unwrap_err();
            assert!(matches!(err, ToolError::AmbiguousSideEffect(_)), "{err}");
            assert_eq!(
                runs.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "retried under {policy}"
            );
        }
    }

    #[tokio::test]
    async fn dispatch_with_retry_runs_shell_with_a_retry_block() {
        let vars = empty_vars();
        let bridge = bridge_ctx(&vars);
        let policy = retry_policy(serde_json::json!({"max_retries": 1, "initial_delay_ms": 1}));
        let tool = Tool::Shell {
            command: None,
            cmds: CmdsList::Multiple(vec!["echo one".into(), "echo two".into()]),
            cwd: None,
            env: HashMap::new(),
            timeout_seconds: None,
            shell: None,
            capture: None,
        };
        let outcome = dispatch_with_retry(&tool, &bridge, Some(&policy)).await.unwrap();
        assert_eq!(shell_test_stdout(&outcome), "two\n");
    }

    #[tokio::test]
    async fn dispatch_via_registry_unsupported_errors() {
        let vars = empty_vars();
        let bridge = bridge_ctx(&vars);
        let tool = Tool::Unsupported;
        let err = dispatch_via_registry(&tool, &bridge).await.unwrap_err();
        assert!(err.to_string().contains("unsupported"));
    }

    // ---- PR-2c-3 — Tool::Rhai bridge integration ---------------------

    #[tokio::test]
    async fn dispatch_rhai_evaluates_simple_arithmetic() {
        let vars = empty_vars();
        let bridge = bridge_ctx(&vars);
        let tool = Tool::Rhai {
            code: "let x = 40; let y = 2; (x + y).to_string()".into(),
            args: HashMap::new(),
        };
        let outcome = dispatch_via_registry(&tool, &bridge).await.unwrap();
        assert_eq!(outcome.result, Some("42".into()));
    }

    #[tokio::test]
    async fn dispatch_rhai_reads_workload_variable_via_scope() {
        // `to_tools_context_for_rhai` groups the CLI's flat
        // `workload.region` key into a nested `workload` Map.
        // Rhai's `workload.region` then resolves as field access.
        let vars: HashMap<String, String> = [("workload.region".into(), "us-west-1".into())].into();
        let bridge = bridge_ctx(&vars);
        let tool = Tool::Rhai {
            code: r#"workload.region.to_string()"#.into(),
            args: HashMap::new(),
        };
        let outcome = dispatch_via_registry(&tool, &bridge).await.unwrap();
        assert_eq!(outcome.result, Some("us-west-1".into()));
    }

    #[tokio::test]
    async fn dispatch_rhai_reads_step_result_via_field_access() {
        // Step results in the CLI surface as `<step>.result` keys.
        // The nested-shape adapter groups them under a step-named map.
        let vars: HashMap<String, String> = [
            ("check_health.result".into(), "ok".into()),
            ("check_health.status".into(), "200".into()),
        ]
        .into();
        let bridge = bridge_ctx(&vars);
        let tool = Tool::Rhai {
            code: r#"check_health.result.to_string()"#.into(),
            args: HashMap::new(),
        };
        let outcome = dispatch_via_registry(&tool, &bridge).await.unwrap();
        assert_eq!(outcome.result, Some("ok".into()));
    }

    #[test]
    fn to_tools_context_for_rhai_groups_workload_prefix() {
        let vars: HashMap<String, String> = [
            ("workload.region".into(), "us-west-1".into()),
            ("workload.tier".into(), "prod".into()),
            ("vars.timeout".into(), "30".into()),
            ("step_a.result".into(), "done".into()),
            ("toplevel".into(), "kept_at_root".into()),
        ]
        .into();
        let bridge = bridge_ctx(&vars);
        let ctx = to_tools_context_for_rhai(&bridge);

        let workload = ctx
            .variables
            .get("workload")
            .expect("workload group should exist")
            .as_object()
            .expect("workload should be an object");
        assert_eq!(workload.get("region"), Some(&serde_json::json!("us-west-1")));
        assert_eq!(workload.get("tier"), Some(&serde_json::json!("prod")));

        let vars_map = ctx.variables.get("vars").and_then(|v| v.as_object()).unwrap();
        assert_eq!(vars_map.get("timeout"), Some(&serde_json::json!("30")));

        let step_a = ctx.variables.get("step_a").and_then(|v| v.as_object()).unwrap();
        assert_eq!(step_a.get("result"), Some(&serde_json::json!("done")));

        assert_eq!(ctx.variables.get("toplevel"), Some(&serde_json::json!("kept_at_root")));
    }

    #[tokio::test]
    async fn dispatch_rhai_string_literal_returns_unquoted() {
        let vars = empty_vars();
        let bridge = bridge_ctx(&vars);
        let tool = Tool::Rhai {
            code: r#""hello world""#.into(),
            args: HashMap::new(),
        };
        let outcome = dispatch_via_registry(&tool, &bridge).await.unwrap();
        // noetl-tools' RhaiTool returns the result through ToolResult.data
        // as a JSON value; for string results that means a JSON-quoted
        // string.  from_tools_result strips the JSON quotes when data
        // is a Value::String.
        assert_eq!(outcome.result, Some("hello world".into()));
    }

    // ---- Compiler proof: AuthConfig from playbook is still constructable
    // even though we don't pass it through to the bridge yet.  Locks in
    // the field surface so PR-2c-5 / PR-2c-8 see a deliberate gap, not
    // a missing type.
    #[test]
    fn cli_auth_config_constructs() {
        let _auth = CliAuthConfig {
            provider: "adc".into(),
            scopes: vec!["https://www.googleapis.com/auth/cloud-platform".into()],
            credential: None,
            header: None,
            ..Default::default()
        };
    }

    // ---- gcs_upload helper (R-3, noetl/ai-meta#31) ------------------
    //
    // These tests exercise `gcs_upload_with_store` — the inner path
    // shared by production (real GCS) and test (InMemory) callers.
    // The `gcs_upload` function (which builds the real GCS store from
    // env) is NOT tested here — real GCS credentials are not available
    // in CI.  The call shape (bucket → builder → store → put) is the
    // same in both paths; the InMemory tests lock in the object_store
    // API surface and the helper's error-handling contract.

    #[tokio::test]
    async fn gcs_upload_with_store_writes_data_to_object_store() {
        // Verifies the happy path: data is uploaded and can be read
        // back from the same InMemory store — proving gcs_upload_with_store
        // calls ObjectStore::put with the correct path + payload.
        use object_store::memory::InMemory;
        use object_store::ObjectStore;

        let store = Arc::new(InMemory::new());
        gcs_upload_with_store(
            Arc::clone(&store) as Arc<dyn ObjectStore>,
            "output/data.json",
            r#"{"k":"v"}"#,
        )
        .await
        .expect("upload should succeed");

        let path = StorePath::from("output/data.json");
        let retrieved = store.get(&path).await.expect("should read back uploaded object");
        let body = retrieved.bytes().await.expect("should get bytes");
        assert_eq!(body, bytes::Bytes::from(r#"{"k":"v"}"#));
    }

    #[tokio::test]
    async fn gcs_upload_with_store_overwrites_existing_key() {
        // Second upload to the same key must overwrite the first — the
        // InMemory store's put is idempotent on the key, which is the
        // same contract the real GCS object-level PUT provides.
        use object_store::memory::InMemory;
        use object_store::ObjectStore;

        let store = Arc::new(InMemory::new());
        gcs_upload_with_store(Arc::clone(&store) as Arc<dyn ObjectStore>, "data.csv", "first")
            .await
            .unwrap();
        gcs_upload_with_store(Arc::clone(&store) as Arc<dyn ObjectStore>, "data.csv", "second")
            .await
            .unwrap();

        let path = StorePath::from("data.csv");
        let body = store.get(&path).await.unwrap().bytes().await.unwrap();
        assert_eq!(body, bytes::Bytes::from("second"));
    }

    #[tokio::test]
    async fn gcs_upload_with_store_handles_nested_key_paths() {
        // GCS object keys can contain slashes (they are logical paths
        // within a bucket, not filesystem paths).  StorePath should
        // preserve the full slash-separated key.
        use object_store::memory::InMemory;
        use object_store::ObjectStore;

        let store = Arc::new(InMemory::new());
        gcs_upload_with_store(
            Arc::clone(&store) as Arc<dyn ObjectStore>,
            "runs/2026-06-01/output/result.json",
            "[]",
        )
        .await
        .unwrap();

        let path = StorePath::from("runs/2026-06-01/output/result.json");
        let body = store.get(&path).await.unwrap().bytes().await.unwrap();
        assert_eq!(body, bytes::Bytes::from("[]"));
    }

    #[tokio::test]
    async fn gcs_upload_with_store_uploads_empty_string() {
        // An empty payload is a valid GCS object — the helper must not
        // short-circuit or error on empty data.
        use object_store::memory::InMemory;
        use object_store::ObjectStore;

        let store = Arc::new(InMemory::new());
        gcs_upload_with_store(Arc::clone(&store) as Arc<dyn ObjectStore>, "empty.txt", "")
            .await
            .unwrap();

        let path = StorePath::from("empty.txt");
        let body = store.get(&path).await.unwrap().bytes().await.unwrap();
        assert_eq!(body.len(), 0);
    }

    // -----------------------------------------------------------------
    // Single-render guard (noetl/ai-meta#477)
    // -----------------------------------------------------------------

    /// Nested context, like rhai's, where a stray `{{ workload.secret }}`
    /// would actually resolve.
    fn secret_template_ctx() -> HashMap<String, serde_json::Value> {
        let mut ctx = HashMap::new();
        ctx.insert("workload".to_string(), serde_json::json!({ "secret": "S3CRET" }));
        ctx.insert("secret".to_string(), serde_json::json!("S3CRET"));
        ctx
    }

    #[test]
    fn escape_template_markers_renders_back_verbatim() {
        let engine = noetl_tools::template::TemplateEngine::new();
        let ctx = secret_template_ctx();
        for s in [
            "x {{ workload.secret }}",
            "{{secret}}",
            "{% if true %}S3CRET{% endif %}",
            "{# comment #} {{ secret }}",
            "{{{ secret }}}",
            "{{ '{' }}",
            "{% raw %}{{ secret }}{% endraw %}",
            "a { b } }} %} #} {{",
            "trailing newline {{ secret }}\n",
            "two newlines {{ secret }}\n\n",
            "\n{{ secret }}\n",
            "ünïcödé {{ secret }} ✓",
            "ends with brace {",
            "{{",
            "{{ secret }} {\"o\":{}}",
            "{{ secret }} {}}",
            "{{ secret }} {\n",
            "{{ secret }} {\r\n",
            "{%{#{{{",
        ] {
            let escaped = escape_template_markers(s);
            assert_eq!(engine.render(&escaped, &ctx).unwrap(), s, "escaped: {escaped}");
        }
    }

    #[test]
    fn a_subscription_tool_maps_every_set_field_and_registers_inline_secrets() {
        let _lock = crate::secret_scrubber::test_lock();
        let _run = crate::secret_scrubber::begin_run();
        let tool: Tool = serde_yaml::from_str(
            "kind: subscription\nsource: nats\nurl: nats://u:sub-url-pw-41d2@h:4222\npassword: sub-pass-7c1e9a\ntoken: sub-tok-90b3\nstream: S\nconsumer: C\nbatch: 5\nack: defer\nack_ids: [a1, a2]\n",
        )
        .unwrap();
        assert!(
            !format!("{tool:?}").contains("sub-pass-7c1e9a"),
            "Debug redacts the password"
        );
        let vars = empty_vars();
        let (cfg, _ctx) = subscription_tool_config(&tool, &bridge_ctx(&vars)).unwrap();
        assert_eq!(cfg.kind, "subscription");
        assert_eq!(
            cfg.config,
            serde_json::json!({
                "source": "nats", "url": "nats://u:sub-url-pw-41d2@h:4222", "password": "sub-pass-7c1e9a",
                "token": "sub-tok-90b3", "stream": "S", "consumer": "C", "batch": 5, "ack": "defer",
                "ack_ids": ["a1", "a2"]
            })
        );
        for secret in ["sub-pass-7c1e9a", "sub-tok-90b3", "sub-url-pw-41d2"] {
            let text = format!("connect failed: {secret}");
            assert!(
                !crate::secret_scrubber::scrub_str(&text).contains(secret),
                "{secret} is scrubbed"
            );
        }
    }

    #[test]
    fn a_pubsub_publish_tool_maps_every_publish_and_extend_field() {
        let vars = empty_vars();
        let publish: Tool = serde_yaml::from_str(
            "kind: subscription\nsource: pubsub\noperation: publish\nproject: p1\ntopic: orders\n\
             data: {id: 1}\ndata_encoding: json\nattributes: {kind: order.created}\nordering_key: c-7\n\
             timeout_ms: 5000\nendpoint: http://localhost:8085\n",
        )
        .unwrap();
        let (cfg, _ctx) = subscription_tool_config(&publish, &bridge_ctx(&vars)).unwrap();
        assert_eq!(cfg.kind, "subscription");
        assert_eq!(
            cfg.config,
            serde_json::json!({
                "source": "pubsub", "operation": "publish", "project": "p1", "topic": "orders",
                "data": {"id": 1}, "data_encoding": "json", "attributes": {"kind": "order.created"},
                "ordering_key": "c-7", "timeout_ms": 5000, "endpoint": "http://localhost:8085"
            })
        );
        // `subscription` is not required (and not invented) for a publish.
        assert!(cfg.config.get("subscription").is_none());

        let batch: Tool = serde_yaml::from_str(
            "kind: subscription\nsource: pubsub\noperation: publish\ntopic: projects/p/topics/t\n\
             messages: [{data: a}, {data: b, attributes: {k: v}}]\n",
        )
        .unwrap();
        let (cfg, _ctx) = subscription_tool_config(&batch, &bridge_ctx(&vars)).unwrap();
        assert_eq!(
            cfg.config["messages"],
            serde_json::json!([{"data": "a"}, {"data": "b", "attributes": {"k": "v"}}])
        );
        assert!(cfg.config.get("data").is_none(), "unset fields are left out");

        for alias in ["extend", "modify_ack_deadline", "lease_extend"] {
            let extend: Tool = serde_yaml::from_str(&format!(
                "kind: subscription\nsource: pubsub\noperation: {alias}\nproject: p1\nsubscription: s\n\
                 ack_ids: [a1, a2]\nack_id: a3\nack_deadline_seconds: 120\ntimeout_ms: 2000\n"
            ))
            .unwrap();
            let (cfg, _ctx) = subscription_tool_config(&extend, &bridge_ctx(&vars)).unwrap();
            assert_eq!(
                cfg.config,
                serde_json::json!({
                    "source": "pubsub", "operation": alias, "project": "p1", "subscription": "s",
                    "ack_ids": ["a1", "a2"], "ack_id": "a3", "ack_deadline_seconds": 120, "timeout_ms": 2000
                })
            );
        }
    }

    #[test]
    fn escape_prerendered_only_touches_marker_strings() {
        let config = ToolConfig {
            kind: "shell".to_string(),
            config: serde_json::json!({
                "cmds": ["echo plain", "echo {{ workload.secret }}"],
                "nested": { "s": "{% x %}", "n": 3, "b": true, "brace": "{ a }" },
            }),
            timeout: None,
            retry: None,
            auth: None,
        };
        let escaped = escape_prerendered(config).config;
        assert_eq!(escaped["cmds"][0], "echo plain");
        assert_eq!(escaped["cmds"][1], "echo {{ '{' }}{{ '{' }} workload.secret {{ '}' }}}");
        assert_eq!(escaped["nested"]["s"], "{{ '{' }}% x {{ '%' }}}");
        assert_eq!(escaped["nested"]["n"], 3);
        assert_eq!(escaped["nested"]["b"], true);
        assert_eq!(escaped["nested"]["brace"], "{ a }");
    }

    #[test]
    fn escaped_config_survives_tools_render_value() {
        let engine = noetl_tools::template::TemplateEngine::new();
        let original = serde_json::json!({
            "cmds": ["echo 'x {{ workload.secret }}'"],
            "body": { "msg": "{{ secret }}", "plain": "ok" },
        });
        let mut escaped = original.clone();
        escape_template_value(&mut escaped);
        let rendered = engine.render_value(&escaped, &secret_template_ctx()).unwrap();
        assert_eq!(rendered, original);
    }
}

/// `kind: object_store`: config mapping, credential lookups and leaks.  The
/// requests themselves are covered by `tests/object_store_local.rs` (in the
/// `noetl` package).
#[cfg(test)]
mod object_store_tests {
    use super::*;
    use serde_json::json;

    fn tool(yaml: &str) -> Tool {
        serde_yaml::from_str(yaml).unwrap()
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn emulator(name: &str) -> Option<String> {
        (name == "STORAGE_EMULATOR_HOST").then(|| "localhost:4443".to_string())
    }

    fn bridge<'a>(
        vars: &'a HashMap<String, String>,
        keychain_auth: Option<&'a HashMap<String, String>>,
    ) -> BridgeContext<'a> {
        BridgeContext {
            execution_id: 1,
            step: "s",
            variables: vars,
            server_url: String::new(),
            worker_id: None,
            command_id: None,
            keychain_auth,
        }
    }

    fn as_written(path: &str) -> Result<String> {
        Ok(path.to_string())
    }

    const LIST: &str = "kind: object_store\nprovider: gcs\noperation: object_list\nbucket: acme\n";

    #[test]
    fn the_config_keeps_every_key_as_written_except_the_step_s_own() {
        let t = tool(
            "kind: object_store\nname: up\nretry: {max_attempts: 2}\ninput: {a: 1}\nprovider: gcs\n\
             operation: object_put\nbucket: acme\nkey: \"007\"\ncontent: null\nauth: null\nendpoint: \"\"\n\
             timeout: 9\nmetadata: {n: 1}\nbukcet: typo\n",
        );
        let config = object_store_tool_config(&t).unwrap();
        assert_eq!(config.kind, "object_store");
        assert!(config.auth.is_none() && config.timeout.is_none() && config.retry.is_none());
        assert_eq!(
            config.config,
            json!({
                "provider": "gcs", "operation": "object_put", "bucket": "acme", "key": "007", "content": null,
                "auth": null, "endpoint": "", "timeout": 9, "metadata": {"n": 1}, "bukcet": "typo"
            })
        );
        // Absent stays absent.
        let config = object_store_tool_config(&tool(LIST)).unwrap().config;
        assert!(config.get("auth").is_none() && config.get("content").is_none());
        assert!(object_store_tool_config(&tool("kind: noop")).is_err());
    }

    #[test]
    fn debug_never_shows_a_secret_or_a_payload() {
        let t = tool(
            "kind: object_store\nprovider: s3\noperation: object_put\nbucket: acme\nkey: k\n\
             auth: {secret_access_key: S3NTINEL-a}\ncontent: S3NTINEL-b\ntokne: S3NTINEL-c\n\
             endpoint: http://u:S3NTINEL-d@h\n",
        );
        let shown = format!("{t:?}");
        assert!(!shown.contains("S3NTINEL"), "{shown}");
        assert!(shown.contains("acme") && shown.contains("tokne"), "{shown}");
        let absent = format!("{:?}", tool(LIST));
        assert!(absent.contains("auth: None"), "{absent}");
        let null = format!("{:?}", tool(&format!("{LIST}auth: null\n")));
        assert!(null.contains("auth: Some(<redacted>)"), "{null}");
    }

    #[test]
    fn only_an_alias_is_looked_up_and_never_in_emulator_mode() {
        let alias = |auth: &str, env: &dyn Fn(&str) -> Option<String>| {
            object_store_alias(&tool(&format!("{LIST}auth: {auth}\n")), env)
        };
        assert_eq!(alias("tenant_a", &no_env).as_deref(), Some("tenant_a"));
        assert_eq!(
            alias("{credential: ' tenant_a '}", &no_env).as_deref(),
            Some("tenant_a")
        );
        for literal in ["{token: tenant_a}", "{mode: none}", "{mode: gcp_adc}", "null", "''"] {
            assert_eq!(alias(literal, &no_env), None, "{literal}");
        }
        assert_eq!(alias("tenant_a", &emulator), None);
        assert_eq!(alias("{credential: tenant_a}", &emulator), None);
        // The variable is for GCS without a step endpoint only.
        let with_endpoint = tool(&format!("{LIST}auth: tenant_a\nendpoint: https://gcs.example\n"));
        assert_eq!(
            object_store_alias(&with_endpoint, &emulator).as_deref(),
            Some("tenant_a")
        );
        let s3 = tool("kind: object_store\nprovider: s3\noperation: bucket_list\nauth: tenant_a\n");
        assert_eq!(object_store_alias(&s3, &emulator).as_deref(), Some("tenant_a"));
        assert_eq!(object_store_alias(&tool(LIST), &no_env), None);
    }

    #[test]
    fn an_alias_resolves_from_the_keychain_and_an_unknown_one_is_not_echoed() {
        let _lock = crate::secret_scrubber::test_lock();
        let _run = crate::secret_scrubber::begin_run();
        let vars = HashMap::new();
        let stored = r#"{"token":"os-kc-token-51aa"}"#;
        let keychain: HashMap<String, String> = [("os_kc_alias".into(), stored.into())].into();
        let t = tool(&format!("{LIST}auth: os_kc_alias\n"));
        let call = ObjectStoreCall::resolve_with(&t, &bridge(&vars, Some(&keychain)), &as_written, &no_env).unwrap();
        let plan = object_store_tool::plan(&call.config, &call.ctx, &no_env).unwrap();
        assert_eq!(
            (plan.host.as_str(), plan.auth_mode),
            ("storage.googleapis.com", "bearer")
        );
        assert!(!crate::secret_scrubber::scrub_str("x os-kc-token-51aa").contains("51aa"));

        let pasted = tool(&format!("{LIST}auth: pasted-token-77f0\n"));
        let Err(e) = ObjectStoreCall::resolve_with(&pasted, &bridge(&vars, Some(&keychain)), &as_written, &no_env)
        else {
            panic!("an unknown alias must fail");
        };
        let e = format!("{e:#}");
        assert!(!e.contains("pasted-token-77f0"), "{e}");
        assert!(e.contains("auth: {token: ...}"), "{e}");
        // Emulator mode needs no credential at all.
        assert!(ObjectStoreCall::resolve_with(&pasted, &bridge(&vars, None), &as_written, &emulator).is_ok());
    }

    /// Codex r1 P2: the `service_account_file` of an aliased document goes
    /// through the caller's path rule before the plan and the dispatch.
    #[test]
    fn an_aliased_service_account_file_is_resolved_like_an_inline_one() {
        let _lock = crate::secret_scrubber::test_lock();
        let _run = crate::secret_scrubber::begin_run();
        let vars = HashMap::new();
        let in_playbook = |path: &str| -> Result<String> {
            let path = std::path::Path::new("/playbook/dir").join(path);
            Ok(path.to_str().unwrap().to_string())
        };
        let t = tool(&format!("{LIST}auth: os_sa_alias\n"));
        let call = |document: &str| {
            let keychain: HashMap<String, String> = [("os_sa_alias".into(), document.into())].into();
            ObjectStoreCall::resolve_with(&t, &bridge(&vars, Some(&keychain)), &in_playbook, &no_env).unwrap()
        };
        for (document, want) in [
            (
                r#"{"service_account_file":"keys/sa.json"}"#,
                "/playbook/dir/keys/sa.json",
            ),
            (
                r#" {"type":"service_account","data":{"service_account_file":"keys/sa.json","project":"p"}} "#,
                "/playbook/dir/keys/sa.json",
            ),
            (r#"{"service_account_file":"/abs/sa.json"}"#, "/abs/sa.json"),
        ] {
            let call = call(document);
            let plan = object_store_tool::plan(&call.config, &call.ctx, &no_env).unwrap();
            assert_eq!(plan.service_account_file, Some(want.into()), "{document}");
            assert_eq!(plan.auth_mode, "service_account", "{document}");
        }
        // Everything else reaches the tool byte for byte.
        for document in [
            "plain-token",
            r#"{ "token": "t",  "project": "p" }"#,
            r#"{ "service_account_file": " " }"#,
            r#"{ "service_account_file": 7 }"#,
            r#"{ "data": "x", "service_account_file": "keys/sa.json" }"#,
            r#"["service_account_file"]"#,
        ] {
            assert_eq!(
                call(document).ctx.get_secret("os_sa_alias"),
                Some(document),
                "{document}"
            );
        }
    }

    #[test]
    fn literal_and_ambient_secrets_are_registered() {
        let _lock = crate::secret_scrubber::test_lock();
        let _run = crate::secret_scrubber::begin_run();
        let vars = HashMap::new();
        let env = |name: &str| match name {
            "AWS_ACCESS_KEY_ID" => Some("AKIAEXAMPLE".to_string()),
            "AWS_SECRET_ACCESS_KEY" => Some("os-env-secret-0c1d".to_string()),
            _ => None,
        };
        let literal = tool(
            "kind: object_store\nprovider: s3\noperation: bucket_list\n\
             auth: {access_key_id: id1, secret_access_key: os-lit-secret-9e2b, session_token: os-lit-session-4d3c}\n",
        );
        ObjectStoreCall::resolve_with(&literal, &bridge(&vars, None), &as_written, &env).unwrap();
        for secret in ["os-lit-secret-9e2b", "os-lit-session-4d3c", "os-env-secret-0c1d"] {
            let text = format!("x {secret} y");
            assert!(!crate::secret_scrubber::scrub_str(&text).contains(secret), "{secret}");
        }
    }

    /// A rendered value holding template markers reaches the tool unchanged:
    /// the tool's own render must not evaluate it.
    #[test]
    fn markers_in_rendered_values_are_not_evaluated_again() {
        let vars: HashMap<String, String> = [("secret".into(), "S3NTINEL".into())].into();
        let mut t = tool(
            "kind: object_store\nprovider: gcs\noperation: object_get\nbucket: acme\nkey: k\n\
             endpoint: http://localhost:1\n",
        );
        for path in ["/d/{{ secret }}", "/d/{{ secret }}/{\"o\":{}}", "/d/{% x %} {"] {
            if let Tool::ObjectStore { fields, .. } = &mut t {
                fields.0.insert("file_path".into(), json!(path));
            }
            let call = ObjectStoreCall::resolve_with(&t, &bridge(&vars, None), &as_written, &no_env).unwrap();
            let plan = object_store_tool::plan(&call.config, &call.ctx, &no_env).unwrap();
            assert_eq!(plan.file.unwrap().0, std::path::PathBuf::from(path));
        }
    }

    #[test]
    fn the_tool_is_shared_per_runtime() {
        let runtime = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        };
        let (a, b) = (runtime(), runtime());
        let a1 = a.block_on(async { shared_object_store_registry().0 });
        let a2 = a.block_on(async { shared_object_store_registry().0 });
        let b1 = b.block_on(async { shared_object_store_registry().0 });
        assert!(Arc::ptr_eq(&a1, &a2));
        assert!(!Arc::ptr_eq(&a1, &b1));
    }
}

/// `kind: postgres` (noetl/cli#145): connection resolution and the params
/// pass-through.  No database needed; the live test is
/// `tests/postgres_live.rs` (in the `noetl` package).
#[cfg(test)]
mod postgres_tests {
    use super::*;
    use std::str::FromStr;

    const TRICKY_PW: &str = "p@ss:/w'o\\rd #?& x";

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn parse(cs: &str) -> tokio_postgres::Config {
        tokio_postgres::Config::from_str(cs).unwrap_or_else(|e| panic!("tokio-postgres refused the string: {e}"))
    }

    fn host_of(cfg: &tokio_postgres::Config) -> String {
        match &cfg.get_hosts()[0] {
            tokio_postgres::config::Host::Tcp(h) => h.clone(),
            #[cfg(unix)]
            tokio_postgres::config::Host::Unix(p) => p.display().to_string(),
        }
    }

    fn assert_conn(cs: &str, host: &str, port: u16, user: &str, password: Option<&str>, db: &str) {
        let cfg = parse(cs);
        assert_eq!(host_of(&cfg), host, "{cs}");
        assert_eq!(cfg.get_ports(), &[port], "{cs}");
        assert_eq!(cfg.get_user(), Some(user), "{cs}");
        assert_eq!(cfg.get_password(), password.map(str::as_bytes), "password");
        assert_eq!(cfg.get_dbname(), Some(db), "{cs}");
    }

    fn bridge(vars: &HashMap<String, String>) -> BridgeContext<'_> {
        BridgeContext {
            execution_id: 0,
            step: "pg",
            variables: vars,
            server_url: String::new(),
            worker_id: None,
            command_id: None,
            keychain_auth: None,
        }
    }

    fn pg_tool(params: Vec<serde_json::Value>, connection_string: &str) -> Tool {
        Tool::Postgres {
            command: Some("INSERT INTO t (a) VALUES ($1)".into()),
            query: None,
            params,
            auth: None,
            credential: None,
            connection_string: Some(connection_string.into()),
            host: None,
            port: None,
            database: None,
            user: None,
            password: None,
            schema: None,
            as_objects: None,
        }
    }

    #[test]
    fn decodes_the_issue_step() {
        let yaml = r#"
kind: postgres
auth: app_db
query: |
  INSERT INTO records (tenant_id, raw_data) SELECT $1, e FROM jsonb_array_elements($2::text::jsonb -> 'data') AS e
params: ["{{ tenant_id }}", "{{ fetch.body }}"]
"#;
        match serde_yaml::from_str::<Tool>(yaml).unwrap() {
            Tool::Postgres {
                auth, query, params, ..
            } => {
                assert_eq!(auth.as_deref(), Some("app_db"));
                assert!(query.unwrap().starts_with("INSERT INTO records"));
                assert_eq!(params.len(), 2);
            }
            other => panic!("expected postgres, got {other:?}"),
        }
        let port: Tool = serde_yaml::from_str("kind: postgres\ncommand: select 1\nport: \"6543\"\n").unwrap();
        assert!(matches!(port, Tool::Postgres { port: Some(_), .. }));
    }

    #[test]
    fn sql_is_command_or_query_exactly_once() {
        assert_eq!(postgres_sql(Some("select 1"), None).unwrap(), "select 1");
        assert_eq!(postgres_sql(None, Some("select 2")).unwrap(), "select 2");
        assert!(postgres_sql(Some("a"), Some("b"))
            .unwrap_err()
            .to_string()
            .contains("not both"));
        assert!(postgres_sql(None, None)
            .unwrap_err()
            .to_string()
            .starts_with("postgres:"));
        assert!(postgres_sql(Some(" \n"), None).is_err());
        // duckdb keeps its wording.
        assert_eq!(
            duckdb_sql(None, None).unwrap_err().to_string(),
            "duckdb: the step has no SQL; set `command:` (or its alias `query:`)"
        );
    }

    #[test]
    fn dsn_credential_passes_through_as_written() {
        for dsn in [
            "postgresql://app:secret@db.internal:5433/orders?application_name=noetl",
            "postgres://app@db.internal/orders",
            "host=db.internal port=5433 user=app password=secret dbname=orders",
        ] {
            let got =
                postgres_connection_string(&PgConnFields::default(), None, Some(("app_db", dsn)), &no_env).unwrap();
            assert_eq!(got, dsn);
        }
    }

    #[test]
    fn json_credential_maps_prefixed_and_unprefixed_fields() {
        let prefixed = r#"{"type": "postgres", "db_host": "pg.local", "db_port": "6543", "db_user": "app",
                           "db_password": "s3cret", "db_name": "orders"}"#;
        let cs =
            postgres_connection_string(&PgConnFields::default(), None, Some(("app_db", prefixed)), &no_env).unwrap();
        assert_conn(&cs, "pg.local", 6543, "app", Some("s3cret"), "orders");

        let unprefixed =
            r#"{"host": "pg2", "port": 5544, "user": "u", "password": "p", "dbname": "d", "sslmode": "prefer"}"#;
        let cs = postgres_connection_string(&PgConnFields::default(), None, Some(("x", unprefixed)), &no_env).unwrap();
        assert_conn(&cs, "pg2", 5544, "u", Some("p"), "d");
        assert!(cs.ends_with("sslmode=prefer"), "{cs}");

        // Prefixed wins over unprefixed, as in the worker's map order.
        let both = r#"{"db_host": "prefixed", "host": "plain", "database": "db1", "dbname": "db2"}"#;
        let cs = postgres_connection_string(&PgConnFields::default(), None, Some(("x", both)), &no_env).unwrap();
        let cfg = parse(&cs);
        assert_eq!(host_of(&cfg), "prefixed");
        assert_eq!(cfg.get_dbname(), Some("db1"));
    }

    #[test]
    fn explicit_step_fields_override_the_credential() {
        let explicit = PgConnFields {
            port: Some(6543),
            database: Some("override_db".into()),
            ..Default::default()
        };
        let json =
            r#"{"db_host": "pg.local", "db_port": 5432, "db_user": "app", "db_password": "pw", "db_name": "orders"}"#;
        let cs = postgres_connection_string(&explicit, None, Some(("c", json)), &no_env).unwrap();
        assert_conn(&cs, "pg.local", 6543, "app", Some("pw"), "override_db");

        // Over a DSN credential: decomposed, overridden, rebuilt.
        let dsn = "postgresql://app:pw@pg.local:5432/orders";
        let cs = postgres_connection_string(&explicit, None, Some(("c", dsn)), &no_env).unwrap();
        assert_conn(&cs, "pg.local", 6543, "app", Some("pw"), "override_db");

        // But NOT over the step's own connection_string: as on the worker it
        // is authoritative and passed unchanged (the fields are ignored and
        // `noetl dsl validate` names them).
        let cs = postgres_connection_string(&explicit, Some(dsn), None, &no_env).unwrap();
        assert_eq!(cs, dsn);
    }

    #[test]
    fn without_a_credential_the_pg_environment_is_the_base() {
        let env: HashMap<&str, &str> = [
            ("PGHOST", "envhost"),
            ("PGPORT", "6000"),
            ("PGUSER", "envuser"),
            ("PGPASSWORD", "envpw"),
            ("PGDATABASE", "envdb"),
            ("PGSSLMODE", "disable"),
        ]
        .into_iter()
        .collect();
        let env = |k: &str| env.get(k).map(|v| v.to_string());
        let cs = postgres_connection_string(&PgConnFields::default(), None, None, &env).unwrap();
        assert_conn(&cs, "envhost", 6000, "envuser", Some("envpw"), "envdb");
        assert!(cs.ends_with("sslmode=disable"), "{cs}");

        let explicit = PgConnFields {
            host: Some("stephost".into()),
            ..Default::default()
        };
        let cs = postgres_connection_string(&explicit, None, None, &env).unwrap();
        assert_conn(&cs, "stephost", 6000, "envuser", Some("envpw"), "envdb");
    }

    #[test]
    fn nothing_set_uses_the_tool_defaults() {
        let cs = postgres_connection_string(&PgConnFields::default(), None, None, &no_env).unwrap();
        assert_conn(&cs, "localhost", 5432, "postgres", None, "postgres");
    }

    #[test]
    fn any_password_survives_the_key_value_string() {
        for pw in [TRICKY_PW, "'", "\\", "a b", "{{ x }}", "%40%2F", "trailing\\"] {
            let explicit = PgConnFields {
                password: Some(pw.to_string()),
                user: Some("o'neil".into()),
                ..Default::default()
            };
            let cs = postgres_connection_string(&explicit, None, None, &no_env).unwrap();
            assert_conn(&cs, "localhost", 5432, "o'neil", Some(pw), "postgres");
        }
        let json = serde_json::json!({"host": "h", "user": "u", "password": TRICKY_PW, "database": "d"}).to_string();
        let cs = postgres_connection_string(&PgConnFields::default(), None, Some(("c", &json)), &no_env).unwrap();
        assert_conn(&cs, "h", 5432, "u", Some(TRICKY_PW), "d");
    }

    /// The TLS options of a connection string, as noetl-tools will read them
    /// (a later occurrence wins).
    fn tls_of(cs: &str) -> PgConnFields {
        let mut out = PgConnFields::default();
        for (k, v) in pg_dsn_options(cs).unwrap_or_else(|| panic!("untokenizable: {cs}")) {
            if let Some(slot) = out.tls_slot(&k) {
                *slot = Some(v);
            }
        }
        out
    }

    fn tls(mode: Option<&str>, root: Option<&str>, cert: Option<&str>, key: Option<&str>) -> PgConnFields {
        PgConnFields {
            sslmode: mode.map(str::to_string),
            sslrootcert: root.map(str::to_string),
            sslcert: cert.map(str::to_string),
            sslkey: key.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn every_libpq_sslmode_is_accepted_from_a_json_credential() {
        for (given, canonical) in [
            ("disable", "disable"),
            ("allow", "allow"),
            ("prefer", "prefer"),
            ("require", "require"),
            ("verify-ca", "verify-ca"),
            ("verify-full", "verify-full"),
            (" Verify-Full ", "verify-full"),
        ] {
            let json = serde_json::json!({
                "host": "h", "user": "u", "password": TRICKY_PW, "database": "d",
                "sslmode": given, "sslrootcert": "/etc/pg ca/root.pem",
            })
            .to_string();
            let cs = postgres_connection_string(&PgConnFields::default(), None, Some(("c", &json)), &no_env).unwrap();
            assert_eq!(
                tls_of(&cs),
                tls(Some(canonical), Some("/etc/pg ca/root.pem"), None, None),
                "{cs}"
            );
            // The rest still parses as tokio-postgres will see it.
            assert_conn(&pg_strip_tls(&cs).unwrap(), "h", 5432, "u", Some(TRICKY_PW), "d");
        }
        // Client certificate + key, and the `data` keychain shape.
        let json = r#"{"type": "postgres", "data": {"db_host": "h", "sslmode": "verify-full",
                       "sslrootcert": "/ca.pem", "sslcert": "/client.pem", "sslkey": "/client.key"}}"#;
        let cs = postgres_connection_string(&PgConnFields::default(), None, Some(("c", json)), &no_env).unwrap();
        assert_eq!(
            tls_of(&cs),
            tls(
                Some("verify-full"),
                Some("/ca.pem"),
                Some("/client.pem"),
                Some("/client.key")
            )
        );
        // A blank TLS field counts as unset (plaintext, as before).
        let json = r#"{"host": "h", "sslmode": "", "sslrootcert": " "}"#;
        let cs = postgres_connection_string(&PgConnFields::default(), None, Some(("c", json)), &no_env).unwrap();
        assert_eq!(tls_of(&cs), PgConnFields::default(), "{cs}");
        // TLS keys alone are not a connection.
        let err = postgres_connection_string(
            &PgConnFields::default(),
            None,
            Some(("c", r#"{"sslmode": "require"}"#)),
            &no_env,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("no postgres connection field"), "{err}");
    }

    #[test]
    fn tls_dsns_pass_through_as_written() {
        for dsn in [
            "postgresql://u:hunter2@h:5433/d?sslmode=verify-full&sslrootcert=%2Fetc%2Fca.pem",
            "postgresql://u:hunter2@h/d?application_name=x&sslmode=require",
            "postgres://u@h/d?sslmode=allow",
            "host=h user=u password=hunter2 sslmode = 'verify-ca' sslrootcert=/ca.pem",
            "host=h sslmode=verify-full sslrootcert=system sslcert=/c.pem sslkey=/c.key",
        ] {
            let got = postgres_connection_string(&PgConnFields::default(), Some(dsn), None, &no_env).unwrap();
            assert_eq!(got, dsn);
            let got = postgres_connection_string(&PgConnFields::default(), None, Some(("c", dsn)), &no_env).unwrap();
            assert_eq!(got, dsn);
        }
        let cs = "postgresql://u:hunter2@h:5433/d?sslmode=verify-full&sslrootcert=%2Fetc%2Fca.pem";
        assert_eq!(tls_of(cs), tls(Some("verify-full"), Some("/etc/ca.pem"), None, None));
        assert_eq!(pg_strip_tls(cs).unwrap(), "postgresql://u:hunter2@h:5433/d");
        assert_eq!(
            pg_strip_tls("postgresql://u:p@h/d?application_name=x&sslmode=require").unwrap(),
            "postgresql://u:p@h/d?application_name=x"
        );
        // Empty query pairs (a trailing `&`, `&&`) are skipped, not malformed.
        assert_eq!(
            pg_strip_tls("postgresql://u:p@h/d?application_name=x&&sslmode=require&").unwrap(),
            "postgresql://u:p@h/d?application_name=x"
        );
        assert_eq!(
            pg_dsn_password("postgresql://u:hunter2@h/d?sslmode=require&")
                .as_deref()
                .map(String::as_str),
            Some("hunter2")
        );
        let got = postgres_connection_string(
            &PgConnFields::default(),
            Some("postgresql://u:p@h/d?sslmode=require&"),
            None,
            &no_env,
        )
        .unwrap();
        assert_eq!(got, "postgresql://u:p@h/d?sslmode=require");
    }

    #[test]
    fn tls_from_the_pg_environment() {
        let env: HashMap<&str, &str> = [
            ("PGHOST", "envhost"),
            ("PGPASSWORD", "envpw"),
            ("PGSSLMODE", "verify-full"),
            ("PGSSLROOTCERT", "/ca.pem"),
            ("PGSSLCERT", "/client.pem"),
            ("PGSSLKEY", "/client.key"),
        ]
        .into_iter()
        .collect();
        let env = |k: &str| env.get(k).map(|v| v.to_string());
        let cs = postgres_connection_string(&PgConnFields::default(), None, None, &env).unwrap();
        assert_conn(
            &pg_strip_tls(&cs).unwrap(),
            "envhost",
            5432,
            "postgres",
            Some("envpw"),
            "postgres",
        );
        assert_eq!(
            tls_of(&cs),
            tls(
                Some("verify-full"),
                Some("/ca.pem"),
                Some("/client.pem"),
                Some("/client.key")
            )
        );
        // PG* TLS is not read when a credential is the source.
        let env = |k: &str| (k == "PGSSLMODE").then(|| "verify-full".to_string());
        let cs = postgres_connection_string(&PgConnFields::default(), None, Some(("c", "host=h")), &env).unwrap();
        assert_eq!(cs, "host=h");
    }

    #[test]
    fn json_tls_fields_override_a_dsn_held_in_the_credential() {
        let json = r#"{"url": "postgresql://u:p@h/d?sslmode=require", "sslmode": "verify-full", "sslrootcert": "/ca dir/ca.pem"}"#;
        let cs = postgres_connection_string(&PgConnFields::default(), None, Some(("c", json)), &no_env).unwrap();
        assert_eq!(
            cs,
            "postgresql://u:p@h/d?sslmode=require&sslmode=verify-full&sslrootcert=%2Fca%20dir%2Fca.pem"
        );
        assert_eq!(
            tls_of(&cs),
            tls(Some("verify-full"), Some("/ca dir/ca.pem"), None, None)
        );

        let json = r#"{"dsn": "host=h password=p", "sslmode": "require"}"#;
        let cs = postgres_connection_string(&PgConnFields::default(), None, Some(("c", json)), &no_env).unwrap();
        assert_eq!(cs, "host=h password=p sslmode=require");

        // With explicit step fields the DSN is rebuilt and keeps its TLS.
        let explicit = PgConnFields {
            port: Some(6543),
            ..Default::default()
        };
        let json = r#"{"url": "postgresql://u:p@h/d?sslrootcert=%2Fca.pem", "sslmode": "verify-full"}"#;
        let cs = postgres_connection_string(&explicit, None, Some(("c", json)), &no_env).unwrap();
        assert_conn(&pg_strip_tls(&cs).unwrap(), "h", 6543, "u", Some("p"), "d");
        assert_eq!(tls_of(&cs), tls(Some("verify-full"), Some("/ca.pem"), None, None));
    }

    #[test]
    fn bad_tls_settings_are_refused_without_secrets() {
        let json = serde_json::json!({"host": "h", "password": TRICKY_PW, "sslmode": "hunter2"}).to_string();
        let err = postgres_connection_string(&PgConnFields::default(), None, Some(("c", &json)), &no_env)
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown sslmode") && err.contains("verify-full"), "{err}");
        assert!(!err.contains(TRICKY_PW) && !err.contains("hunter2"), "leaked: {err}");

        for dsn in [
            "postgresql://u:hunter2@h/d?sslmode=hunter2",
            "host=h user=u password=hunter2 sslmode='hunter2'",
            "postgresql://u:hunter2@h/d?sslmode=",
        ] {
            for (cs, cred) in [(Some(dsn), None), (None, Some(("c", dsn)))] {
                let err = postgres_connection_string(&PgConnFields::default(), cs, cred, &no_env)
                    .unwrap_err()
                    .to_string();
                assert!(err.contains("unknown sslmode"), "{dsn}: {err}");
                assert!(!err.contains("hunter2"), "password leaked: {err}");
            }
        }
        let env = |k: &str| (k == "PGSSLMODE").then(|| "hunter2".to_string());
        let err = postgres_connection_string(&PgConnFields::default(), None, None, &env)
            .unwrap_err()
            .to_string();
        assert!(err.contains("the PG* environment") && !err.contains("hunter2"), "{err}");

        // sslcert without sslkey (and the other way round).
        for dsn in [
            "host=h password=hunter2 sslmode=verify-full sslcert=/c.pem",
            "postgresql://u:hunter2@h/d?sslkey=%2Fc.key",
        ] {
            let err = postgres_connection_string(&PgConnFields::default(), Some(dsn), None, &no_env)
                .unwrap_err()
                .to_string();
            assert!(err.contains("sslcert / sslkey") && !err.contains("hunter2"), "{err}");
        }
    }

    #[test]
    fn tls_dsn_passwords_are_still_found_for_the_scrubber() {
        for dsn in [
            "postgresql://u:hunter2@h/d?sslmode=verify-full&sslrootcert=%2Fca.pem",
            "host=h user=u password=hunter2 sslmode=verify-ca sslrootcert='/ca.pem'",
            "host=h password='hunter2' sslmode=allow",
        ] {
            assert_eq!(
                pg_dsn_password(dsn).as_deref().map(String::as_str),
                Some("hunter2"),
                "{dsn}"
            );
        }
        // File paths are not secrets.
        for key in ["sslmode", "sslrootcert", "sslcert", "sslkey", "ssl_key"] {
            assert!(!crate::local_credentials::is_sensitive_key(key), "{key}");
        }
    }

    /// The noetl-tools config and context of a `connection_string:` step.
    fn pg_config(connection_string: &str) -> (ToolConfig, ToolsExecutionContext) {
        let vars = HashMap::new();
        let no_resolve = |_: &str| -> Result<String> { panic!("no alias here") };
        postgres_tool_config_with(
            &pg_tool(vec![], connection_string),
            &bridge(&vars),
            &no_env,
            &no_resolve,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn pools_are_shared_per_resolved_params_and_cleared_at_run_end() {
        // A private cache (the process-wide one is shared with other tests).
        // Nothing listens on port 1: each dispatch fails to connect, but the
        // pool is created (and cached) before the first connection attempt.
        let pools = crate::postgres_pools::PgPools::new(8, None);
        let run = pools.begin_run();
        let dispatch = |cs: &'static str| {
            let tool = pools.tool();
            async move {
                let (config, ctx) = pg_config(cs);
                let err = run_registered(tool, config, None, &ctx).await.unwrap_err().to_string();
                assert!(!err.contains("hunter"), "password leaked: {err}");
            }
        };
        dispatch("postgresql://u:hunter1@127.0.0.1:1/d").await;
        assert_eq!(pools.pool_count(), 1);
        // The same parameters (here spelled as key=value) reuse that pool.
        dispatch("postgresql://u:hunter1@127.0.0.1:1/d").await;
        dispatch("host=127.0.0.1 port=1 user=u password=hunter1 dbname=d").await;
        assert_eq!(pools.pool_count(), 1);
        // Another password, or other TLS options, never share it.
        dispatch("postgresql://u:hunter2@127.0.0.1:1/d").await;
        assert_eq!(pools.pool_count(), 2);
        dispatch("postgresql://u:hunter1@127.0.0.1:1/d?sslmode=prefer").await;
        assert_eq!(pools.pool_count(), 3);
        // Run end (the last guard): every pool is dropped (idle connections
        // close; checked-out ones close when returned).
        drop(run);
        assert_eq!(pools.pool_count(), 0);

        // The size bound holds (least recently used evicted).
        let small = crate::postgres_pools::PgPools::new(2, None);
        for cs in [
            "postgresql://u:a@127.0.0.1:1/d",
            "postgresql://u:b@127.0.0.1:1/d",
            "postgresql://u:c@127.0.0.1:1/d",
        ] {
            let (config, ctx) = pg_config(cs);
            run_registered(small.tool(), config, None, &ctx).await.unwrap_err();
        }
        assert_eq!(small.pool_count(), 2);
    }

    #[test]
    fn a_guard_from_another_runtime_drops_the_cached_pools() {
        // As above: nothing listens on port 1, but the pool is cached.
        let pools = crate::postgres_pools::PgPools::new(8, None);
        let runtime = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        };
        let (rt_a, rt_b) = (runtime(), runtime());
        let outer = rt_a.block_on(async {
            let run = pools.begin_run();
            let (config, ctx) = pg_config("postgresql://u:hunter1@127.0.0.1:1/d");
            run_registered(pools.tool(), config, None, &ctx).await.unwrap_err();
            run
        });
        assert_eq!(pools.pool_count(), 1);
        // A run begun on another runtime while `outer` is active must not
        // see pools opened on runtime A.
        let other = rt_b.block_on(async { pools.begin_run() });
        assert_eq!(pools.pool_count(), 0);
        assert_eq!(pools.active_runs(), 2);
        drop((outer, other));
        assert_eq!(pools.active_runs(), 0);
    }

    #[test]
    fn errors_never_show_the_password_or_the_dsn() {
        let cases = [
            // malformed DSN
            "postgresql://u:hunter2@h:notaport/d",
            "host=h password=hunter2 port=",
            // neither DSN nor JSON
            "hunter2",
            // broken JSON
            "{\"password\": \"hunter2\"",
        ];
        for raw in cases {
            let err = postgres_connection_string(&PgConnFields::default(), None, Some(("c", raw)), &no_env)
                .unwrap_err()
                .to_string();
            assert!(!err.contains("hunter2"), "password leaked for {raw:?}: {err}");
            assert!(err.contains("credential `c`"), "{err}");
        }
        let json = r#"{"password": {"nested": "hunter2"}}"#;
        let err = postgres_connection_string(&PgConnFields::default(), None, Some(("c", json)), &no_env)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("`password` must be a string") && !err.contains("hunter2"),
            "{err}"
        );

        let port = r#"{"db_port": "54x2"}"#;
        let err = postgres_connection_string(&PgConnFields::default(), None, Some(("c", port)), &no_env)
            .unwrap_err()
            .to_string();
        assert!(err.contains("`db_port`") && err.contains("not a port number"), "{err}");

        let fields = PgConnFields {
            password: Some("hunter2".into()),
            ..Default::default()
        };
        assert!(!format!("{fields:?}").contains("hunter2"));
    }

    #[tokio::test]
    async fn missing_alias_names_the_variable_and_tls_setup_errors_name_the_file() {
        let vars = HashMap::new();
        let mut tool = pg_tool(vec![], "");
        if let Tool::Postgres {
            auth,
            connection_string,
            ..
        } = &mut tool
        {
            *auth = Some("pg-test-145-missing-alias".into());
            *connection_string = None;
        }
        let err = dispatch_via_registry(&tool, &bridge(&vars))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("NOETL_CREDENTIAL_PG_TEST_145_MISSING_ALIAS"), "{err}");

        // TLS modes now reach the tool; a TLS setup error names the file,
        // never the password.
        let tool = pg_tool(
            vec![],
            "postgresql://u:hunter2@127.0.0.1:1/d?sslmode=verify-full&sslrootcert=%2Fno%2Fsuch%2Fca.pem",
        );
        let err = dispatch_via_registry(&tool, &bridge(&vars))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("/no/such/ca.pem") && !err.contains("hunter2"), "{err}");
    }

    #[test]
    fn auth_alias_resolves_through_the_injected_resolver() {
        // No process env is touched: the resolver and the PG* lookup are
        // injected (tests run in parallel).
        let vars = HashMap::new();
        let mut tool = pg_tool(vec![], "");
        if let Tool::Postgres {
            credential,
            connection_string,
            port,
            ..
        } = &mut tool
        {
            *credential = Some("pg-test-145-env-alias".into());
            *connection_string = None;
            *port = Some(serde_yaml::Value::String("7001".into()));
        }
        let resolve = |alias: &str| -> Result<String> {
            assert_eq!(alias, "pg-test-145-env-alias");
            Ok(r#"{"db_host": "envcred", "db_port": "7000", "db_user": "u", "db_name": "d"}"#.to_string())
        };
        // PG* must not be read when an alias is set.
        let env = |k: &str| -> Option<String> { panic!("PG* read with a credential alias: {k}") };
        let (config, ctx) = postgres_tool_config_with(&tool, &bridge(&vars), &env, &resolve).unwrap();
        let rendered = noetl_tools::template::TemplateEngine::new()
            .render_value(&config.config, &ctx.to_template_context())
            .unwrap();
        assert_conn(
            rendered["connection_string"].as_str().unwrap(),
            "envcred",
            7001,
            "u",
            None,
            "d",
        );
        for k in ["auth", "credential", "host", "port", "user", "password", "database"] {
            assert!(
                config.config.get(k).is_none(),
                "`{k}` handed to the tool: {}",
                config.config
            );
        }

        // With neither alias nor connection_string, the injected PG* lookup.
        let env = |k: &str| (k == "PGHOST").then(|| "from-env".to_string());
        let no_resolve = |_: &str| -> Result<String> { panic!("resolver called without an alias") };
        let mut plain = pg_tool(vec![], "");
        if let Tool::Postgres { connection_string, .. } = &mut plain {
            *connection_string = None;
        }
        let (config, ctx) = postgres_tool_config_with(&plain, &bridge(&vars), &env, &no_resolve).unwrap();
        let rendered = noetl_tools::template::TemplateEngine::new()
            .render_value(&config.config, &ctx.to_template_context())
            .unwrap();
        assert_conn(
            rendered["connection_string"].as_str().unwrap(),
            "from-env",
            5432,
            "postgres",
            None,
            "postgres",
        );
    }

    #[test]
    fn connection_source_is_validated_before_it_is_shown() {
        use PgConnSource as S;
        assert_eq!(
            postgres_connection_source(Some("app_db"), Some("other"), None).unwrap(),
            S::Credential {
                field: "auth",
                alias: "app_db"
            }
        );
        assert_eq!(
            postgres_connection_source(None, Some("app_db"), None).unwrap(),
            S::Credential {
                field: "credential",
                alias: "app_db"
            }
        );
        assert_eq!(
            postgres_connection_source(None, None, Some("host=h")).unwrap(),
            S::ConnectionString
        );
        // Presence, not value: an empty connection_string is still the
        // source (and refused later as empty).
        assert_eq!(
            postgres_connection_source(None, None, Some("  ")).unwrap(),
            S::ConnectionString
        );
        assert_eq!(postgres_connection_source(None, None, None).unwrap(), S::FieldsAndEnv);
        assert_eq!(S::ConnectionString.to_string(), "connection_string");
        assert_eq!(
            S::Credential {
                field: "auth",
                alias: "app_db"
            }
            .to_string(),
            "credential `app_db`"
        );

        // connection_string wins over an alias, as on the worker; the alias
        // is not even validated (so a junk one is never shown).
        assert_eq!(
            postgres_connection_source(Some("postgresql://u:hunter2@h/d"), None, Some("host=h")).unwrap(),
            S::ConnectionString
        );

        // A DSN pasted into `auth:` / `credential:` is never echoed.
        for (auth, credential, field) in [
            (Some("postgresql://u:hunter2@h/d"), None, "`auth:`"),
            (None, Some("host=h password=hunter2"), "`credential:`"),
            (Some("hunter2 secret"), None, "`auth:`"),
        ] {
            let err = postgres_connection_source(auth, credential, None)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(field) && err.contains("not a valid credential alias"),
                "{err}"
            );
            assert!(!err.contains("hunter2"), "alias value leaked: {err}");
        }
    }

    #[tokio::test]
    async fn dispatch_refuses_an_invalid_alias_without_echoing_it() {
        let vars = HashMap::new();
        let mut tool = pg_tool(vec![], "");
        if let Tool::Postgres {
            auth,
            connection_string,
            ..
        } = &mut tool
        {
            *auth = Some("postgresql://u:hunter2@h/d".into());
            *connection_string = None;
        }
        let err = format!("{:#}", dispatch_via_registry(&tool, &bridge(&vars)).await.unwrap_err());
        assert!(err.contains("not a valid credential alias"), "{err}");
        assert!(!err.contains("hunter2"), "{err}");
    }

    #[test]
    fn port_errors_never_show_the_value() {
        let json = r#"{"db_port": "hunter2"}"#;
        let err = postgres_connection_string(&PgConnFields::default(), None, Some(("c", json)), &no_env)
            .unwrap_err()
            .to_string();
        assert!(err.contains("`db_port`") && err.contains("not a port number"), "{err}");
        assert!(!err.contains("hunter2"), "{err}");
        let env = |k: &str| (k == "PGPORT").then(|| "hunter2".to_string());
        let err = postgres_connection_string(&PgConnFields::default(), None, None, &env)
            .unwrap_err()
            .to_string();
        assert!(err.contains("`PGPORT`") && !err.contains("hunter2"), "{err}");
        let vars = HashMap::new();
        let mut tool = pg_tool(vec![], "host=h");
        if let Tool::Postgres { port, .. } = &mut tool {
            *port = Some(serde_yaml::Value::String("hunter2".into()));
        }
        let err = postgres_tool_config(&tool, &bridge(&vars)).unwrap_err().to_string();
        assert!(err.contains("`port`") && !err.contains("hunter2"), "{err}");
    }

    #[test]
    fn sslmode_is_read_key_aware_and_kept_when_rebuilding() {
        let override_port = PgConnFields {
            port: Some(6543),
            ..Default::default()
        };
        // A quoted password that *contains* `sslmode=disable` does not hide
        // the real `verify-full`, and the rebuilt string keeps it.
        for dsn in [
            "host=h sslmode=verify-full password='sslmode=disable'",
            "host=h password='sslmode=disable' sslmode=verify-full",
            "host=h password=x\\ sslmode=disable sslmode=verify-full",
            "postgresql://u:sslmode%3Ddisable@h/d?sslmode=verify-full",
            "postgresql://u:p@h/d?application_name=sslmode%3Ddisable&sslmode=verify-full",
        ] {
            assert_eq!(tls_of(dsn).sslmode.as_deref(), Some("verify-full"), "{dsn}");
            let cs = postgres_connection_string(&override_port, None, Some(("c", dsn)), &no_env).unwrap();
            assert_eq!(tls_of(&cs).sslmode.as_deref(), Some("verify-full"), "{dsn} -> {cs}");
            assert_eq!(parse(&pg_strip_tls(&cs).unwrap()).get_ports(), &[6543], "{cs}");
        }
        // And a password that mentions `sslmode=require` does not trip it.
        let dsn = "host=h user=u password='sslmode=require' sslmode=disable";
        let cs = postgres_connection_string(&PgConnFields::default(), Some(dsn), None, &no_env).unwrap();
        assert_eq!(cs, dsn);
        let cs = postgres_connection_string(&override_port, None, Some(("c", dsn)), &no_env).unwrap();
        let cfg = parse(&cs);
        assert_eq!(cfg.get_password(), Some("sslmode=require".as_bytes()));
        assert_eq!(cfg.get_ports(), &[6543]);
        assert_eq!(cfg.get_ssl_mode(), tokio_postgres::config::SslMode::Disable, "{cs}");

        // The rebuild keeps the mode (prefer stays prefer).
        let cs =
            postgres_connection_string(&override_port, None, Some(("c", "host=h sslmode=prefer")), &no_env).unwrap();
        assert!(cs.ends_with("sslmode=prefer"), "{cs}");
    }

    #[test]
    fn malformed_credentials_get_a_fixed_message() {
        for raw in [
            "dGVzdA==",
            "password=my secret=x",
            "host=h hunter2=x",
            "host=h password='hunter2",
            "postgresql://u:hunter2@h:notaport/d",
            "postgresql://u:p@h/d?hunter2",
        ] {
            let err = postgres_connection_string(&PgConnFields::default(), None, Some(("c", raw)), &no_env)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("credential `c` is a malformed key=value or URL connection string"),
                "{err}"
            );
            for secret in ["hunter2", "dGVzdA", "my secret", "secret=x"] {
                assert!(!err.contains(secret), "{raw:?} leaked {secret:?}: {err}");
            }
        }
    }

    #[test]
    fn tool_debug_and_the_display_config_hide_connection_material() {
        let yaml = "kind: postgres\ncommand: select 1\npassword: hunter2\n\
                    connection_string: \"postgresql://u:hunter3@h/d\"\nhost: h\n";
        let tool: Tool = serde_yaml::from_str(yaml).unwrap();
        let debug = format!("{tool:?}");
        assert!(!debug.contains("hunter2") && !debug.contains("hunter3"), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");
        let cfg = to_tools_config(&tool).config;
        let text = cfg.to_string();
        assert!(!text.contains("hunter2") && !text.contains("hunter3"), "{text}");
        assert!(cfg.get("password").is_none() && cfg.get("connection_string").is_none());
        assert_eq!(cfg["host"], "h");
    }

    /// The final config the tool sees (after noetl-tools' own render pass).
    fn tool_view(tool: &Tool, vars: &HashMap<String, String>) -> serde_json::Value {
        let (config, ctx) = postgres_tool_config(tool, &bridge(vars)).unwrap();
        noetl_tools::template::TemplateEngine::new()
            .render_value(&config.config, &ctx.to_template_context())
            .unwrap()
    }

    /// Review P1-a: string params are never retyped.  Each value must reach
    /// the tool's final config byte for byte, both written literally and
    /// substituted from a variable (`{{ v }}`), through the CLI render
    /// (`postgres_render_params`, what the runner calls) and noetl-tools'
    /// own render of the config (`PostgresTool::parse_config` is
    /// `TemplateEngine::render_value` + deserialize).
    #[test]
    fn string_params_arrive_byte_exact() {
        let json_text = "{ \"b\" : 1,\n  \"a\":\"caf\\u00e9 {{ x }} }} '\\\" \\\\ \\\\u0000\",  \"n\": 123456789012345678901234567890.10 }";
        let cases = [
            "007",
            "",
            "null",
            "None",
            "True",
            "false",
            "1.50",
            "  42  ",
            "123456789012345678901234567890",
            "[1, 2]",
            json_text,
        ];
        let mut vars = HashMap::new();
        for (i, c) in cases.iter().enumerate() {
            vars.insert(format!("v{i}"), c.to_string());
        }
        let step_results = HashMap::new();
        // Literal strings, then `{{ vN }}`, then the value with a prefix.
        let mut step_params: Vec<serde_json::Value> = cases.iter().map(|c| serde_json::json!(c)).collect();
        step_params.extend((0..cases.len()).map(|i| serde_json::json!(format!("{{{{ v{i} }}}}"))));
        step_params.extend((0..cases.len()).map(|i| serde_json::json!(format!("<{{{{ v{i} }}}}>"))));
        // Native YAML scalars keep their type.
        step_params.extend([serde_json::json!(42), serde_json::json!(true), serde_json::json!(null)]);

        let rendered = postgres_render_params(&step_params, &vars, &step_results).unwrap();
        let mut expected: Vec<serde_json::Value> = Vec::new();
        // A literal is a template too (noetl/cli#130): the JSON text's
        // unbound `{{ x }}` renders empty, the rest is kept byte for byte.
        expected.extend(cases.iter().map(|c| serde_json::json!(c.replace("{{ x }}", ""))));
        expected.extend(cases.iter().map(|c| serde_json::json!(c)));
        expected.extend(cases.iter().map(|c| serde_json::json!(format!("<{c}>"))));
        expected.extend([serde_json::json!(42), serde_json::json!(true), serde_json::json!(null)]);
        assert_eq!(rendered, expected);

        let view = tool_view(&pg_tool(rendered, "host=h user=u"), &vars);
        let got = view["params"].as_array().unwrap();
        assert_eq!(got.len(), expected.len());
        for (g, e) in got.iter().zip(&expected) {
            match e {
                serde_json::Value::String(s) => {
                    assert_eq!(g.as_str(), Some(s.as_str()), "byte-exact: {s:?} became {g}");
                }
                _ => assert_eq!(g, e),
            }
        }
        assert_eq!(view["query"], "INSERT INTO t (a) VALUES ($1)");
        assert_eq!(view["connection_string"], "host=h user=u");
        assert_eq!(view["as_objects"], true);

        // A native YAML container binds as its JSON text (its strings are
        // rendered as text inside).
        let container = vec![serde_json::json!({"k": "{{ v0 }}", "n": 1})];
        let rendered = postgres_render_params(&container, &vars, &step_results).unwrap();
        assert_eq!(rendered[0], serde_json::json!({"k": "007", "n": 1}));
        let view = tool_view(&pg_tool(rendered, "host=h"), &vars);
        assert_eq!(view["params"][0], serde_json::json!(r#"{"k":"007","n":1}"#));
    }

    /// Codex r2 #1 / #2: a parent key with dotted children (an object or
    /// array result and its fields, as the runner binds them) is its exact
    /// text in any param expression, booleans, nulls and odd spacing kept,
    /// while its fields still resolve; and the `steps` namespace is an empty
    /// map before any step completes.
    #[test]
    fn a_parent_with_children_keeps_its_exact_text_in_params() {
        let data = "{\"id\": 7 , \"ok\":true,\"gone\" :null, \"rows\":[ {\"n\":1} ,false ]}";
        let rows = "[ {\"n\":1} ,false ]";
        let mut vars = HashMap::new();
        for (k, v) in [
            ("fetch.data", data),
            ("fetch.data.id", "7"),
            ("fetch.data.ok", "true"),
            ("fetch.data.gone", ""),
            ("fetch.data.rows", rows),
            ("fetch.data.rows.0", r#"{"n":1}"#),
            ("fetch.data.rows.0.n", "1"),
            ("fetch.data.rows.1", "false"),
        ] {
            vars.insert(k.to_string(), v.to_string());
        }
        let step_results = HashMap::new();
        let params: Vec<serde_json::Value> = [
            "prefix={{ fetch.data }}",
            "{{ fetch.data | string }}",
            "{{ fetch.data ~ '!' }}",
            "{{ fetch.data }}",
            "<{{ fetch.data.rows }}>",
            "{{ fetch.data.id }}/{{ fetch.data.ok }}/{{ fetch.data.rows.1 }}/[{{ fetch.data.gone }}]",
            "{{ fetch.data.rows.0.n }}",
            "{{ steps | length }} {{ steps is mapping }}",
        ]
        .iter()
        .map(|t| serde_json::json!(t))
        .collect();
        let rendered = postgres_render_params(&params, &vars, &step_results).unwrap();
        let expected = [
            format!("prefix={data}"),
            data.to_string(),
            format!("{data}!"),
            data.to_string(),
            format!("<{rows}>"),
            "7/true/false/[]".to_string(),
            "1".to_string(),
            "0 True".to_string(),
        ];
        let got: Vec<&str> = rendered.iter().map(|v| v.as_str().unwrap()).collect();
        assert_eq!(got, expected);

        let view = tool_view(&pg_tool(rendered, "host=h"), &vars);
        let arrived: Vec<&str> = view["params"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(arrived, expected, "byte-exact through the tool's own render");
    }

    /// The `{{ }}`-in-a-JSON-text hazard: the escape used for other kinds
    /// would let noetl-tools JSON-parse the text back into an object; the
    /// pass-through keeps the string.
    #[test]
    fn a_json_text_with_markers_is_not_reparsed_by_the_tool() {
        let json_text = r#"{"data": [{"note": "{{ hi }}", "q": "'\"", "bs": "\\", "nul": "\u0000", "z": 1}], "a": 2}"#;
        let vars = HashMap::new();
        let view = tool_view(&pg_tool(vec![serde_json::json!(json_text)], "host=h"), &vars);
        assert_eq!(view["params"][0], serde_json::json!(json_text));
        let escaped = escape_prerendered(ToolConfig {
            kind: "postgres".into(),
            config: serde_json::json!({ "params": [json_text] }),
            timeout: None,
            retry: None,
            auth: None,
        });
        let via_escape = noetl_tools::template::TemplateEngine::new()
            .render_value(&escaped.config, &HashMap::new())
            .unwrap();
        assert!(via_escape["params"][0].is_object(), "escape path: {via_escape}");
    }

    fn no_resolve(_: &str) -> Result<String> {
        panic!("credential resolver called")
    }

    #[test]
    fn postgres_secrets_are_registered_with_the_scrubber() {
        use crate::secret_scrubber::{begin_run, scrub_str, test_lock};
        let _s = test_lock();
        let _g = begin_run();
        // Step `password:` over the PG* environment (PGPASSWORD too).
        let tool = with_fields(|t| {
            if let Tool::Postgres { password, user, .. } = t {
                *password = Some("step-pw-'q".into());
                *user = Some("app".into());
            }
        });
        let env = |k: &str| (k == "PGPASSWORD").then(|| "env-pgpassword-1".to_string());
        let dsn = final_dsn(&tool, &env, &no_resolve).unwrap();
        assert_eq!(scrub_str("x step-pw-'q y"), "x [REDACTED] y");
        assert_eq!(scrub_str("x env-pgpassword-1 y"), "x [REDACTED] y");
        // The quoted form inside the final connection string, too.
        assert!(!scrub_str(&dsn).contains("step-pw"), "{}", scrub_str(&dsn));
        assert_eq!(scrub_str("user app"), "user app");

        // A step `connection_string:`: the DSN and its password.
        let tool = pg_tool(vec![], "postgresql://app:cs-pass-55@db.internal/orders");
        final_dsn(&tool, &panicking_env, &no_resolve).unwrap();
        assert_eq!(scrub_str("auth cs-pass-55"), "auth [REDACTED]");
    }

    #[test]
    fn basic_auth_blocks_register_the_header_pair() {
        use crate::secret_scrubber::{begin_run, scrub_str, test_lock};
        use base64::Engine as _;
        let _s = test_lock();
        let _g = begin_run();
        let auth: ToolsAuthConfig = serde_json::from_value(serde_json::json!({
            "type": "basic", "username": "svc", "credential": "alias"
        }))
        .unwrap();
        register_tools_auth(&auth, Some("basic-secret-pw"));
        let pair = base64::engine::general_purpose::STANDARD.encode("svc:basic-secret-pw");
        assert_eq!(scrub_str(&format!("Basic {pair}")), "Basic [REDACTED]");
        assert_eq!(scrub_str("basic-secret-pw"), "[REDACTED]");
    }

    fn panicking_env(k: &str) -> Option<String> {
        panic!("PG* read: {k}")
    }

    /// The final connection string the tool sees for `tool`.
    fn final_dsn(
        tool: &Tool,
        env: &dyn Fn(&str) -> Option<String>,
        resolve: &dyn Fn(&str) -> Result<String>,
    ) -> Result<String> {
        let vars = HashMap::new();
        let (config, ctx) = postgres_tool_config_with(tool, &bridge(&vars), env, resolve)?;
        let view = noetl_tools::template::TemplateEngine::new()
            .render_value(&config.config, &ctx.to_template_context())
            .unwrap();
        Ok(view["connection_string"].as_str().unwrap().to_string())
    }

    fn with_fields(f: impl FnOnce(&mut Tool)) -> Tool {
        let mut tool = pg_tool(vec![], "");
        if let Tool::Postgres { connection_string, .. } = &mut tool {
            *connection_string = None;
        }
        f(&mut tool);
        tool
    }

    /// Item 1: key presence counts, as on the worker (`contains_key`).
    #[test]
    fn a_set_but_empty_explicit_field_still_overrides() {
        let cred = |_: &str| -> Result<String> {
            Ok(r#"{"db_host": "pg.local", "db_user": "app", "db_password": "credpw", "db_name": "orders"}"#.into())
        };
        // `password: ""` suppresses the credential's password.
        let tool = with_fields(|t| {
            if let Tool::Postgres { auth, password, .. } = t {
                *auth = Some("app_db".into());
                *password = Some("".into());
            }
        });
        let cs = final_dsn(&tool, &panicking_env, &cred).unwrap();
        assert_conn(&cs, "pg.local", 5432, "app", None, "orders");

        // Unset: the credential's password is used.
        let tool = with_fields(|t| {
            if let Tool::Postgres { auth, .. } = t {
                *auth = Some("app_db".into());
            }
        });
        assert_conn(
            &final_dsn(&tool, &panicking_env, &cred).unwrap(),
            "pg.local",
            5432,
            "app",
            Some("credpw"),
            "orders",
        );

        // A password with surrounding spaces is used as is, never trimmed.
        let tool = with_fields(|t| {
            if let Tool::Postgres { auth, password, .. } = t {
                *auth = Some("app_db".into());
                *password = Some("  spaced pw  ".into());
            }
        });
        assert_conn(
            &final_dsn(&tool, &panicking_env, &cred).unwrap(),
            "pg.local",
            5432,
            "app",
            Some("  spaced pw  "),
            "orders",
        );

        // Same over a DSN credential (decomposed, overridden, rebuilt) and
        // over the PG* environment.
        let dsn = |_: &str| -> Result<String> { Ok("postgresql://app:credpw@pg.local:5433/orders".into()) };
        let tool = with_fields(|t| {
            if let Tool::Postgres {
                credential, password, ..
            } = t
            {
                *credential = Some("app_db".into());
                *password = Some("".into());
            }
        });
        assert_conn(
            &final_dsn(&tool, &panicking_env, &dsn).unwrap(),
            "pg.local",
            5433,
            "app",
            None,
            "orders",
        );
        let env = |k: &str| (k == "PGPASSWORD").then(|| "envpw".to_string());
        let tool = with_fields(|t| {
            if let Tool::Postgres { password, .. } = t {
                *password = Some("".into());
            }
        });
        assert_conn(
            &final_dsn(&tool, &env, &no_resolve).unwrap(),
            "localhost",
            5432,
            "postgres",
            None,
            "postgres",
        );
    }

    /// Item 1: `auth` is selected before `credential` by presence; an empty
    /// selected alias is an error and never falls through.
    #[test]
    fn an_empty_selected_alias_is_an_error_without_fall_through() {
        for empty in ["", "   "] {
            let tool = with_fields(|t| {
                if let Tool::Postgres { auth, credential, .. } = t {
                    *auth = Some(empty.into());
                    *credential = Some("app_db".into());
                }
            });
            let err = final_dsn(&tool, &panicking_env, &no_resolve).unwrap_err().to_string();
            assert!(err.contains("`auth:` is set but empty"), "{err}");
            assert!(err.contains("does not fall back"), "{err}");
        }
        let tool = with_fields(|t| {
            if let Tool::Postgres { credential, .. } = t {
                *credential = Some("".into());
            }
        });
        let err = final_dsn(&tool, &panicking_env, &no_resolve).unwrap_err().to_string();
        assert!(err.contains("`credential:` is set but empty"), "{err}");

        // Both set: `auth` is the one resolved.
        let tool = with_fields(|t| {
            if let Tool::Postgres { auth, credential, .. } = t {
                *auth = Some("first".into());
                *credential = Some("second".into());
            }
        });
        let resolve = |alias: &str| -> Result<String> {
            assert_eq!(alias, "first");
            Ok(r#"{"host": "h"}"#.into())
        };
        assert!(final_dsn(&tool, &panicking_env, &resolve).is_ok());
    }

    /// Item 2: `as_objects` takes a boolean or a template.
    #[test]
    fn as_objects_accepts_a_template_and_checks_the_rendered_value() {
        let decode =
            |v: &str| serde_yaml::from_str::<Tool>(&format!("kind: postgres\ncommand: select 1\nas_objects: {v}\n"));
        for ok in ["true", "false", "\"{{ workload.objects }}\"", "\"True\"", "\"false\""] {
            assert!(decode(ok).is_ok(), "{ok}: {:?}", decode(ok).err());
        }
        for bad in ["\"yes\"", "1", "[true]", "\"\""] {
            let err = decode(bad).unwrap_err().to_string();
            assert!(
                err.contains("`as_objects:` must be true, false or a template"),
                "{bad}: {err}"
            );
        }

        use serde_json::json;
        assert!(postgres_as_objects(None).unwrap());
        assert!(!postgres_as_objects(Some(&json!(false))).unwrap());
        assert!(postgres_as_objects(Some(&json!(" True "))).unwrap());
        assert!(!postgres_as_objects(Some(&json!("false"))).unwrap());
        for bad in [json!("maybe"), json!(""), json!("{{ workload.objects }}"), json!(1)] {
            let err = postgres_as_objects(Some(&bad)).unwrap_err().to_string();
            assert!(err.contains("`as_objects:`"), "{err}");
        }

        // The (rendered) template reaches the tool as a boolean.
        let vars = HashMap::new();
        let mut tool = pg_tool(vec![], "host=h");
        if let Tool::Postgres { as_objects, .. } = &mut tool {
            *as_objects = Some(json!("false"));
        }
        assert_eq!(tool_view(&tool, &vars)["as_objects"], json!(false));
        if let Tool::Postgres { as_objects, .. } = &mut tool {
            *as_objects = Some(json!("{{ workload.objects }}"));
        }
        assert!(postgres_tool_config(&tool, &bridge(&vars)).is_err());
    }

    /// Item 3: the server keychain shape, a DSN inside JSON, and a loud
    /// failure for an object with no connection key.
    #[test]
    fn json_credential_shapes() {
        let cs = |raw: &str| postgres_connection_string(&PgConnFields::default(), None, Some(("app_db", raw)), &no_env);

        let keychain = r#"{"type": "postgres", "data": {"db_host": "kc", "db_port": 6000, "db_user": "u",
                           "db_password": "hunter2", "db_name": "d"}}"#;
        assert_conn(&cs(keychain).unwrap(), "kc", 6000, "u", Some("hunter2"), "d");
        let nested_typed = r#"{"data": {"type": "postgresql", "host": "kc"}}"#;
        assert_conn(&cs(nested_typed).unwrap(), "kc", 5432, "postgres", None, "postgres");

        for wrong in [
            r#"{"type": "other_db", "data": {"db_host": "h", "db_password": "hunter2"}}"#,
            r#"{"type": 7, "host": "h"}"#,
            r#"{"data": {"type": "document_store", "host": "h"}}"#,
        ] {
            let err = cs(wrong).unwrap_err().to_string();
            assert!(
                err.contains("credential `app_db` has a `type` that is not `postgres`"),
                "{err}"
            );
            assert!(!err.contains("hunter2") && !err.contains("other_db"), "{err}");
        }
        let err = cs(r#"{"type": "postgres", "data": "hunter2"}"#)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("field `data` must be an object") && !err.contains("hunter2"),
            "{err}"
        );

        // A DSN under connection_string / dsn / url, flat or nested.
        for key in ["connection_string", "dsn", "url"] {
            let flat = serde_json::json!({ key: "postgresql://u:pw@dsnhost:5544/d" }).to_string();
            assert_conn(&cs(&flat).unwrap(), "dsnhost", 5544, "u", Some("pw"), "d");
            let nested =
                serde_json::json!({"type": "postgres", "data": { key: "host=nh user=u dbname=d" }}).to_string();
            assert_eq!(cs(&nested).unwrap(), "host=nh user=u dbname=d");
        }
        // A DSN from JSON follows the DSN-credential rule: explicit fields win.
        let explicit = PgConnFields {
            port: Some(7000),
            ..Default::default()
        };
        let got = postgres_connection_string(
            &explicit,
            None,
            Some(("app_db", r#"{"dsn": "postgresql://u@h:5432/d"}"#)),
            &no_env,
        )
        .unwrap();
        assert_conn(&got, "h", 7000, "u", None, "d");

        let err = cs(r#"{"url": "postgresql://h/d", "host": "h", "password": "hunter2"}"#)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("mixes a whole connection string") && !err.contains("hunter2"),
            "{err}"
        );
        let err = cs(r#"{"dsn": "postgresql://h/d", "url": "postgresql://h2/d"}"#)
            .unwrap_err()
            .to_string();
        assert!(err.contains("mixes"), "{err}");
        let err = cs(r#"{"dsn": 5}"#).unwrap_err().to_string();
        assert!(err.contains("field `dsn` must be a string"), "{err}");
        let err = cs(r#"{"dsn": "  "}"#).unwrap_err().to_string();
        assert!(err.contains("empty connection string"), "{err}");

        // No recognised key: a loud error naming the alias and the expected
        // keys, never a value, never postgres@localhost.
        for raw in [
            "{}",
            r#"{"hostname": "hunter2", "pass": "hunter2"}"#,
            r#"{"type": "postgres", "data": {"secret": "hunter2"}}"#,
            r#"{"sslmode": "disable"}"#,
        ] {
            let err = cs(raw).unwrap_err().to_string();
            assert!(err.contains("credential `app_db`"), "{err}");
            assert!(err.contains("no postgres connection field"), "{err}");
            assert!(
                err.contains("connection_string") && err.contains("db_host/host"),
                "{err}"
            );
            assert!(!err.contains("hunter2"), "{err}");
        }
    }

    /// Item 4: the step's `connection_string:` is authoritative and passed
    /// unchanged (no trim), whatever explicit fields and aliases say.
    #[test]
    fn connection_string_is_authoritative_and_untouched() {
        let dsn = "  host=h user=u password='  pw  ' dbname=d  ";
        let tool = with_fields(|t| {
            if let Tool::Postgres {
                connection_string,
                auth,
                credential,
                host,
                port,
                user,
                password,
                database,
                ..
            } = t
            {
                *connection_string = Some(dsn.into());
                *auth = Some("postgresql://junk:hunter2@x/y".into());
                *credential = Some("other".into());
                *host = Some("ignored".into());
                *port = Some(serde_yaml::Value::from(1));
                *user = Some("ignored".into());
                *password = Some("ignored".into());
                *database = Some("ignored".into());
            }
        });
        assert_eq!(final_dsn(&tool, &panicking_env, &no_resolve).unwrap(), dsn);

        let tool = with_fields(|t| {
            if let Tool::Postgres { connection_string, .. } = t {
                *connection_string = Some(" ".into());
            }
        });
        let err = final_dsn(&tool, &panicking_env, &no_resolve).unwrap_err().to_string();
        assert!(err.contains("`connection_string:` is empty"), "{err}");

        // The keys a warning names.
        let keys = |set: &[&str]| {
            let set: Vec<String> = set.iter().map(|s| s.to_string()).collect();
            postgres_ignored_keys(&|k: &str| set.iter().any(|s| s == k))
        };
        assert_eq!(
            keys(&["connection_string", "host", "password", "auth", "schema"]),
            vec!["auth", "host", "password"]
        );
        assert_eq!(keys(&["connection_string"]), Vec::<&str>::new());
        assert_eq!(keys(&["auth", "credential", "host"]), vec!["credential"]);
        assert_eq!(keys(&["auth", "host", "password"]), Vec::<&str>::new());
    }

    /// Item 6: `schema:` is spliced unquoted, so only identifiers pass.
    #[test]
    fn schema_must_be_a_list_of_identifiers() {
        for ok in [
            "public",
            "_s",
            "a$1",
            "app, public",
            "app,public",
            "\"My Schema\"",
            "\"weird;name\", public",
            "\tx\t",
        ] {
            assert!(postgres_check_schema(ok).is_ok(), "{ok:?}");
        }
        for bad in [
            "",
            " ",
            "public; DROP TABLE hunter2",
            "a b",
            "1abc",
            "a,",
            ",a",
            "\"\"",
            "\"a\"\"b\"",
            "\"a\0b\"",
            "\"unterminated",
            "app.hunter2",
            "x'hunter2'",
            "a\nb",
        ] {
            let err = postgres_check_schema(bad).unwrap_err().to_string();
            assert!(err.contains("`schema:` must be a comma-separated list"), "{err}");
            assert!(!err.contains("hunter2"), "{err}");
        }
        let vars = HashMap::new();
        let mut tool = pg_tool(vec![], "host=h");
        if let Tool::Postgres { schema, .. } = &mut tool {
            *schema = Some("public; select 1".into());
        }
        assert!(postgres_tool_config(&tool, &bridge(&vars)).is_err());
        if let Tool::Postgres { schema, .. } = &mut tool {
            *schema = Some("app, \"Odd Name\"".into());
        }
        assert_eq!(tool_view(&tool, &vars)["schema"], "app, \"Odd Name\"");
    }
}

/// noetl/cli#185 (a failed shell step's error carries its output) and
/// noetl/cli#186 (a tool's credential alias falls back to a root `keychain:`
/// entry).
#[cfg(test)]
mod shell_error_and_alias_fallback_tests {
    use super::*;
    use std::str::FromStr;

    fn bridge(vars: &HashMap<String, String>) -> BridgeContext<'_> {
        bridge_with(vars, None)
    }

    fn bridge_with<'a>(
        vars: &'a HashMap<String, String>,
        keychain_auth: Option<&'a HashMap<String, String>>,
    ) -> BridgeContext<'a> {
        BridgeContext {
            execution_id: 0,
            step: "t",
            variables: vars,
            server_url: String::new(),
            worker_id: None,
            command_id: None,
            keychain_auth,
        }
    }

    /// What the runner hands over for an alias its root `keychain:` resolved.
    fn keychain_auth(alias: &str, value: &str) -> HashMap<String, String> {
        [(alias.to_string(), value.to_string())].into()
    }

    /// A `keychain.<alias>` variable, as a parent playbook's resolved entry
    /// (inherited by a sub-playbook) or a workload key would bind it.
    fn keychain_var(alias: &str, value: &str) -> HashMap<String, String> {
        [(format!("keychain.{alias}"), value.to_string())].into()
    }

    #[test]
    fn shell_failure_shows_stderr_only() {
        assert_eq!(
            shell_failure_message(Some(1), None, "", "boom\n\n"),
            "Command failed with exit code: 1\nstderr:\nboom"
        );
    }

    #[test]
    fn shell_failure_shows_stdout_only() {
        assert_eq!(
            shell_failure_message(Some(2), None, "partial out  \n", " \n"),
            "Command failed with exit code: 2\nstdout:\npartial out"
        );
    }

    #[test]
    fn shell_failure_shows_stderr_then_stdout() {
        assert_eq!(
            shell_failure_message(Some(3), None, "out\n", "err\n"),
            "Command failed with exit code: 3\nstderr:\nerr\nstdout:\nout"
        );
        assert_eq!(
            shell_failure_message(Some(4), None, "", ""),
            "Command failed with exit code: 4"
        );
    }

    #[test]
    fn shell_failure_without_an_exit_code() {
        assert_eq!(
            shell_failure_message(None, Some("Tool timed out after 5 seconds"), "", ""),
            "Command failed with exit code: unknown (Tool timed out after 5 seconds)"
        );
        assert_eq!(
            shell_failure_message(None, None, "", ""),
            "Command failed with exit code: unknown"
        );
        assert!(shell_failure_message(Some(-1), None, "", "").contains("signal"));
    }

    #[test]
    fn shell_failure_keeps_the_tail_of_long_output() {
        let many: String = (0..100).map(|i| format!("line {i}\n")).collect();
        let msg = shell_failure_message(Some(1), None, "", &many);
        assert!(msg.contains("bytes truncated)\nline 60\n"), "{msg}");
        assert!(msg.ends_with("line 99"), "{msg}");
        assert!(!msg.contains("line 59\n"), "{msg}");

        // One long line of 2-byte chars: cut on a char boundary, at most
        // SHELL_ERROR_TAIL_BYTES bytes kept.
        let wide = "é".repeat(5000);
        let msg = shell_failure_message(Some(1), None, &wide, "");
        let kept = msg.rsplit('\n').next().unwrap();
        assert!(
            kept.len() <= SHELL_ERROR_TAIL_BYTES && kept.chars().all(|c| c == 'é'),
            "{}",
            kept.len()
        );
        assert!(
            msg.contains(&format!("... ({} bytes truncated)", wide.len() - kept.len())),
            "{msg}"
        );
    }

    #[test]
    fn shell_failure_scrubs_registered_secrets() {
        let _l = crate::secret_scrubber::test_lock();
        let _g = crate::secret_scrubber::begin_run();
        let secret = "shell-err-secret-5d1c8e";
        crate::secret_scrubber::register(secret);
        let msg = shell_failure_message(
            Some(1),
            None,
            &format!("stdout has {secret}\n"),
            &format!("auth failed for {secret}\n"),
        );
        assert!(!msg.contains(secret), "{msg}");
        assert!(msg.contains("auth failed for [REDACTED]"), "{msg}");
        assert!(msg.contains("stdout has [REDACTED]"), "{msg}");
    }

    #[tokio::test]
    async fn dispatch_shell_failure_carries_stderr_and_stdout() {
        let vars = HashMap::new();
        let tool = Tool::Shell {
            command: Some("echo partial-stdout; echo oops-on-stderr >&2; exit 3".into()),
            cmds: CmdsList::default(),
            cwd: None,
            env: HashMap::new(),
            timeout_seconds: None,
            shell: None,
            capture: None,
        };
        let err = dispatch_via_registry(&tool, &bridge(&vars))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("Command failed with exit code: 3\n"), "{err}");
        assert!(err.contains("stderr:\noops-on-stderr"), "{err}");
        assert!(err.contains("stdout:\npartial-stdout"), "{err}");
    }

    fn aliases(yaml: &str) -> Vec<String> {
        keychain_fallback_aliases(&serde_yaml::from_str::<Tool>(yaml).unwrap())
    }

    const PG: &str = "kind: postgres\ncommand: select 1\n";
    const HTTP: &str = "kind: http\nurl: http://x\n";
    const MCP: &str = "kind: mcp\nurl: http://x/mcp\n";

    #[test]
    fn fallback_aliases_per_tool_kind() {
        let none: [&str; 0] = [];
        let pg_auth = aliases(&format!("{PG}auth: db\ncredential: other"));
        assert_eq!(pg_auth, ["db"]);
        let pg_credential = aliases(&format!("{PG}credential: ' db '"));
        assert_eq!(pg_credential, ["db"]);
        let pg_dsn = aliases(&format!("{PG}auth: db\nconnection_string: host=h"));
        assert_eq!(pg_dsn, none);
        let http_bearer = aliases(&format!("{HTTP}auth: {{type: bearer, credential: a}}"));
        assert_eq!(http_bearer, ["a"]);
        let http_gcp = aliases(&format!("{HTTP}auth: {{type: gcp}}"));
        assert_eq!(http_gcp, none);
        let mcp_bare = aliases(&format!("{MCP}auth: tok"));
        assert_eq!(mcp_bare, ["tok"]);
        let mcp_block = aliases(&format!("{MCP}auth: {{type: bearer, credential: blk}}"));
        assert_eq!(mcp_block, ["blk"]);
        let shell = aliases("kind: shell\ncommand: echo hi\n");
        assert_eq!(shell, none);
    }

    #[test]
    fn alias_falls_back_to_the_keychain_binding_and_is_scrubbed() {
        let _l = crate::secret_scrubber::test_lock();
        let _g = crate::secret_scrubber::begin_run();
        let kc = keychain_auth("kcfb_only_alias", "kc-fallback-value-71a2");
        assert_eq!(
            resolve_credential_alias("kcfb_only_alias", Some(&kc)).unwrap(),
            "kc-fallback-value-71a2"
        );
        let out = crate::secret_scrubber::scrub_str("x kc-fallback-value-71a2 y").into_owned();
        assert_eq!(out, "x [REDACTED] y");
    }

    #[test]
    fn local_store_wins_over_the_keychain_binding() {
        let _l = crate::secret_scrubber::test_lock();
        std::env::set_var("NOETL_CREDENTIAL_KCFB_BOTH_ALIAS", "local-store-value-3c9d");
        let kc = keychain_auth("kcfb_both_alias", "kc-value-3c9d");
        let got = resolve_credential_alias("kcfb_both_alias", Some(&kc));
        std::env::remove_var("NOETL_CREDENTIAL_KCFB_BOTH_ALIAS");
        assert_eq!(got.unwrap(), "local-store-value-3c9d");
    }

    #[test]
    fn unresolved_alias_names_the_store_and_the_keychain() {
        let err = format!(
            "{:#}",
            resolve_credential_alias("kcfb_nowhere_alias", None).unwrap_err()
        );
        assert!(err.contains("NOETL_CREDENTIAL_KCFB_NOWHERE_ALIAS"), "{err}");
        assert!(
            err.contains("no root `keychain:` entry named `kcfb_nowhere_alias`"),
            "{err}"
        );
    }

    /// Codex review P1: a `keychain.api` variable (inherited from a parent
    /// playbook's resolved entry, or a workload key) is not the current
    /// playbook's root `keychain:` entry, so a bare `auth: api` never sends it.
    #[test]
    fn keychain_variable_without_a_root_entry_is_not_a_credential() {
        let _l = crate::secret_scrubber::test_lock();
        let vars = keychain_var("kcfb_inherited_api", "parent-secret-4b7e");
        let tool: Tool = serde_yaml::from_str(&format!("{PG}auth: kcfb_inherited_api")).unwrap();
        let none_for_this_playbook = HashMap::new();
        for kc in [None, Some(&none_for_this_playbook)] {
            let bridge = bridge_with(&vars, kc);
            let err = format!("{:#}", postgres_tool_config(&tool, &bridge).unwrap_err());
            assert!(
                err.contains("no root `keychain:` entry named `kcfb_inherited_api`"),
                "{err}"
            );
            assert!(!err.contains("parent-secret-4b7e"), "{err}");
        }
    }

    /// `auth: <alias>` on `kind: postgres`, backed by a keychain entry such as
    /// `credential: "pg_{{ workload.tenant_code }}"` that the runner resolved.
    #[test]
    fn postgres_auth_alias_uses_the_keychain_binding() {
        let _l = crate::secret_scrubber::test_lock();
        let _g = crate::secret_scrubber::begin_run();
        let tool: Tool = serde_yaml::from_str(&format!("{PG}auth: kcfb_tenant_db")).unwrap();
        let dsn = "postgresql://app:kc-pg-pass-90e1@db-acme:5432/acme";
        let vars = HashMap::new();
        let kc = keychain_auth("kcfb_tenant_db", dsn);
        let (_config, ctx) = postgres_tool_config(&tool, &bridge_with(&vars, Some(&kc))).unwrap();
        let dsn = ctx.variables["_noetl_pg_connection_string"]
            .as_str()
            .unwrap()
            .to_string();
        let cfg = tokio_postgres::Config::from_str(&dsn).unwrap();
        assert_eq!(cfg.get_password(), Some("kc-pg-pass-90e1".as_bytes()));
        assert_eq!(cfg.get_dbname(), Some("acme"));
        let out = crate::secret_scrubber::scrub_str("pw kc-pg-pass-90e1").into_owned();
        assert_eq!(out, "pw [REDACTED]");
    }

    #[tokio::test]
    async fn http_bearer_alias_uses_the_keychain_binding() {
        let cfg = CliAuthConfig {
            provider: "bearer".into(),
            scopes: vec![],
            credential: Some("kcfb-http-alias".into()),
            header: None,
            ..Default::default()
        };
        let kc = keychain_auth("kcfb-http-alias", "kc-bearer-tok-61f0");
        assert_eq!(
            resolve_http_auth_header_in(&cfg, Some(&kc)).await.unwrap(),
            ("Authorization".to_string(), "Bearer kc-bearer-tok-61f0".to_string())
        );
        // Without the resolved entries (the old entry point) the alias is
        // unresolved.
        assert!(resolve_http_auth_header(&cfg).await.is_err());
    }
}

/// Local `kind: shell` / `kind: http` parity with the worker: shell `cwd` /
/// `env` / `timeout_seconds` / `shell` / `capture`, http `json` / `form` /
/// `timeout_seconds` / `follow_redirects` / `response_type` /
/// `expose_response_headers`, http `basic` auth and the bare `auth: <alias>`.
#[cfg(test)]
mod shell_http_parity_tests {
    use super::*;
    use base64::Engine as _;

    /// Runs `fut` on a fresh current-thread runtime while holding the
    /// process-wide scrubber/env test lock (see
    /// [`crate::secret_scrubber::test_lock`]).  These tests register secrets
    /// (credential resolution, basic/bearer headers) or set
    /// `NOETL_CREDENTIAL_*`, so they must not overlap other scrubber tests;
    /// a sync test holding the guard across `block_on` keeps
    /// `clippy::await_holding_lock` quiet.
    fn locked<F: std::future::Future>(fut: F) -> F::Output {
        let _l = crate::secret_scrubber::test_lock();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(fut)
    }

    fn bridge(vars: &HashMap<String, String>) -> BridgeContext<'_> {
        BridgeContext {
            execution_id: 0,
            step: "t",
            variables: vars,
            server_url: String::new(),
            worker_id: None,
            command_id: None,
            keychain_auth: None,
        }
    }

    fn shell(command: &str, opts: ShellOptions) -> Tool {
        let env = opts.env.into_iter().map(|(k, v)| (k, serde_json::Value::String(v)));
        Tool::Shell {
            command: Some(command.to_string()),
            cmds: CmdsList::default(),
            cwd: opts.cwd,
            env: env.collect(),
            timeout_seconds: opts.timeout_seconds.map(serde_json::Value::from),
            shell: opts.shell,
            capture: opts.capture.map(serde_json::Value::from),
        }
    }

    /// What the runner hands over for an alias its root `keychain:` resolved.
    fn kc_map(alias: &str, value: &str) -> HashMap<String, String> {
        [(alias.to_string(), value.to_string())].into()
    }

    fn b64(text: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(text)
    }

    fn block(kind: &str, credential: Option<&str>) -> CliAuthConfig {
        CliAuthConfig {
            provider: kind.into(),
            credential: credential.map(Into::into),
            ..Default::default()
        }
    }

    fn basic_header(user: &str, password: &str) -> (String, String) {
        (
            "Authorization".to_string(),
            format!("Basic {}", b64(&format!("{user}:{password}"))),
        )
    }

    // ---- shell: config building ------------------------------------------

    #[test]
    fn shell_command_config_defaults_are_unchanged() {
        let cfg = shell_command_config("echo hi", &ShellOptions::default());
        assert_eq!(
            cfg.config,
            serde_json::json!({"command": "echo hi", "shell": "bash", "capture": true})
        );
    }

    #[test]
    fn shell_command_config_passes_every_option_through() {
        let opts = ShellOptions {
            cwd: Some("/tmp/work".into()),
            env: [("FOO".to_string(), "bar".to_string())].into(),
            timeout_seconds: Some(7),
            shell: Some("sh".into()),
            capture: Some(false),
        };
        let cfg = shell_command_config("echo hi", &opts);
        assert_eq!(cfg.config["cwd"], "/tmp/work");
        assert_eq!(cfg.config["env"], serde_json::json!({"FOO": "bar"}));
        assert_eq!(cfg.config["timeout_seconds"], 7);
        assert_eq!(cfg.config["shell"], "sh");
        assert_eq!(cfg.config["capture"], false);
    }

    #[test]
    fn to_tools_config_shell_carries_the_new_keys_and_keeps_bash() {
        let plain = to_tools_config(&shell("echo a", ShellOptions::default()));
        assert_eq!(plain.config["shell"], "bash");
        assert_eq!(plain.config["capture"], true);
        for key in ["cwd", "env", "timeout_seconds"] {
            assert!(plain.config.get(key).is_none(), "{key} set by default");
        }
        let yaml = "kind: shell\ncommand: echo a\ncwd: /srv\nenv: {N: 3, B: true, Z: null, S: x}\n\
                    timeout_seconds: 9\nshell: zsh\ncapture: false\n";
        let tool: Tool = serde_yaml::from_str(yaml).unwrap();
        let cfg = to_tools_config(&tool).config;
        assert_eq!(cfg["cwd"], "/srv");
        assert_eq!(cfg["env"], serde_json::json!({"N": 3, "B": true, "Z": null, "S": "x"}));
        assert_eq!(cfg["timeout_seconds"], 9);
        assert_eq!(cfg["shell"], "zsh");
        assert_eq!(cfg["capture"], false);
    }

    #[test]
    fn shell_keys_parse_and_default() {
        let tool: Tool = serde_yaml::from_str("kind: shell\ncommand: echo a\n").unwrap();
        match tool {
            Tool::Shell {
                cwd,
                env,
                timeout_seconds,
                shell,
                capture,
                ..
            } => {
                assert!(cwd.is_none() && env.is_empty() && timeout_seconds.is_none());
                assert!(shell.is_none() && capture.is_none());
            }
            other => panic!("expected shell, got {other:?}"),
        }
    }

    #[test]
    fn shell_env_coerces_like_noetl_tools() {
        let yaml = "{S: text, N: 42, F: 1.5, B: false, Z: null}";
        let env: HashMap<String, serde_json::Value> = serde_yaml::from_str(yaml).unwrap();
        let out = shell_env(&env).unwrap();
        assert_eq!(out["S"], "text");
        assert_eq!(out["N"], "42");
        assert_eq!(out["F"], "1.5");
        assert_eq!(out["B"], "false");
        assert_eq!(out["Z"], "");
    }

    #[test]
    fn shell_env_refuses_containers_without_printing_them() {
        for (value, what) in [
            (serde_json::json!({"secret": "env-obj-val-1"}), "object"),
            (serde_json::json!(["env-arr-val-2"]), "array"),
        ] {
            let env: HashMap<String, serde_json::Value> = [("BAD".to_string(), value)].into();
            let err = shell_env(&env).unwrap_err().to_string();
            assert!(err.contains("env.BAD") && err.contains(what), "{err}");
            assert!(!err.contains("env-obj-val-1"), "{err}");
            assert!(!err.contains("env-arr-val-2"), "{err}");
        }
    }

    // ---- shell: dispatch ---------------------------------------------------

    fn scratch_dir(name: &str) -> std::path::PathBuf {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("noetl-shell-parity-{name}-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    #[test]
    fn shell_cwd_runs_the_process_there() {
        locked(async {
            let dir = scratch_dir("cwd");
            let opts = ShellOptions {
                cwd: Some(dir.to_string_lossy().into_owned()),
                ..ShellOptions::default()
            };
            let vars = HashMap::new();
            let out = dispatch_via_registry(&shell("pwd -P", opts), &bridge(&vars))
                .await
                .unwrap();
            let expected = format!("{}\n", dir.to_string_lossy());
            assert_eq!(shell_test_stdout(&out), expected);
            std::fs::remove_dir_all(&dir).ok();
        });
    }

    #[test]
    fn shell_env_reaches_the_process() {
        locked(async {
            let yaml = "kind: shell\ncommand: 'echo \"$FOO-$NUM-$FLAG-[$NIL]\"'\n\
                        env: {FOO: bar, NUM: 3, FLAG: true, NIL: null}\n";
            let tool: Tool = serde_yaml::from_str(yaml).unwrap();
            let vars = HashMap::new();
            let out = dispatch_via_registry(&tool, &bridge(&vars)).await.unwrap();
            assert_eq!(shell_test_stdout(&out), "bar-3-true-[]\n");
        });
    }

    #[test]
    fn shell_env_object_fails_the_step() {
        locked(async {
            let tool: Tool = serde_yaml::from_str("kind: shell\ncommand: echo x\nenv: {BAD: {a: 1}}\n").unwrap();
            let vars = HashMap::new();
            let err = dispatch_via_registry(&tool, &bridge(&vars)).await.unwrap_err();
            assert!(err.to_string().contains("env.BAD"), "{err}");
        });
    }

    #[test]
    fn shell_timeout_fails_fast_with_the_reason() {
        locked(async {
            let opts = ShellOptions {
                timeout_seconds: Some(1),
                ..ShellOptions::default()
            };
            let vars = HashMap::new();
            let started = std::time::Instant::now();
            let err = dispatch_via_registry(&shell("sleep 5", opts), &bridge(&vars))
                .await
                .unwrap_err()
                .to_string();
            let elapsed = started.elapsed();
            assert!(elapsed < std::time::Duration::from_secs(4), "did not time out");
            assert!(
                err.starts_with("Command failed with exit code: unknown (Execution timed out after 1 seconds)"),
                "{err}"
            );
        });
    }

    /// Codex r5 #2: a timeout kills the process's descendants (its whole
    /// process group), not just the shell.
    #[cfg(unix)]
    #[test]
    fn shell_timeout_kills_background_descendants() {
        locked(async {
            let pid_file = std::env::temp_dir().join(format!("noetl-shell-pgroup-{}.pid", std::process::id()));
            let _ = std::fs::remove_file(&pid_file);
            let opts = ShellOptions {
                timeout_seconds: Some(1),
                ..ShellOptions::default()
            };
            let command = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());
            let vars = HashMap::new();
            let started = std::time::Instant::now();
            let err = dispatch_via_registry(&shell(&command, opts), &bridge(&vars))
                .await
                .unwrap_err()
                .to_string();
            assert!(
                started.elapsed() < std::time::Duration::from_secs(4),
                "did not time out"
            );
            assert!(
                err.starts_with("Command failed with exit code: unknown (Execution timed out after 1 seconds)"),
                "{err}"
            );
            let pid = std::fs::read_to_string(&pid_file).expect("pid file").trim().to_string();
            let _ = std::fs::remove_file(&pid_file);
            assert!(!pid.is_empty(), "no pid recorded");
            let alive = || {
                std::process::Command::new("kill")
                    .args(["-0", pid.as_str()])
                    .stderr(std::process::Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success())
            };
            // The killed `sleep` is reparented and reaped; allow for that.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while alive() && std::time::Instant::now() < deadline {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            assert!(!alive(), "background process {pid} survived the timeout");
        });
    }

    #[test]
    fn shell_interpreter_defaults_to_bash_and_can_be_overridden() {
        locked(async {
            let vars = HashMap::new();
            let default = dispatch_via_registry(&shell("echo \"$0\"", ShellOptions::default()), &bridge(&vars))
                .await
                .unwrap();
            assert_eq!(shell_test_stdout(&default), "bash\n");
            let opts = ShellOptions {
                shell: Some("sh".into()),
                ..ShellOptions::default()
            };
            let sh = dispatch_via_registry(&shell("echo \"$0\"", opts), &bridge(&vars))
                .await
                .unwrap();
            assert_eq!(shell_test_stdout(&sh), "sh\n");
        });
    }

    #[test]
    fn shell_capture_false_returns_no_output() {
        locked(async {
            let opts = ShellOptions {
                capture: Some(false),
                ..ShellOptions::default()
            };
            let vars = HashMap::new();
            let out = dispatch_via_registry(&shell("true", opts), &bridge(&vars))
                .await
                .unwrap();
            assert_eq!(shell_test_stdout(&out), "");
        });
    }

    // ---- http: config building ---------------------------------------------

    fn http(yaml_extra: &str) -> Tool {
        let yaml = format!("kind: http\nmethod: POST\nurl: https://example.com/x\n{yaml_extra}");
        serde_yaml::from_str(&yaml).unwrap()
    }

    #[test]
    fn to_tools_config_http_defaults_keep_the_old_shape() {
        let cfg = to_tools_config(&http("")).config;
        assert_eq!(cfg["follow_redirects"], true);
        assert_eq!(cfg["response_type"], "json");
        for key in ["json", "form", "timeout_seconds"] {
            assert!(cfg.get(key).is_none(), "{key} set by default");
        }
    }

    #[test]
    fn to_tools_config_http_passes_the_new_keys_through() {
        let tool = http("json: {a: 1, b: [x]}\ntimeout_seconds: 4\nfollow_redirects: false\nresponse_type: binary\n");
        let cfg = to_tools_config(&tool).config;
        assert_eq!(cfg["json"], serde_json::json!({"a": 1, "b": ["x"]}));
        assert_eq!(cfg["timeout_seconds"], 4);
        assert_eq!(cfg["follow_redirects"], false);
        assert_eq!(cfg["response_type"], "binary");
        let tool = http("form: {user: me, n: 2, on: true}\nresponse_type: text\n");
        let form = to_tools_config(&tool).config;
        assert_eq!(form["form"], serde_json::json!({"user": "me", "n": 2, "on": true}));
        assert_eq!(form["response_type"], "text");
    }

    /// A `Tool::Http` whose rendered `json:` is null (a quoted `"null"`, a
    /// blank string or a template typing to null).
    fn http_json_null(yaml_extra: &str) -> Tool {
        let mut tool = http(yaml_extra);
        if let Tool::Http { json, .. } = &mut tool {
            *json = Some(serde_json::Value::Null);
        }
        tool
    }

    /// The dispatch path's config for `tool`: [`http_tool_config`] plus
    /// [`apply_http_options`].
    fn dispatched_http_config(tool: &Tool) -> serde_json::Value {
        let Tool::Http {
            method,
            url,
            headers,
            params,
            body,
            ..
        } = tool
        else {
            panic!("expected http");
        };
        let mut config = http_tool_config(method, url, headers, params, body.as_ref(), None);
        apply_http_options(&mut config.config, &HttpOptions::of(tool).unwrap());
        config.config
    }

    #[test]
    fn http_json_null_is_sent_as_a_json_null_body() {
        for cfg in [
            to_tools_config(&http_json_null("")).config,
            dispatched_http_config(&http_json_null("")),
        ] {
            assert!(cfg.get("json").is_none(), "json kept: {cfg}");
            assert_eq!(cfg["body"], "null");
            assert_eq!(cfg["headers"]["Content-Type"], "application/json");
        }
        // The step's own content type wins, whatever its case.
        let tool = http_json_null("headers: {content-type: application/vnd.api+json}\n");
        for cfg in [to_tools_config(&tool).config, dispatched_http_config(&tool)] {
            assert_eq!(cfg["body"], "null");
            assert_eq!(
                cfg["headers"],
                serde_json::json!({"content-type": "application/vnd.api+json"})
            );
        }
    }

    #[test]
    fn http_json_unset_sends_no_body_and_no_content_type() {
        for cfg in [to_tools_config(&http("")).config, dispatched_http_config(&http(""))] {
            assert!(cfg.get("json").is_none(), "{cfg}");
            assert!(cfg["body"].is_null(), "{cfg}");
            assert!(cfg["headers"].get("Content-Type").is_none(), "{cfg}");
        }
        let tool = http("json: {a: 1}\n");
        let cfg = dispatched_http_config(&tool);
        assert_eq!(cfg["json"], serde_json::json!({"a": 1}));
        assert!(cfg["body"].is_null(), "{cfg}");
    }

    #[test]
    fn http_response_type_rejects_an_unknown_value() {
        let err = serde_yaml::from_str::<Tool>("kind: http\nurl: https://x\nresponse_type: xml\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("xml") && err.contains("binary"), "{err}");
    }

    #[test]
    fn scalar_options_accept_templates_at_load_and_check_literals() {
        let yaml = "kind: http\nurl: https://x\ntimeout_seconds: \"{{ workload.t }}\"\n\
                    follow_redirects: \"{{ workload.f }}\"\nresponse_type: \"{{ workload.r }}\"\n";
        let tool: Tool = serde_yaml::from_str(yaml).unwrap();
        let Tool::Http { timeout_seconds, .. } = &tool else {
            panic!("expected http");
        };
        let want = serde_json::json!("{{ workload.t }}");
        assert_eq!(timeout_seconds.as_ref(), Some(&want));
        let yaml = "kind: shell\ncommand: x\ntimeout_seconds: \"5\"\ncapture: \"{{ c }}\"\n";
        let tool: Tool = serde_yaml::from_str(yaml).unwrap();
        assert!(matches!(tool, Tool::Shell { .. }));
        for (yaml, needle) in [
            ("kind: shell\ncommand: x\ntimeout_seconds: -1\n", "timeout_seconds"),
            ("kind: shell\ncommand: x\ntimeout_seconds: soon\n", "timeout_seconds"),
            ("kind: shell\ncommand: x\ncapture: maybe\n", "capture"),
            ("kind: http\nurl: https://x\nfollow_redirects: 1\n", "follow_redirects"),
        ] {
            let err = serde_yaml::from_str::<Tool>(yaml).unwrap_err().to_string();
            assert!(err.contains(needle), "{yaml}: {err}");
        }
    }

    /// Codex r5 #1: a statement-only template (`{% … %}`, no `{{`) in a
    /// typed option is deferred to dispatch like an expression template, so
    /// the renderer's block support reaches it; its rendered value is then
    /// checked as usual.  An unclosed `{%` is deferred too (the renderer
    /// refuses it at dispatch, as it refuses an unclosed `{{`); a literal
    /// without any opener is still checked at load.
    #[test]
    fn typed_options_accept_statement_only_templates() {
        use serde_json::json;
        let block = "\"{% if flag %}true{% else %}false{% endif %}\"";
        let seconds = "\"{% if slow %}60{% else %}5{% endif %}\"";
        let kind = "\"{% if raw %}text{% else %}json{% endif %}\"";
        for yaml in [
            format!("kind: shell\ncommand: x\ncapture: {block}\ntimeout_seconds: {seconds}\n"),
            format!("kind: http\nurl: https://x\nfollow_redirects: {block}\ntimeout_seconds: {seconds}\n"),
            format!("kind: http\nurl: https://x\nresponse_type: {kind}\n"),
            format!("kind: python\ncode: x\ntimeout_seconds: {seconds}\n"),
            format!("kind: python\nscript:\n  source: {{ type: http, endpoint: \"https://x\", timeout: {seconds} }}\n"),
            format!("kind: postgres\ncommand: select 1\nas_objects: {block}\n"),
            "kind: shell\ncommand: x\ncapture: \"{% if flag\"\n".to_string(),
            "kind: postgres\ncommand: select 1\nas_objects: \"{% if flag\"\n".to_string(),
        ] {
            let decoded = serde_yaml::from_str::<Tool>(&yaml);
            assert!(decoded.is_ok(), "{yaml}: {:?}", decoded.err());
        }
        // Still checked at load: literals without a template opener.
        for (yaml, needle) in [
            ("kind: shell\ncommand: x\ncapture: \"if flag %}true\"\n", "capture"),
            (
                "kind: postgres\ncommand: select 1\nas_objects: \"% true %\"\n",
                "as_objects",
            ),
        ] {
            let err = serde_yaml::from_str::<Tool>(yaml).unwrap_err().to_string();
            assert!(err.contains(needle), "{yaml}: {err}");
        }

        // Rendered at dispatch, the block types like any other template.
        let vars: HashMap<String, String> = [("flag".to_string(), "false".to_string())].into();
        let render = |t: &str| json!(crate::template::render_template(t, &vars, &HashMap::new()).unwrap());
        let flag = render("{% if flag %}true{% else %}false{% endif %}");
        assert!(!postgres_as_objects(Some(&flag)).unwrap());
        assert_eq!(option_bool(Some(&flag), "capture"), Ok(Some(false)));
        let seconds = render("{% if flag %}60{% else %}5{% endif %}");
        assert_eq!(option_timeout_seconds(Some(&seconds)), Ok(Some(5)));
    }

    #[test]
    fn rendered_scalar_options_are_typed_like_the_server() {
        use serde_json::json;
        let timeout = |v: serde_json::Value| option_timeout_seconds(Some(&v));
        assert_eq!(timeout(json!(" 30 ")), Ok(Some(30)));
        assert_eq!(timeout(json!(0)), Ok(Some(0)));
        assert_eq!(timeout(json!("")), Ok(None));
        assert_eq!(option_timeout_seconds(None), Ok(None));
        assert!(timeout(json!("1.5")).is_err());
        assert!(timeout(json!("{{ t }}")).is_err());
        let capture = |v: serde_json::Value| option_bool(Some(&v), "capture");
        assert_eq!(capture(json!("False")), Ok(Some(false)));
        assert_eq!(capture(json!(true)), Ok(Some(true)));
        let err = capture(json!("yes")).unwrap_err();
        assert!(err.contains("`capture:`") && err.contains("yes"), "{err}");
        let response = |v: serde_json::Value| option_response_type(Some(&v));
        assert_eq!(response(json!("text")), Ok(Some(HttpResponseType::Text)));
        assert!(response(json!("xml")).is_err());
    }

    #[test]
    fn dispatch_refuses_a_bad_rendered_option_with_the_kind() {
        locked(async {
            let vars = HashMap::new();
            let mut tool = shell("echo x", ShellOptions::default());
            if let Tool::Shell { timeout_seconds, .. } = &mut tool {
                *timeout_seconds = Some(serde_json::json!("soon"));
            }
            let err = dispatch_via_registry(&tool, &bridge(&vars))
                .await
                .unwrap_err()
                .to_string();
            assert!(err.starts_with("shell tool: `timeout_seconds:`"), "{err}");
            let mut tool = http("");
            if let Tool::Http { response_type, .. } = &mut tool {
                *response_type = Some(serde_json::json!("xml"));
            }
            let err = dispatch_via_registry(&tool, &bridge(&vars))
                .await
                .unwrap_err()
                .to_string();
            assert!(err.starts_with("http tool: `response_type:`"), "{err}");
        });
    }

    #[test]
    fn http_body_json_form_are_mutually_exclusive() {
        assert!(http_check_body_fields(true, false, false).is_ok());
        assert!(http_check_body_fields(false, false, false).is_ok());
        let err = http_check_body_fields(true, true, false).unwrap_err().to_string();
        assert!(err.contains("`body` and `json`"), "{err}");
        let err = http_check_body_fields(false, true, true).unwrap_err().to_string();
        assert!(err.contains("`json` and `form`"), "{err}");
    }

    #[test]
    fn http_dispatch_refuses_two_bodies_before_sending() {
        locked(async {
            let tool = http("body: {a: 1}\nform: {b: 2}\n");
            let vars = HashMap::new();
            let err = dispatch_via_registry(&tool, &bridge(&vars)).await.unwrap_err();
            assert!(err.to_string().contains("only one request body"), "{err}");
        });
    }

    fn http_result(headers: serde_json::Value) -> ToolResult {
        ToolResult::success(serde_json::json!({
            "status_code": 200,
            "headers": headers,
            "body": {"ok": true},
            "data": {"ok": true},
        }))
    }

    #[test]
    fn http_result_always_carries_redacted_headers() {
        // noetl/cli#133: headers are always in the result (the worker's
        // shape); `expose_response_headers` no longer changes it.
        let out = http_step_result(http_result(serde_json::json!({"set-cookie": "s=1"}))).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out.result.unwrap()).unwrap();
        assert_eq!(
            v,
            serde_json::json!({
                "status_code": 200,
                "headers": {"set-cookie": "[REDACTED]"},
                "data": {"ok": true},
                "body": {"ok": true},
                "status": 200,
            })
        );
    }

    #[test]
    fn response_headers_are_redacted_and_scrubbed() {
        let _l = crate::secret_scrubber::test_lock();
        let _g = crate::secret_scrubber::begin_run();
        crate::secret_scrubber::register("hdr-run-secret-7c21");
        let headers = serde_json::json!({
            "content-type": "application/json",
            "set-cookie": "session=abc",
            "Authorization": "Bearer x",
            "www-authenticate": "Basic realm=x",
            "x-api-key": "k",
            "x-auth-token": "t",
            "x-client-secret": "s",
            "x-echo": "value hdr-run-secret-7c21",
        });
        let out = http_step_result(http_result(headers)).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out.result.unwrap()).unwrap();
        assert_eq!(v["status_code"], 200);
        assert_eq!(v["body"], serde_json::json!({"ok": true}));
        let h = &v["headers"];
        assert_eq!(h["content-type"], "application/json");
        for name in [
            "set-cookie",
            "authorization",
            "www-authenticate",
            "x-api-key",
            "x-auth-token",
            "x-client-secret",
        ] {
            assert_eq!(h[name], "[REDACTED]", "{name}");
        }
        assert!(h.get("Authorization").is_none(), "names are lowercased");
        assert_eq!(h["x-echo"], "value [REDACTED]");
    }

    /// Every exact name of the audit F17 policy (noetl-tools 6.4.1+), the
    /// CLI's [`SENSITIVE_RESPONSE_HEADERS`] superset.
    const F17_EXACT_SENSITIVE: [&str; 25] = [
        "set-cookie",
        "set-cookie2",
        "cookie",
        "authorization",
        "proxy-authorization",
        "www-authenticate",
        "proxy-authenticate",
        "authentication-info",
        "proxy-authentication-info",
        "x-auth-token",
        "x-access-token",
        "x-refresh-token",
        "x-session-token",
        "x-csrf-token",
        "x-xsrf-token",
        "x-api-key",
        "apikey",
        "x-apikey",
        "x-amz-security-token",
        "x-goog-upload-url",
        "mcp-session-id",
        "session-id",
        "sessionid",
        "x-session-id",
        "x-sessionid",
    ];

    /// `name` in alternating ASCII case (`SeT-CoOkIe`).
    fn mixed_case(name: &str) -> String {
        name.chars()
            .enumerate()
            .map(|(i, c)| if i % 2 == 0 { c.to_ascii_uppercase() } else { c })
            .collect()
    }

    /// The redacted `headers` of a successful response carrying `names`, each
    /// with the value `v-<name>`.
    fn redacted_headers_of(names: &[&str]) -> serde_json::Value {
        let map: serde_json::Map<String, serde_json::Value> = names
            .iter()
            .map(|n| (n.to_string(), serde_json::json!(format!("v-{n}"))))
            .collect();
        redact_response_headers(Some(&serde_json::Value::Object(map)))
    }

    #[test]
    fn f17_every_exact_sensitive_name_is_redacted_in_any_case() {
        for name in F17_EXACT_SENSITIVE {
            assert!(
                SENSITIVE_RESPONSE_HEADERS.contains(&name),
                "{name} missing from the list"
            );
            for spelling in [name.to_string(), name.to_ascii_uppercase(), mixed_case(name)] {
                assert!(is_sensitive_response_header(&spelling), "{spelling}");
                let h = redacted_headers_of(&[spelling.as_str()]);
                assert_eq!(h, serde_json::json!({ name: "[REDACTED]" }), "{spelling}");
            }
        }
    }

    #[test]
    fn f17_underscore_spellings_are_redacted_under_the_lowercased_key() {
        for (name, key) in [
            ("set_cookie", "set_cookie"),
            ("Set_Cookie", "set_cookie"),
            ("x_auth_token", "x_auth_token"),
            ("foo_session_id", "foo_session_id"),
            ("x_db_password", "x_db_password"),
            ("MCP_Session_Id", "mcp_session_id"),
            ("x_goog_upload_url", "x_goog_upload_url"),
            ("proxy_authentication_info", "proxy_authentication_info"),
        ] {
            assert!(is_sensitive_response_header(name), "{name}");
            // The key keeps its `_`: only the check normalises it.
            assert_eq!(
                redacted_headers_of(&[name]),
                serde_json::json!({ key: "[REDACTED]" }),
                "{name}"
            );
        }
    }

    #[test]
    fn f17_suffix_rule_redacts_prefixed_names() {
        for name in [
            "x-custom-token",
            "x-client-secret",
            "x-db-password",
            "X-DB-Password",
            "x-partner-api-key",
            "x-upstream-session-id",
            "x-amzn-remapped-authorization",
            "x-forwarded-authorization",
            "a-password",
            "a-api-key",
            "a-session-id",
            "a-authorization",
        ] {
            assert!(is_sensitive_response_header(name), "{name}");
            assert_eq!(
                redacted_headers_of(&[name])[name.to_ascii_lowercase()],
                "[REDACTED]",
                "{name}"
            );
        }
    }

    #[test]
    fn f17_keeps_the_token_and_secret_substring_rule() {
        // noetl/cli#133's rule, broader than noetl-tools': kept.
        for name in [
            "token",
            "tokens-x",
            "api-token-x",
            "x-token-expiry",
            "-token",
            "secret",
            "x-secret-hint",
            "x-client-secret",
            "clientsecret",
            "x_secret_ref",
        ] {
            assert!(is_sensitive_response_header(name), "{name}");
            assert_eq!(redacted_headers_of(&[name])[name], "[REDACTED]", "{name}");
        }
    }

    #[test]
    fn f17_near_misses_stay_visible() {
        for name in [
            "set-cookies",
            "x-set-cookie-policy",
            "x-session-idle",
            "apikeys",
            "x-apikey-id",
            "authorization-hint",
            "cookie-policy",
            "session",
            "x-session",
            "password",
            // A bare suffix has no prefix: not the suffix rule (noetl-tools
            // agrees), and none of these holds `token` / `secret`.
            "-password",
            "-api-key",
            "-session-id",
            "-authorization",
            "content-type",
            "location",
            "x-trace",
            "x-request-id",
            "etag",
        ] {
            assert!(!is_sensitive_response_header(name), "{name}");
            assert_eq!(redacted_headers_of(&[name])[name], format!("v-{name}"), "{name}");
        }
    }

    #[test]
    fn f17_url_bearing_headers_pass_through_scrubbed_of_run_secrets_only() {
        let _l = crate::secret_scrubber::test_lock();
        let _g = crate::secret_scrubber::begin_run();
        crate::secret_scrubber::register("f17-url-secret-91ab");
        let headers = serde_json::json!({
            "Location": "https://api.example.test/next?page=2",
            "Content-Location": "https://api.example.test/item?sig=f17-url-secret-91ab",
            "Link": "<https://api.example.test/p?cursor=abc>; rel=\"next\"",
            "Content-Type": "text/plain",
            "X-Trace": "trace-1",
            "Content-Length": 12,
        });
        let h = redact_response_headers(Some(&headers));
        assert_eq!(
            h,
            serde_json::json!({
                "location": "https://api.example.test/next?page=2",
                "content-location": "https://api.example.test/item?sig=[REDACTED]",
                "link": "<https://api.example.test/p?cursor=abc>; rel=\"next\"",
                "content-type": "text/plain",
                "x-trace": "trace-1",
                "content-length": "12",
            })
        );
    }

    #[test]
    fn f17_missing_or_malformed_headers_are_an_empty_object() {
        assert_eq!(redact_response_headers(None), serde_json::json!({}));
        for bad in [
            serde_json::json!(null),
            serde_json::json!("set-cookie: sid=1"),
            serde_json::json!(["set-cookie", "sid=1"]),
            serde_json::json!(7),
        ] {
            assert_eq!(redact_response_headers(Some(&bad)), serde_json::json!({}), "{bad}");
        }
        // A success without `headers` still has `headers: {}`.
        let result = ToolResult::success(serde_json::json!({"status_code": 200, "body": "x"}));
        let out = http_step_result(result).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out.result.unwrap()).unwrap();
        assert_eq!(v["headers"], serde_json::json!({}));
        assert_eq!(out.worker_result.unwrap()["data"]["headers"], serde_json::json!({}));
    }

    #[test]
    fn f17_worker_result_view_carries_the_same_redacted_headers() {
        let mut headers = serde_json::Map::new();
        for name in F17_EXACT_SENSITIVE {
            headers.insert(mixed_case(name), serde_json::json!(format!("leak-{name}")));
        }
        for name in [
            "X_DB_Password",
            "x-upstream-session-id",
            "x-custom-token",
            "Content-Type",
        ] {
            headers.insert(name.to_string(), serde_json::json!(format!("leak-{name}")));
        }
        let out = http_step_result(http_result(serde_json::Value::Object(headers))).unwrap();
        let local: serde_json::Value = serde_json::from_str(out.result.as_deref().unwrap()).unwrap();
        let worker = out.worker_result.expect("a success has a worker result");
        assert_eq!(worker["status"], "success");
        assert_eq!(
            worker["data"]["headers"], local["headers"],
            "both views share one value"
        );
        assert!(
            worker["data"].get("status").is_none(),
            "no local alias in the worker view"
        );
        let h = local["headers"].as_object().unwrap();
        assert_eq!(h.len(), F17_EXACT_SENSITIVE.len() + 4);
        for (name, value) in h {
            if name == "content-type" {
                assert_eq!(value, "leak-Content-Type");
            } else {
                assert_eq!(value, "[REDACTED]", "{name}");
            }
        }
        for view in [out.result.as_deref().unwrap().to_string(), worker.to_string()] {
            // Only the non-sensitive `content-type` value is shown.
            assert_eq!(view.matches("leak-").count(), 1, "{view}");
            assert!(view.contains("leak-Content-Type"), "{view}");
        }
    }

    #[test]
    fn f17_a_non_2xx_error_never_holds_a_response_header_value() {
        let mut headers = serde_json::Map::new();
        for name in
            F17_EXACT_SENSITIVE
                .iter()
                .copied()
                .chain(["x-db-password", "x_partner_api_key", "token", "location"])
        {
            headers.insert(name.to_string(), serde_json::json!(format!("hdr-val-{name}-4f2")));
        }
        for code in [302u16, 401, 403, 500] {
            let result = ToolResult::error(format!("HTTP {code} response"))
                .with_data(serde_json::json!({
                    "status_code": code,
                    "headers": headers.clone(),
                    "data": {"error": "denied"},
                    "body": {"error": "denied"},
                }))
                .with_exit_code(1);
            let err = http_step_result(result).unwrap_err().to_string();
            assert!(err.starts_with(&format!("HTTP {code} response")), "{err}");
            assert!(!err.contains("hdr-val-"), "a header value in the error: {err}");
        }
    }

    #[test]
    fn f17_expose_response_headers_is_a_bool_only() {
        // A deprecated no-op bool locally; the noetl-tools 6.4.1+ list form
        // (an opt-in to reveal named headers) is not accepted, so it cannot
        // be mistaken for one: a list or a string is a load-time error.
        for value in ["[set-cookie]", "set-cookie", "\"true\"", "{a: 1}"] {
            let yaml = format!("kind: http\nurl: https://x\nexpose_response_headers: {value}\n");
            let err = serde_yaml::from_str::<Tool>(&yaml).unwrap_err().to_string();
            assert!(err.contains("expected a boolean"), "{value}: {err}");
        }
        for (value, expected) in [("true", true), ("false", false)] {
            let yaml = format!("kind: http\nurl: https://x\nexpose_response_headers: {value}\n");
            match serde_yaml::from_str::<Tool>(&yaml).unwrap() {
                Tool::Http {
                    expose_response_headers,
                    ..
                } => assert_eq!(expose_response_headers, expected),
                other => panic!("expected http, got {other:?}"),
            }
        }
    }

    #[test]
    fn http_keys_parse_with_bare_and_block_auth() {
        match http("auth: my_api\nexpose_response_headers: true\n") {
            Tool::Http {
                auth: Some(a),
                expose_response_headers,
                ..
            } => {
                assert!(a.bare);
                assert_eq!(a.credential.as_deref(), Some("my_api"));
                assert!(expose_response_headers);
            }
            other => panic!("expected http, got {other:?}"),
        }
        match http("auth: {type: basic, username: u1, password: inline-pw-0b7e}\n") {
            Tool::Http { auth: Some(a), .. } => {
                assert!(!a.bare);
                assert_eq!(a.provider, "basic");
                assert_eq!(a.username.as_deref(), Some("u1"));
                assert_eq!(a.password.as_ref().map(|p| p.expose()), Some("inline-pw-0b7e"));
                assert!(!format!("{a:?}").contains("inline-pw-0b7e"), "Debug shows the password");
            }
            other => panic!("expected http, got {other:?}"),
        }
        let err = serde_yaml::from_str::<Tool>("kind: http\nurl: https://x\nauth: [a]\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("credential alias"), "{err}");
    }

    #[test]
    fn keychain_fallback_covers_basic_and_bare_http_aliases() {
        assert_eq!(
            keychain_fallback_aliases(&http("auth: {type: basic, credential: basic_api}\n")),
            vec!["basic_api".to_string()]
        );
        let bare = keychain_fallback_aliases(&http("auth: bare_api\n"));
        assert_eq!(bare, vec!["bare_api".to_string()]);
        let inline = http("auth: {type: basic, username: u, password: p}\n");
        assert!(keychain_fallback_aliases(&inline).is_empty());
    }

    // ---- http basic auth -----------------------------------------------------

    #[test]
    fn basic_auth_from_a_user_colon_password_credential() {
        locked(async {
            std::env::set_var("NOETL_CREDENTIAL_PARITY_BASIC_PAIR", "svc-user:pair-pw-31d9");
            let got = resolve_http_auth_header(&block("basic", Some("parity_basic_pair"))).await;
            std::env::remove_var("NOETL_CREDENTIAL_PARITY_BASIC_PAIR");
            assert_eq!(got.unwrap(), basic_header("svc-user", "pair-pw-31d9"));
        });
    }

    #[test]
    fn basic_auth_from_a_json_credential_and_username_override() {
        locked(async {
            std::env::set_var(
                "NOETL_CREDENTIAL_PARITY_BASIC_JSON",
                r#"{"type":"basic","data":{"username":"stored-u","password":"json-pw-58aa"}}"#,
            );
            let stored = resolve_http_auth_header(&block("basic", Some("parity_basic_json"))).await;
            let mut cfg = block("basic", Some("parity_basic_json"));
            cfg.username = Some("override-u".into());
            let overridden = resolve_http_auth_header(&cfg).await;
            std::env::remove_var("NOETL_CREDENTIAL_PARITY_BASIC_JSON");
            assert_eq!(stored.unwrap(), basic_header("stored-u", "json-pw-58aa"));
            assert_eq!(overridden.unwrap(), basic_header("override-u", "json-pw-58aa"));
        });
    }

    #[test]
    fn basic_auth_password_only_credential_needs_a_username() {
        locked(async {
            std::env::set_var("NOETL_CREDENTIAL_PARITY_BASIC_PW", "pw:with-colon-77");
            let mut cfg = block("basic", Some("parity_basic_pw"));
            cfg.username = Some("named-u".into());
            let with_user = resolve_http_auth_header(&cfg).await;
            std::env::remove_var("NOETL_CREDENTIAL_PARITY_BASIC_PW");
            // With `username:` the whole stored string is the password.
            assert_eq!(with_user.unwrap(), basic_header("named-u", "pw:with-colon-77"));

            std::env::set_var("NOETL_CREDENTIAL_PARITY_BASIC_NOCOLON", "lonely-pw-9e3c");
            let err = resolve_http_auth_header(&block("basic", Some("parity_basic_nocolon"))).await;
            std::env::remove_var("NOETL_CREDENTIAL_PARITY_BASIC_NOCOLON");
            let err = err.unwrap_err().to_string();
            assert!(err.contains("username:"), "{err}");
            assert!(!err.contains("lonely-pw-9e3c"), "secret in error: {err}");
        });
    }

    #[test]
    fn basic_auth_falls_back_to_the_keychain_binding() {
        locked(async {
            let stored = r#"{"username":"kc-user","password":"kc-basic-pw-2f60"}"#;
            let kc = kc_map("parity-kc-basic", stored);
            let cfg = block("basic", Some("parity-kc-basic"));
            assert_eq!(
                resolve_http_auth_header_in(&cfg, Some(&kc)).await.unwrap(),
                basic_header("kc-user", "kc-basic-pw-2f60")
            );
            assert!(resolve_http_auth_header(&cfg).await.is_err());
        });
    }

    #[test]
    fn basic_auth_inline_username_and_password() {
        locked(async {
            let mut cfg = block("basic", None);
            cfg.username = Some("inline-u".into());
            cfg.password = Some("inline-pw-4c11".into());
            assert_eq!(
                resolve_http_auth_header(&cfg).await.unwrap(),
                basic_header("inline-u", "inline-pw-4c11")
            );
        });
    }

    #[test]
    fn basic_auth_allows_an_empty_password() {
        locked(async {
            let want = basic_header("empty-pw-user", "");
            assert_eq!(want.1, format!("Basic {}", b64("empty-pw-user:")));
            // Inline `password: ""`.
            let mut cfg = block("basic", None);
            cfg.username = Some("empty-pw-user".into());
            cfg.password = Some("".into());
            assert_eq!(resolve_http_auth_header(&cfg).await.unwrap(), want);
            // A stored `user:` pair.
            let kc = kc_map("parity-empty-pair", "empty-pw-user:");
            let cfg = block("basic", Some("parity-empty-pair"));
            assert_eq!(resolve_http_auth_header_in(&cfg, Some(&kc)).await.unwrap(), want);
            // A stored JSON object with `"password": ""`.
            let kc = kc_map("parity-empty-json", r#"{"username":"empty-pw-user","password":""}"#);
            let cfg = block("basic", Some("parity-empty-json"));
            assert_eq!(resolve_http_auth_header_in(&cfg, Some(&kc)).await.unwrap(), want);
            // A missing password still errors; so does an unknown alias.
            let mut cfg = block("basic", None);
            cfg.username = Some("empty-pw-user".into());
            let err = resolve_http_auth_header(&cfg).await.unwrap_err().to_string();
            assert!(err.contains("credential: <alias>"), "{err}");
            let cfg = block("basic", Some("parity_basic_no_such_alias_5e1d"));
            assert!(resolve_http_auth_header(&cfg).await.is_err());
        });
    }

    #[test]
    fn basic_auth_errors_never_show_the_secret() {
        locked(async {
            // Nothing set.
            let err = resolve_http_auth_header(&block("basic", None)).await.unwrap_err();
            let err = err.to_string();
            assert!(err.contains("username:"), "{err}");
            assert!(err.contains("credential: <alias>"), "{err}");
            // Password without a username.
            let mut cfg = block("basic", None);
            cfg.password = Some("orphan-pw-6d02".into());
            let err = resolve_http_auth_header(&cfg).await.unwrap_err().to_string();
            assert!(err.contains("username:"), "{err}");
            assert!(!err.contains("orphan-pw-6d02"), "{err}");
            // Both password and credential.
            let mut cfg = block("basic", Some("whatever"));
            cfg.username = Some("u".into());
            cfg.password = Some("both-pw-1a1a".into());
            let err = resolve_http_auth_header(&cfg).await.unwrap_err().to_string();
            assert!(err.contains("not both"), "{err}");
            assert!(!err.contains("both-pw-1a1a"), "{err}");
            // A JSON credential without a password.
            let kc = kc_map("parity-nopw", r#"{"username":"u"}"#);
            let err = resolve_http_auth_header_in(&block("basic", Some("parity-nopw")), Some(&kc))
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("no `password` field"), "{err}");
        });
    }

    #[test]
    fn basic_auth_refuses_a_google_oauth_document() {
        locked(async {
            let doc = r#"{"type":"google_oauth","client_id":"c","client_secret":"s","refresh_token":"rt-basic-9"}"#;
            let kc = kc_map("parity-goog", doc);
            let mut cfg = block("basic", Some("parity-goog"));
            cfg.username = Some("u".into());
            let err = resolve_http_auth_header_in(&cfg, Some(&kc))
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("use `type: google_oauth`"), "{err}");
            assert!(!err.contains("rt-basic-9"), "{err}");
        });
    }

    #[test]
    fn unsupported_http_auth_type_lists_basic() {
        locked(async {
            let err = resolve_http_auth_header(&block("digest", None)).await.unwrap_err();
            let err = err.to_string();
            assert!(err.contains("bearer, api_key, basic, google_oauth"), "{err}");
        });
    }

    #[test]
    fn basic_auth_registers_password_token_and_header() {
        locked(async {
            let _g = crate::secret_scrubber::begin_run();
            let mut cfg = block("basic", None);
            cfg.username = Some("scrub-user".into());
            cfg.password = Some("scrub-basic-pw-8b41".into());
            let (_, value) = resolve_http_auth_header(&cfg).await.unwrap();
            let token = b64("scrub-user:scrub-basic-pw-8b41");
            assert_eq!(value, format!("Basic {token}"));
            for text in ["scrub-basic-pw-8b41", token.as_str(), value.as_str()] {
                let out = crate::secret_scrubber::scrub_str(&format!("x {text} y")).into_owned();
                assert!(!out.contains(text), "not scrubbed: {out}");
                assert!(out.contains("[REDACTED]"), "{out}");
            }
        });
    }

    // ---- bare `auth: <alias>` ------------------------------------------------

    #[test]
    fn bare_alias_plain_string_is_a_bearer_token() {
        let _l = crate::secret_scrubber::test_lock();
        assert_eq!(
            bare_alias_header("a", "  plain-tok-1  ").unwrap(),
            ("Authorization".to_string(), "Bearer plain-tok-1".to_string())
        );
    }

    #[test]
    fn bare_alias_structured_values() {
        let _l = crate::secret_scrubber::test_lock();
        assert_eq!(
            bare_alias_header("a", r#"{"type":"bearer","token":"struct-tok-2"}"#).unwrap(),
            ("Authorization".to_string(), "Bearer struct-tok-2".to_string())
        );
        assert_eq!(
            bare_alias_header("a", r#"{"type":"bearer","data":{"token":"env-tok-3"}}"#).unwrap(),
            ("Authorization".to_string(), "Bearer env-tok-3".to_string())
        );
        assert_eq!(
            bare_alias_header("a", r#"{"type":"basic","username":"bu","password":"bp-44"}"#).unwrap(),
            basic_header("bu", "bp-44")
        );
        assert_eq!(
            bare_alias_header("a", r#"{"username":"tu","password":"typeless-55"}"#).unwrap(),
            basic_header("tu", "typeless-55")
        );
        assert_eq!(
            bare_alias_header("a", r#"{"type":"api_key","header":"X-Key","value":"key-66"}"#).unwrap(),
            ("X-Key".to_string(), "key-66".to_string())
        );
        assert_eq!(
            bare_alias_header("a", r#"{"type":"api_key","key":"key-77"}"#).unwrap(),
            ("X-API-Key".to_string(), "key-77".to_string())
        );
    }

    #[test]
    fn bare_alias_refusals_never_show_the_value() {
        let _l = crate::secret_scrubber::test_lock();
        let goog = r#"{"type":"google_oauth","client_id":"c","client_secret":"s","refresh_token":"rt-bare-8"}"#;
        let err = bare_alias_header("gm", goog).unwrap_err().to_string();
        assert!(err.contains("type: google_oauth"), "{err}");
        assert!(!err.contains("rt-bare-8"), "{err}");
        let err = bare_alias_header("pg", r#"{"type":"postgres","password":"pg-pw-99"}"#)
            .unwrap_err()
            .to_string();
        assert!(err.contains("type `postgres`"), "{err}");
        assert!(!err.contains("pg-pw-99"), "{err}");
        let err = bare_alias_header("o", r#"{"what":"obj-val-10"}"#).unwrap_err();
        let err = err.to_string();
        assert!(err.contains("without a `type`"), "{err}");
        assert!(!err.contains("obj-val-10"), "{err}");
    }

    /// Codex r5 #1: object-looking text that does not parse (a truncated
    /// google_oauth document) and JSON arrays are refused, never sent as a
    /// bearer token, and neither the error nor the scrubber holds the value.
    #[test]
    fn bare_alias_refuses_malformed_json_documents() {
        locked(async {
            let _g = crate::secret_scrubber::begin_run();
            let truncated = r#"{"type":"google_oauth","client_secret":"cs-trunc-14","refresh_token":"rt-trunc-15"#;
            let array = r#"["arr-secret-16", "arr-secret-17"]"#;
            let padded = "  \n{\"token\": \"pad-secret-18\"";
            for value in [truncated, array, padded] {
                let err = bare_alias_header("doc", value).unwrap_err().to_string();
                assert!(err.contains("credential `doc` looks like a JSON document"), "{err}");
                assert!(!err.contains("Bearer"), "{err}");
                for secret in [
                    "cs-trunc-14",
                    "rt-trunc-15",
                    "arr-secret-16",
                    "arr-secret-17",
                    "pad-secret-18",
                ] {
                    assert!(!err.contains(secret), "{err}");
                }
            }
            // Refused values are not registered with the scrubber either.
            let out = crate::secret_scrubber::scrub_str("x rt-trunc-15 y").into_owned();
            assert_eq!(out, "x rt-trunc-15 y");
        });
    }

    #[test]
    fn bare_alias_plain_and_jwt_tokens_stay_bearer() {
        let _l = crate::secret_scrubber::test_lock();
        assert_eq!(
            bare_alias_header("a", "plain-tok-19").unwrap(),
            ("Authorization".to_string(), "Bearer plain-tok-19".to_string())
        );
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ4In0.c2lnLTIw";
        assert_eq!(
            bare_alias_header("a", jwt).unwrap(),
            ("Authorization".to_string(), format!("Bearer {jwt}"))
        );
    }

    #[test]
    fn bare_alias_resolves_from_the_store_then_the_keychain() {
        locked(async {
            std::env::set_var("NOETL_CREDENTIAL_PARITY_BARE_STORE", "bare-store-tok-11");
            let stored = resolve_http_auth_header(&CliAuthConfig::bare_alias("parity_bare_store")).await;
            std::env::remove_var("NOETL_CREDENTIAL_PARITY_BARE_STORE");
            assert_eq!(
                stored.unwrap(),
                ("Authorization".to_string(), "Bearer bare-store-tok-11".to_string())
            );
            let stored = r#"{"username":"kc-bu","password":"kc-bare-pw-12"}"#;
            let kc = kc_map("parity-bare-kc", stored);
            let cfg = CliAuthConfig::bare_alias("parity-bare-kc");
            assert_eq!(
                resolve_http_auth_header_in(&cfg, Some(&kc)).await.unwrap(),
                basic_header("kc-bu", "kc-bare-pw-12")
            );
            let err = resolve_http_auth_header(&cfg).await.unwrap_err().to_string();
            assert!(err.contains("parity-bare-kc"), "{err}");
        });
    }

    #[test]
    fn bare_alias_registers_the_token() {
        locked(async {
            let _g = crate::secret_scrubber::begin_run();
            let kc = kc_map("parity-bare-scrub", "bare-scrub-tok-13");
            let cfg = CliAuthConfig::bare_alias("parity-bare-scrub");
            resolve_http_auth_header_in(&cfg, Some(&kc)).await.unwrap();
            let out = crate::secret_scrubber::scrub_str("t=bare-scrub-tok-13").into_owned();
            assert_eq!(out, "t=[REDACTED]");
        });
    }
}

/// `kind: python` (noetl-tools 6.4.0 `PythonTool` semantics, run locally).
/// Each test that spawns python returns early, with a note, when the
/// interpreter is missing.
#[cfg(test)]
mod python_tests {
    use super::*;
    use crate::playbook::PythonScriptSource;
    use serde_json::json;

    fn have_python() -> bool {
        let found = std::process::Command::new(default_python())
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !found {
            eprintln!("skipping: `{}` is not on PATH", default_python());
        }
        found
    }

    fn locked<F: std::future::Future>(fut: F) -> F::Output {
        let _l = crate::secret_scrubber::test_lock();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(fut)
    }

    fn bridge(vars: &HashMap<String, String>) -> BridgeContext<'_> {
        BridgeContext {
            execution_id: 0,
            step: "t",
            variables: vars,
            server_url: String::new(),
            worker_id: None,
            command_id: None,
            keychain_auth: None,
        }
    }

    fn python(code: &str) -> Tool {
        Tool::Python {
            code: Some(code.to_string()),
            script: None,
            args: HashMap::new(),
            python: None,
            env: HashMap::new(),
            timeout_seconds: None,
            cwd: None,
        }
    }

    fn with_args(mut tool: Tool, new_args: serde_json::Value) -> Tool {
        if let Tool::Python { args, .. } = &mut tool {
            *args = serde_json::from_value(new_args).expect("an args map");
        }
        tool
    }

    /// The step result, parsed when it is JSON (a string result is stored
    /// as is).
    async fn run(tool: &Tool) -> Result<serde_json::Value> {
        let vars = HashMap::new();
        let outcome = dispatch_via_registry(tool, &bridge(&vars)).await?;
        let text = outcome.result.expect("a python step has a result");
        Ok(serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text)))
    }

    /// The local runner reproduces noetl-tools' `PythonTool::execute_code`:
    /// same status, data, exit code, stdout, stderr and error for the same
    /// script, args and context.
    #[test]
    fn local_runner_matches_noetl_tools_python_tool() {
        if !have_python() {
            return;
        }
        locked(async {
            let scripts = [
                "result = {'n': n * 2, 'name': name, 'via': input_data['name']}",
                "def main(n, **kw):\n    return {'sum': n + len(kw)}",
                "async def main(name):\n    return name.upper()",
                "# a comment\nreturn {'top': input_data['n'], 'args': sorted(args)}",
                "print('only printing')\nimport sys\nsys.stderr.write('warn\\n')",
                "import sys\nprint('partial')\nsys.stderr.write('bad\\n')\nsys.exit(3)",
                "result = 'plain string'",
                "result = None\nprint('{\"looks\": \"json\"}')",
                "result = {'step': step, 'id': execution_id, 'vars': variables}",
            ];
            let mut args = HashMap::new();
            args.insert("n".to_string(), json!(21));
            args.insert("name".to_string(), json!("py"));
            let mut ctx = ToolsExecutionContext {
                execution_id: 7,
                step: "the_step".to_string(),
                ..ToolsExecutionContext::default()
            };
            ctx.variables.insert("workload.x".to_string(), json!("1"));
            let tool = noetl_tools::tools::PythonTool::new();
            let no_env = HashMap::new();
            let opts = PythonOptions {
                args: args.clone(),
                ..PythonOptions::default()
            };
            for code in scripts {
                let theirs = tool
                    .execute_code(code, &args, &no_env, &default_python(), None, None, &ctx)
                    .await
                    .expect("noetl-tools runs it");
                let ours = run_python_process(code, &opts, &ctx).await.expect("the bridge runs it");
                assert_eq!(ours.status, theirs.status, "{code}");
                assert_eq!(ours.data, theirs.data, "{code}");
                assert_eq!(ours.exit_code, theirs.exit_code, "{code}");
                assert_eq!(ours.stdout, theirs.stdout, "{code}");
                assert_eq!(ours.stderr, theirs.stderr, "{code}");
                assert_eq!(ours.error, theirs.error, "{code}");
            }
        });
    }

    #[test]
    fn result_shapes_are_the_workers() {
        if !have_python() {
            return;
        }
        locked(async {
            let code = "result = {'n': n, 'items': items, 'deep': cfg['deep']}";
            let global = with_args(python(code), json!({"n": 2, "items": [1, 2], "cfg": {"deep": true}}));
            let got = run(&global).await.unwrap();
            assert_eq!(got, json!({"n": 2, "items": [1, 2], "deep": true}));

            let code = "def main(a, b=1):\n    return a + b";
            let main = with_args(python(code), json!({"a": 40, "b": 2}));
            assert_eq!(run(&main).await.unwrap(), json!(42));

            let code = "return {'got': input_data.get('k')}";
            let top = with_args(python(code), json!({"k": "v"}));
            assert_eq!(run(&top).await.unwrap(), json!({"got": "v"}));

            let printed = run(&python("print('hi')")).await.unwrap();
            assert_eq!(printed, json!({"stdout": "hi\n", "stderr": ""}));

            let text = run(&python("result = 'plain'")).await.unwrap();
            assert_eq!(text, json!("plain"));
        });
    }

    #[test]
    fn nonzero_exit_fails_with_the_scrubbed_tail() {
        if !have_python() {
            return;
        }
        locked(async {
            let guard = crate::secret_scrubber::begin_run();
            guard.register("py-bridge-secret-5531");
            let code = "import sys\nprint('out py-bridge-secret-5531')\n\
                        sys.stderr.write('err py-bridge-secret-5531\\n')\nsys.exit(4)";
            let err = run(&python(code)).await.unwrap_err().to_string();
            assert!(err.starts_with("Python script exited with code 4"), "{err}");
            assert!(err.contains("stderr:\nerr [REDACTED]"), "{err}");
            assert!(err.contains("stdout:\nout [REDACTED]"), "{err}");
            assert!(!err.contains("py-bridge-secret-5531"), "{err}");

            let raised = run(&python("raise RuntimeError('boom-77')")).await;
            let raised = raised.unwrap_err().to_string();
            assert!(raised.starts_with("Python script exited with code 1"), "{raised}");
            assert!(raised.contains("RuntimeError: boom-77"), "{raised}");
        });
    }

    /// A timeout kills the interpreter's whole process group: a subprocess
    /// the script started does not survive it.
    #[cfg(unix)]
    #[test]
    fn timeout_kills_the_scripts_children() {
        if !have_python() {
            return;
        }
        locked(async {
            let pid_file = std::env::temp_dir().join(format!("noetl-python-pgroup-{}.pid", std::process::id()));
            let _ = std::fs::remove_file(&pid_file);
            let code = format!(
                "import subprocess, time\np = subprocess.Popen(['sleep', '30'])\n\
                 with open(r'{}', 'w') as f:\n    f.write(str(p.pid))\ntime.sleep(30)",
                pid_file.display()
            );
            let mut tool = python(&code);
            if let Tool::Python { timeout_seconds, .. } = &mut tool {
                *timeout_seconds = Some(json!(1));
            }
            let started = std::time::Instant::now();
            let err = run(&tool).await.unwrap_err().to_string();
            assert!(
                started.elapsed() < std::time::Duration::from_secs(5),
                "did not time out"
            );
            let want = "Python script timed out (Execution timed out after 1 seconds)";
            assert!(err.starts_with(want), "{err}");
            let pid = std::fs::read_to_string(&pid_file).expect("pid file").trim().to_string();
            let _ = std::fs::remove_file(&pid_file);
            assert!(!pid.is_empty(), "no pid recorded");
            let alive = || {
                std::process::Command::new("kill")
                    .args(["-0", pid.as_str()])
                    .stderr(std::process::Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success())
            };
            // The killed `sleep` is reparented and reaped; allow for that.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while alive() && std::time::Instant::now() < deadline {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            assert!(!alive(), "child process {pid} survived the timeout");
        });
    }

    #[test]
    fn env_cwd_and_interpreter_apply() {
        if !have_python() {
            return;
        }
        locked(async {
            let dir = std::env::temp_dir().join(format!("noetl-python-cwd-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let dir = dir.canonicalize().unwrap();
            let code = "import os\nresult = {'v': os.environ['PY_V'], 'n': os.environ['PY_N'], 'cwd': os.getcwd()}";
            let mut env = HashMap::new();
            env.insert("PY_V".to_string(), json!("from-env"));
            env.insert("PY_N".to_string(), json!(" 3x"));
            let tool = Tool::Python {
                code: Some(code.to_string()),
                script: None,
                args: HashMap::new(),
                python: Some(default_python()),
                env,
                timeout_seconds: Some(json!("30")),
                cwd: Some(dir.display().to_string()),
            };
            let got = run(&tool).await.unwrap();
            assert_eq!(got["v"], "from-env");
            assert_eq!(got["n"], " 3x", "a string value is set as is");
            let cwd = std::path::PathBuf::from(got["cwd"].as_str().unwrap());
            assert_eq!(cwd.canonicalize().unwrap(), dir);
            std::fs::remove_dir_all(&dir).ok();

            let mut bad = python("result = 1");
            if let Tool::Python { env, .. } = &mut bad {
                env.insert("OBJ".to_string(), json!({"a": 1}));
            }
            let err = run(&bad).await.unwrap_err().to_string();
            assert!(err.contains("python tool: env.OBJ must be a string"), "{err}");

            let mut missing = python("result = 1");
            if let Tool::Python { python, .. } = &mut missing {
                *python = Some("noetl-no-such-python-interpreter".to_string());
            }
            let err = run(&missing).await.unwrap_err().to_string();
            assert!(err.contains("noetl-no-such-python-interpreter"), "{err}");
        });
    }

    /// Root `keychain:` values never reach the script's stdin `variables`.
    #[test]
    fn stdin_variables_leave_out_keychain_values() {
        if !have_python() {
            return;
        }
        locked(async {
            let mut vars = HashMap::new();
            vars.insert("workload.region".to_string(), "eu".to_string());
            vars.insert("keychain.api".to_string(), "kc-value".to_string());
            let tool = python("result = {'keys': sorted(variables), 'step': step}");
            let outcome = dispatch_via_registry(&tool, &bridge(&vars)).await.unwrap();
            let got: serde_json::Value = serde_json::from_str(outcome.result.as_deref().unwrap()).unwrap();
            assert_eq!(got, json!({"keys": ["workload.region"], "step": "t"}));
        });
    }

    #[test]
    fn script_file_source_loads_through_noetl_tools() {
        if !have_python() {
            return;
        }
        locked(async {
            let file = std::env::temp_dir().join(format!("noetl-python-src-{}.py", std::process::id()));
            std::fs::write(&file, "result = {'from_file': x + 1}\n").unwrap();
            let script = PythonScript {
                uri: Some(file.display().to_string()),
                source: Some(PythonScriptSource {
                    source_type: Some("file".to_string()),
                    ..Default::default()
                }),
            };
            let tool = Tool::Python {
                code: None,
                script: Some(script),
                args: [("x".to_string(), json!(1))].into(),
                python: None,
                env: HashMap::new(),
                timeout_seconds: None,
                cwd: None,
            };
            let got = run(&tool).await;
            std::fs::remove_file(&file).ok();
            assert_eq!(got.unwrap(), json!({"from_file": 2}));
        });
    }

    /// noetl-tools 6.4.0 deserializes `PythonConfig.env` as a string map, so
    /// the worker refuses a number, bool or null (unlike the shell `env:`):
    /// the local runtime refuses them too, naming the variable, never the
    /// value.
    #[test]
    fn python_env_refuses_what_the_worker_refuses() {
        let one = |v: serde_json::Value| python_env(&[("SECRET_VAR".to_string(), v)].into());
        let ok = one(json!("8080")).unwrap();
        assert_eq!(ok["SECRET_VAR"], "8080", "a string is set as is");
        assert_eq!(one(json!("")).unwrap()["SECRET_VAR"], "");
        for (value, got) in [
            (json!(8080), "got a number"),
            (json!(1.5), "got a number"),
            (json!(true), "got a bool"),
            (serde_json::Value::Null, "got null"),
            (json!(["s3cr3t-value"]), "got an array"),
            (json!({"k": "s3cr3t-value"}), "got an object"),
        ] {
            let err = one(value.clone()).unwrap_err().to_string();
            assert!(err.contains("python tool: env.SECRET_VAR must be a string"), "{err}");
            assert!(err.contains(got), "{value}: {err}");
            assert!(!err.contains("s3cr3t-value") && !err.contains("8080"), "{err}");
        }
        // Each value matches what the worker accepts: its config type is a
        // `HashMap<String, String>`.
        let worker_accepts = |v: serde_json::Value| serde_json::from_value::<HashMap<String, String>>(json!({"K": v}));
        for value in [json!("x"), json!(1), json!(false), serde_json::Value::Null] {
            let local = python_env(&[("K".to_string(), value.clone())].into()).is_ok();
            assert_eq!(local, worker_accepts(value.clone()).is_ok(), "{value}");
        }
        // The shell `env:` still coerces (noetl-tools' `ShellConfig` does).
        let shell = shell_env(&[("N".to_string(), json!(3))].into()).unwrap();
        assert_eq!(shell["N"], "3");
    }

    #[test]
    fn python_env_number_fails_the_step_before_python_runs() {
        locked(async {
            let mut tool = python("result = 1");
            if let Tool::Python { env, .. } = &mut tool {
                env.insert("PORT".to_string(), json!(8080));
            }
            let err = run(&tool).await.unwrap_err().to_string();
            assert!(
                err.contains("python tool: env.PORT must be a string; got a number"),
                "{err}"
            );
        });
    }

    /// A one-request-per-connection HTTP server on 127.0.0.1 answering the
    /// i-th request with `responses[i]` (the last one repeats); returns its
    /// address and the number of requests served.
    async fn scripted_server(
        responses: Vec<(u16, &'static str)>,
    ) -> (std::net::SocketAddr, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::Ordering;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let served = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = served.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = vec![0u8; 8192];
                let mut request: Vec<u8> = Vec::new();
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }
                let i = counter.fetch_add(1, Ordering::SeqCst);
                let (status, body) = responses[i.min(responses.len() - 1)];
                let resp = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        (addr, served)
    }

    fn http_source_tool(addr: std::net::SocketAddr) -> Tool {
        Tool::Python {
            code: None,
            script: Some(PythonScript {
                uri: None,
                source: Some(PythonScriptSource {
                    source_type: Some("http".to_string()),
                    endpoint: Some(format!("http://{addr}/step.py")),
                    ..Default::default()
                }),
            }),
            args: HashMap::new(),
            python: None,
            env: HashMap::new(),
            timeout_seconds: None,
            cwd: None,
        }
    }

    fn fast_retry(max_retries: u32) -> RetryConfig {
        let policy = json!({"max_retries": max_retries, "initial_delay_ms": 1, "max_delay_ms": 1});
        serde_json::from_value(policy).expect("a valid retry block")
    }

    /// The worker loads an external source inside `PythonTool::execute`, so
    /// a `retry:` block retries a failed fetch: each attempt fetches again.
    /// (The fetch fails before any interpreter starts.)
    #[test]
    fn retry_covers_loading_an_external_source() {
        locked(async {
            let vars = HashMap::new();
            let (addr, served) = scripted_server(vec![(503, "busy")]).await;
            let tool = http_source_tool(addr);
            let policy = fast_retry(2);
            let err = dispatch_with_retry(&tool, &bridge(&vars), Some(&policy))
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("returned HTTP 503"), "{err}");
            let n = served.load(std::sync::atomic::Ordering::SeqCst);
            assert_eq!(n, 3, "max_retries 2: three fetches, got {n}");

            // Without a retry block the fetch runs once.
            let (addr, served) = scripted_server(vec![(503, "busy")]).await;
            dispatch_via_registry(&http_source_tool(addr), &bridge(&vars))
                .await
                .unwrap_err();
            assert_eq!(served.load(std::sync::atomic::Ordering::SeqCst), 1);
        });
    }

    #[test]
    fn retried_fetch_then_runs_the_script() {
        if !have_python() {
            return;
        }
        locked(async {
            let vars = HashMap::new();
            let (addr, served) = scripted_server(vec![(503, "busy"), (200, "result = {'loaded': True}")]).await;
            let policy = fast_retry(3);
            let outcome = dispatch_with_retry(&http_source_tool(addr), &bridge(&vars), Some(&policy))
                .await
                .unwrap();
            let got: serde_json::Value = serde_json::from_str(outcome.result.as_deref().unwrap()).unwrap();
            assert_eq!(got, json!({"loaded": true}));
            assert_eq!(served.load(std::sync::atomic::Ordering::SeqCst), 2);
        });
    }

    /// Loader errors keep the class the worker's loader gives them, so the
    /// retry engine treats them alike: a missing file is a retryable `Io`
    /// error, a source that does not classify a non-retryable
    /// `Configuration` error.
    #[test]
    fn load_errors_keep_their_noetl_tools_class() {
        locked(async {
            let missing = PythonScript {
                uri: Some("/nonexistent/noetl/step.py".to_string()),
                source: Some(PythonScriptSource {
                    source_type: Some("file".to_string()),
                    ..Default::default()
                }),
            };
            let err = python_load_code(None, Some(&missing)).await.unwrap_err();
            assert!(matches!(err, ToolError::Io(_)) && err.is_retryable(), "{err}");
            let err = python_load_code(None, None).await.unwrap_err();
            assert!(
                matches!(err, ToolError::Configuration(_)) && !err.is_retryable(),
                "{err}"
            );
            assert_eq!(python_load_code(Some("x = 1"), None).await.unwrap(), "x = 1");
        });
    }

    #[test]
    fn scrubbed_tool_error_keeps_its_class() {
        let _l = crate::secret_scrubber::test_lock();
        let http = scrub_tool_error(ToolError::Http("fetch failed".into()));
        assert!(matches!(&http, ToolError::Http(m) if m == "fetch failed"), "{http}");
        let io = scrub_tool_error(ToolError::Io("x".into()));
        assert!(matches!(io, ToolError::Io(_)));
        let timeout = scrub_tool_error(ToolError::Timeout(5));
        assert!(matches!(timeout, ToolError::Timeout(5)));
    }

    #[test]
    fn source_kinds_follow_noetl_tools() {
        let source = |t: &str| PythonScriptSource {
            source_type: Some(t.to_string()),
            ..Default::default()
        };
        let script = |uri: Option<&str>, src: PythonScriptSource| PythonScript {
            uri: uri.map(str::to_string),
            source: Some(src),
        };
        let inline = PythonScriptSource {
            code: Some("x = 1".to_string()),
            ..Default::default()
        };
        let kind = |code: Option<&str>, s: PythonScript| python_source_kind(code, Some(&s)).unwrap();
        let flat = kind(Some("flat"), script(None, inline.clone()));
        assert_eq!(flat, PythonSourceKind::Inline("flat".to_string()));
        let nested = kind(None, script(None, inline));
        assert_eq!(nested, PythonSourceKind::Inline("x = 1".to_string()));
        let file = kind(None, script(Some("a.py"), source("file")));
        assert_eq!(file, PythonSourceKind::File("a.py".to_string()));
        let gcs = kind(None, script(Some("gs://b/o.py"), source("gcs")));
        assert_eq!(gcs, PythonSourceKind::Gcs("gs://b/o.py".to_string()));
        let mut http = source("http");
        http.endpoint = Some("https://h/s.py".to_string());
        let http = kind(None, script(Some("label"), http));
        assert_eq!(http, PythonSourceKind::Http("https://h/s.py".to_string()));
        let err = |s: Option<PythonScript>| python_source_kind(None, s.as_ref()).unwrap_err().to_string();
        let none = err(None);
        assert!(none.contains("has no code"), "{none}");
        let no_uri = err(Some(script(None, source("file"))));
        assert!(no_uri.contains("requires `script.uri`"), "{no_uri}");
        let no_url = err(Some(script(None, source("http"))));
        assert!(no_url.contains("requires `source.endpoint`"), "{no_url}");
        let unknown = err(Some(script(None, source("s3"))));
        assert!(unknown.contains("`source.type: s3` is unknown"), "{unknown}");
        let empty = err(Some(script(None, source("inline"))));
        assert!(empty.contains("has no `code`"), "{empty}");
    }

    /// `script.source.timeout` is template-capable like the server's
    /// rendered config: a template is kept at load, a bad literal fails at
    /// load, and the bridge types the rendered value for the loader (text
    /// `"45"` is 45, blank is unset) or refuses it before the step runs.
    #[test]
    fn source_timeout_is_typed_after_rendering() {
        let parsed = |yaml: &str| serde_yaml::from_str::<PythonScriptSource>(yaml);
        let templated = parsed("{ type: http, timeout: '{{ workload.fetch_timeout }}' }");
        let templated = templated.unwrap();
        assert_eq!(templated.timeout, Some(json!("{{ workload.fetch_timeout }}")));
        assert_eq!(parsed("{ timeout: 12 }").unwrap().timeout, Some(json!(12)));
        assert_eq!(parsed("{ timeout: ~ }").unwrap().timeout, None);
        let bad = parsed("{ timeout: soon }").unwrap_err().to_string();
        assert!(bad.contains("`script.source.timeout:`"), "{bad}");

        let script = |timeout: serde_json::Value| PythonScript {
            uri: Some("https://h/s.py".to_string()),
            source: Some(PythonScriptSource {
                source_type: Some("http".to_string()),
                timeout: Some(timeout),
                ..Default::default()
            }),
        };
        let typed = |v: serde_json::Value| python_script_typed(&script(v)).map(|s| s.source.unwrap().timeout);
        assert_eq!(typed(json!("45")).unwrap(), Some(json!(45)));
        assert_eq!(typed(json!(" 7 ")).unwrap(), Some(json!(7)));
        assert_eq!(typed(json!(9)).unwrap(), Some(json!(9)));
        assert_eq!(typed(json!("")).unwrap(), None);
        let err = typed(json!("later")).unwrap_err().to_string();
        assert!(err.contains("python tool: `script.source.timeout:`"), "{err}");
        // The typed block is what noetl-tools' loader config accepts.
        let typed_script = python_script_typed(&script(json!("45"))).unwrap();
        let loader = serde_json::to_value(typed_script).unwrap();
        assert_eq!(loader["source"]["timeout"], json!(45));
    }

    /// Only an absent `python:` defaults; an explicit blank is refused, as
    /// the worker refuses the null the server renders it to.
    #[test]
    fn interpreter_defaults_only_when_absent() {
        assert_eq!(python_interpreter(None).unwrap(), default_python());
        assert_eq!(
            python_interpreter(Some(" /usr/bin/python3 ")).unwrap(),
            "/usr/bin/python3"
        );
        for blank in ["", "   "] {
            let err = python_interpreter(Some(blank)).unwrap_err().to_string();
            assert!(err.contains("`python:` is blank"), "{blank:?}: {err}");
        }
    }

    /// A blank `python:` fails the step before any interpreter runs.
    #[test]
    fn blank_interpreter_fails_the_step() {
        locked(async {
            let mut tool = python("print('ran-the-script')");
            if let Tool::Python { python, .. } = &mut tool {
                *python = Some(String::new());
            }
            let err = run(&tool).await.unwrap_err().to_string();
            assert!(err.contains("`python:` is blank"), "{err}");
        });
    }

    /// An explicit YAML-null `python:` is refused at load (the worker's
    /// required `PythonConfig.python` string rejects it); only an absent key
    /// takes the `$PYTHON_PATH` / `python3` default.
    #[test]
    fn null_interpreter_is_refused_at_load() {
        for null in ["null", "~", ""] {
            let yaml = format!("kind: python\ncode: result = 1\npython: {null}\n");
            let err = serde_yaml::from_str::<Tool>(&yaml).unwrap_err().to_string();
            assert!(err.contains("`python:` is null"), "{null:?}: {err}");
        }
        let absent: Tool = serde_yaml::from_str("kind: python\ncode: result = 1\n").unwrap();
        assert!(matches!(absent, Tool::Python { python: None, .. }));
        let set: Tool = serde_yaml::from_str("kind: python\ncode: result = 1\npython: python3\n").unwrap();
        assert!(matches!(set, Tool::Python { python: Some(ref p), .. } if p == "python3"));
    }

    /// A null `args:` / `input:` is no arguments, as on the worker (the
    /// server omits it and noetl-tools defaults `args` to an empty map).
    #[test]
    fn null_args_are_no_arguments() {
        for key in ["args", "input"] {
            for null in ["null", "~", ""] {
                let yaml = format!("kind: python\ncode: result = 1\n{key}: {null}\n");
                let tool: Tool = serde_yaml::from_str(&yaml).unwrap_or_else(|e| panic!("{yaml}: {e}"));
                assert!(
                    matches!(tool, Tool::Python { ref args, .. } if args.is_empty()),
                    "{yaml}"
                );
            }
        }
        let tool: Tool = serde_yaml::from_str("kind: python\ncode: result = 1\ninput: {a: 1}\n").unwrap();
        assert!(matches!(tool, Tool::Python { ref args, .. } if args.get("a") == Some(&json!(1))));
    }

    #[test]
    fn wrapper_is_noetl_tools_wrapper() {
        let wrapped = python_wrapper_script("return 1");
        let def = "def __noetl_step__(args, input_data, **kw):\n    return 1\n\n";
        assert!(wrapped.contains(def), "{wrapped}");
        let call = "\nresult = __noetl_step__(args, input_data)\n";
        assert!(wrapped.contains(call), "{wrapped}");
        let emit = "sys.stdout.write('@@__NOETL_RESULT__@@' + json.dumps(__noetl_captured, default=str) + '\\n')";
        assert!(wrapped.contains(emit), "{wrapped}");
        // A `return` inside a function is not top-level.
        let plain = python_wrapper_script("def main():\n    return 1");
        assert!(!plain.contains("__noetl_step__"), "{plain}");
        let (captured, rest) = python_extract_result("a\n@@__NOETL_RESULT__@@{\"k\": 1}\nb\n");
        assert_eq!(captured, Some(json!({"k": 1})));
        assert_eq!(rest, "a\nb\n");
    }

    #[test]
    fn failure_messages() {
        let reason = Some("Execution timed out after 2 seconds");
        let timeout = python_failure_message(None, true, reason, "", "");
        assert_eq!(timeout, "Python script timed out (Execution timed out after 2 seconds)");
        let signal = python_failure_message(Some(-1), false, None, "", "");
        assert_eq!(signal, "Python script exited with code -1 (terminated by a signal)");
        let exit = python_failure_message(Some(2), false, Some("x"), "o\n", "e\n");
        assert_eq!(exit, "Python script exited with code 2\nstderr:\ne\nstdout:\no");
    }
}
