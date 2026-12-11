//! `noetl serve` — playbooks as an MCP server and as agents, on the local
//! runtime (and, through `noetl subscribe --serve`, on the daemon).
//!
//! The same surface noetl-server exposes behind `NOETL_MCP_SERVER` and
//! `NOETL_AGENT_ENDPOINT` (build plan items 5 and 7), answered by running the
//! playbook in-process with [`PlaybookRunner`]:
//!
//! | Route | What |
//! |---|---|
//! | `POST /mcp` | MCP Streamable HTTP, JSON replies, stateless: `initialize`, `ping`, `tools/list`, `tools/call`; notifications get `202` |
//! | `GET /api/agents` | the cards of every playbook with `metadata.expose.agent` |
//! | `GET /api/agents/cards/{*path}` | one card |
//! | `POST /api/agents/send` | `{agent, input, callback_url?}` → `202 {task_id, status, callback_token?}` |
//! | `GET /api/agents/tasks/{task_id}` | `{task_id, agent, status, result \| error}` |
//! | `POST /hooks/{*path}` | with `--webhooks`: a playbook with `metadata.expose.webhook`, run with the JSON body as its typed workload, synchronously or (`mode: async`) as a task (see [`webhook`]) |
//! | `GET /hooks/tasks/{task_id}` | with `--webhooks`: a webhook task's `{task_id, route, status, result? \| error?, timed_out?, expires_at?}` (global bearer) |
//! | `GET /healthz` | liveness |
//! | `GET /readyz` | readiness: `200 {"status":"ready"}`, or `503` while draining, when the playbook directory is gone, or (`--strict`) when an exposed playbook cannot be served |
//!
//! # Same opt-in as the server
//!
//! A playbook is served only if it declares `metadata.expose.mcp` (`tool`,
//! `description`, `input_schema`, optional `mode`, `timeout`, `result_step`)
//! or `metadata.expose.agent` (`card.{name, description, version?, skills?}`,
//! `input_schema` or the mcp one, `result_step`). The input schema is written
//! by hand and is the argument allowlist: an argument not under `properties`
//! is refused unless `additionalProperties: true`, so a caller cannot set a
//! `workload` key the author did not expose. Arguments become `workload.*`
//! variables verbatim, never template-rendered, with `{{`, `{%` and `{#` defanged
//! (`{ {`, `{ %`, `{ #`) — the same
//! treatment model output gets in an agent's sub-playbook call.
//!
//! The playbook directory is rescanned on every listing and call, so editing a
//! playbook needs no restart. Files that declare `expose:` but cannot be
//! served are reported under `_meta["noetl/not_served"]` / `not_served`.
//!
//! # Service mode (containers, Cloud Run)
//!
//! - `--port N` listens on `0.0.0.0:N`. Without `--listen` and `--port`, the
//!   `PORT` environment variable (which Cloud Run sets) is used the same way
//!   when set and not empty, and the startup line says so; `PORT` is ignored
//!   (not even parsed) when `--listen` or `--port` is given. A non-loopback
//!   listener still needs `--token-file`.
//! - `--no-rescan` scans the playbook directory once at startup and serves
//!   that snapshot (an immutable image needs no per-request scan); the
//!   playbook *files* are still read when a run starts.
//! - `--strict` refuses to start when a file declares `expose:` but cannot be
//!   served (a typo would otherwise only show up as `not_served`), and turns
//!   `/readyz` to `503` if that happens later under rescanning (that check
//!   rescans at most every 5 s).
//! - `GET /readyz` answers without the bearer token, like `/healthz`, and
//!   says nothing but the status.
//!
//! # Exposure
//!
//! The listener binds `127.0.0.1` by default. `--token-file` requires
//! `Authorization: Bearer <token>` on every route except `/healthz`,
//! `/readyz` and the webhook routes, which carry their own per-route auth
//! ([`webhook`]). A non-loopback listener needs `--token-file` while `/mcp`
//! or `/api/agents` are served; `--no-mcp --no-agents --webhooks` serves only
//! webhook routes and needs none. Callbacks
//! go only to origins listed with `--callback-origin` (none → every
//! `callback_url` is refused), redirects are not followed, and the callback
//! carries `Authorization: Bearer <callback_token>`, a random token minted for
//! that task alone. Results pass through a key-based redaction of credential
//! fields before they leave the process.
//!
//! # Secret values
//!
//! Each run (an MCP call, an agent task, a resumed task) holds its own
//! scope of the value scrubber ([`noetl_executor::secret_scrubber`]): every
//! secret the run resolves or mints (credential values, `gsm://` payloads,
//! access tokens, ...) is replaced by `[REDACTED]` in its result and error
//! **before** they enter the task state, the `--task-db` SQLite file, an HTTP
//! / MCP response or a callback, whatever key they appear under. The
//! key-based redaction stays as a second layer. A panic inside a run is
//! scrubbed inside its scope too. Runs in flight at the same time share one
//! registry, so they may also scrub each other's values; a value is dropped
//! once every run that was in flight when it was registered has ended.
//!
//! NOT scrubbed, by design: what the CALLER sends. A task's `input` and its
//! callback token are stored raw in `--task-db` (a rerun needs them); they are
//! inputs, not credentials this process resolved. Do not pass secrets as task
//! input: name a credential alias (`credential:` / `gsm://`) in the playbook.
//!
//! # What this is not
//!
//! By default tasks live in memory: they are lost on restart, and the oldest
//! finished tasks are dropped past [`MAX_TASKS`]. With `--task-db FILE` they
//! are kept in SQLite instead ([`store`]): a restart answers for finished
//! tasks, reruns the ones that were working (at-least-once, bounded), and
//! delivers callbacks that were still owed. At most `--max-concurrent`
//! playbooks run at once; more are refused with 503 rather than queued without
//! bound.
//!
//! # Shutdown
//!
//! On the shutdown future (the CLI passes Ctrl-C **or SIGTERM**) the listener
//! stops accepting and `serve` drains: requests in flight finish, and so do
//! running agent tasks, for at most [`ServeConfig::shutdown_grace`] (`noetl
//! serve --shutdown-grace`, default [`DEFAULT_SHUTDOWN_GRACE_SECS`], which stays
//! under the 10 s a Cloud Run instance gets after SIGTERM).  When the cap is
//! reached `serve` returns anyway and the process exits; a task still working
//! is left to the durable store (`--task-db`: rerun on the next start,
//! at-least-once) or lost (memory store).

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::body::Bytes;
use axum::extract::{Path as AxPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Map, Value};
use tokio::sync::Semaphore;
use tracing::Instrument;

use crate::playbook_runner::{defang_template_markers, PlaybookRunner, RunOutcome};

/// Protocol revisions answered, newest first (same set as noetl-server).
pub const SUPPORTED_PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
pub const HELPER_PREFIX: &str = "noetl.";
pub const HELPER_STATUS: &str = "noetl.execution.status";
pub const HELPER_RESULT: &str = "noetl.execution.result";
pub const DEFAULT_SYNC_TIMEOUT_SECS: u64 = 30;
pub const MAX_SYNC_TIMEOUT_SECS: u64 = 120;
/// Tasks kept in memory; the oldest finished ones are dropped first.
pub const MAX_TASKS: usize = 1024;
/// Default cap on the drain after a shutdown signal (seconds).
pub const DEFAULT_SHUTDOWN_GRACE_SECS: u64 = 8;
/// The loopback port `noetl serve` listens on without `--listen` / `--port`.
pub const DEFAULT_PORT: u16 = 8765;
const MAX_SCAN_FILES: usize = 2000;
const MAX_BODY_BYTES: usize = 1024 * 1024;

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

/// `noetl serve` options.  `Debug` redacts the bearer token.
#[derive(Clone)]
pub struct ServeConfig {
    pub playbooks: PathBuf,
    pub listen: SocketAddr,
    pub mcp: bool,
    pub agents: bool,
    /// Bearer token required on every route but `/healthz`.
    pub token: Option<String>,
    /// Allowed callback origins (`scheme://host[:port]`).
    pub callback_origins: Vec<String>,
    pub max_concurrent: usize,
    pub verbose: bool,
    /// SQLite file for durable agent tasks (`--task-db`); `None` = in memory.
    pub task_db: Option<PathBuf>,
    /// How long to drain in-flight requests and running tasks after the
    /// shutdown signal before giving up (`--shutdown-grace`); zero = do not wait.
    pub shutdown_grace: Duration,
    /// Refuse to start (and report not ready) when a playbook declares
    /// `expose` but cannot be served (`--strict`).
    pub strict: bool,
    /// Rescan the playbook directory on every request (default); `false`
    /// serves the catalog scanned at startup (`--no-rescan`).
    pub rescan: bool,
    /// Serve `POST /hooks/<path>` for playbooks with `expose.webhook` (`--webhooks`).
    pub webhooks: bool,
    /// Serve `auth.kind: none` webhook routes (loopback listeners only;
    /// `--allow-unauthenticated-webhooks`).
    pub allow_unauthenticated_webhooks: bool,
    /// Proxies in front of the listener (`--trust-proxy`): webhook
    /// per-caller limits key on the address they recorded.
    pub trust_proxy: usize,
    /// The URL this server is reached at from outside (`--public-url`): a
    /// `google_oidc` route without `audience` requires `<url>/hooks/<route>`.
    pub public_url: Option<String>,
    /// Where Google's signing keys are fetched (`--google-jwks-url`, for
    /// tests); `None`: Google's own JWKS.
    pub google_jwks_url: Option<String>,
}

/// Where `noetl serve` listens: `--listen` if given, else `0.0.0.0:<port>`
/// for `--port`, else `0.0.0.0:$PORT` when the `PORT` environment variable
/// (`port_env`) is set and not empty, else the loopback default. `PORT` is
/// not even parsed when `--listen` or `--port` is given. The flag is `true`
/// when the address came from `PORT`.
pub fn resolve_listen(
    listen: Option<SocketAddr>,
    port: Option<u16>,
    port_env: Option<&str>,
) -> Result<(SocketAddr, bool)> {
    let all = |p: u16| SocketAddr::from(([0, 0, 0, 0], p));
    if let Some(l) = listen {
        return Ok((l, false));
    }
    if let Some(p) = port {
        return Ok((all(p), false));
    }
    match port_env.map(str::trim).filter(|v| !v.is_empty()) {
        Some(v) => {
            let p: u16 = v
                .parse()
                .map_err(|_| anyhow::anyhow!("the PORT environment variable must be a port number (0-65535), got `{v}`; pass --listen to ignore it"))?;
            Ok((all(p), true))
        }
        None => Ok((SocketAddr::from(([127, 0, 0, 1], DEFAULT_PORT)), false)),
    }
}

impl std::fmt::Debug for ServeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServeConfig")
            .field("playbooks", &self.playbooks)
            .field("listen", &self.listen)
            .field("mcp", &self.mcp)
            .field("agents", &self.agents)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("callback_origins", &self.callback_origins)
            .field("max_concurrent", &self.max_concurrent)
            .field("verbose", &self.verbose)
            .field("task_db", &self.task_db)
            .field("shutdown_grace", &self.shutdown_grace)
            .field("strict", &self.strict)
            .field("rescan", &self.rescan)
            .field("webhooks", &self.webhooks)
            .field("allow_unauthenticated_webhooks", &self.allow_unauthenticated_webhooks)
            .field("trust_proxy", &self.trust_proxy)
            .field("public_url", &self.public_url)
            .field("google_jwks_url", &self.google_jwks_url)
            .finish()
    }
}

pub mod check;
pub mod google_oidc;
pub mod limits;
pub mod pubsub;
pub mod schema;
pub mod store;
pub mod webhook;
use store::{Recovered, TaskInput, TaskKind, TaskStore};
use webhook::WebhookExpose;

// ---------------------------------------------------------------------------
// Exposed playbooks
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Sync,
    Async,
}

#[derive(Debug, Clone)]
pub struct McpExpose {
    pub tool: String,
    pub description: String,
    pub input_schema: Value,
    pub mode: Mode,
    pub timeout: u64,
    pub result_step: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AgentExpose {
    pub name: String,
    pub description: String,
    pub version: Option<String>,
    pub skills: Value,
    pub input_schema: Value,
    pub result_step: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Exposed {
    /// `metadata.path`, else the file path relative to the playbook dir
    /// without the extension.
    pub path: String,
    pub file: PathBuf,
    pub mcp: Option<McpExpose>,
    pub agent: Option<AgentExpose>,
    /// `metadata.expose.webhook` (served with `--webhooks`).
    pub webhook: Option<WebhookExpose>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Problem {
    pub source: String,
    pub reason: String,
}

#[derive(Debug, Default, Clone)]
pub struct Catalog {
    pub playbooks: Vec<Exposed>,
    pub problems: Vec<Problem>,
}

impl Catalog {
    fn mcp_tool(&self, name: &str) -> Option<&Exposed> {
        self.playbooks
            .iter()
            .find(|p| p.mcp.as_ref().is_some_and(|m| m.tool == name))
    }

    fn webhook(&self, route: &str) -> Option<(&Exposed, &WebhookExpose)> {
        let route = route.trim_matches('/');
        self.playbooks
            .iter()
            .find_map(|p| p.webhook.as_ref().filter(|w| w.route == route).map(|w| (p, w)))
    }

    fn agent(&self, path: &str) -> Option<&Exposed> {
        self.playbooks
            .iter()
            .find(|p| p.agent.is_some() && p.path == path.trim_matches('/'))
    }
}

fn valid_tool_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn text(v: Option<&serde_yaml::Value>) -> Option<String> {
    v.and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn to_json(v: &serde_yaml::Value) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

/// Parse one playbook's `metadata.expose`. `Ok(None)`: nothing exposed.
pub fn parse_exposed(path: &str, file: &Path, doc: &serde_yaml::Value) -> Result<Option<Exposed>, String> {
    let Some(expose) = doc.get("metadata").and_then(|m| m.get("expose")) else {
        return Ok(None);
    };
    let mcp_schema = expose.get("mcp").and_then(|m| m.get("input_schema"));
    let mcp = match expose.get("mcp") {
        None => None,
        Some(m) => {
            let tool = text(m.get("tool")).ok_or("`expose.mcp.tool` is required")?;
            if !valid_tool_name(&tool) {
                return Err(format!("`expose.mcp.tool` `{tool}` must match [A-Za-z0-9_.-]{{1,64}}"));
            }
            if tool.starts_with(HELPER_PREFIX) {
                return Err(format!("`expose.mcp.tool` may not start with `{HELPER_PREFIX}`"));
            }
            let description = text(m.get("description")).ok_or("`expose.mcp.description` is required")?;
            let input_schema = mcp_schema
                .map(to_json)
                .filter(Value::is_object)
                .ok_or("`expose.mcp.input_schema` (an object) is required and is written by hand")?;
            let mode = match text(m.get("mode")).as_deref() {
                None | Some("sync") => Mode::Sync,
                Some("async") => Mode::Async,
                Some(other) => return Err(format!("`expose.mcp.mode` must be sync or async, got `{other}`")),
            };
            let timeout = m
                .get("timeout")
                .and_then(|t| t.as_u64())
                .unwrap_or(DEFAULT_SYNC_TIMEOUT_SECS)
                .clamp(1, MAX_SYNC_TIMEOUT_SECS);
            Some(McpExpose {
                tool,
                description,
                input_schema,
                mode,
                timeout,
                result_step: text(m.get("result_step")),
            })
        }
    };
    let agent = match expose.get("agent") {
        None => None,
        Some(a) => {
            let card = a.get("card").ok_or("`expose.agent.card` (a mapping) is required")?;
            let name = text(card.get("name")).ok_or("`expose.agent.card.name` is required")?;
            let description = text(card.get("description")).ok_or("`expose.agent.card.description` is required")?;
            let input_schema = a
                .get("input_schema")
                .or(mcp_schema)
                .map(to_json)
                .filter(Value::is_object)
                .ok_or("`expose.agent.input_schema` is required and is written by hand (it is not derived from `workload`)")?;
            let skills = match card.get("skills") {
                None => json!([]),
                Some(s) if s.is_sequence() => to_json(s),
                Some(_) => return Err("`expose.agent.card.skills` must be a list".into()),
            };
            Some(AgentExpose {
                name,
                description,
                version: card.get("version").map(|v| match v {
                    serde_yaml::Value::String(s) => s.clone(),
                    other => to_json(other).to_string(),
                }),
                skills,
                input_schema,
                result_step: text(a.get("result_step")),
            })
        }
    };
    let webhook = match expose.get("webhook") {
        None => None,
        Some(w) => Some(webhook::parse(path, w)?),
    };
    if mcp.is_none() && agent.is_none() && webhook.is_none() {
        return Ok(None);
    }
    Ok(Some(Exposed {
        path: path.to_string(),
        file: file.to_path_buf(),
        mcp,
        agent,
        webhook,
    }))
}

/// Walk `dir` for `*.yaml` / `*.yml` playbooks that opt in.
pub fn scan(dir: &Path) -> Catalog {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || name == "target" || name == "node_modules" {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
            } else if matches!(p.extension().and_then(|x| x.to_str()), Some("yaml" | "yml")) {
                files.push(p);
            }
            if files.len() >= MAX_SCAN_FILES {
                break;
            }
        }
    }
    files.sort();
    let mut cat = Catalog::default();
    for file in files {
        let Ok(body) = std::fs::read_to_string(&file) else {
            continue;
        };
        let rel = file
            .strip_prefix(dir)
            .unwrap_or(&file)
            .with_extension("")
            .to_string_lossy()
            .replace('\\', "/");
        add_to_catalog(&mut cat, &file, &body, rel, None);
    }
    // Mounted bundles (`--bundle`, `--plugins-dir`): their playbooks are
    // served from memory at their virtual paths, after the directory's.
    for m in crate::bundle::registered() {
        for pb in &m.bundle.manifest.playbooks {
            let Some(body) = m.bundle.source(&pb.path) else {
                continue;
            };
            let member = pb.path.strip_prefix(crate::bundle::SRC_PREFIX).unwrap_or(&pb.path);
            let rel = Path::new(member).with_extension("").to_string_lossy().into_owned();
            let label = format!("{}#{}", m.root.display(), pb.path);
            add_to_catalog(&mut cat, &m.path_of(&pb.path), body, rel, Some(&label));
        }
    }
    cat
}

/// Add one playbook (`body` read from `file`, or a bundle member at its
/// virtual path) to `cat`; `rel` is its default route path. `label` names
/// where a bundle member came from in its problems.
fn add_to_catalog(cat: &mut Catalog, file: &Path, body: &str, rel: String, label: Option<&str>) {
    if !body.contains("expose") {
        return;
    }
    let Ok(doc) = serde_yaml::from_str::<serde_yaml::Value>(body) else {
        return;
    };
    if doc.get("kind").and_then(|k| k.as_str()) != Some("Playbook") {
        return;
    }
    let path = doc
        .get("metadata")
        .and_then(|m| m.get("path"))
        .and_then(|p| p.as_str())
        .map(|p| p.trim_matches('/').to_string())
        .unwrap_or(rel);
    let source = match label {
        Some(l) => format!("{path} ({l})"),
        None => path.clone(),
    };
    match parse_exposed(&path, file, &doc) {
        Ok(Some(e)) => {
            if let Some(m) = &e.mcp {
                if cat.mcp_tool(&m.tool).is_some() {
                    cat.problems.push(Problem {
                        source: source.clone(),
                        reason: format!("mcp tool name `{}` is already served by another playbook", m.tool),
                    });
                    return;
                }
            }
            if let Some(w) = &e.webhook {
                if cat.webhook(&w.route).is_some() {
                    cat.problems.push(Problem {
                        source: source.clone(),
                        reason: format!(
                            "webhook route `/hooks/{}` is already served by another playbook",
                            w.route
                        ),
                    });
                    return;
                }
            }
            if e.agent.is_some() && cat.agent(&e.path).is_some() {
                cat.problems.push(Problem {
                    source: source.clone(),
                    reason: "agent path is already served by another playbook".into(),
                });
                return;
            }
            cat.playbooks.push(e);
        }
        Ok(None) => {}
        Err(reason) => cat.problems.push(Problem { source, reason }),
    }
}

// ---------------------------------------------------------------------------
// Arguments and results (same rules as noetl-server's /api/mcp)
// ---------------------------------------------------------------------------

pub fn check_arguments(schema: &Value, args: Option<&Value>) -> Result<Map<String, Value>, String> {
    let args = match args {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => return Err("`arguments` must be an object".into()),
    };
    let props = schema
        .get("properties")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let open = schema.get("additionalProperties").and_then(Value::as_bool) == Some(true);
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        let missing: Vec<&str> = required
            .iter()
            .filter_map(Value::as_str)
            .filter(|k| !args.contains_key(*k))
            .collect();
        if !missing.is_empty() {
            return Err(format!("missing required argument(s): {}", missing.join(", ")));
        }
    }
    for (key, value) in &args {
        match props.get(key) {
            None if open => {}
            None => return Err(format!("argument `{key}` is not declared in the tool's input_schema")),
            Some(prop) => {
                if let Some(ty) = prop.get("type").and_then(Value::as_str) {
                    let ok = match ty {
                        "string" => value.is_string(),
                        "integer" => value.is_i64() || value.is_u64(),
                        "number" => value.is_number(),
                        "boolean" => value.is_boolean(),
                        "object" => value.is_object(),
                        "array" => value.is_array(),
                        "null" => value.is_null(),
                        _ => true,
                    };
                    if !ok {
                        return Err(format!("argument `{key}` must be of type `{ty}`"));
                    }
                }
            }
        }
    }
    Ok(args)
}

/// Keys whose values are masked before a result leaves the process.
const SENSITIVE: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "api_key",
    "apikey",
    "authorization",
    "access_key",
    "private_key",
    "client_secret",
    "credential",
];

pub fn redact(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, val)| {
                    let lk = k.to_ascii_lowercase();
                    if SENSITIVE.iter().any(|s| lk.contains(s)) && !val.is_object() && !val.is_array() {
                        (k.clone(), json!("***"))
                    } else {
                        (k.clone(), redact(val))
                    }
                })
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(redact).collect()),
        other => other.clone(),
    }
}

fn parse_value(s: &str) -> Value {
    serde_json::from_str(s).unwrap_or_else(|_| Value::String(s.to_string()))
}

/// The result a caller sees: `result_step`'s result, else the playbook's
/// final result (the same fallback `kind: playbook` `return_result` uses).
pub fn select_result(outcome: &RunOutcome, result_step: Option<&str>) -> Result<Value, String> {
    match result_step {
        Some(step) => outcome
            .step_results
            .get(step)
            .map(|s| parse_value(s))
            .ok_or_else(|| format!("result_step `{step}` produced no result")),
        None => Ok(outcome.final_result.as_deref().map(parse_value).unwrap_or(Value::Null)),
    }
}

// ---------------------------------------------------------------------------
// Runs and tasks
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) enum TaskState {
    Working,
    Completed(Value),
    Failed(String),
}

#[derive(Debug, Clone)]
pub(crate) struct Task {
    /// The agent path, or the webhook route of a hook task.
    agent: String,
    state: TaskState,
    kind: TaskKind,
    /// A sync webhook run that outlived its timeout.
    timed_out: bool,
    /// Unix ms after which the finished task is gone (hook tasks).
    expires_at: Option<i64>,
}

impl Task {
    fn is_hook(&self) -> bool {
        matches!(self.kind, TaskKind::Hook(_))
    }
}

#[derive(Default)]
pub(crate) struct Tasks {
    by_id: HashMap<String, Task>,
    order: VecDeque<String>,
    /// Idempotency keys of webhook deliveries (the memory store's).
    deliveries: store::Deliveries,
}

impl Tasks {
    fn insert(&mut self, id: String, task: Task) {
        while self.by_id.len() >= MAX_TASKS {
            let Some(pos) = self
                .order
                .iter()
                .position(|i| !matches!(self.by_id.get(i).map(|t| &t.state), Some(TaskState::Working)))
            else {
                break;
            };
            if let Some(old) = self.order.remove(pos) {
                self.by_id.remove(&old);
            }
        }
        self.order.push_back(id.clone());
        self.by_id.insert(id, task);
    }

    /// Drop finished tasks whose retention ended by `now_ms`.
    fn sweep(&mut self, now_ms: i64) -> usize {
        let before = self.by_id.len();
        self.by_id
            .retain(|_, t| matches!(t.state, TaskState::Working) || t.expires_at.is_none_or(|e| e > now_ms));
        let by_id = &self.by_id;
        self.order.retain(|id| by_id.contains_key(id));
        before - self.by_id.len()
    }
}

#[derive(Clone)]
pub struct AppState {
    cfg: Arc<ServeConfig>,
    tasks: Arc<TaskStore>,
    slots: Arc<Semaphore>,
    http: reqwest::Client,
    /// Background work (a task's run, its store update and callback; owed
    /// callbacks) that shutdown waits for.
    inflight: Arc<Inflight>,
    /// `true` once shutdown was requested: resumed tasks still queued for a
    /// slot are left `working` in the store instead of starting.
    draining: Arc<tokio::sync::watch::Sender<bool>>,
    /// The catalog scanned at startup when `cfg.rescan` is off.
    snapshot: Option<Arc<Catalog>>,
    /// `/readyz` under `--strict` with rescanning: the last verdict and when
    /// it was taken, so an unauthenticated caller cannot trigger a scan per
    /// request.
    strict_verdict: Arc<std::sync::Mutex<Option<(std::time::Instant, bool)>>>,
    /// Webhook route lookups under rescanning: the last scan and when it was
    /// taken, so unauthenticated requests cannot force a scan each.
    hook_catalog: Arc<std::sync::Mutex<Option<TimedCatalog>>>,
    /// Set while a webhook catalog rescan runs (others keep the stale one).
    hook_scanning: Arc<std::sync::atomic::AtomicBool>,
    /// Ticks each time a webhook catalog rescan finishes.
    hook_scanned: Arc<tokio::sync::watch::Sender<u64>>,
    /// Route credential digests (see [`webhook::SecretCache`]).
    hook_secrets: Arc<webhook::SecretCache>,
    /// Webhook rate and concurrency limit state (`rate_limit`).
    limits: Arc<limits::Limits>,
    /// Google's signing keys for `google_oidc` routes.
    google_keys: Arc<google_oidc::GoogleKeys>,
}

/// A catalog scan and when it was taken.
type TimedCatalog = (std::time::Instant, Arc<Catalog>);

/// How often expired webhook tasks are deleted.
const SWEEP_EVERY: Duration = Duration::from_secs(60);

/// How long a `/readyz` strict verdict is reused.
const READY_SCAN_TTL: Duration = Duration::from_secs(5);

/// A count of background jobs with an "all done" wait (see [`AppState::inflight`]).
#[derive(Default)]
struct Inflight {
    count: std::sync::atomic::AtomicUsize,
    idle: tokio::sync::Notify,
}

struct InflightGuard(Arc<Inflight>);

impl Inflight {
    fn enter(self: &Arc<Self>) -> InflightGuard {
        self.count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        InflightGuard(self.clone())
    }

    fn running(&self) -> usize {
        self.count.load(std::sync::atomic::Ordering::SeqCst)
    }

    async fn wait_idle(&self) {
        loop {
            // Created before the check: a wake-up between them is not lost.
            let woken = self.idle.notified();
            if self.running() == 0 {
                return;
            }
            woken.await;
        }
    }
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        if self.0.count.fetch_sub(1, std::sync::atomic::Ordering::SeqCst) == 1 {
            self.0.idle.notify_waiters();
        }
    }
}

impl AppState {
    /// [`open`](Self::open), panicking if the task db cannot be opened.
    pub fn new(cfg: ServeConfig) -> Self {
        Self::open(cfg).expect("open the task store")
    }

    /// Build the state, opening `cfg.task_db` when set.
    pub fn open(cfg: ServeConfig) -> Result<Self> {
        let slots = Arc::new(Semaphore::new(cfg.max_concurrent.max(1)));
        let tasks = match &cfg.task_db {
            Some(path) => TaskStore::open_sqlite(path)?,
            None => TaskStore::memory(),
        };
        let snapshot = (!cfg.rescan).then(|| Arc::new(scan(&cfg.playbooks)));
        Ok(AppState {
            snapshot,
            strict_verdict: Arc::default(),
            hook_catalog: Arc::default(),
            hook_scanning: Arc::default(),
            hook_scanned: Arc::new(tokio::sync::watch::channel(0).0),
            hook_secrets: Arc::default(),
            limits: Arc::default(),
            google_keys: Arc::new(google_oidc::GoogleKeys::new(cfg.google_jwks_url.as_deref())),
            cfg: Arc::new(cfg),
            tasks: Arc::new(tasks),
            slots,
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap_or_default(),
            inflight: Arc::new(Inflight::default()),
            draining: Arc::new(tokio::sync::watch::channel(false).0),
        })
    }

    fn is_draining(&self) -> bool {
        *self.draining.borrow()
    }

    /// Resume what a previous process left behind in the durable store: rerun
    /// working tasks, deliver owed callbacks. A no-op for the memory store.
    /// Returns how many of each were scheduled.
    pub fn resume(&self) -> Result<(usize, usize)> {
        let (mut reruns, mut redeliveries) = (0, 0);
        for r in self.tasks.recover()? {
            match r {
                Recovered::Rerun { id, input, attempt } if input.kind != TaskKind::Agent => {
                    reruns += 1;
                    webhook::resume_task(self, id, input, attempt);
                }
                Recovered::Rerun { id, input, attempt } => {
                    reruns += 1;
                    let cat = self.catalog();
                    let Some(p) = cat.agent(&input.agent) else {
                        let _ = self.tasks.finish(
                            &id,
                            &input.agent,
                            TaskState::Failed(format!(
                                "agent {} is no longer served; not rerun after restart",
                                input.agent
                            )),
                        );
                        continue;
                    };
                    tracing::info!(task_id = %id, agent = %input.agent, attempt, "resuming a task interrupted by a restart");
                    let st = self.clone();
                    let file = p.file.clone();
                    tokio::spawn(async move {
                        // Wait for a slot: a resumed task is queued, not refused.
                        // Once shutdown starts it is not started at all: it stays
                        // `working` in the store and the next start reruns it.
                        let mut draining = st.draining.subscribe();
                        let permit = tokio::select! {
                            p = st.slots.clone().acquire_owned() => p,
                            _ = draining.wait_for(|d| *d) => return,
                        };
                        let Ok(permit) = permit else {
                            return;
                        };
                        // Count the run before looking at the flag: shutdown sets the
                        // flag, then waits for the count to reach zero.
                        let guard = st.inflight.enter();
                        if st.is_draining() {
                            return;
                        }
                        spawn_run(&st, id, input, file, permit, guard);
                    });
                }
                Recovered::Redeliver { id, url, token, view } => {
                    redeliveries += 1;
                    let st = self.clone();
                    let guard = st.inflight.enter();
                    tokio::spawn(async move {
                        let _guard = guard;
                        if deliver_callback(&st.http, &url, &token, &view, || st.is_draining()).await {
                            let _ = st.tasks.callback_delivered(&id);
                        }
                    });
                }
            }
        }
        Ok((reruns, redeliveries))
    }

    /// The served catalog: the startup snapshot (`--no-rescan`), else a
    /// fresh scan.
    fn catalog(&self) -> Arc<Catalog> {
        match &self.snapshot {
            Some(c) => c.clone(),
            None => Arc::new(scan(&self.cfg.playbooks)),
        }
    }

    /// The catalog webhook requests are matched against: the snapshot, else a
    /// scan reused for [`webhook::CATALOG_TTL`]. A rescan runs in a detached
    /// blocking task, one at a time, and requests keep the stale scan while
    /// it runs; only before the first scan do they wait for it (`None`: it
    /// did not finish in time).
    async fn hook_catalog(&self) -> Option<Arc<Catalog>> {
        use std::sync::atomic::Ordering;
        if let Some(c) = &self.snapshot {
            return Some(c.clone());
        }
        let mut done = self.hook_scanned.subscribe();
        let cached = self.hook_catalog.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some((at, cat)) = &cached {
            if at.elapsed() < webhook::CATALOG_TTL {
                return Some(cat.clone());
            }
        }
        if self
            .hook_scanning
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let (slot, flag, tick, dir) = (
                self.hook_catalog.clone(),
                self.hook_scanning.clone(),
                self.hook_scanned.clone(),
                self.cfg.playbooks.clone(),
            );
            tokio::spawn(async move {
                if let Ok(cat) = tokio::task::spawn_blocking(move || scan(&dir)).await {
                    *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some((std::time::Instant::now(), Arc::new(cat)));
                }
                flag.store(false, Ordering::Release);
                tick.send_modify(|n| *n = n.wrapping_add(1));
            });
        }
        if let Some((_, cat)) = cached {
            return Some(cat);
        }
        let _ = tokio::time::timeout(Duration::from_secs(30), done.changed()).await;
        let cached = self.hook_catalog.lock().unwrap_or_else(|e| e.into_inner()).clone();
        cached.map(|(_, c)| c)
    }

    /// `None` when ready, else why not (a short, fixed reason: `/readyz` is
    /// unauthenticated).
    fn not_ready(&self) -> Option<&'static str> {
        if self.is_draining() {
            return Some("draining");
        }
        if !self.cfg.playbooks.is_dir() {
            return Some("playbook directory missing");
        }
        if self.cfg.strict && !self.strict_clean() {
            return Some("a playbook cannot be served");
        }
        None
    }

    /// `true` when the catalog has no problems; rescans at most every
    /// [`READY_SCAN_TTL`].
    fn strict_clean(&self) -> bool {
        if let Some(c) = &self.snapshot {
            return c.problems.is_empty();
        }
        let cached = *self.strict_verdict.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, clean)) = cached {
            if at.elapsed() < READY_SCAN_TTL {
                return clean;
            }
        }
        // Scan without the lock held: concurrent callers may scan twice, but
        // none waits on another's scan.
        let clean = self.catalog().problems.is_empty();
        *self.strict_verdict.lock().unwrap_or_else(|e| e.into_inner()) = Some((std::time::Instant::now(), clean));
        clean
    }
}

fn new_id() -> String {
    use rand::RngCore;
    let mut b = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut b);
    // A decimal id, like a server execution id.
    (u64::from_be_bytes(b) >> 1).to_string()
}

fn new_token() -> String {
    use rand::RngCore;
    let mut b = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// What a run holds until it really ends: it moves into the blocking
/// closure, so it is released when the playbook returns, not when a caller
/// stops waiting (a sync timeout). The slot keeps abandoned runs from
/// oversubscribing `--max-concurrent`; the in-flight count (request-bound
/// runs) keeps the shutdown drain, and its cap, aware of them.
pub(crate) struct RunTicket {
    _slot: tokio::sync::OwnedSemaphorePermit,
    _route_slot: Option<tokio::sync::OwnedSemaphorePermit>,
    _inflight: Option<InflightGuard>,
}

impl RunTicket {
    /// A request-bound run: its slot plus an in-flight count.
    fn for_request(state: &AppState, slot: tokio::sync::OwnedSemaphorePermit) -> Self {
        RunTicket {
            _slot: slot,
            _route_slot: None,
            _inflight: Some(state.inflight.enter()),
        }
    }

    /// Also hold a webhook route's `max_concurrent` slot until the run ends.
    fn with_route_slot(mut self, slot: Option<tokio::sync::OwnedSemaphorePermit>) -> Self {
        self._route_slot = slot;
        self
    }

    /// A detached task's run (the task already counts as in flight).
    fn slot_only(slot: tokio::sync::OwnedSemaphorePermit) -> Self {
        RunTicket {
            _slot: slot,
            _route_slot: None,
            _inflight: None,
        }
    }
}

/// Run one exposed playbook with `args` as its workload, off the async
/// runtime (the runner is synchronous). `ticket` is released when the run
/// really ends ([`RunTicket`]).
async fn run_playbook(
    file: PathBuf,
    args: Map<String, Value>,
    verbose: bool,
    ticket: Option<RunTicket>,
) -> Result<RunOutcome, String> {
    let vars: HashMap<String, String> = args
        .into_iter()
        .map(|(k, v)| {
            let s = match v {
                Value::String(s) => s,
                other => other.to_string(),
            };
            (format!("workload.{k}"), defang_template_markers(&s))
        })
        .collect();
    run_blocking(move || {
        let _ticket = ticket;
        PlaybookRunner::new(file)
            .with_variables(vars)
            .with_verbose(verbose)
            .with_quiet(!verbose)
            .run()
    })
    .await
}

/// Run `run` off the async runtime.  Called inside the run's scrubbing scope
/// ([`run_scoped`]): a panic's text (and an error's chain) can quote a
/// secret, so both are scrubbed here, before they are stored or logged.
async fn run_blocking(run: impl FnOnce() -> anyhow::Result<RunOutcome> + Send + 'static) -> Result<RunOutcome, String> {
    tokio::task::spawn_blocking(run)
        .await
        .map_err(|e| noetl_executor::secret_scrubber::scrub_string(format!("run panicked: {e}")))?
        .map_err(|e| noetl_executor::secret_scrubber::scrub_error_text(&e))
}

/// The task state for a finished run: the selected result, key-redacted
/// ([`redact`]) and value-scrubbed, or the scrubbed error.  Call it inside the
/// run's scrubbing scope ([`run_scoped`]).
fn outcome_to_state(outcome: Result<RunOutcome, String>, result_step: Option<&str>) -> TaskState {
    use noetl_executor::secret_scrubber::{scrub_json, scrub_string};
    match outcome {
        Ok(o) if o.status == "ok" => match select_result(&o, result_step) {
            Ok(v) => TaskState::Completed(scrub_json(&redact(&v))),
            Err(e) => TaskState::Failed(scrub_string(e)),
        },
        Ok(o) => TaskState::Failed(scrub_string(o.error.unwrap_or_else(|| "the playbook failed".into()))),
        Err(e) => TaskState::Failed(scrub_string(e)),
    }
}

/// Run one playbook and turn its outcome into a [`TaskState`] inside one
/// scrubbing scope, so its secrets are still registered when the result and
/// error are scrubbed, and are wiped once no other run is in flight.
async fn run_scoped(
    file: PathBuf,
    args: Map<String, Value>,
    verbose: bool,
    result_step: Option<&str>,
    ticket: Option<RunTicket>,
) -> TaskState {
    let _scrub = noetl_executor::secret_scrubber::begin_run();
    let outcome = run_playbook(file, args, verbose, ticket).await;
    outcome_to_state(outcome, result_step)
}

pub(crate) fn task_view(id: &str, t: &Task) -> Value {
    if t.is_hook() {
        return webhook::task_view(id, t);
    }
    let mut v = json!({"task_id": id, "agent": t.agent});
    match &t.state {
        TaskState::Working => v["status"] = json!("working"),
        TaskState::Completed(r) => {
            v["status"] = json!("completed");
            v["result"] = r.clone();
        }
        TaskState::Failed(e) => {
            v["status"] = json!("failed");
            v["error"] = json!(e);
        }
    }
    v
}

/// Start a task: reserve a slot, record it, run it in the background.
/// `on_done` runs once with the final view (the callback).
fn start_task(
    state: &AppState,
    agent: String,
    file: PathBuf,
    args: Map<String, Value>,
    result_step: Option<String>,
    on_done: Option<(String, String)>,
) -> Result<String, Response> {
    if state.is_draining() {
        return Err(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "shutting down; retry on another instance",
        ));
    }
    let permit = state
        .slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| error(StatusCode::SERVICE_UNAVAILABLE, "all run slots are busy; retry later"))?;
    let id = new_id();
    let input = TaskInput {
        agent,
        args,
        result_step,
        callback: on_done,
        kind: TaskKind::Agent,
    };
    if let Err(e) = state.tasks.insert(&id, &input) {
        tracing::error!(error = %e, "task store insert failed");
        return Err(error(StatusCode::INTERNAL_SERVER_ERROR, "could not record the task"));
    }
    let guard = state.inflight.enter();
    spawn_run(state, id.clone(), input, file, permit, guard);
    Ok(id)
}

/// Run a recorded task, store its outcome, deliver its callback.  `guard`
/// keeps shutdown waiting until all of that is done (the run slot is freed
/// as soon as the playbook returns, long before a callback is delivered).
fn spawn_run(
    state: &AppState,
    task_id: String,
    input: TaskInput,
    file: PathBuf,
    permit: tokio::sync::OwnedSemaphorePermit,
    guard: InflightGuard,
) {
    let st = state.clone();
    let span = tracing::info_span!("serve.run", agent = %input.agent, task_id = %task_id);
    tokio::spawn(
        async move {
            let _guard = guard;
            let new_state = run_scoped(
                file,
                input.args.clone(),
                st.cfg.verbose,
                input.result_step.as_deref(),
                Some(RunTicket::slot_only(permit)),
            )
            .await;
            if let Err(e) = st.tasks.finish(&task_id, &input.agent, new_state.clone()) {
                tracing::error!(task_id = %task_id, error = %e, "task store update failed");
            }
            let view = task_view(
                &task_id,
                &Task {
                    agent: input.agent.clone(),
                    state: new_state,
                    kind: TaskKind::Agent,
                    timed_out: false,
                    expires_at: None,
                },
            );
            tracing::info!(task_id = %task_id, status = %view["status"], "task finished");
            if let Some((url, token)) = &input.callback {
                if deliver_callback(&st.http, url, token, &view, || st.is_draining()).await {
                    let _ = st.tasks.callback_delivered(&task_id);
                }
            }
        }
        .instrument(span),
    );
}

/// Deliver a finished task's view; `true` once the receiver acknowledged it.
/// Retries with a 1, 2, 4 s backoff; stops retrying once `stop()` says the
/// server is draining (with `--task-db` the callback is redelivered on the
/// next start).
async fn deliver_callback(
    http: &reqwest::Client,
    url: &str,
    token: &str,
    view: &Value,
    stop: impl Fn() -> bool,
) -> bool {
    deliver_callback_with(http, url, token, view, stop, Duration::from_secs(1)).await
}

async fn deliver_callback_with(
    http: &reqwest::Client,
    url: &str,
    token: &str,
    view: &Value,
    stop: impl Fn() -> bool,
    backoff: Duration,
) -> bool {
    const ATTEMPTS: u32 = 4;
    for attempt in 0..ATTEMPTS {
        match http.post(url).bearer_auth(token).json(view).send().await {
            Ok(r) if r.status().is_success() => return true,
            Ok(r) => tracing::warn!(status = %r.status(), attempt, "callback refused"),
            // `without_url`: the error's Display appends the full URL, whose
            // path and query are chosen by the client and may hold a signature.
            Err(e) => tracing::warn!(error = %e.without_url(), attempt, "callback failed"),
        }
        if attempt + 1 == ATTEMPTS || stop() {
            break;
        }
        tokio::time::sleep(backoff * (1 << attempt)).await;
    }
    false
}

pub fn origin_of(url: &str) -> Option<String> {
    let u = reqwest::Url::parse(url).ok()?;
    if !matches!(u.scheme(), "http" | "https") {
        return None;
    }
    let host = u.host_str()?;
    Some(match u.port() {
        Some(p) => format!("{}://{}:{}", u.scheme(), host, p),
        None => format!("{}://{}", u.scheme(), host),
    })
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({"error": message.into()}))).into_response()
}

fn authorized(state: &AppState, headers: &HeaderMap) -> bool {
    let Some(want) = &state.cfg.token else { return true };
    let got = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    // Constant-time compare.
    got.len() == want.len() && got.bytes().zip(want.bytes()).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0
}

pub fn router(state: AppState) -> Router {
    let mut r = Router::new()
        .route("/healthz", get(|| async { Json(json!({"status": "ok"})) }))
        .route("/readyz", get(readyz));
    if state.cfg.mcp {
        r = r.route("/mcp", post(mcp_post).get(|| async { StatusCode::METHOD_NOT_ALLOWED }));
    }
    if state.cfg.agents {
        r = r
            .route("/api/agents", get(list_cards))
            .route("/api/agents/cards/*path", get(get_card))
            .route("/api/agents/send", post(send))
            .route("/api/agents/tasks/:id", get(get_task));
    }
    if state.cfg.webhooks {
        r = r
            .route("/hooks/tasks/:id", get(webhook::get_task))
            .route("/hooks/*path", post(webhook::hook));
    }
    r.layer(axum::extract::DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state)
}

async fn readyz(State(state): State<AppState>) -> Response {
    match state.not_ready() {
        None => Json(json!({"status": "ready"})).into_response(),
        Some(reason) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"status": "not_ready", "reason": reason})),
        )
            .into_response(),
    }
}

fn rpc_result(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn rpc_error(id: &Value, code: i64, message: impl Into<String>) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message.into()}})
}

fn tool_result(value: &Value, is_error: bool, meta: Value) -> Value {
    let text = match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let mut out = json!({"content": [{"type": "text", "text": text}], "isError": is_error, "_meta": meta});
    if value.is_object() {
        out["structuredContent"] = value.clone();
    }
    out
}

async fn mcp_post(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    if !authorized(&state, &headers) {
        return error(StatusCode::UNAUTHORIZED, "missing or wrong bearer token");
    }
    let msg: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return Json(rpc_error(&Value::Null, PARSE_ERROR, format!("parse error: {e}"))).into_response(),
    };
    match handle_rpc(&state, &msg).await {
        Some(reply) => Json(reply).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

/// One JSON-RPC message. `None` for a notification.
pub async fn handle_rpc(state: &AppState, msg: &Value) -> Option<Value> {
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("").to_string();
    handle_rpc_inner(state, msg)
        .instrument(tracing::info_span!("serve.mcp", method = %method))
        .await
}

async fn handle_rpc_inner(state: &AppState, msg: &Value) -> Option<Value> {
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        return Some(rpc_error(
            msg.get("id").unwrap_or(&Value::Null),
            INVALID_REQUEST,
            "`method` is required",
        ));
    };
    let Some(id) = msg.get("id").cloned() else {
        return None; // notification
    };
    let params = msg.get("params").cloned().unwrap_or(json!({}));
    Some(match method {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
            let version = SUPPORTED_PROTOCOL_VERSIONS
                .iter()
                .find(|v| **v == asked)
                .unwrap_or(&SUPPORTED_PROTOCOL_VERSIONS[0]);
            rpc_result(
                &id,
                json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {"listChanged": false}},
                    "serverInfo": {"name": "noetl-serve", "version": env!("CARGO_PKG_VERSION")},
                }),
            )
        }
        "ping" => rpc_result(&id, json!({})),
        "tools/list" => {
            let cat = state.catalog();
            let mut tools: Vec<Value> = cat
                .playbooks
                .iter()
                .filter_map(|p| p.mcp.as_ref().map(|m| (p, m)))
                .map(|(p, m)| {
                    json!({
                        "name": m.tool,
                        "description": m.description,
                        "inputSchema": m.input_schema,
                        "_meta": {"noetl/playbook": p.path, "noetl/mode": if m.mode == Mode::Async { "async" } else { "sync" }},
                    })
                })
                .collect();
            let id_schema = json!({"type": "object", "properties": {"execution_id": {"type": "string"}}, "required": ["execution_id"]});
            tools.push(json!({"name": HELPER_STATUS, "description": "Status of an execution started by a mode: async tool.", "inputSchema": id_schema}));
            tools.push(json!({"name": HELPER_RESULT, "description": "Result of a finished execution started by a mode: async tool.", "inputSchema": id_schema}));
            let not_served: Vec<Value> = cat
                .problems
                .iter()
                .map(|p| json!({"source": p.source, "reason": p.reason}))
                .collect();
            rpc_result(&id, json!({"tools": tools, "_meta": {"noetl/not_served": not_served}}))
        }
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(rpc_error(&id, INVALID_PARAMS, "`params.name` is required"));
            };
            let args = params.get("arguments");
            if name.starts_with(HELPER_PREFIX) {
                return Some(match call_helper(state, name, args) {
                    Ok(v) => rpc_result(&id, v),
                    Err(e) => rpc_error(&id, INVALID_PARAMS, e),
                });
            }
            let cat = state.catalog();
            let Some(p) = cat.mcp_tool(name) else {
                return Some(rpc_error(&id, INVALID_PARAMS, format!("unknown tool `{name}`")));
            };
            let m = p.mcp.clone().unwrap_or_else(|| unreachable!());
            let args = match check_arguments(&m.input_schema, args) {
                Ok(a) => a,
                Err(e) => return Some(rpc_result(&id, tool_result(&json!(e), true, json!({})))),
            };
            let meta = |eid: &str| json!({"noetl/execution_id": eid, "noetl/playbook": p.path});
            if state.is_draining() {
                return Some(rpc_result(
                    &id,
                    tool_result(&json!("shutting down; retry on another instance"), true, json!({})),
                ));
            }
            match m.mode {
                Mode::Async => {
                    match start_task(state, p.path.clone(), p.file.clone(), args, m.result_step.clone(), None) {
                        Ok(tid) => rpc_result(
                            &id,
                            tool_result(&json!({"status": "started", "execution_id": tid}), false, meta(&tid)),
                        ),
                        Err(_) => rpc_result(
                            &id,
                            tool_result(&json!("all run slots are busy; retry later"), true, json!({})),
                        ),
                    }
                }
                Mode::Sync => {
                    let Ok(permit) = state.slots.clone().try_acquire_owned() else {
                        return Some(rpc_result(
                            &id,
                            tool_result(&json!("all run slots are busy; retry later"), true, json!({})),
                        ));
                    };
                    // The slot stays taken until the run really ends, even past the timeout.
                    let run = run_scoped(
                        p.file.clone(),
                        args,
                        state.cfg.verbose,
                        m.result_step.as_deref(),
                        Some(RunTicket::for_request(state, permit)),
                    );
                    let outcome = tokio::time::timeout(Duration::from_secs(m.timeout), run).await;
                    match outcome {
                        Err(_) => rpc_result(
                            &id,
                            tool_result(
                                &json!(format!(
                                    "the playbook did not finish within {}s; use mode: async for long tools",
                                    m.timeout
                                )),
                                true,
                                json!({}),
                            ),
                        ),
                        Ok(state) => match state {
                            TaskState::Completed(v) => {
                                rpc_result(&id, tool_result(&v, false, json!({"noetl/playbook": p.path})))
                            }
                            TaskState::Failed(e) => {
                                rpc_result(&id, tool_result(&json!(e), true, json!({"noetl/playbook": p.path})))
                            }
                            TaskState::Working => unreachable!(),
                        },
                    }
                }
            }
        }
        other => rpc_error(&id, METHOD_NOT_FOUND, format!("method `{other}` is not supported")),
    })
}

fn call_helper(state: &AppState, name: &str, args: Option<&Value>) -> Result<Value, String> {
    let eid = args
        .and_then(|a| a.get("execution_id"))
        .and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.as_u64().map(|n| n.to_string()))
        })
        .ok_or("`execution_id` is required")?;
    let t = state
        .tasks
        .get(&eid)
        .map_err(|e| format!("task store: {e}"))?
        // Webhook tasks are polled on /hooks/tasks only.
        .filter(|t| !t.is_hook())
        .ok_or_else(|| format!("no execution `{eid}` on this server"))?;
    let view = task_view(&eid, &t);
    match name {
        HELPER_STATUS => Ok(tool_result(
            &json!({"execution_id": eid, "status": view["status"]}),
            false,
            json!({}),
        )),
        HELPER_RESULT => match &t.state {
            TaskState::Completed(v) => Ok(tool_result(v, false, json!({"noetl/execution_id": eid}))),
            TaskState::Failed(e) => Ok(tool_result(&json!(e), true, json!({"noetl/execution_id": eid}))),
            TaskState::Working => Ok(tool_result(
                &json!({"execution_id": eid, "status": "working"}),
                false,
                json!({}),
            )),
        },
        other => Err(format!("unknown helper `{other}`")),
    }
}

fn card(p: &Exposed) -> Value {
    let a = p.agent.as_ref().unwrap_or_else(|| unreachable!());
    json!({
        "name": a.name,
        "description": a.description,
        "version": a.version,
        "agent": p.path,
        "skills": a.skills,
        "inputSchema": a.input_schema,
        "defaultInputModes": ["application/json"],
        "defaultOutputModes": ["application/json"],
        "capabilities": {"callbacks": true, "streaming": false},
        "endpoints": {"send": "/api/agents/send", "task": "/api/agents/tasks/{task_id}"},
    })
}

async fn list_cards(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers) {
        return error(StatusCode::UNAUTHORIZED, "missing or wrong bearer token");
    }
    let cat = state.catalog();
    let cards: Vec<Value> = cat.playbooks.iter().filter(|p| p.agent.is_some()).map(card).collect();
    let not_served: Vec<Value> = cat
        .problems
        .iter()
        .map(|p| json!({"source": p.source, "reason": p.reason}))
        .collect();
    Json(json!({"agents": cards, "not_served": not_served})).into_response()
}

async fn get_card(State(state): State<AppState>, headers: HeaderMap, AxPath(path): AxPath<String>) -> Response {
    if !authorized(&state, &headers) {
        return error(StatusCode::UNAUTHORIZED, "missing or wrong bearer token");
    }
    match state.catalog().agent(&path) {
        Some(p) => Json(card(p)).into_response(),
        None => error(StatusCode::NOT_FOUND, "no such agent"),
    }
}

async fn send(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if !authorized(&state, &headers) {
        return error(StatusCode::UNAUTHORIZED, "missing or wrong bearer token");
    }
    let Some(agent_path) = body.get("agent").and_then(Value::as_str) else {
        return error(StatusCode::BAD_REQUEST, "`agent` (the playbook path) is required");
    };
    let cat = state.catalog();
    let Some(p) = cat.agent(agent_path) else {
        return error(StatusCode::NOT_FOUND, "no such agent");
    };
    let a = p.agent.as_ref().unwrap_or_else(|| unreachable!());
    let input = match check_arguments(&a.input_schema, body.get("input")) {
        Ok(m) => m,
        Err(e) => return error(StatusCode::UNPROCESSABLE_ENTITY, e),
    };
    let callback = match body.get("callback_url").and_then(Value::as_str) {
        None => None,
        Some(url) => {
            let Some(origin) = origin_of(url) else {
                return error(StatusCode::BAD_REQUEST, "`callback_url` must be an http(s) URL");
            };
            if !state
                .cfg
                .callback_origins
                .iter()
                .any(|o| o.trim_end_matches('/') == origin)
            {
                return error(
                    StatusCode::FORBIDDEN,
                    format!("callback origin {origin} is not allowed (serve --callback-origin)"),
                );
            }
            Some((url.to_string(), new_token()))
        }
    };
    let token = callback.as_ref().map(|(_, t)| t.clone());
    match start_task(
        &state,
        p.path.clone(),
        p.file.clone(),
        input,
        a.result_step.clone(),
        callback,
    ) {
        Ok(id) => {
            let mut reply = json!({"task_id": id, "status": "submitted"});
            if let Some(t) = token {
                reply["callback_token"] = json!(t);
            }
            (StatusCode::ACCEPTED, Json(reply)).into_response()
        }
        Err(r) => r,
    }
}

async fn get_task(State(state): State<AppState>, headers: HeaderMap, AxPath(id): AxPath<String>) -> Response {
    if !authorized(&state, &headers) {
        return error(StatusCode::UNAUTHORIZED, "missing or wrong bearer token");
    }
    match state.tasks.get(&id) {
        // A webhook task is polled on its own route.
        Ok(Some(t)) if !t.is_hook() => Json(task_view(&id, &t)).into_response(),
        Ok(_) => error(StatusCode::NOT_FOUND, "no such task"),
        Err(e) => {
            tracing::error!(error = %e, "task store read failed");
            error(StatusCode::INTERNAL_SERVER_ERROR, "could not read the task")
        }
    }
}

/// Bind and serve until `shutdown` resolves.
pub async fn serve(cfg: ServeConfig, shutdown: impl std::future::Future<Output = ()> + Send + 'static) -> Result<()> {
    serve_ready(cfg, shutdown, None).await
}

/// [`serve`], telling `ready` once it is bound, its startup checks passed
/// and durable tasks resumed (just before it takes requests). `ready` is
/// dropped unsent when startup fails.
pub async fn serve_ready(
    cfg: ServeConfig,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    ready: Option<tokio::sync::oneshot::Sender<()>>,
) -> Result<()> {
    // A panic message can quote a run's secret: print it scrubbed.
    noetl_executor::secret_scrubber::install_panic_hook();
    // Postgres pools outlive each run while the server is up (bounded by
    // NOETL_PG_POOL_MAX / NOETL_PG_POOL_IDLE_SECS, idle ones swept about
    // once a minute); dropped when it stops.
    let _pg_pools = noetl_executor::postgres_pools::begin_run();
    let _pg_sweeper = noetl_executor::postgres_pools::spawn_idle_sweeper();
    if !cfg.mcp && !cfg.agents && !cfg.webhooks {
        anyhow::bail!("nothing to serve: both --no-mcp and --no-agents were given (and no --webhooks; under noetl subscribe: --serve-no-mcp, --serve-no-agents, --serve-webhooks)");
    }
    if !cfg.playbooks.is_dir() {
        anyhow::bail!("playbook directory {} does not exist", cfg.playbooks.display());
    }
    if !cfg.listen.ip().is_loopback() && cfg.token.is_none() && (cfg.mcp || cfg.agents) {
        anyhow::bail!(
            "refusing to listen on {} without --token-file (noetl subscribe: --serve-token-file): /mcp and /api/agents on a non-loopback listener must require a bearer token (webhook routes carry their own auth: --no-mcp --no-agents --webhooks serves only those)",
            cfg.listen
        );
    }
    if let Some(u) = &cfg.public_url {
        google_oidc::check_public_url(u).map_err(|e| anyhow::anyhow!(e))?;
    }
    if let Some(u) = &cfg.google_jwks_url {
        google_oidc::check_jwks_url(u).map_err(|e| anyhow::anyhow!(e))?;
    }
    let durable = cfg.task_db.clone();
    let strict = cfg.strict;
    let rescan = cfg.rescan;
    let state = AppState::open(cfg)?;
    let cfg = state.cfg.clone();
    let cat = state.catalog();
    if strict && !cat.problems.is_empty() {
        let list: Vec<String> = cat
            .problems
            .iter()
            .map(|p| format!("  {} — {}", p.source, p.reason))
            .collect();
        anyhow::bail!(
            "--strict: {} playbook(s) declare expose but cannot be served:\n{}",
            cat.problems.len(),
            list.join("\n")
        );
    }
    let listener = tokio::net::TcpListener::bind(cfg.listen)
        .await
        .with_context(|| format!("bind {}", cfg.listen))?;
    let addr = listener.local_addr()?;
    eprintln!("🛰  noetl serve — {} on http://{}", cfg.playbooks.display(), addr);
    if cfg.mcp {
        let n = cat.playbooks.iter().filter(|p| p.mcp.is_some()).count();
        eprintln!("   mcp    : POST /mcp ({n} tool(s))");
    }
    if cfg.agents {
        let n = cat.playbooks.iter().filter(|p| p.agent.is_some()).count();
        eprintln!(
            "   agents : /api/agents ({n} agent(s)), callbacks to {} origin(s)",
            cfg.callback_origins.len()
        );
    }
    if cfg.webhooks {
        let refused = check_webhooks(&cat, &webhook::Exposure::of(&cfg), cfg.public_url.as_deref(), strict).await?;
        // Warm the route-key cache, so a rotation's previous secret (looked
        // up without waiting) is ready for the first request.
        for w in cat.playbooks.iter().filter_map(|p| p.webhook.as_ref()) {
            for alias in w.auth.credentials() {
                let _ = state.hook_secrets.key_cached(alias, &w.route);
            }
        }
        let exposure = webhook::Exposure::of(&cfg);
        let oidc = cat
            .playbooks
            .iter()
            .filter_map(|p| p.webhook.as_ref())
            .any(|w| matches!(w.auth, webhook::WebhookAuth::GoogleOidc(_)) && exposure.allows(w));
        if oidc {
            if cfg.google_jwks_url.is_some() {
                eprintln!(
                    "   warning: --google-jwks-url: google_oidc tokens are checked against {}, not Google's keys (testing only)",
                    state.google_keys.url()
                );
            }
            // Not fatal (also under --strict): a request refetches the keys.
            match state.google_keys.warm().await {
                Ok(n) => eprintln!("   google : {n} signing key(s) from {}", state.google_keys.url()),
                Err(e) => eprintln!("   warning: {e}; google_oidc routes answer 503 until it can be fetched"),
            }
        }
        let n = cat.playbooks.iter().filter(|p| p.webhook.is_some()).count();
        eprintln!("   hooks  : POST /hooks/<path> ({} route(s))", n - refused);
    }
    for p in &cat.problems {
        eprintln!("   not served: {} — {}", p.source, p.reason);
    }
    if !rescan {
        eprintln!("   catalog: scanned once at startup (--no-rescan)");
    }
    if let Some(db) = durable {
        let (reruns, redeliveries) = state.resume()?;
        eprintln!(
            "   tasks  : durable in {} ({reruns} resumed, {redeliveries} callback(s) owed)",
            db.display()
        );
    }
    // Retention: finished webhook tasks are deleted once their
    // `retention_secs` ran out (also checked on every finish and read).
    let sweeper = {
        let st = state.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(SWEEP_EVERY);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let st = st.clone();
                let swept = tokio::task::spawn_blocking(move || st.tasks.sweep(store::now())).await;
                match swept {
                    Ok(Ok(n)) if n > 0 => tracing::debug!(rows = n, "expired webhook tasks deleted"),
                    Ok(Err(e)) => tracing::warn!(error = %e, "task retention sweep failed"),
                    _ => {}
                }
            }
        })
    };
    if let Some(r) = ready {
        let _ = r.send(());
    }
    let served = run_until_drained(listener, state, shutdown).await;
    sweeper.abort();
    served
}

/// Print each webhook route, resolve its credential once (which also warms
/// the Secret Manager cache), and refuse unauthenticated routes on a
/// non-loopback listener. Under `--strict` any problem is fatal. Returns how
/// many routes are refused.
async fn check_webhooks(
    cat: &Catalog,
    exposure: &webhook::Exposure,
    public_url: Option<&str>,
    strict: bool,
) -> Result<usize> {
    let mut problems = Vec::new();
    let mut refused = 0;
    // One at a time: a Secret Manager outage can stall startup by its fetch
    // timeout per route (a known limit).
    for (p, w) in cat.playbooks.iter().filter_map(|p| p.webhook.as_ref().map(|w| (p, w))) {
        if let Some(reason) = exposure.refusal(w) {
            refused += 1;
            let why = format!("/hooks/{} ({}): {reason}; refused", w.route, p.path);
            eprintln!("   refused: {why}");
            problems.push(why);
            continue;
        }
        eprintln!(
            "            /hooks/{} → {} (auth: {}{})",
            w.route,
            p.path,
            w.auth_kind(),
            if w.is_pubsub() { ", format: pubsub_push" } else { "" }
        );
        if matches!(&w.format, webhook::BodyFormat::PubsubPush(p) if p.wrapper == pubsub::Wrapper::None) {
            eprintln!(
                "   note: /hooks/{} takes unwrapped pushes: without --push-no-wrapper-write-metadata there is no message id, so no idempotency key",
                w.route
            );
        }
        if let webhook::WebhookAuth::GoogleOidc(g) = &w.auth {
            let audience = google_oidc::audience(g, public_url, &w.route);
            eprintln!(
                "              audience {}, service accounts: {}",
                audience.as_deref().unwrap_or("?"),
                g.service_accounts.join(", ")
            );
        }
        if w.records_tasks() && !exposure.loopback && !exposure.has_token {
            eprintln!(
                "   note: /hooks/{} records tasks, but GET /hooks/tasks/<id> answers 403 off loopback without --token-file",
                w.route
            );
        }
        for (i, credential) in w.auth.credentials().into_iter().enumerate() {
            let alias = credential.to_string();
            let resolved = tokio::task::spawn_blocking(move || webhook::resolve_secret(&alias).map(|_| ()))
                .await
                .map_err(|e| anyhow::anyhow!("credential check panicked: {e}"))?;
            if let Err(e) = resolved {
                let detail = noetl_executor::secret_scrubber::scrub_error_text(&e);
                let effect = if i == 0 {
                    "requests get 503 until it resolves"
                } else {
                    "the previous secret is not accepted until it resolves"
                };
                let why = format!("/hooks/{}: {detail} ({effect})", w.route);
                eprintln!("   warning: {why}");
                problems.push(why);
            }
        }
    }
    if strict && !problems.is_empty() {
        anyhow::bail!("--strict: webhook route problems:\n  {}", problems.join("\n  "));
    }
    Ok(refused)
}

/// Serve on `listener` until `shutdown` resolves, then drain for at most
/// `cfg.shutdown_grace`: the listener closes first (axum's graceful shutdown
/// lets in-flight requests finish), then every background job must end (agent
/// tasks run detached from their request: their run, store update and
/// callback).  Resumed tasks still waiting for a slot are not started.
/// Returns when drained or when the cap is reached, whichever is first.
async fn run_until_drained(
    listener: tokio::net::TcpListener,
    state: AppState,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let grace = state.cfg.shutdown_grace;
    let inflight = state.inflight.clone();
    let draining = state.draining.clone();
    let (signalled_tx, signalled_rx) = tokio::sync::oneshot::channel::<()>();
    let app = router(state).into_make_service_with_connect_info::<SocketAddr>();
    let server = axum::serve(listener, app).with_graceful_shutdown(async move {
        shutdown.await;
        draining.send_replace(true);
        tracing::info!(
            grace_secs = grace.as_secs_f64(),
            "shutdown requested: no new connections; draining in-flight work"
        );
        let _ = signalled_tx.send(());
    });
    // The cap starts at the signal, not at start-up.
    let cap = async move {
        if signalled_rx.await.is_err() {
            // The shutdown future was dropped without resolving: no cap.
            std::future::pending::<()>().await;
        }
        tokio::time::sleep(grace).await;
    };
    let drain = async {
        std::future::IntoFuture::into_future(server).await.context("serve")?;
        inflight.wait_idle().await;
        Ok::<(), anyhow::Error>(())
    };
    tokio::select! {
        r = drain => {
            if r.is_ok() {
                tracing::info!("drained; stopped");
            }
            r
        }
        _ = cap => {
            ABANDONED_WORK.store(true, std::sync::atomic::Ordering::SeqCst);
            tracing::warn!(
                grace_secs = grace.as_secs_f64(),
                background_jobs = inflight.running(),
                "shutdown grace elapsed; stopping with work still in flight"
            );
            Ok(())
        }
    }
}

/// Set when a drain hit its cap with work still running.  A runtime waits for
/// its `spawn_blocking` tasks when dropped, which would hold the process past
/// the cap: [`abandoned_work`] lets the CLI bound that wait.
static ABANDONED_WORK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `true` once a shutdown drain gave up on work still in flight.
pub fn abandoned_work() -> bool {
    ABANDONED_WORK.load(std::sync::atomic::Ordering::SeqCst)
}

/// Read a bearer token file (trimmed; must not be empty).
pub fn read_token_file(path: &Path) -> Result<String> {
    let t = std::fs::read_to_string(path).with_context(|| format!("read token file {}", path.display()))?;
    let t = t.trim().to_string();
    if t.len() < 16 {
        anyhow::bail!("token file {} must hold at least 16 characters", path.display());
    }
    Ok(t)
}

#[cfg(test)]
mod pubsub_tests;
#[cfg(test)]
mod tests;
