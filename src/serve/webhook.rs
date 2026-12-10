//! Webhook routes: `POST /hooks/<path>` runs the playbook that declares
//! `metadata.expose.webhook` and answers with its result (`mode: sync`, the
//! default) or with `202` and a task id to poll (`mode: async`). Served only
//! with `noetl serve --webhooks`.
//!
//! ```yaml
//! metadata:
//!   path: orders/status
//!   expose:
//!     webhook:
//!       path: order-status            # route: POST /hooks/order-status (default: metadata.path)
//!       auth:
//!         kind: bearer                # bearer | hmac | google_oidc | none
//!         credential: order_hook      # alias: NOETL_CREDENTIAL_ORDER_HOOK, the credentials file, or a gsm:// reference in either
//!       input_schema: { ... }         # required, hand-written, enforced at every depth (see `schema`)
//!       result_step: respond          # optional; else the playbook's final result
//!       timeout: 25                   # whole seconds, 1..=120 (default 30)
//!       max_body_bytes: 65536         # default 256 KiB, at most 1 MiB
//!       expose_errors: false          # true: a failed run's (scrubbed) error goes back to the caller
//!       mode: sync                    # sync (default) | async
//!       persist: none                 # none (default) | result | input_and_result
//!       retention_secs: 86400         # how long a finished task is kept, 60..=2592000 (default 24 h)
//!       format: json                  # json (default) | pubsub_push (see `pubsub`)
//! ```
//!
//! `auth.kind: google_oidc` accepts a Google-signed OIDC ID token instead
//! (Pub/Sub push, Cloud Scheduler, Cloud Tasks): see [`super::google_oidc`].
//! `format: pubsub_push` takes Pub/Sub push deliveries: see [`super::pubsub`]
//! for the envelope, the workload it becomes and how outcomes map to
//! ack / nack.
//!
//! `auth.kind: hmac` checks a signature of the raw request bytes instead:
//!
//! ```yaml
//!       auth:
//!         kind: hmac
//!         credential: order_hook          # the signing secret (alias, as for bearer)
//!         previous_credential: order_hook_old  # optional: also accepted while rotating
//!         signature_header: x-signature   # default x-signature
//!         timestamp_header: x-timestamp   # optional; or `t=` inside the signature
//!         tolerance_secs: 300             # replay window, 1..=3600 (default 300)
//!         require_timestamp: true         # default; false accepts raw-body signatures without a window
//! ```
//!
//! The signature header holds `sha256=<hex>` or `<hex>` (one signature), or
//! `t=<unix>,v1=<hex>[,v1=<hex>…]` (at most 4 signatures; other fields such as
//! `v0=` are ignored). With a timestamp (`t=` first, else `timestamp_header`)
//! the signed bytes are `<timestamp>.<raw body>`, and a timestamp more than
//! `tolerance_secs` away from now is refused; without one they are the raw
//! body, which only `require_timestamp: false` allows (no replay window: use
//! it only for senders that cannot sign a timestamp). The HMAC-SHA256 is
//! compared in constant time, under the current secret and, when that does
//! not match, the previous one (a request never waits for it: it is
//! resolved at startup, then refreshed in the background when a request
//! needs it and its last resolution is over a minute old; the last value
//! that resolved is used meanwhile, so a sender retrying hours later still
//! gets in, and a failed refresh stops accepting it). Verification runs on the raw bytes before
//! anything is parsed. Every failure is the same `401`; the debug log names a
//! reason code (`no_signature`, `bad_signature`, `no_timestamp`,
//! `bad_timestamp`, `stale_timestamp`, `future_timestamp`, `mismatch`), never
//! a header value. Rotation: put the new secret in `credential` and the old
//! one in `previous_credential`, switch the sender, then remove the
//! `previous_credential` line.
//!
//! The window bounds replays, it does not stop them: a captured request is
//! accepted again until its timestamp is `tolerance_secs` old (there is no
//! nonce store), so a route whose effect must not repeat should be
//! idempotent. With `require_timestamp: false` there is no window at all,
//! and since the signed bytes carry no domain separation, a signature
//! captured from a timestamped route sharing the secret signs the body
//! `<timestamp>.<body>` there (refused only because it is not a JSON
//! object): give such routes their own secret.
//!
//! The cache keeps a route secret as its SHA-256 digest and a keyed HMAC
//! state (key-equivalent, not wiped on drop) rather than as a string; the
//! resolved string is wiped after use. Each alias's current secret is also
//! registered with the secret scrubber (its forms live in the scrubber's
//! registry until the next refresh), so a run that prints it has it
//! scrubbed.
//!
//! # A request, in order
//!
//! 1. Unknown route `404`; any method but `POST` `405`; shutting down, or the route
//!    catalog still loading at startup, `503`.
//! 2. Auth, before the body is parsed (it has been read, up to the global
//!    1 MiB cap): the HMAC signature (above), or `Authorization: Bearer
//!    <secret>` (scheme in any case),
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
//! 3. `Content-Type` must be `application/json` (or `…+json`): else `415`
//!    (except an unwrapped Pub/Sub push, whose body is the raw data).
//! 4. Larger than `max_body_bytes`: `413`.
//! 5. (`format: pubsub_push`: the delivery is decoded instead, `400` when it
//!    is malformed, and `input_schema` checks the message data; see
//!    [`super::pubsub`].) Not JSON `400`. Every string in the body, and every key, is defanged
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
//! # Rate and concurrency limits
//!
//! ```yaml
//!       rate_limit:
//!         per_caller_per_minute: 60   # per client address, before auth
//!         per_caller_burst: 10        # default: per_caller_per_minute
//!         per_minute: 600             # the whole route, after auth
//!         burst: 50                   # default: per_minute
//!         max_concurrent: 2           # runs of this route at once
//! ```
//!
//! At least one of `per_caller_per_minute`, `per_minute` and
//! `max_concurrent` is set; a burst defaults to its per-minute rate (at most 100 000). A request over a token bucket
//! gets `429 {"error": "rate_limited"}` with `Retry-After` (seconds until a
//! token is back); over `max_concurrent`, `429 {"error": "route_busy"}`
//! with `Retry-After: 1` (all of `--max-concurrent` busy stays `503`). The
//! per-caller bucket is taken before auth and before the body is read, so
//! a flood from one address costs little; the route bucket only after auth,
//! so unauthenticated traffic cannot use up the sender's budget. The caller
//! is the TCP peer, or with `--trust-proxy N` the `N`th `X-Forwarded-For`
//! entry from the right (Cloud Run: `--trust-proxy 1`); IPv6 counts per
//! `/64`. Buckets are in memory and per instance, start full, and start
//! over when a rescan finds the route's `rate_limit` changed (runs started
//! under the old one do not count against the new `max_concurrent`).
//! Every request counts against the buckets, idempotent repeats too; a
//! repeat is answered before the `max_concurrent` slot (so for the moment
//! between a first delivery's claim and its `429`/`503`, a retry can get
//! `409 in_progress` naming a task that never starts). Restarted
//! (resumed) tasks do not take a `max_concurrent` slot. Per route, at most
//! 10 000 callers are tracked: past it, callers whose bucket is full again
//! are forgotten, then all of them (the route bucket still holds). Behind a
//! proxy without `--trust-proxy` every caller shares the proxy's bucket,
//! which anonymous traffic can drain. A body must arrive within 10 s
//! (`408`), at least ~100 KB/s for a 1 MiB body.
//!
//! # Idempotency keys
//!
//! ```yaml
//!       idempotency:
//!         header: x-event-id        # required: the request header with the key
//!         ttl_secs: 86400           # how long a key is remembered, 60..=2592000 (default 24 h)
//!         on_conflict: replay       # replay (default) | reject
//! ```
//!
//! A request without the header runs as usual. With it (1..=200 visible
//! ASCII characters, else `400`), the key is claimed once the body passed
//! its checks (before a run slot is taken: a first delivery that then
//! finds no slot releases it); the first delivery runs, and a repeat
//! of the same key within `ttl_secs`:
//!
//! - with another body (SHA-256 of the raw bytes): `422`;
//! - `on_conflict: reject`: `409 {"error": "duplicate", "task_id"}`;
//! - `replay`, first delivery finished: its answer again, with
//!   `Idempotent-Replayed: true`: the same `202` for an async route; for a
//!   sync route `200` and the result when `persist` keeps results, else
//!   `200 {"status": "completed", "request_id"}`;
//! - `replay`, first delivery still running (sync, also past its `504`):
//!   `409 {"error": "in_progress", "task_id"}` with `Retry-After: 1`.
//!
//! A sync run that fails releases its key, so the sender's retry runs again
//! (an async task keeps its key whatever its outcome, also when a restart
//! fails it: poll it). The run settles its key itself, also after a `504`
//! or when the sender hung up. A key stays pending for `ttl_secs` (at least
//! a sync route's `timeout`); a run that outlives its `504` past `ttl_secs`
//! can be started again by a retry. On a route that records tasks, a
//! finished key is kept for `min(ttl_secs, retention_secs)`, so a replay
//! never names a task that is gone. A repeat is answered without a run slot.
//! Keep `ttl_secs` well above the
//! timeout: with them equal, a retry right after the `504` can start a
//! second run. Of the key and the body only digests are stored (the answer
//! too when `persist` keeps results, scrubbed like the task row), in the memory store (at most
//! 10 000 keys, oldest dropped first, pending or not) or in `--task-db` (table
//! `webhook_delivery`, which survives a restart; a key whose run was still
//! going when the process stopped is forgotten, so the retry runs). Keys are
//! per instance: senders reaching several instances can still run twice, so
//! keep the playbook idempotent too.
//!
//! # Async routes, persistence and retention
//!
//! `mode: async` answers `202 {"task_id", "status": "submitted",
//! "status_url": "/hooks/tasks/<id>"}` once the task is recorded (step 8
//! becomes this); the run goes on in the background, holding its slot.
//! `GET /hooks/tasks/<id>` answers `{task_id, route, status, result? |
//! error?, timed_out?, expires_at?}` (`expires_at`: unix seconds) and is
//! guarded by the global
//! `--token-file` bearer (providers cannot send it, so this is for your own
//! systems); without a token it is answered on a loopback listener only
//! (`403` otherwise). It never shows agent tasks, nor do
//! `/api/agents/tasks/<id>` and the MCP execution helpers show webhook tasks. `timeout` applies to sync routes
//! only; the route `tasks/...` is reserved for polling.
//!
//! What a task keeps, in the memory store or in `--task-db`, is the route's
//! `persist` policy:
//!
//! | `persist` | kept | after a restart, a task that was running |
//! |---|---|---|
//! | `none` (default) | status only: no body, no result, a failure is `playbook_failed` | failed by name ("the request body was not retained") |
//! | `result` | also the scrubbed result; the scrubbed error only with `expose_errors: true` | failed by name |
//! | `input_and_result` (async only) | also the (defanged, validated) body | rerun (at least once, up to 3 starts), if it still passes the route's `input_schema` |
//!
//! A sync route records a task only when `persist` is not `none`: the
//! request id is then the task id, and a `504` carries `task_id` and
//! `status_url`, so the caller can poll for the run that outlived its
//! timeout (`"timed_out": true` in the task). A sync route with the default
//! `persist: none` stores nothing, as before. A finished task is deleted
//! `retention_secs` after it finished (checked every minute, on every
//! finish, and on every read), or earlier when the store's row cap (1024
//! in memory, 10 000 in `--task-db`, shared with agent tasks) pushes the
//! oldest finished rows out. The sender's retry (with an idempotent
//! playbook) covers a task that a restart failed.
//!
//! The request body is not logged; log lines carry the route, status, latency and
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

use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, Path as AxPath, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Map, Value};

use super::google_oidc::{self, GoogleOidcAuth};
use super::limits::{self, Limited, RateLimit};
use super::pubsub::{self, PubsubPush, Wrapper};
use super::store::{Claim, Persist, TaskInput, TaskKind, DEFAULT_RETENTION_SECS};
use super::{
    error, outcome_to_state, run_blocking, schema, text, to_json, AppState, InflightGuard, RunTicket, Task, TaskState,
};
use super::{DEFAULT_SYNC_TIMEOUT_SECS, MAX_BODY_BYTES, MAX_SYNC_TIMEOUT_SECS};
use crate::playbook_runner::{defang_value, PlaybookRunner};

/// Default `max_body_bytes`.
pub const DEFAULT_WEBHOOK_BODY_BYTES: usize = 256 * 1024;
/// A route credential shorter than this is refused (same floor as `--token-file`).
const MIN_SECRET_LEN: usize = 16;
const MAX_ROUTE_LEN: usize = 200;
/// `retention_secs` bounds.
const MIN_RETENTION_SECS: u64 = 60;
const MAX_RETENTION_SECS: u64 = 30 * 86_400;

/// `expose.webhook.mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookMode {
    Sync,
    Async,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebhookAuth {
    /// `Authorization: Bearer <value of the credential alias>`.
    Bearer { credential: String },
    /// An HMAC-SHA256 signature of the raw body (see [`HmacAuth`]).
    Hmac(HmacAuth),
    /// A Google-signed OIDC ID token (see [`google_oidc`]).
    GoogleOidc(GoogleOidcAuth),
    /// No auth (`allow_unauthenticated: true`); loopback listeners only.
    None,
}

/// `auth.kind: hmac`: the sender signs the exact request bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HmacAuth {
    /// Alias of the signing secret.
    pub credential: String,
    /// Alias of the secret being rotated out, also accepted while set.
    pub previous_credential: Option<String>,
    /// Lowercase header holding `sha256=<hex>`, `<hex>`, or `t=<unix>,v1=<hex>[,v1=<hex>]`.
    pub signature_header: String,
    /// Lowercase header holding the unix timestamp, when the signature does
    /// not carry `t=`.
    pub timestamp_header: Option<String>,
    /// Largest accepted distance between the timestamp and now.
    pub tolerance_secs: u64,
    /// Refuse a request without a timestamp (no replay window otherwise).
    pub require_timestamp: bool,
}

/// Default `tolerance_secs`.
pub const DEFAULT_HMAC_TOLERANCE_SECS: u64 = 300;
const MAX_HMAC_TOLERANCE_SECS: u64 = 3600;
/// At most this many `v1=` signatures are tried.
const MAX_SIGNATURES: usize = 4;

impl WebhookAuth {
    /// The credential aliases this auth resolves: the current one first.
    pub fn credentials(&self) -> Vec<&str> {
        match self {
            WebhookAuth::Bearer { credential } => vec![credential],
            WebhookAuth::Hmac(h) => std::iter::once(h.credential.as_str())
                .chain(h.previous_credential.as_deref())
                .collect(),
            WebhookAuth::GoogleOidc(_) | WebhookAuth::None => vec![],
        }
    }
}

/// `expose.webhook.format`: what a request body is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BodyFormat {
    /// A JSON object whose top-level keys become workload keys (default).
    Json,
    /// A Google Cloud Pub/Sub push delivery (see [`pubsub`]).
    PubsubPush(PubsubPush),
}

#[derive(Debug, Clone)]
pub struct WebhookExpose {
    /// The route under `/hooks/`, without leading or trailing `/`.
    pub route: String,
    pub auth: WebhookAuth,
    pub format: BodyFormat,
    pub input_schema: Value,
    pub result_step: Option<String>,
    pub timeout: u64,
    pub max_body_bytes: usize,
    pub expose_errors: bool,
    pub mode: HookMode,
    pub persist: Persist,
    pub retention_secs: u64,
    pub idempotency: Option<Idempotency>,
    pub rate_limit: Option<RateLimit>,
}

/// How long a request body may take to arrive.
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(10);

fn parse_rate_limit(v: &serde_yaml::Value) -> Result<RateLimit, String> {
    keys_of(
        v,
        &[
            "per_minute",
            "burst",
            "per_caller_per_minute",
            "per_caller_burst",
            "max_concurrent",
        ],
        "expose.webhook.rate_limit",
    )?;
    let num = |k: &str, max: u64| -> Result<Option<u64>, String> {
        match v.get(k) {
            None => Ok(None),
            Some(x) => match x.as_u64() {
                Some(n) if (1..=max).contains(&n) => Ok(Some(n)),
                _ => Err(format!("`expose.webhook.rate_limit.{k}` must be 1..={max}")),
            },
        }
    };
    let per_minute = num("per_minute", limits::MAX_PER_MINUTE)?;
    let burst = num("burst", limits::MAX_BURST)?;
    let per_caller_per_minute = num("per_caller_per_minute", limits::MAX_PER_MINUTE)?;
    let per_caller_burst = num("per_caller_burst", limits::MAX_BURST)?;
    let max_concurrent = num("max_concurrent", limits::MAX_ROUTE_CONCURRENCY as u64)?.map(|n| n as usize);
    if burst.is_some() && per_minute.is_none() {
        return Err("`expose.webhook.rate_limit.burst` needs `per_minute`".into());
    }
    if per_caller_burst.is_some() && per_caller_per_minute.is_none() {
        return Err("`expose.webhook.rate_limit.per_caller_burst` needs `per_caller_per_minute`".into());
    }
    if per_minute.is_none() && per_caller_per_minute.is_none() && max_concurrent.is_none() {
        return Err(
            "`expose.webhook.rate_limit` must set `per_minute`, `per_caller_per_minute` or `max_concurrent`".into(),
        );
    }
    let default_burst = |pm: Option<u64>| pm.unwrap_or(1).min(limits::MAX_BURST);
    Ok(RateLimit {
        per_minute,
        burst: burst.unwrap_or_else(|| default_burst(per_minute)),
        per_caller_per_minute,
        per_caller_burst: per_caller_burst.unwrap_or_else(|| default_burst(per_caller_per_minute)),
        max_concurrent,
    })
}

/// `expose.webhook.idempotency`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Idempotency {
    /// The request header carrying the key (lowercased); `None` for a
    /// Pub/Sub route, whose key is the message id.
    pub header: Option<String>,
    pub ttl_secs: u64,
    /// `true`: a repeat gets the first answer; `false` (`reject`): `409`.
    pub replay: bool,
}

/// Longest idempotency key accepted.
const MAX_IDEMPOTENCY_KEY_LEN: usize = 200;

/// Parse `expose.webhook.idempotency`. A Pub/Sub route (`pubsub`) keys on
/// the message id: no `header`, and a repeat is always replayed.
fn parse_idempotency(v: &serde_yaml::Value, pubsub: bool) -> Result<Idempotency, String> {
    keys_of(v, &["header", "ttl_secs", "on_conflict"], "expose.webhook.idempotency")?;
    let header = if pubsub {
        if v.get("header").is_some() {
            return Err(
                "`expose.webhook.idempotency.header` does not apply to format: pubsub_push (the key is the message id)"
                    .into(),
            );
        }
        None
    } else {
        let header = v
            .get("header")
            .and_then(|h| h.as_str())
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| axum::http::HeaderName::from_bytes(h.as_bytes()).is_ok())
            .ok_or("`expose.webhook.idempotency.header` (an HTTP header name) is required")?;
        if ["authorization", "proxy-authorization", "cookie"].contains(&header.as_str()) {
            return Err(format!(
                "`expose.webhook.idempotency.header` cannot be `{header}`: a credential is not an event id"
            ));
        }
        Some(header)
    };
    let ttl_secs = match v.get("ttl_secs") {
        None => DEFAULT_RETENTION_SECS,
        Some(t) => match t.as_u64() {
            Some(n) if (MIN_RETENTION_SECS..=MAX_RETENTION_SECS).contains(&n) => n,
            _ => {
                return Err(format!(
                    "`expose.webhook.idempotency.ttl_secs` must be whole seconds, {MIN_RETENTION_SECS}..={MAX_RETENTION_SECS}"
                ))
            }
        },
    };
    let replay = match v.get("on_conflict").map(|c| c.as_str()) {
        None | Some(Some("replay")) => true,
        Some(Some("reject")) => false,
        _ => return Err("`expose.webhook.idempotency.on_conflict` must be replay or reject".into()),
    };
    if pubsub && !replay {
        return Err("`expose.webhook.idempotency.on_conflict: reject` does not apply to format: pubsub_push (a 409 is a nack: the message would be redelivered until it is dead-lettered)".into());
    }
    Ok(Idempotency {
        header,
        ttl_secs,
        replay,
    })
}

impl WebhookExpose {
    /// Whether a request to this route becomes a recorded task.
    pub fn records_tasks(&self) -> bool {
        self.mode == HookMode::Async || self.persist != Persist::None
    }

    pub fn auth_kind(&self) -> &'static str {
        match self.auth {
            WebhookAuth::Bearer { .. } => "bearer",
            WebhookAuth::Hmac(_) => "hmac",
            WebhookAuth::GoogleOidc(_) => "google_oidc",
            WebhookAuth::None => "none",
        }
    }

    pub fn is_pubsub(&self) -> bool {
        matches!(self.format, BodyFormat::PubsubPush(_))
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

fn parse_hmac(auth: &serde_yaml::Value) -> Result<HmacAuth, String> {
    if auth.get("allow_unauthenticated").is_some() {
        return Err("`expose.webhook.auth.allow_unauthenticated` applies to kind: none only".into());
    }
    let alias = |k: &str| -> Result<Option<String>, String> {
        match auth.get(k) {
            None => Ok(None),
            Some(v) => {
                let a = v
                    .as_str()
                    .ok_or_else(|| format!("`expose.webhook.auth.{k}` must be a credential alias"))?;
                noetl_executor::local_credentials::validate_alias(a).map_err(|e| e.to_string())?;
                Ok(Some(a.to_string()))
            }
        }
    };
    let credential = alias("credential")?
        .ok_or("`expose.webhook.auth.credential` (a credential alias) is required for kind: hmac")?;
    let previous_credential = alias("previous_credential")?;
    if previous_credential.as_deref() == Some(credential.as_str()) {
        return Err("`expose.webhook.auth.previous_credential` must differ from `credential`".into());
    }
    let header = |k: &str| -> Result<Option<String>, String> {
        match auth.get(k) {
            None => Ok(None),
            Some(v) => {
                let h = v
                    .as_str()
                    .map(|h| h.trim().to_ascii_lowercase())
                    .filter(|h| axum::http::HeaderName::from_bytes(h.as_bytes()).is_ok())
                    .ok_or_else(|| format!("`expose.webhook.auth.{k}` must be an HTTP header name"))?;
                Ok(Some(h))
            }
        }
    };
    let signature_header = header("signature_header")?.unwrap_or_else(|| "x-signature".to_string());
    let timestamp_header = header("timestamp_header")?;
    let tolerance_secs = match auth.get("tolerance_secs") {
        None => DEFAULT_HMAC_TOLERANCE_SECS,
        Some(v) => match v.as_u64() {
            Some(n) if (1..=MAX_HMAC_TOLERANCE_SECS).contains(&n) => n,
            _ => {
                return Err(format!(
                    "`expose.webhook.auth.tolerance_secs` must be whole seconds, 1..={MAX_HMAC_TOLERANCE_SECS}"
                ))
            }
        },
    };
    let require_timestamp = match auth.get("require_timestamp") {
        None => true,
        Some(v) => v
            .as_bool()
            .ok_or("`expose.webhook.auth.require_timestamp` must be true or false")?,
    };
    Ok(HmacAuth {
        credential,
        previous_credential,
        signature_header,
        timestamp_header,
        tolerance_secs,
        require_timestamp,
    })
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
            "persist",
            "retention_secs",
            "idempotency",
            "rate_limit",
            "format",
            "pubsub",
        ],
        "expose.webhook",
    )?;
    let format = match text(w.get("format")).as_deref() {
        None | Some("json") => {
            if w.get("pubsub").is_some() {
                return Err("`expose.webhook.pubsub` applies to format: pubsub_push only".into());
            }
            BodyFormat::Json
        }
        Some("pubsub_push") => BodyFormat::PubsubPush(pubsub::parse(w.get("pubsub"))?),
        Some(other) => {
            return Err(format!(
                "`expose.webhook.format` must be json or pubsub_push, got `{other}`"
            ))
        }
    };
    let is_pubsub = matches!(format, BodyFormat::PubsubPush(_));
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
    if route == "tasks" || route.starts_with("tasks/") {
        return Err(format!(
            "webhook route `{route}`: `tasks` is reserved (GET /hooks/tasks/<id> polls webhook tasks)"
        ));
    }
    let mode = match text(w.get("mode")).as_deref() {
        None | Some("sync") => HookMode::Sync,
        Some("async") => HookMode::Async,
        Some(other) => return Err(format!("`expose.webhook.mode` must be sync or async, got `{other}`")),
    };
    if is_pubsub && mode == HookMode::Async {
        return Err("`expose.webhook.format: pubsub_push` needs mode: sync (a 202 acks the message before the run, so a failed run would not be redelivered)".into());
    }
    if mode == HookMode::Async && w.get("timeout").is_some() {
        return Err("`expose.webhook.timeout` applies to mode: sync only (an async task runs to its end)".into());
    }
    let persist = match w.get("persist") {
        None => Persist::None,
        Some(v) => v
            .as_str()
            .and_then(Persist::parse)
            .ok_or("`expose.webhook.persist` must be none, result or input_and_result")?,
    };
    let retention_secs = match w.get("retention_secs") {
        None => DEFAULT_RETENTION_SECS,
        Some(v) => match v.as_u64() {
            Some(n) if (MIN_RETENTION_SECS..=MAX_RETENTION_SECS).contains(&n) => n,
            _ => {
                return Err(format!(
                    "`expose.webhook.retention_secs` must be whole seconds, {MIN_RETENTION_SECS}..={MAX_RETENTION_SECS}"
                ))
            }
        },
    };
    if mode == HookMode::Sync && persist == Persist::InputAndResult {
        return Err(
            "`expose.webhook.persist: input_and_result` needs mode: async (a sync task is never rerun, so its body would be kept for nothing); use persist: result"
                .into(),
        );
    }
    let auth = w.get("auth").ok_or(
        "`expose.webhook.auth` is required: `{kind: bearer, credential: <alias>}`, `{kind: hmac, credential: <alias>, ...}` (or `{kind: none, allow_unauthenticated: true}` for local testing)",
    )?;
    keys_of(
        auth,
        &[
            "kind",
            "credential",
            "allow_unauthenticated",
            "previous_credential",
            "signature_header",
            "timestamp_header",
            "tolerance_secs",
            "require_timestamp",
            "audience",
            "service_accounts",
        ],
        "expose.webhook.auth",
    )?;
    let kind = text(auth.get("kind"));
    if kind.as_deref() != Some("google_oidc") {
        for k in ["audience", "service_accounts"] {
            if auth.get(k).is_some() {
                return Err(format!("`expose.webhook.auth.{k}` applies to kind: google_oidc only"));
            }
        }
    }
    if kind.as_deref() != Some("hmac") {
        for k in [
            "previous_credential",
            "signature_header",
            "timestamp_header",
            "tolerance_secs",
            "require_timestamp",
        ] {
            if auth.get(k).is_some() {
                return Err(format!("`expose.webhook.auth.{k}` applies to kind: hmac only"));
            }
        }
    }
    let auth = match kind.as_deref() {
        Some("hmac") => WebhookAuth::Hmac(parse_hmac(auth)?),
        Some("google_oidc") => {
            for k in ["credential", "allow_unauthenticated"] {
                if auth.get(k).is_some() {
                    return Err(format!(
                        "`expose.webhook.auth.{k}` does not apply to kind: google_oidc (the token is checked against Google's keys and `service_accounts`)"
                    ));
                }
            }
            WebhookAuth::GoogleOidc(google_oidc::parse(auth)?)
        }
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
                "`expose.webhook.auth.kind` must be bearer, hmac, google_oidc or none, got `{other}`"
            ))
        }
        None => return Err("`expose.webhook.auth.kind` is required (bearer, hmac, google_oidc or none)".into()),
    };
    let input_schema = w
        .get("input_schema")
        .map(to_json)
        .filter(Value::is_object)
        .ok_or("`expose.webhook.input_schema` (a mapping) is required and is written by hand")?;
    schema::check_schema(&input_schema).map_err(|e| format!("`expose.webhook.input_schema`: {e}"))?;
    // A Pub/Sub route's schema checks the message data (any type), which
    // lands under `workload.message.data` and so cannot override other keys.
    if !is_pubsub && input_schema.get("type").is_some_and(|t| t.as_str() != Some("object")) {
        return Err("`expose.webhook.input_schema.type` must be object (the body is a JSON object)".into());
    }
    if !is_pubsub
        && !matches!(
            input_schema.get("additionalProperties"),
            None | Some(Value::Bool(false))
        )
    {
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
        format,
        input_schema,
        result_step: text(w.get("result_step")),
        timeout,
        max_body_bytes,
        expose_errors,
        mode,
        persist,
        retention_secs,
        idempotency: match w
            .get("idempotency")
            .map(|i| parse_idempotency(i, is_pubsub))
            .transpose()?
            // A Pub/Sub route dedupes on the message id by default.
            .or_else(|| {
                is_pubsub.then_some(Idempotency {
                    header: None,
                    ttl_secs: DEFAULT_RETENTION_SECS,
                    replay: true,
                })
            }) {
            Some(i) if mode == HookMode::Sync && i.ttl_secs < timeout => {
                return Err(format!(
                    "`expose.webhook.idempotency.ttl_secs` ({}) must be at least the route's timeout ({timeout}), or a key could expire while its run is going",
                    i.ttl_secs
                ))
            }
            other => other,
        },
        rate_limit: w.get("rate_limit").map(parse_rate_limit).transpose()?,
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

/// What a resolved route credential is kept as: the SHA-256 of the secret
/// (bearer checks) and an HMAC-SHA256 state keyed with it (signature checks).
/// Neither holds the secret text.
pub(super) struct RouteKey {
    digest: [u8; 32],
    mac: hmac::Hmac<sha2::Sha256>,
}

impl RouteKey {
    /// The SHA-256 of the secret (tests).
    #[cfg(test)]
    pub(super) fn fingerprint(&self) -> [u8; 32] {
        self.digest
    }

    fn new(secret: &[u8]) -> Self {
        use hmac::Mac;
        RouteKey {
            digest: digest(secret),
            mac: hmac::Hmac::<sha2::Sha256>::new_from_slice(secret).expect("HMAC takes a key of any length"),
        }
    }
}

/// Route credentials by alias, kept as [`RouteKey`]s. Each alias's current
/// secret is also registered with the secret scrubber (under a pinned guard
/// of its own, replaced at every refresh), so a run that prints it (through
/// the same alias, say) is scrubbed.
///
/// Resolution is single-flight per alias and runs as a detached task, so a
/// slow Secret Manager fetch never holds a lock, a dropped request does not
/// cancel it (or start a second one), and one broken alias cannot stall the
/// routes of another. A stale but valid digest keeps answering while its
/// refresh runs (for at most [`SECRET_GRACE`] past its TTL); a request with no usable digest waits at most
/// [`SECRET_WAIT`].
#[derive(Default)]
pub struct SecretCache {
    map: std::sync::Mutex<std::collections::HashMap<String, SecretEntry>>,
}

/// One alias: its last resolution (when, and the digest, `None` when it
/// failed), whether a refresh is running, and a channel that ticks each time
/// one finishes.
struct SecretEntry {
    resolved: Option<(Instant, Option<Arc<RouteKey>>)>,
    /// Owns the scrubber registration of the current secret.
    scrub: Option<noetl_executor::secret_scrubber::RunGuard>,
    refreshing: bool,
    done: tokio::sync::watch::Sender<u64>,
}

impl SecretCache {
    pub(super) async fn key(self: &Arc<Self>, alias: &str, route: &str) -> Option<Arc<RouteKey>> {
        let mut rx = {
            let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
            let entry = map.entry(alias.to_string()).or_insert_with(|| SecretEntry {
                resolved: None,
                scrub: None,
                refreshing: false,
                done: tokio::sync::watch::channel(0).0,
            });
            match &entry.resolved {
                Some((at, Some(d))) if at.elapsed() < SECRET_TTL + SECRET_GRACE => {
                    let d = d.clone();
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
        let map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        map.get(alias)
            .and_then(|e| e.resolved.as_ref())
            .and_then(|(_, d)| d.clone())
    }

    /// Store a resolution as if it happened at `at` (tests).
    #[cfg(test)]
    pub(super) fn seed(&self, alias: &str, at: Instant, secret: Option<&str>) {
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(
            alias.to_string(),
            SecretEntry {
                resolved: Some((at, secret.map(|s| Arc::new(RouteKey::new(s.as_bytes()))))),
                scrub: None,
                refreshing: false,
                done: tokio::sync::watch::channel(0).0,
            },
        );
    }

    /// The last key of `alias` that resolved, whatever its age, without
    /// waiting (a refresh starts in the background when it is older than
    /// [`SECRET_TTL`]); `None` when it never resolved or its last refresh
    /// failed. For the previous
    /// secret of a rotation, so a bad signature cannot make a request wait.
    pub(super) fn key_cached(self: &Arc<Self>, alias: &str, route: &str) -> Option<Arc<RouteKey>> {
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(alias.to_string()).or_insert_with(|| SecretEntry {
            resolved: None,
            scrub: None,
            refreshing: false,
            done: tokio::sync::watch::channel(0).0,
        });
        match &entry.resolved {
            // Any age: the previous secret is old by design, and a sender
            // retrying hours later must still get in. A refresh starts, and
            // its result (a new value, or a failure that stops accepting it)
            // applies from the next request.
            Some((at, Some(d))) => {
                let d = d.clone();
                if at.elapsed() >= SECRET_TTL {
                    self.refresh(entry, alias, route);
                }
                Some(d)
            }
            Some((at, None)) if at.elapsed() < SECRET_RETRY => None,
            _ => {
                self.refresh(entry, alias, route);
                None
            }
        }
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
            let mut scrub = None;
            let d = match resolved {
                Ok(Ok(secret)) => {
                    let secret = zeroize::Zeroizing::new(secret);
                    scrub = scrub_guard(&secret, &route);
                    Some(Arc::new(RouteKey::new(secret.as_bytes())))
                }
                Ok(Err(e)) => {
                    let detail = noetl_executor::secret_scrubber::scrub_error_text(&e);
                    tracing::error!(route = ?route, error = %detail, "webhook credential does not resolve");
                    None
                }
                Err(_) => None,
            };
            let mut map = cache.map.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = map.get_mut(&alias) {
                entry.resolved = Some((Instant::now(), d));
                // The old secret's registration goes with its guard.
                entry.scrub = scrub;
                entry.refreshing = false;
                entry.done.send_modify(|n| *n = n.wrapping_add(1));
            }
        });
    }
}

/// Register `secret` with the scrubber under a pinned guard of its own. A
/// registration the scrubber cannot hold (it is full) would poison every
/// scrub while the guard lives, so then the guard is dropped at once (which
/// heals it) and the secret is left unregistered, with a warning.
fn scrub_guard(secret: &str, route: &str) -> Option<noetl_executor::secret_scrubber::RunGuard> {
    use noetl_executor::secret_scrubber as scrubber;
    let guard = scrubber::begin_pinned();
    noetl_executor::local_credentials::register_credential_value_for(&guard, secret);
    if guard.is_poisoned() {
        drop(guard);
        tracing::warn!(route = ?route, "webhook credential not registered with the secret scrubber (over its capacity)");
        return None;
    }
    Some(guard)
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

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// What a signed request claims: its timestamp (signed as `<t>.<body>`) and
/// up to [`MAX_SIGNATURES`] HMAC-SHA256 signatures.
#[derive(Debug)]
pub(super) struct Signed {
    timestamp: Option<String>,
    signatures: Vec<[u8; 32]>,
}

impl Signed {
    /// Whether any signature is the HMAC of this request under `key`
    /// (constant-time comparison).
    pub(super) fn verify(&self, key: &RouteKey, body: &[u8]) -> bool {
        use hmac::Mac;
        let mut mac = key.mac.clone();
        if let Some(t) = &self.timestamp {
            mac.update(t.as_bytes());
            mac.update(b".");
        }
        mac.update(body);
        let mut ok = false;
        for sig in &self.signatures {
            ok |= mac.clone().verify_slice(sig).is_ok();
        }
        ok
    }
}

fn hex32(s: &str) -> Option<[u8; 32]> {
    let b = s.trim().as_bytes();
    if b.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, pair) in b.chunks(2).enumerate() {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out[i] = (hi * 16 + lo) as u8;
    }
    Some(out)
}

/// Read the signature (and timestamp) headers and check the replay window.
/// `Err` carries a reason code for the debug log, never header values.
pub(super) fn signed_request(h: &HmacAuth, headers: &HeaderMap, now: u64) -> Result<Signed, &'static str> {
    let raw = headers
        .get(h.signature_header.as_str())
        .and_then(|v| v.to_str().ok())
        .ok_or("no_signature")?;
    let mut timestamp = None;
    let mut sigs = Vec::new();
    let parts: Vec<&str> = raw.split(',').map(str::trim).collect();
    if parts.iter().any(|p| p.starts_with("t=") || p.starts_with("v1=")) {
        for p in parts {
            match p.split_once('=') {
                Some(("t", t)) => {
                    if timestamp.replace(t.to_string()).is_some() {
                        return Err("bad_signature");
                    }
                }
                Some(("v1", sig)) => sigs.push(sig),
                _ => {} // other schemes (v0=, ...) are ignored
            }
        }
    } else {
        let v = raw.trim();
        let v = match v.get(..7) {
            Some(p) if p.eq_ignore_ascii_case("sha256=") => &v[7..],
            _ => v,
        };
        sigs.push(v);
    }
    if sigs.is_empty() || sigs.len() > MAX_SIGNATURES {
        return Err("bad_signature");
    }
    let signatures = sigs
        .into_iter()
        .map(hex32)
        .collect::<Option<Vec<_>>>()
        .ok_or("bad_signature")?;
    if timestamp.is_none() {
        if let Some(th) = &h.timestamp_header {
            timestamp = headers
                .get(th.as_str())
                .and_then(|v| v.to_str().ok())
                .map(|t| t.trim().to_string());
        }
    }
    match &timestamp {
        None if h.require_timestamp => return Err("no_timestamp"),
        None => {}
        Some(t) => {
            if t.is_empty() || t.len() > 12 || !t.bytes().all(|b| b.is_ascii_digit()) {
                return Err("bad_timestamp");
            }
            let ts: u64 = t.parse().map_err(|_| "bad_timestamp")?;
            if ts.abs_diff(now) > h.tolerance_secs {
                return Err(if ts < now {
                    "stale_timestamp"
                } else {
                    "future_timestamp"
                });
            }
        }
    }
    Ok(Signed { timestamp, signatures })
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

/// `401` for a signature failure: no `WWW-Authenticate` (there is no
/// standard scheme for it, and naming one would only mislead).
fn bad_signature() -> Response {
    (StatusCode::UNAUTHORIZED, Json(json!({"error": "unauthorized"}))).into_response()
}

/// Which webhook routes this server may serve.
#[derive(Debug, Clone, Copy)]
pub struct Exposure {
    pub loopback: bool,
    pub allow_unauthenticated: bool,
    /// A global `--token-file` bearer is set (task polling off loopback).
    pub has_token: bool,
    /// `--public-url` is set (the default `google_oidc` audience).
    pub has_public_url: bool,
}

impl Exposure {
    pub fn of(cfg: &super::ServeConfig) -> Self {
        Exposure {
            loopback: cfg.listen.ip().is_loopback(),
            allow_unauthenticated: cfg.allow_unauthenticated_webhooks,
            has_token: cfg.token.is_some(),
            has_public_url: cfg.public_url.is_some(),
        }
    }

    /// An authenticated route always; `kind: none` only with the flag on a
    /// loopback listener; `google_oidc` without an `audience` only with
    /// `--public-url`.
    pub fn allows(&self, hook: &WebhookExpose) -> bool {
        self.refusal(hook).is_none()
    }

    /// Why a route is not served, if it is not.
    pub fn refusal(&self, hook: &WebhookExpose) -> Option<&'static str> {
        match &hook.auth {
            WebhookAuth::None if !(self.loopback && self.allow_unauthenticated) => {
                Some("auth kind none is only served with --allow-unauthenticated-webhooks on a loopback listener")
            }
            WebhookAuth::GoogleOidc(g) if g.audience.is_none() && !self.has_public_url => {
                Some("auth kind google_oidc needs `audience`, or --public-url to default it to the route's URL")
            }
            _ => None,
        }
    }
}

pub(super) async fn hook(
    State(state): State<AppState>,
    AxPath(route): AxPath<String>,
    peer: Option<ConnectInfo<std::net::SocketAddr>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let started = Instant::now();
    let route = route.trim_matches('/').to_string();
    let response = handle(&state, &route, peer.map(|c| c.0.ip()), &headers, body).await;
    tracing::info!(
        route = ?route,
        status = response.status().as_u16(),
        latency_ms = started.elapsed().as_millis() as u64,
        "webhook"
    );
    response
}

/// A `429` for a limited request.
fn limited(route: &str, l: Limited) -> Response {
    tracing::debug!(route = ?route, limit = ?l, "webhook request limited");
    let (retry, body) = match l {
        Limited::Rate(secs) => (secs, json!({"error": "rate_limited"})),
        Limited::Busy => (1, json!({"error": "route_busy"})),
    };
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::RETRY_AFTER, retry.to_string())],
        Json(body),
    )
        .into_response()
}

/// Read the body (at most `MAX_BODY_BYTES`, within `BODY_READ_TIMEOUT`).
async fn read_body(body: Body) -> Result<Bytes, Response> {
    match tokio::time::timeout(BODY_READ_TIMEOUT, axum::body::to_bytes(body, MAX_BODY_BYTES)).await {
        Err(_) => Err(error(StatusCode::REQUEST_TIMEOUT, "the body took too long to arrive")),
        Ok(Err(e)) if e.to_string().contains("length limit") => Err(error(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("the body is larger than {MAX_BODY_BYTES} bytes"),
        )),
        Ok(Err(_)) => Err(error(StatusCode::BAD_REQUEST, "could not read the body")),
        Ok(Ok(b)) => Ok(b),
    }
}

async fn handle(
    state: &AppState,
    route: &str,
    peer: Option<std::net::IpAddr>,
    headers: &HeaderMap,
    body: Body,
) -> Response {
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
    let rate = hook.rate_limit.as_ref();
    if let Some(rl) = rate {
        let caller = limits::caller_ip(peer, headers, state.cfg.trust_proxy);
        if let Err(l) = state.limits.check_caller(route, rl, caller, state.limits.now_ms()) {
            return limited(route, l);
        }
    }
    let body = match read_body(body).await {
        Ok(b) => b,
        Err(answer) => return answer,
    };
    match &hook.auth {
        WebhookAuth::Bearer { credential } => {
            let Some(want) = state.hook_secrets.key(credential, route).await else {
                return error(StatusCode::SERVICE_UNAVAILABLE, "webhook unavailable");
            };
            if !bearer_matches(headers, &want.digest) {
                tracing::debug!(route = ?route, "webhook auth failed");
                return unauthorized();
            }
        }
        WebhookAuth::Hmac(h) => {
            let Some(current) = state.hook_secrets.key(&h.credential, route).await else {
                return error(StatusCode::SERVICE_UNAVAILABLE, "webhook unavailable");
            };
            let signed = match signed_request(h, headers, unix_now()) {
                Ok(s) => s,
                Err(reason) => {
                    tracing::debug!(route = ?route, reason, "webhook auth failed");
                    return bad_signature();
                }
            };
            // The previous secret is consulted only when the current one does
            // not match, so a broken previous alias never slows other requests.
            let mut ok = signed.verify(&current, &body);
            if !ok {
                if let Some(prev) = &h.previous_credential {
                    if let Some(prev) = state.hook_secrets.key_cached(prev, route) {
                        ok = signed.verify(&prev, &body);
                    }
                }
            }
            if !ok {
                tracing::debug!(route = ?route, reason = "mismatch", "webhook auth failed");
                return bad_signature();
            }
        }
        WebhookAuth::GoogleOidc(g) => {
            let Some(audience) = google_oidc::audience(g, state.cfg.public_url.as_deref(), &hook.route) else {
                // `Exposure::allows` refused such a route above.
                return error(StatusCode::NOT_FOUND, "no such webhook");
            };
            match google_oidc::authenticate(&state.google_keys, headers, g, &audience).await {
                Ok(_) => {}
                Err(google_oidc::Refused::Unauthorized(reason)) => {
                    tracing::debug!(route = ?route, reason, "webhook auth failed");
                    return unauthorized();
                }
                Err(google_oidc::Refused::Unavailable) => {
                    return error(StatusCode::SERVICE_UNAVAILABLE, "webhook unavailable");
                }
            }
        }
        WebhookAuth::None => {}
    }
    if let Some(rl) = rate {
        if let Err(l) = state.limits.check_route(route, rl, state.limits.now_ms()) {
            return limited(route, l);
        }
    }
    // An unwrapped Pub/Sub push carries the raw message data, of any type.
    let unwrapped = matches!(&hook.format, BodyFormat::PubsubPush(p) if p.wrapper == Wrapper::None);
    if !unwrapped && !is_json(headers) {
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
    let (workload, key, body_sha256) = match &hook.format {
        BodyFormat::Json => match json_workload(hook, headers, body) {
            Ok(w) => w,
            Err(answer) => return answer,
        },
        BodyFormat::PubsubPush(p) => match pubsub_workload(hook, p, headers, body) {
            Ok(w) => w,
            Err(answer) => return answer,
        },
    };
    // Auth may have waited on a credential: re-check before starting a run.
    if state.is_draining() {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "shutting down; retry on another instance",
        );
    }
    let request_id = super::new_id();
    // A repeated idempotency key is answered here, before any run slot: a
    // retry while the first delivery runs gets `409 in_progress`. A key
    // claimed by a request that then finds no slot is released (dropped).
    let delivery = match claim(state, route, hook, key.as_deref(), body_sha256.as_deref(), &request_id) {
        Ok(d) => d,
        Err(answer) => return answer,
    };
    let route_slot = match rate.map(|rl| state.limits.route_slot(route, rl)).transpose() {
        Ok(s) => s.flatten(),
        Err(l) => return limited(route, l),
    };
    let Ok(permit) = state.slots.clone().try_acquire_owned() else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "all run slots are busy; retry later");
    };
    if hook.records_tasks() {
        return start_task(
            state,
            route,
            p.file.clone(),
            hook,
            workload,
            (permit, route_slot),
            request_id,
            delivery,
        )
        .await;
    }
    let work = run_webhook(
        p.file.clone(),
        workload,
        state.cfg.verbose,
        hook.result_step.clone(),
        RunTicket::for_request(state, permit).with_route_slot(route_slot),
    );
    // The key is settled by the run itself (also after a 504 or a client
    // hang-up); shutdown waits for that.
    let tracked = delivery.map(|d| (d, state.inflight.enter()));
    let mut run = tokio::spawn(async move {
        let done = work.await;
        if let Some((d, _guard)) = tracked {
            d.settle(&done);
        }
        done
    });
    match tokio::time::timeout(Duration::from_secs(hook.timeout), &mut run).await {
        Err(_) => {
            tracing::warn!(route = ?route, request_id = %request_id, timeout_secs = hook.timeout, "webhook run timed out");
            (
                StatusCode::GATEWAY_TIMEOUT,
                Json(json!({"error": "timed_out", "request_id": request_id})),
            )
                .into_response()
        }
        Ok(done) => {
            let done = done.unwrap_or_else(|e| {
                tracing::error!(route = ?route, request_id = %request_id, error = %e, "webhook run task failed");
                TaskState::Failed("the run ended without a result".into())
            });
            respond(route, &request_id, hook, done)
        }
    }
}

/// A workload and its idempotency key and body digest.
type Prepared = (Map<String, Value>, Option<String>, Option<String>);

/// `format: json`: the body's top-level keys, defanged and checked against
/// the schema; the key from the route's idempotency header.
fn json_workload(hook: &WebhookExpose, headers: &HeaderMap, body: Bytes) -> Result<Prepared, Response> {
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return Err(error(StatusCode::BAD_REQUEST, "the body is not valid JSON")),
    };
    // Digest of the exact bytes, for idempotency (a retry resends them).
    let body_sha256 = hook.idempotency.as_ref().map(|_| hex_sha256(&body));
    drop(body);
    // Defang first: the schema checks what the playbook will get.
    let Value::Object(workload) = defang_value(&parsed) else {
        return Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "the body must be a JSON object",
        ));
    };
    drop(parsed);
    let workload = Value::Object(workload);
    if let Err(errors) = schema::validate(&hook.input_schema, &workload) {
        return Err(schema_refused(errors));
    }
    let Value::Object(workload) = workload else {
        unreachable!("checked above");
    };
    let key = idempotency_key(hook, headers)?.map(str::to_string);
    Ok((workload, key, body_sha256))
}

/// `format: pubsub_push`: the decoded message (`400` when the delivery is
/// malformed), defanged, its data checked against the schema; the key is
/// the message id.
fn pubsub_workload(
    hook: &WebhookExpose,
    p: &PubsubPush,
    headers: &HeaderMap,
    body: Bytes,
) -> Result<Prepared, Response> {
    let mut delivery = match p.wrapper {
        Wrapper::Envelope => pubsub::from_envelope(&body),
        Wrapper::None => pubsub::from_unwrapped(&body, headers, p),
    }
    .map_err(|reason| error(StatusCode::BAD_REQUEST, reason))?;
    drop(body);
    let key = delivery.key();
    let body_sha256 = hook
        .idempotency
        .as_ref()
        .filter(|_| key.is_some())
        .map(|_| hex_sha256(delivery.digest_input()));
    let data = std::mem::take(&mut delivery.data);
    let Value::Object(workload) = defang_value(&Value::Object(delivery.into_workload(data))) else {
        unreachable!("an object defangs to an object");
    };
    let data = workload
        .get("message")
        .and_then(|m| m.get("data"))
        .unwrap_or(&Value::Null);
    if let Err(errors) = schema::validate(&hook.input_schema, data) {
        return Err(schema_refused(errors));
    }
    Ok((workload, key, body_sha256))
}

fn schema_refused(errors: Vec<String>) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({"error": "the body does not match the input schema", "details": errors})),
    )
        .into_response()
}

fn hex_sha256(b: &[u8]) -> String {
    digest(b).iter().map(|x| format!("{x:02x}")).collect()
}

/// An idempotency key this request claimed (it runs as `task_id`). It is
/// moved into the spawned run and settled there, so a sender that hangs up
/// mid-run does not leave it pending; dropped unsettled (the request ended
/// before its run started, or the run panicked) it is released.
struct DeliveryKey {
    state: AppState,
    route: String,
    key_sha256: String,
    task_id: String,
    persist: Persist,
    /// Set when the route records tasks: a stored answer then lives no
    /// longer than the task row it names.
    retention_secs: Option<u64>,
    settled: bool,
}

impl DeliveryKey {
    /// Remember a finished sync run's answer, or release the key when the
    /// run failed (so the sender's retry runs again). The answer body is
    /// kept only when the route's `persist` keeps results.
    fn settle(mut self, done: &TaskState) {
        if let TaskState::Completed(v) = done {
            let keep = (self.persist != Persist::None).then_some(v);
            self.complete(200, keep);
        }
    }

    /// An async task was recorded: a repeat gets this same `202`.
    fn accepted(mut self, answer: &Value) {
        self.complete(202, Some(answer));
    }

    fn complete(&mut self, status: u16, response: Option<&Value>) {
        let until = self
            .retention_secs
            .map(|s| super::store::now().saturating_add(s.saturating_mul(1000) as i64));
        match self
            .state
            .tasks
            .complete_delivery(&self.route, &self.key_sha256, &self.task_id, status, response, until)
        {
            Ok(()) => self.settled = true,
            Err(e) => tracing::error!(task_id = %self.task_id, error = %e, "idempotency key update failed"),
        }
    }
}

impl Drop for DeliveryKey {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        if let Err(e) = self
            .state
            .tasks
            .release_delivery(&self.route, &self.key_sha256, &self.task_id)
        {
            tracing::error!(task_id = %self.task_id, error = %e, "idempotency key update failed");
        }
    }
}

/// The request's idempotency key, checked before a run slot is taken:
/// `Ok(None)` when the route has no `idempotency` or the request no key
/// header, `Err(400)` for a malformed key.
fn idempotency_key<'h>(hook: &WebhookExpose, headers: &'h HeaderMap) -> Result<Option<&'h str>, Response> {
    let Some(header) = hook.idempotency.as_ref().and_then(|i| i.header.as_deref()) else {
        return Ok(None);
    };
    let Some(raw) = headers.get(header) else {
        return Ok(None);
    };
    raw.to_str()
        .ok()
        .filter(|k| !k.is_empty() && k.len() <= MAX_IDEMPOTENCY_KEY_LEN && k.bytes().all(|b| b.is_ascii_graphic()))
        .map(Some)
        .ok_or_else(|| {
            error(
                StatusCode::BAD_REQUEST,
                format!("the idempotency key must be 1..={MAX_IDEMPOTENCY_KEY_LEN} visible ASCII characters"),
            )
        })
}

/// Claim the request's idempotency key: `Ok(None)` without one (the route
/// has no `idempotency`, or the request no key header), `Ok(Some)` for a
/// first delivery, `Err(answer)` for a repeat (replayed, `409`, or `422`
/// for the same key with another body).
fn claim(
    state: &AppState,
    route: &str,
    hook: &WebhookExpose,
    key: Option<&str>,
    body_sha256: Option<&str>,
    task_id: &str,
) -> Result<Option<DeliveryKey>, Response> {
    let (Some(idem), Some(key), Some(body_sha256)) = (&hook.idempotency, key, body_sha256) else {
        return Ok(None);
    };
    let key_sha256 = hex_sha256(key.as_bytes());
    let claimed = state
        .tasks
        .claim_delivery(
            route,
            &key_sha256,
            body_sha256,
            task_id,
            // Pending for the full ttl; a stored answer is capped at the
            // route's retention when it is settled.
            idem.ttl_secs,
            super::store::now(),
        )
        .map_err(|e| {
            tracing::error!(route = ?route, error = %e, "idempotency key claim failed");
            error(StatusCode::INTERNAL_SERVER_ERROR, "could not check the idempotency key")
        })?;
    let d = match claimed {
        Claim::New => {
            return Ok(Some(DeliveryKey {
                state: state.clone(),
                route: route.to_string(),
                key_sha256,
                task_id: task_id.to_string(),
                persist: hook.persist,
                retention_secs: hook.records_tasks().then_some(hook.retention_secs),
                settled: false,
            }))
        }
        Claim::Existing(d) => d,
    };
    tracing::info!(route = ?route, task_id = %d.task_id, "repeated idempotency key");
    if d.body_sha256 != body_sha256 {
        return Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "this idempotency key was used with a different body",
        ));
    }
    if !idem.replay {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({"error": "duplicate", "task_id": d.task_id})),
        )
            .into_response());
    }
    let Some((status, body)) = d.outcome else {
        return Err((
            StatusCode::CONFLICT,
            [(header::RETRY_AFTER, "1")],
            Json(json!({"error": "in_progress", "task_id": d.task_id})),
        )
            .into_response());
    };
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
    let body = body.unwrap_or_else(|| json!({"status": "completed", "request_id": d.task_id}));
    Err((status, [("idempotent-replayed", "true")], Json(body)).into_response())
}

/// The sync answer for a finished run.
fn respond(route: &str, request_id: &str, hook: &WebhookExpose, done: TaskState) -> Response {
    match done {
        // Pub/Sub ignores the body: `204` acks the message.
        TaskState::Completed(_) if hook.is_pubsub() => StatusCode::NO_CONTENT.into_response(),
        TaskState::Completed(v) => Json(v).into_response(),
        TaskState::Failed(e) => {
            // The error can quote request values (a tool's error text): debug only.
            tracing::warn!(route = ?route, request_id = %request_id, "webhook run failed");
            tracing::debug!(route = ?route, request_id = %request_id, error = %e, "webhook run failed");
            let mut body = json!({"error": "playbook_failed", "request_id": request_id});
            if hook.expose_errors {
                body["detail"] = json!(e);
            }
            (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
        }
        TaskState::Working => error(StatusCode::INTERNAL_SERVER_ERROR, "unexpected run state"),
    }
}

/// What a recorded webhook run needs besides its workload.
struct HookRun {
    route: String,
    file: std::path::PathBuf,
    result_step: Option<String>,
    persist: Persist,
    retention_secs: u64,
    expose_errors: bool,
}

impl HookRun {
    fn of(route: &str, file: std::path::PathBuf, hook: &WebhookExpose) -> Self {
        HookRun {
            route: route.to_string(),
            file,
            result_step: hook.result_step.clone(),
            persist: hook.persist,
            retention_secs: hook.retention_secs,
            expose_errors: hook.expose_errors,
        }
    }
}

/// What the store keeps of a finished run, under the route's policy: with
/// `none` no result and no error text; the error text only with
/// `expose_errors` (it can quote request values).
fn kept(done: &TaskState, persist: Persist, expose_errors: bool) -> TaskState {
    match done {
        TaskState::Completed(_) if persist == Persist::None => TaskState::Completed(Value::Null),
        TaskState::Completed(v) => TaskState::Completed(v.clone()),
        TaskState::Failed(e) if persist != Persist::None && expose_errors => TaskState::Failed(e.clone()),
        TaskState::Failed(_) => TaskState::Failed("playbook_failed".into()),
        TaskState::Working => TaskState::Working,
    }
}

/// A run's `--max-concurrent` slot and its route's `max_concurrent` one.
type Permits = (
    tokio::sync::OwnedSemaphorePermit,
    Option<tokio::sync::OwnedSemaphorePermit>,
);

/// Record a task for an async route (answer `202`), or for a sync route
/// that persists (answer with the result, or `504` naming the task).
#[allow(clippy::too_many_arguments)]
async fn start_task(
    state: &AppState,
    route: &str,
    file: std::path::PathBuf,
    hook: &WebhookExpose,
    workload: Map<String, Value>,
    permit: Permits,
    id: String,
    mut delivery: Option<DeliveryKey>,
) -> Response {
    let input = TaskInput {
        agent: route.to_string(),
        args: workload,
        result_step: hook.result_step.clone(),
        callback: None,
        kind: TaskKind::Hook(hook.persist),
    };
    if let Err(e) = state.tasks.insert(&id, &input) {
        tracing::error!(route = ?route, error = %e, "task store insert failed");
        // Dropping `delivery` releases the key.
        return error(StatusCode::INTERNAL_SERVER_ERROR, "could not record the task");
    }
    let status_url = format!("/hooks/tasks/{id}");
    let answer = json!({"task_id": id, "status": "submitted", "status_url": status_url});
    // An async key is done once its task is recorded: a repeat gets this
    // same 202 (the task is the outcome to poll).
    if hook.mode == HookMode::Async {
        if let Some(d) = delivery.take() {
            d.accepted(&answer);
        }
    }
    let guard = state.inflight.enter();
    let mut done = spawn_task(
        state,
        id.clone(),
        HookRun::of(route, file, hook),
        input.args,
        permit,
        guard,
        delivery,
    );
    if hook.mode == HookMode::Async {
        return (StatusCode::ACCEPTED, Json(answer)).into_response();
    }
    match tokio::time::timeout(Duration::from_secs(hook.timeout), &mut done).await {
        Err(_) => {
            if let Err(e) = state.tasks.mark_timed_out(&id) {
                tracing::error!(task_id = %id, error = %e, "task store update failed");
            }
            tracing::warn!(route = ?route, request_id = %id, timeout_secs = hook.timeout, "webhook run timed out");
            (
                StatusCode::GATEWAY_TIMEOUT,
                Json(json!({"error": "timed_out", "request_id": id, "task_id": id, "status_url": status_url})),
            )
                .into_response()
        }
        Ok(Ok(finished)) => respond(route, &id, hook, finished),
        // The run panicked; its key was released when it unwound.
        Ok(Err(_)) => error(StatusCode::INTERNAL_SERVER_ERROR, "the run ended without a result"),
    }
}

/// Run a recorded webhook task in the background and store what its
/// policy keeps; the receiver gets the full outcome (for a sync answer).
/// `guard` keeps shutdown waiting until the row (and a sync run's
/// idempotency key) is updated.
fn spawn_task(
    state: &AppState,
    id: String,
    run: HookRun,
    workload: Map<String, Value>,
    permit: Permits,
    guard: InflightGuard,
    delivery: Option<DeliveryKey>,
) -> tokio::sync::oneshot::Receiver<TaskState> {
    use tracing::Instrument;
    let (tx, rx) = tokio::sync::oneshot::channel();
    let st = state.clone();
    let span = tracing::info_span!("serve.hook_task", route = ?run.route, task_id = %id);
    tokio::spawn(
        async move {
            let _guard = guard;
            let done = run_webhook(
                run.file,
                workload,
                st.cfg.verbose,
                run.result_step,
                RunTicket::slot_only(permit.0).with_route_slot(permit.1),
            )
            .await;
            if let TaskState::Failed(e) = &done {
                tracing::debug!(task_id = %id, error = %e, "webhook task failed");
            }
            let expires_at = super::store::now().saturating_add(run.retention_secs.saturating_mul(1000) as i64);
            let keep = kept(&done, run.persist, run.expose_errors);
            // SQLite with FULL sync: off the async workers.
            let (tasks, row, route) = (st.tasks.clone(), id.clone(), run.route.clone());
            match tokio::task::spawn_blocking(move || tasks.finish_until(&row, &route, keep, Some(expires_at))).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::error!(task_id = %id, error = %e, "task store update failed"),
                Err(e) => tracing::error!(task_id = %id, error = %e, "task store update panicked"),
            }
            if let Some(d) = delivery {
                d.settle(&done);
            }
            let status = match &done {
                TaskState::Completed(_) => "completed",
                TaskState::Failed(_) => "failed",
                TaskState::Working => "working",
            };
            tracing::info!(task_id = %id, status, "webhook task finished");
            let _ = tx.send(done);
        }
        .instrument(span),
    );
    rx
}

/// A webhook task a restart found running with its body kept: rerun it on
/// the route as it is now (async, `input_and_result`, still served), queued
/// for a slot; otherwise fail it by name.
pub(super) fn resume_task(state: &AppState, id: String, input: TaskInput, attempt: i64) {
    let cat = state.catalog();
    // Not served at all without --webhooks: then nothing could poll it.
    let served = cat
        .webhook(&input.agent)
        .filter(|_| state.cfg.webhooks)
        .filter(|(_, h)| Exposure::of(&state.cfg).allows(h))
        .filter(|(_, h)| h.mode == HookMode::Async && h.persist == Persist::InputAndResult);
    let current = served.map(|(p, h)| {
        let fits = schema::validate(&h.input_schema, &Value::Object(input.args.clone())).is_ok();
        (p, h, fits)
    });
    let Some((p, hook, true)) = current else {
        let why = match current {
            Some(_) => format!(
                "the body of this task no longer matches the input_schema of webhook route {}; not rerun after restart",
                input.agent
            ),
            None if !state.cfg.webhooks => format!(
                "webhook route {}: the server restarted without --webhooks; not rerun after restart",
                input.agent
            ),
            None => format!(
                "webhook route {} is no longer served as mode: async with persist: input_and_result; not rerun after restart",
                input.agent
            ),
        };
        let expires_at = super::store::now() + DEFAULT_RETENTION_SECS as i64 * 1000;
        let _ = state
            .tasks
            .finish_until(&id, &input.agent, TaskState::Failed(why), Some(expires_at));
        return;
    };
    tracing::info!(task_id = %id, route = ?input.agent, attempt, "resuming a webhook task interrupted by a restart");
    let run = HookRun::of(&input.agent, p.file.clone(), hook);
    let st = state.clone();
    tokio::spawn(async move {
        // Queued for a slot, not refused; not started once shutdown began
        // (it stays `working` and the next start reruns it).
        let mut draining = st.draining.subscribe();
        let permit = tokio::select! {
            p = st.slots.clone().acquire_owned() => p,
            _ = draining.wait_for(|d| *d) => return,
        };
        let Ok(permit) = permit else {
            return;
        };
        let guard = st.inflight.enter();
        if st.is_draining() {
            return;
        }
        // Nobody waits for a resumed task's outcome.
        drop(spawn_task(&st, id, run, input.args, (permit, None), guard, None));
    });
}

/// A webhook task as `GET /hooks/tasks/<id>` shows it.
pub(super) fn task_view(id: &str, t: &Task) -> Value {
    let mut v = json!({"task_id": id, "route": t.agent});
    match &t.state {
        TaskState::Working => v["status"] = json!("working"),
        TaskState::Completed(r) => {
            v["status"] = json!("completed");
            if !matches!(t.kind, TaskKind::Hook(Persist::None)) {
                v["result"] = r.clone();
            }
        }
        TaskState::Failed(e) => {
            v["status"] = json!("failed");
            v["error"] = json!(e);
        }
    }
    if t.timed_out {
        v["timed_out"] = json!(true);
    }
    if let Some(e) = t.expires_at {
        v["expires_at"] = json!(e / 1000);
    }
    v
}

/// `GET /hooks/tasks/<id>`: the global bearer (or, without `--token-file`,
/// a loopback listener).
pub(super) async fn get_task(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxPath(id): AxPath<String>,
) -> Response {
    if state.cfg.token.is_none() && !state.cfg.listen.ip().is_loopback() {
        return error(
            StatusCode::FORBIDDEN,
            "polling webhook tasks off loopback needs --token-file",
        );
    }
    if !super::authorized(&state, &headers) {
        return error(StatusCode::UNAUTHORIZED, "missing or wrong bearer token");
    }
    match state.tasks.get(&id) {
        Ok(Some(t)) if t.is_hook() => Json(task_view(&id, &t)).into_response(),
        Ok(_) => error(StatusCode::NOT_FOUND, "no such task"),
        Err(e) => {
            tracing::error!(error = %e, "task store read failed");
            error(StatusCode::INTERNAL_SERVER_ERROR, "could not read the task")
        }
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
