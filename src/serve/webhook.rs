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
//!       timeout: 25                   # seconds, 1..=120 (default 30)
//!       max_body_bytes: 65536         # default 256 KiB, at most 1 MiB
//!       expose_errors: false          # true: a failed run's (scrubbed) error goes back to the caller
//! ```
//!
//! # A request, in order
//!
//! 1. Unknown route `404`; any method but `POST` `405`; shutting down `503`.
//! 2. Auth, before the body is looked at: `Authorization: Bearer <secret>`,
//!    compared in constant time (as SHA-256 digests, so the length does not
//!    leak either) with the route's credential, resolved on every request
//!    (rotation needs no restart; `gsm://` values are cached by the Secret
//!    Manager client). One generic `401` for every failure. A credential that
//!    does not resolve gives `503` and an error in the log (never the value).
//!    The global `--token-file` bearer does not apply to `/hooks/*`.
//! 3. `Content-Type` must be `application/json` (or `…+json`): else `415`.
//! 4. Larger than `max_body_bytes`: `413`.
//! 5. Not JSON `400`; not a JSON object, or against `input_schema`: `422`
//!    with the locations and rules that failed (never the values).
//! 6. Every string in the body, and every key, is defanged (`{{` → `{ {`, as
//!    for MCP arguments), and the body's top-level keys become **typed**
//!    workload values (`workload.order.items[0].qty` stays a number). Never
//!    template-rendered. The schema's root is closed unless
//!    `additionalProperties: true`, so a caller cannot override a workload key
//!    the author did not list.
//! 7. A free run slot (`--max-concurrent`) or `503`. The slot is held until
//!    the run really ends, even after a timeout.
//! 8. `200` with the selected result (key-redacted and value-scrubbed, as
//!    every serve result); a failed run `500 {"error":"playbook_failed",
//!    "request_id"}` (the scrubbed detail only with `expose_errors: true`;
//!    the log always has it under the same `request_id`); past `timeout`
//!    `504 {"error":"timed_out","request_id"}` (the run itself cannot be
//!    cancelled and finishes in the background).
//!
//! Nothing is stored: a webhook run never enters the task store, and the
//! request body is never logged (log lines carry the route, status, latency
//! and request id).
//!
//! `auth.kind: none` needs `allow_unauthenticated: true` and is only served
//! on a loopback listener (local testing); on any other address the route is
//! refused (`404`, listed at startup, and fatal under `--strict`).

use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Path as AxPath, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Map, Value};

use super::{error, outcome_to_state, run_blocking, schema, text, to_json, AppState, TaskState};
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
    let timeout = w
        .get("timeout")
        .and_then(|t| t.as_u64())
        .unwrap_or(DEFAULT_SYNC_TIMEOUT_SECS)
        .clamp(1, MAX_SYNC_TIMEOUT_SECS);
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

/// Constant-time bearer check: both sides are hashed first, so neither the
/// content nor the length of the secret shows in the timing.
pub(super) fn bearer_matches(headers: &HeaderMap, secret: &str) -> bool {
    let got = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    let (a, b) = (digest(got.as_bytes()), digest(secret.as_bytes()));
    let diff = a.iter().zip(b.iter()).fold(0u8, |acc, (x, y)| acc | (x ^ y));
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

/// `true` when a route may be served on this listener.
pub(super) fn allowed_on(hook: &WebhookExpose, loopback: bool) -> bool {
    loopback || hook.auth != WebhookAuth::None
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
        route = %route,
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
    let cat = state.catalog();
    let loopback = state.cfg.listen.ip().is_loopback();
    let Some((p, hook)) = cat.webhook(route).filter(|(_, h)| allowed_on(h, loopback)) else {
        return error(StatusCode::NOT_FOUND, "no such webhook");
    };
    if let WebhookAuth::Bearer { credential } = &hook.auth {
        let alias = credential.clone();
        let secret = match tokio::task::spawn_blocking(move || resolve_secret(&alias)).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                let detail = noetl_executor::secret_scrubber::scrub_error_text(&e);
                tracing::error!(route = %route, error = %detail, "webhook credential does not resolve");
                return error(StatusCode::SERVICE_UNAVAILABLE, "webhook unavailable");
            }
            Err(_) => return error(StatusCode::SERVICE_UNAVAILABLE, "webhook unavailable"),
        };
        if !bearer_matches(headers, &secret) {
            tracing::warn!(route = %route, "webhook auth failed");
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
    let Value::Object(_) = parsed else {
        return error(StatusCode::UNPROCESSABLE_ENTITY, "the body must be a JSON object");
    };
    if let Err(errors) = schema::validate(&hook.input_schema, &parsed) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"error": "the body does not match the input schema", "details": errors})),
        )
            .into_response();
    }
    let Value::Object(workload) = defang_value(&parsed) else {
        unreachable!("defang keeps the shape");
    };
    drop(parsed);
    let Ok(permit) = state.slots.clone().try_acquire_owned() else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "all run slots are busy; retry later");
    };
    let request_id = super::new_id();
    let run = run_webhook(
        p.file.clone(),
        workload,
        state.cfg.verbose,
        hook.result_step.clone(),
        permit,
    );
    match tokio::time::timeout(Duration::from_secs(hook.timeout), run).await {
        Err(_) => {
            tracing::warn!(route = %route, request_id = %request_id, timeout_secs = hook.timeout, "webhook run timed out");
            (
                StatusCode::GATEWAY_TIMEOUT,
                Json(json!({"error": "timed_out", "request_id": request_id})),
            )
                .into_response()
        }
        Ok(TaskState::Completed(v)) => Json(v).into_response(),
        Ok(TaskState::Failed(e)) => {
            tracing::warn!(route = %route, request_id = %request_id, error = %e, "webhook run failed");
            let mut body = json!({"error": "playbook_failed", "request_id": request_id});
            if hook.expose_errors {
                body["detail"] = json!(e);
            }
            (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
        }
        Ok(TaskState::Working) => error(StatusCode::INTERNAL_SERVER_ERROR, "unexpected run state"),
    }
}

/// Run the playbook with a typed workload inside one scrubbing scope. The run
/// slot moves into the blocking closure: it is released when the run really
/// ends, not when the request gives up on it.
async fn run_webhook(
    file: std::path::PathBuf,
    workload: Map<String, Value>,
    verbose: bool,
    result_step: Option<String>,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> TaskState {
    let _scrub = noetl_executor::secret_scrubber::begin_run();
    let outcome = run_blocking(move || {
        let _slot = permit;
        PlaybookRunner::new(file)
            .with_workload(workload)
            .with_verbose(verbose)
            .with_quiet(!verbose)
            .run()
    })
    .await;
    outcome_to_state(outcome, result_step.as_deref())
}
