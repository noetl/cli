//! Webhook routes: `POST /hooks/<path>` runs the playbook that declares
//! `metadata.expose.webhook`, synchronously, and answers with its result.
//! Served only with `noetl serve --webhooks`.
//!
//! ```yaml
//! metadata:
//!   path: orders/status
//!   expose:
//!     webhook:
//!       path: order-status            # route: POST /hooks/order-status (default: metadata.path)
//!       auth:
//!         kind: bearer                # bearer | none
//!         credential: order_hook      # alias: NOETL_CREDENTIAL_ORDER_HOOK, the credentials file, or a gsm:// reference in either
//!       input_schema: { ... }         # required, hand-written, enforced at every depth (see `schema`)
//!       result_step: respond          # optional; else the playbook's final result
//!       timeout: 25                   # whole seconds, 1..=120 (default 30)
//!       max_body_bytes: 65536         # default 256 KiB, at most 1 MiB
//!       expose_errors: false          # true: a failed run's (scrubbed) error goes back to the caller
//! ```
//!
//! # A request, in order
//!
//! 1. Unknown route `404`; any method but `POST` `405`; shutting down, or the route
//!    catalog still loading at startup, `503`.
//! 2. Auth, before the body is parsed (it has been read, up to the global
//!    1 MiB cap): `Authorization: Bearer <secret>` (scheme in any case),
//!    compared in constant time (as SHA-256 digests, so the length does not
//!    leak either) with the route's credential. The credential is resolved
//!    once and its digest reused; after 60 s a refresh starts in the
//!    background while the old digest keeps answering (never past 2 minutes:
//!    an older digest is not used, the request waits for the refresh). A
//!    rotated secret is therefore picked up within 2 minutes for a credentials-file
//!    alias, and within 2 minutes plus the executor's Secret Manager cache
//!    (`NOETL_GSM_CACHE_TTL_SECS`, default 300 s) for a `gsm://` one; an
//!    environment variable needs a restart. Each alias resolves single-flight
//!    in a detached task, a failure is remembered for 5 s, and a request
//!    waits at most 5 s for a credential with no usable digest, so anonymous
//!    traffic cannot hammer Secret Manager and one broken credential does not
//!    stall other routes. One generic `401` for every auth failure. A
//!    credential that does not resolve gives `503` and an error in the log
//!    (never the value).
//!    The global `--token-file` bearer does not apply to `/hooks/*`. Routes
//!    are matched against a catalog scan reused for 2 s (or the
//!    `--no-rescan` snapshot).
//! 3. `Content-Type` must be `application/json` (or `…+json`): else `415`.
//! 4. Larger than `max_body_bytes`: `413`.
//! 5. Not JSON `400`. Every string in the body, and every key, is defanged
//!    (`{{` → `{ {`, as for MCP arguments); then not a JSON object, or
//!    against `input_schema`: `422` with the locations and rules that failed
//!    (never the values). The schema checks the defanged body, which is what
//!    the playbook gets.
//! 6. The body's top-level keys become **typed** workload values
//!    (`workload.order.items[0].qty` stays a number), never template-rendered.
//!    The schema's root is always closed (`additionalProperties: true` there
//!    is refused when the playbook loads), so a caller can set only the keys
//!    the schema lists: a listed key replaces the playbook's `workload:`
//!    default of the same name, and nothing else can be overridden.
//! 7. A free run slot (`--max-concurrent`) or `503`. The slot is held until
//!    the run really ends, even after a timeout.
//! 8. `200` with the selected result (key-redacted and value-scrubbed, as
//!    every serve result); a failed run `500 {"error":"playbook_failed",
//!    "request_id"}` (the scrubbed detail only with `expose_errors: true`;
//!    the log always has it under the same `request_id`); past `timeout`
//!    `504 {"error":"timed_out","request_id"}` (the run itself cannot be
//!    cancelled and finishes in the background).
//!
//! Nothing is stored: a webhook run never enters the task store. The request
//! body is not logged; log lines carry the route, status, latency and
//! request id. A failed run's error is logged only at `debug` level
//! (`RUST_LOG=noetl=debug`), because a tool's error text (a Postgres type
//! error, shell stderr) can quote request values; `--verbose` prints rendered
//! steps, request values included. The statuses tell a caller which routes
//! exist (`404` vs `401`).
//!
//! `auth.kind: none` needs `allow_unauthenticated: true` in the playbook,
//! `--allow-unauthenticated-webhooks` on the command line, and a loopback
//! listener (local testing; a loopback listener behind a proxy is not
//! private). Otherwise the route is refused (`404`, listed at startup, and
//! fatal under `--strict`).
//!
//! A `metadata.expose.webhook` block is parsed even without `--webhooks`: a
//! malformed one makes the whole playbook not served (also for MCP and
//! agents).

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Path as AxPath, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Map, Value};

use super::{error, outcome_to_state, run_blocking, schema, text, to_json, AppState, RunTicket, TaskState};
use super::{DEFAULT_SYNC_TIMEOUT_SECS, MAX_BODY_BYTES, MAX_SYNC_TIMEOUT_SECS};
use crate::playbook_runner::{defang_value, PlaybookRunner};

/// Default `max_body_bytes`.
pub const DEFAULT_WEBHOOK_BODY_BYTES: usize = 256 * 1024;
/// A route credential shorter than this is refused (same floor as `--token-file`).
const MIN_SECRET_LEN: usize = 16;
const MAX_ROUTE_LEN: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebhookAuth {
    /// `Authorization: Bearer <value of the credential alias>`.
    Bearer { credential: String },
    /// No auth (`allow_unauthenticated: true`); loopback listeners only.
    None,
}

#[derive(Debug, Clone)]
pub struct WebhookExpose {
    /// The route under `/hooks/`, without leading or trailing `/`.
    pub route: String,
    pub auth: WebhookAuth,
    pub input_schema: Value,
    pub result_step: Option<String>,
    pub timeout: u64,
    pub max_body_bytes: usize,
    pub expose_errors: bool,
}

impl WebhookExpose {
    pub fn auth_kind(&self) -> &'static str {
        match self.auth {
            WebhookAuth::Bearer { .. } => "bearer",
            WebhookAuth::None => "none",
        }
    }
}

fn valid_route(route: &str) -> bool {
    !route.is_empty()
        && route.len() <= MAX_ROUTE_LEN
        && route.split('/').all(|seg| {
            !seg.is_empty()
                && seg != "."
                && seg != ".."
                && seg
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        })
}

fn keys_of(m: &serde_yaml::Value, allowed: &[&str], at: &str) -> Result<(), String> {
    let Some(map) = m.as_mapping() else {
        return Err(format!("`{at}` must be a mapping"));
    };
    for k in map.keys() {
        let k = k.as_str().unwrap_or("?");
        if !allowed.contains(&k) {
            return Err(format!(
                "`{at}.{k}` is not supported (supported: {})",
                allowed.join(", ")
            ));
        }
    }
    Ok(())
}

/// Parse `metadata.expose.webhook`. `path` is the playbook's catalog path
/// (the default route).
pub fn parse(path: &str, w: &serde_yaml::Value) -> Result<WebhookExpose, String> {
    keys_of(
        w,
        &[
            "path",
            "mode",
            "description",
            "auth",
            "input_schema",
            "result_step",
            "timeout",
            "max_body_bytes",
            "expose_errors",
        ],
        "expose.webhook",
    )?;
    if w.get("path").is_some_and(|p| !p.is_string()) {
        return Err("`expose.webhook.path` must be a string".into());
    }
    let route = text(w.get("path"))
        .unwrap_or_else(|| path.to_string())
        .trim_matches('/')
        .to_string();
    if !valid_route(&route) {
        return Err(format!(
            "webhook route `{route}` must be `/`-separated segments of [A-Za-z0-9_.-] (no `.` or `..`), at most {MAX_ROUTE_LEN} characters"
        ));
    }
    match text(w.get("mode")).as_deref() {
        None | Some("sync") => {}
        Some("async") => return Err("`expose.webhook.mode: async` is not supported yet (sync only)".into()),
        Some(other) => return Err(format!("`expose.webhook.mode` must be sync, got `{other}`")),
    }
    let auth = w.get("auth").ok_or(
        "`expose.webhook.auth` is required: `{kind: bearer, credential: <alias>}` (or `{kind: none, allow_unauthenticated: true}` for local testing)",
    )?;
    keys_of(
        auth,
        &["kind", "credential", "allow_unauthenticated"],
        "expose.webhook.auth",
    )?;
    let auth = match text(auth.get("kind")).as_deref() {
        Some("bearer") => {
            let credential = text(auth.get("credential"))
                .ok_or("`expose.webhook.auth.credential` (a credential alias) is required for kind: bearer")?;
            noetl_executor::local_credentials::validate_alias(&credential).map_err(|e| e.to_string())?;
            WebhookAuth::Bearer { credential }
        }
        Some("none") => {
            if auth.get("allow_unauthenticated").and_then(|v| v.as_bool()) != Some(true) {
                return Err("`expose.webhook.auth.kind: none` also needs `allow_unauthenticated: true`".into());
            }
            WebhookAuth::None
        }
        Some(other) => {
            return Err(format!(
                "`expose.webhook.auth.kind` must be bearer or none, got `{other}`"
            ))
        }
        None => return Err("`expose.webhook.auth.kind` is required (bearer or none)".into()),
    };
    let input_schema = w
        .get("input_schema")
        .map(to_json)
        .filter(Value::is_object)
        .ok_or("`expose.webhook.input_schema` (a mapping) is required and is written by hand")?;
    schema::check_schema(&input_schema).map_err(|e| format!("`expose.webhook.input_schema`: {e}"))?;
    if input_schema.get("type").is_some_and(|t| t.as_str() != Some("object")) {
        return Err("`expose.webhook.input_schema.type` must be object (the body is a JSON object)".into());
    }
    if !matches!(
        input_schema.get("additionalProperties"),
        None | Some(Value::Bool(false))
    ) {
        return Err(
            "`expose.webhook.input_schema` must be closed at the top level (no `additionalProperties` there): list every key a caller may set, so it cannot override other workload keys"
                .into(),
        );
    }
    let timeout = match w.get("timeout") {
        None => DEFAULT_SYNC_TIMEOUT_SECS,
        Some(t) => match t.as_u64() {
            Some(n) if (1..=MAX_SYNC_TIMEOUT_SECS).contains(&n) => n,
            _ => {
                return Err(format!(
                    "`expose.webhook.timeout` must be whole seconds, 1..={MAX_SYNC_TIMEOUT_SECS}"
                ))
            }
        },
    };
    let max_body_bytes = match w.get("max_body_bytes") {
        None => DEFAULT_WEBHOOK_BODY_BYTES,
        Some(v) => match v.as_u64() {
            Some(n) if n >= 1 && n as usize <= MAX_BODY_BYTES => n as usize,
            _ => return Err(format!("`expose.webhook.max_body_bytes` must be 1..={MAX_BODY_BYTES}")),
        },
    };
    let expose_errors = match w.get("expose_errors") {
        None => false,
        Some(v) => v
            .as_bool()
            .ok_or("`expose.webhook.expose_errors` must be true or false")?,
    };
    Ok(WebhookExpose {
        route,
        auth,
        input_schema,
        result_step: text(w.get("result_step")),
        timeout,
        max_body_bytes,
        expose_errors,
    })
}

/// Resolve a route credential (blocking: a `gsm://` cache miss fetches).
pub fn resolve_secret(credential: &str) -> anyhow::Result<String> {
    let v = noetl_executor::local_credentials::resolve(credential)?;
    if v.len() < MIN_SECRET_LEN {
        anyhow::bail!("credential `{credential}` must hold at least {MIN_SECRET_LEN} characters");
    }
    Ok(v)
}

fn digest(s: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(s).into()
}

/// How long a webhook route lookup reuses a catalog scan.
pub const CATALOG_TTL: Duration = Duration::from_secs(2);
/// How long a resolved route credential (its digest) is reused before a
/// refresh starts. A stale digest keeps answering while the refresh runs.
const SECRET_TTL: Duration = Duration::from_secs(60);
/// How long past [`SECRET_TTL`] a stale digest may still answer while its
/// refresh runs; older than that, a request waits for the refresh like a
/// first use, so a rotated or revoked secret is not accepted after an idle
/// spell.
const SECRET_GRACE: Duration = Duration::from_secs(60);
/// How long a failed resolution is remembered.
const SECRET_RETRY: Duration = Duration::from_secs(5);
/// How long a request waits for a credential that has no usable digest yet
/// (first use, or after a failure) before it is answered `503`.
const SECRET_WAIT: Duration = Duration::from_secs(5);

/// Route credential digests by alias. Only the SHA-256 of a secret is kept.
///
/// Resolution is single-flight per alias and runs as a detached task, so a
/// slow Secret Manager fetch never holds a lock, a dropped request does not
/// cancel it (or start a second one), and one broken alias cannot stall the
/// routes of another. A stale but valid digest keeps answering while its
/// refresh runs (for at most [`SECRET_GRACE`] past its TTL); a request with no usable digest waits at most
/// [`SECRET_WAIT`].
#[derive(Default)]
pub struct SecretCache(std::sync::Mutex<std::collections::HashMap<String, SecretEntry>>);

/// One alias: its last resolution (when, and the digest, `None` when it
/// failed), whether a refresh is running, and a channel that ticks each time
/// one finishes.
struct SecretEntry {
    resolved: Option<(Instant, Option<[u8; 32]>)>,
    refreshing: bool,
    done: tokio::sync::watch::Sender<u64>,
}

impl SecretCache {
    pub(super) async fn digest(self: &Arc<Self>, alias: &str, route: &str) -> Option<[u8; 32]> {
        let mut rx = {
            let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
            let entry = map.entry(alias.to_string()).or_insert_with(|| SecretEntry {
                resolved: None,
                refreshing: false,
                done: tokio::sync::watch::channel(0).0,
            });
            match entry.resolved {
                Some((at, Some(d))) if at.elapsed() < SECRET_TTL + SECRET_GRACE => {
                    if at.elapsed() >= SECRET_TTL {
                        self.refresh(entry, alias, route);
                    }
                    return Some(d);
                }
                Some((at, None)) if at.elapsed() < SECRET_RETRY => return None,
                _ => {}
            }
            let rx = entry.done.subscribe();
            self.refresh(entry, alias, route);
            rx
        };
        if tokio::time::timeout(SECRET_WAIT, rx.changed()).await.is_err() {
            tracing::warn!(route = ?route, "webhook credential is still resolving");
            return None;
        }
        let map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        map.get(alias).and_then(|e| e.resolved).and_then(|(_, d)| d)
    }

    /// Store a resolution as if it happened at `at` (tests).
    #[cfg(test)]
    pub(super) fn seed(&self, alias: &str, at: Instant, digest: Option<[u8; 32]>) {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(
            alias.to_string(),
            SecretEntry {
                resolved: Some((at, digest)),
                refreshing: false,
                done: tokio::sync::watch::channel(0).0,
            },
        );
    }

    /// Start a detached resolution of `alias` unless one is running.
    fn refresh(self: &Arc<Self>, entry: &mut SecretEntry, alias: &str, route: &str) {
        if entry.refreshing {
            return;
        }
        entry.refreshing = true;
        let (cache, alias, route) = (self.clone(), alias.to_string(), route.to_string());
        tokio::spawn(async move {
            let owned = alias.clone();
            let resolved = tokio::task::spawn_blocking(move || resolve_secret(&owned)).await;
            let d = match resolved {
                Ok(Ok(secret)) => Some(digest(secret.as_bytes())),
                Ok(Err(e)) => {
                    let detail = noetl_executor::secret_scrubber::scrub_error_text(&e);
                    tracing::error!(route = ?route, error = %detail, "webhook credential does not resolve");
                    None
                }
                Err(_) => None,
            };
            let mut map = cache.0.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = map.get_mut(&alias) {
                entry.resolved = Some((Instant::now(), d));
                entry.refreshing = false;
                entry.done.send_modify(|n| *n = n.wrapping_add(1));
            }
        });
    }
}

/// Constant-time bearer check against a secret's digest: the presented token
/// is hashed first, so neither the content nor the length of the secret shows
/// in the timing. The scheme is matched in any case (RFC 7235).
pub(super) fn bearer_matches(headers: &HeaderMap, want: &[u8; 32]) -> bool {
    let got = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            let (scheme, rest) = v.trim().split_once(' ')?;
            scheme.eq_ignore_ascii_case("bearer").then(|| rest.trim())
        })
        .unwrap_or("");
    let a = digest(got.as_bytes());
    let diff = a.iter().zip(want.iter()).fold(0u8, |acc, (x, y)| acc | (x ^ y));
    std::hint::black_box(diff) == 0 && !got.is_empty()
}

fn is_json(headers: &HeaderMap) -> bool {
    let Some(ct) = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let mime = ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    mime == "application/json" || (mime.starts_with("application/") && mime.ends_with("+json"))
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
        Json(json!({"error": "unauthorized"})),
    )
        .into_response()
}

/// Which webhook routes this server may serve.
#[derive(Debug, Clone, Copy)]
pub struct Exposure {
    pub loopback: bool,
    pub allow_unauthenticated: bool,
}

impl Exposure {
    pub fn of(cfg: &super::ServeConfig) -> Self {
        Exposure {
            loopback: cfg.listen.ip().is_loopback(),
            allow_unauthenticated: cfg.allow_unauthenticated_webhooks,
        }
    }

    /// An authenticated route always; `kind: none` only with the flag on a
    /// loopback listener.
    pub fn allows(&self, hook: &WebhookExpose) -> bool {
        hook.auth != WebhookAuth::None || (self.loopback && self.allow_unauthenticated)
    }
}

pub(super) async fn hook(
    State(state): State<AppState>,
    AxPath(route): AxPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let started = Instant::now();
    let route = route.trim_matches('/').to_string();
    let response = handle(&state, &route, &headers, body).await;
    tracing::info!(
        route = ?route,
        status = response.status().as_u16(),
        latency_ms = started.elapsed().as_millis() as u64,
        "webhook"
    );
    response
}

async fn handle(state: &AppState, route: &str, headers: &HeaderMap, body: Bytes) -> Response {
    if state.is_draining() {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "shutting down; retry on another instance",
        );
    }
    let Some(cat) = state.hook_catalog().await else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "webhooks are loading; retry later");
    };
    let exposure = Exposure::of(&state.cfg);
    let Some((p, hook)) = cat.webhook(route).filter(|(_, h)| exposure.allows(h)) else {
        return error(StatusCode::NOT_FOUND, "no such webhook");
    };
    if let WebhookAuth::Bearer { credential } = &hook.auth {
        let Some(want) = state.hook_secrets.digest(credential, route).await else {
            return error(StatusCode::SERVICE_UNAVAILABLE, "webhook unavailable");
        };
        if !bearer_matches(headers, &want) {
            tracing::debug!(route = ?route, "webhook auth failed");
            return unauthorized();
        }
    }
    if !is_json(headers) {
        return error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Content-Type must be application/json",
        );
    }
    if body.len() > hook.max_body_bytes {
        return error(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("the body is larger than {} bytes", hook.max_body_bytes),
        );
    }
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return error(StatusCode::BAD_REQUEST, "the body is not valid JSON"),
    };
    drop(body);
    // Defang first: the schema checks what the playbook will get.
    let Value::Object(workload) = defang_value(&parsed) else {
        return error(StatusCode::UNPROCESSABLE_ENTITY, "the body must be a JSON object");
    };
    drop(parsed);
    let workload = Value::Object(workload);
    if let Err(errors) = schema::validate(&hook.input_schema, &workload) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"error": "the body does not match the input schema", "details": errors})),
        )
            .into_response();
    }
    let Value::Object(workload) = workload else {
        unreachable!("checked above");
    };
    // Auth may have waited on a credential: re-check before starting a run.
    if state.is_draining() {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "shutting down; retry on another instance",
        );
    }
    let Ok(permit) = state.slots.clone().try_acquire_owned() else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "all run slots are busy; retry later");
    };
    let request_id = super::new_id();
    let run = run_webhook(
        p.file.clone(),
        workload,
        state.cfg.verbose,
        hook.result_step.clone(),
        RunTicket::for_request(state, permit),
    );
    match tokio::time::timeout(Duration::from_secs(hook.timeout), run).await {
        Err(_) => {
            tracing::warn!(route = ?route, request_id = %request_id, timeout_secs = hook.timeout, "webhook run timed out");
            (
                StatusCode::GATEWAY_TIMEOUT,
                Json(json!({"error": "timed_out", "request_id": request_id})),
            )
                .into_response()
        }
        Ok(TaskState::Completed(v)) => Json(v).into_response(),
        Ok(TaskState::Failed(e)) => {
            // The error can quote request values (a tool's error text): debug only.
            tracing::warn!(route = ?route, request_id = %request_id, "webhook run failed");
            tracing::debug!(route = ?route, request_id = %request_id, error = %e, "webhook run failed");
            let mut body = json!({"error": "playbook_failed", "request_id": request_id});
            if hook.expose_errors {
                body["detail"] = json!(e);
            }
            (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
        }
        Ok(TaskState::Working) => error(StatusCode::INTERNAL_SERVER_ERROR, "unexpected run state"),
    }
}

/// Run the playbook with a typed workload inside one scrubbing scope. The
/// [`RunTicket`] moves into the blocking closure: released when the run
/// really ends, not when the request gives up on it.
async fn run_webhook(
    file: std::path::PathBuf,
    workload: Map<String, Value>,
    verbose: bool,
    result_step: Option<String>,
    ticket: RunTicket,
) -> TaskState {
    let _scrub = noetl_executor::secret_scrubber::begin_run();
    let outcome = run_blocking(move || {
        let _ticket = ticket;
        PlaybookRunner::new(file)
            .with_workload(workload)
            .with_verbose(verbose)
            .with_quiet(!verbose)
            .run()
    })
    .await;
    outcome_to_state(outcome, result_step.as_deref())
}
