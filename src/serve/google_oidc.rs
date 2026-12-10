//! `auth.kind: google_oidc`: the caller presents a Google-signed OpenID
//! Connect ID token (`Authorization: Bearer <JWT>`), as Pub/Sub push
//! subscriptions, Cloud Scheduler and Cloud Tasks send with an OIDC token.
//!
//! ```yaml
//!       auth:
//!         kind: google_oidc
//!         service_accounts:                     # required: the token's `email` must be one of these
//!           - orders-push@PROJECT.iam.gserviceaccount.com
//!         audience: https://orders-abc123-uc.a.run.app/hooks/orders/events   # default: --public-url + /hooks/<route>
//! ```
//!
//! A token is accepted when all of these hold:
//!
//! - its header names `alg: RS256` and a `kid`, and the RS256 signature
//!   verifies against that key from Google's JWKS
//!   (`https://www.googleapis.com/oauth2/v3/certs`);
//! - `iss` is `accounts.google.com` or `https://accounts.google.com`;
//! - `exp` is in the future and `iat` (required) is not, each with 60 s of
//!   clock skew (`nbf`, when present, too);
//! - `aud` is the route's audience exactly;
//! - `email_verified` is `true` and `email` is one of `service_accounts`
//!   (compared without case).
//!
//! The audience defaults to the route's public URL,
//! `<--public-url>/hooks/<route>`: the URL Pub/Sub pushes to, which is also
//! what `gcloud` uses when `--push-auth-token-audience` is not given. It is
//! never taken from the request's `Host` header (a caller chooses that). A
//! route without `audience` on a server without `--public-url` is refused
//! (listed at startup, fatal under `--strict`, `404`).
//!
//! The JWKS is fetched on first use (a server with a `google_oidc` route
//! also fetches it at startup) and kept for the response's
//! `Cache-Control: max-age` (60 s to 24 h; 1 h without one). A token naming
//! a `kid` the cache does not have refetches it, at most once per 30 s, so
//! Google's key rotation is picked up at once and made-up `kid`s cannot
//! hammer Google. Fetches are single-flight and time out after 5 s; when one
//! fails, the keys already held are used for up to 6 h past their expiry.
//! No usable key set at all: `503`. Every token failure is the same `401`;
//! the debug log names a reason code (`no_token`, `malformed`, `bad_alg`,
//! `no_kid`, `unknown_kid`, `signature_removed`, `bad_signature`, `expired`,
//! `not_yet_valid`, `bad_iss`, `bad_aud`, `future_iat`, `email_unverified`,
//! `email_not_allowed`), never the token or its claims. `iss` and `aud`
//! must be single strings (an array is refused, even one that holds the
//! right value). `signature_removed`: a front end (Cloud Run's, for a user
//! account's token or `X-Serverless-Authorization`) replaced the signature
//! with `SIGNATURE_REMOVED_BY_GOOGLE`; such a token is never accepted.
//!
//! **A token is not bound to the request.** Whoever holds one (from a log
//! line, a proxy, a debugging session) can send any request, any body and
//! any message id, to every route that accepts its audience until it expires
//! (Google's ID tokens live an hour). Idempotency keys only stop a repeat of
//! the same message. So never log `Authorization` headers, give each route
//! (or each service) its own audience, and keep a front-end check (Cloud
//! Run IAM) where you can.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::{header, HeaderMap};
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::Deserialize;

/// Google's OAuth 2.0 / OIDC signing keys, as a JWKS.
pub const GOOGLE_JWKS_URL: &str = "https://www.googleapis.com/oauth2/v3/certs";
/// The issuers Google's ID tokens carry.
const ISSUERS: [&str; 2] = ["accounts.google.com", "https://accounts.google.com"];
/// Clock skew allowed on `exp`, `nbf` and `iat`.
pub const LEEWAY_SECS: u64 = 60;
/// A longer bearer value is not a Google ID token.
const MAX_TOKEN_BYTES: usize = 8 * 1024;
/// At most this many service accounts per route.
const MAX_SERVICE_ACCOUNTS: usize = 50;
const MAX_AUDIENCE_LEN: usize = 2048;
/// JWKS fetch limits.
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_JWKS_BYTES: usize = 64 * 1024;
const MAX_KEYS: usize = 32;
/// A key set is fresh for its `max-age`, clamped to this range.
const MIN_MAX_AGE: Duration = Duration::from_secs(60);
const MAX_MAX_AGE: Duration = Duration::from_secs(86_400);
const DEFAULT_MAX_AGE: Duration = Duration::from_secs(3600);
/// How long past its expiry a key set is still used while refetches fail.
const STALE_GRACE: Duration = Duration::from_secs(6 * 3600);
/// A `kid` miss refetches at most this often.
const MIN_REFETCH: Duration = Duration::from_secs(30);

/// `expose.webhook.auth` with `kind: google_oidc`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoogleOidcAuth {
    /// The required `aud`; `None`: `<--public-url>/hooks/<route>`.
    pub audience: Option<String>,
    /// Allowed `email` claims, lowercased.
    pub service_accounts: Vec<String>,
}

/// Parse the `google_oidc` keys of `expose.webhook.auth` (the caller has
/// checked that no other kind's keys are present).
pub fn parse(auth: &serde_yaml::Value) -> Result<GoogleOidcAuth, String> {
    let audience = match auth.get("audience") {
        None => None,
        Some(v) => {
            let a = v
                .as_str()
                .map(str::trim)
                .filter(|a| !a.is_empty() && a.len() <= MAX_AUDIENCE_LEN && !a.chars().any(char::is_whitespace))
                .ok_or_else(|| {
                    format!("`expose.webhook.auth.audience` must be a non-empty string of at most {MAX_AUDIENCE_LEN} characters without spaces")
                })?;
            Some(a.to_string())
        }
    };
    let list = auth
        .get("service_accounts")
        .and_then(|v| v.as_sequence())
        .filter(|s| !s.is_empty())
        .ok_or("`expose.webhook.auth.service_accounts` (a list of service account emails) is required for kind: google_oidc")?;
    if list.len() > MAX_SERVICE_ACCOUNTS {
        return Err(format!(
            "`expose.webhook.auth.service_accounts` lists more than {MAX_SERVICE_ACCOUNTS} accounts"
        ));
    }
    let mut service_accounts = Vec::with_capacity(list.len());
    for v in list {
        let email = v
            .as_str()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| valid_email(s))
            .ok_or("`expose.webhook.auth.service_accounts` entries must be email addresses")?;
        if !service_accounts.contains(&email) {
            service_accounts.push(email);
        }
    }
    Ok(GoogleOidcAuth {
        audience,
        service_accounts,
    })
}

fn valid_email(s: &str) -> bool {
    let Some((local, domain)) = s.split_once('@') else {
        return false;
    };
    s.len() <= 254
        && !local.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !domain.contains('@')
        && s.bytes().all(|b| b.is_ascii_graphic())
}

/// The audience a route requires: its own, else the public URL of the route.
pub fn audience(auth: &GoogleOidcAuth, public_url: Option<&str>, route: &str) -> Option<String> {
    auth.audience
        .clone()
        .or_else(|| public_url.map(|u| format!("{}/hooks/{route}", u.trim_end_matches('/'))))
}

/// Check `--public-url`: an absolute `http(s)` URL without query or fragment.
pub fn check_public_url(u: &str) -> Result<(), String> {
    let parsed = url::Url::parse(u).map_err(|e| format!("--public-url `{u}` is not a URL: {e}"))?;
    if !matches!(parsed.scheme(), "https" | "http") || parsed.host_str().is_none() {
        return Err(format!("--public-url `{u}` must be an http(s) URL with a host"));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() || !parsed.username().is_empty() {
        return Err(format!(
            "--public-url `{u}` must not carry a query, a fragment or credentials"
        ));
    }
    Ok(())
}

/// Check `--google-jwks-url` (testing): `https`, or `http` to a loopback host.
pub fn check_jwks_url(u: &str) -> Result<(), String> {
    let parsed = url::Url::parse(u).map_err(|e| format!("--google-jwks-url `{u}` is not a URL: {e}"))?;
    let loopback = match parsed.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(d)) => d == "localhost",
        None => false,
    };
    match parsed.scheme() {
        "https" if parsed.host().is_some() => Ok(()),
        "http" if loopback => Ok(()),
        _ => Err(format!(
            "--google-jwks-url `{u}` must be https, or http to a loopback host"
        )),
    }
}

/// Why a request was not let in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// `401`, with a reason code for the debug log.
    Unauthorized(&'static str),
    /// `503`: no usable key set (Google's JWKS cannot be fetched).
    Unavailable,
}

/// Check the request's bearer token. Returns the verified `email`.
pub async fn authenticate(
    keys: &GoogleKeys,
    headers: &HeaderMap,
    auth: &GoogleOidcAuth,
    audience: &str,
) -> Result<String, Refused> {
    let token = bearer(headers).ok_or(Refused::Unauthorized("no_token"))?;
    if token.len() > MAX_TOKEN_BYTES {
        return Err(Refused::Unauthorized("malformed"));
    }
    let head = jsonwebtoken::decode_header(token).map_err(|_| Refused::Unauthorized("malformed"))?;
    if head.alg != Algorithm::RS256 {
        return Err(Refused::Unauthorized("bad_alg"));
    }
    let kid = head
        .kid
        .filter(|k| !k.is_empty() && k.len() <= 256)
        .ok_or(Refused::Unauthorized("no_kid"))?;
    let key = keys.key(&kid).await.map_err(|e| match e {
        KeyError::Unknown => Refused::Unauthorized("unknown_kid"),
        KeyError::Unavailable => Refused::Unavailable,
    })?;
    verify(token, &key, auth, audience, unix_now()).map_err(Refused::Unauthorized)
}

/// The bearer value (scheme in any case), if any.
fn bearer(headers: &HeaderMap) -> Option<&str> {
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, rest) = v.trim().split_once(' ')?;
    let rest = rest.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !rest.is_empty()).then_some(rest)
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Deserialize)]
struct Claims {
    iat: u64,
    /// Strings only (checked after `jsonwebtoken`, which reports a missing
    /// claim and accepts an array holding the audience or issuer); Google
    /// signs single values, so an array is refused.
    #[serde(default)]
    iss: serde_json::Value,
    #[serde(default)]
    aud: serde_json::Value,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    email_verified: Option<serde_json::Value>,
}

/// Verify a token's signature (with `key`, the JWKS key its `kid` names)
/// and claims at `now` (unix seconds). Returns the verified `email`, or a
/// reason code.
pub fn verify(
    token: &str,
    key: &DecodingKey,
    auth: &GoogleOidcAuth,
    audience: &str,
    now: u64,
) -> Result<String, &'static str> {
    use jsonwebtoken::errors::ErrorKind;
    if token.rsplit('.').next() == Some("SIGNATURE_REMOVED_BY_GOOGLE") {
        return Err("signature_removed");
    }
    let mut v = Validation::new(Algorithm::RS256);
    v.leeway = LEEWAY_SECS;
    v.validate_exp = true;
    v.validate_nbf = true;
    v.set_issuer(&ISSUERS);
    v.set_audience(&[audience]);
    v.set_required_spec_claims(&["exp", "iss", "aud"]);
    let data = jsonwebtoken::decode::<Claims>(token, key, &v).map_err(|e| match e.kind() {
        ErrorKind::InvalidSignature => "bad_signature",
        ErrorKind::ExpiredSignature => "expired",
        ErrorKind::ImmatureSignature => "not_yet_valid",
        ErrorKind::InvalidIssuer => "bad_iss",
        ErrorKind::InvalidAudience => "bad_aud",
        ErrorKind::InvalidAlgorithm => "bad_alg",
        ErrorKind::MissingRequiredClaim(c) if c == "iss" => "bad_iss",
        ErrorKind::MissingRequiredClaim(c) if c == "aud" => "bad_aud",
        _ => "malformed",
    })?;
    let c = data.claims;
    if !c.iss.is_string() || !c.aud.is_string() {
        return Err("malformed");
    }
    if c.iat > now.saturating_add(LEEWAY_SECS) {
        return Err("future_iat");
    }
    let verified = match &c.email_verified {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::String(s)) => s == "true",
        _ => false,
    };
    if !verified {
        return Err("email_unverified");
    }
    let email = c.email.map(|e| e.to_ascii_lowercase()).unwrap_or_default();
    if email.is_empty() || !auth.service_accounts.contains(&email) {
        return Err("email_not_allowed");
    }
    Ok(email)
}

/// Why a key was not found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyError {
    /// The key set has no such `kid` (and was refetched recently).
    Unknown,
    /// There is no usable key set.
    Unavailable,
}

/// Google's signing keys by `kid`, fetched from a JWKS URL and cached.
pub struct GoogleKeys {
    url: String,
    http: reqwest::Client,
    state: Arc<std::sync::Mutex<KeySet>>,
    /// Held while a fetch runs (single-flight), by the detached fetch task.
    fetching: Arc<tokio::sync::Mutex<()>>,
    /// A `kid` miss refetches at most this often ([`MIN_REFETCH`]).
    min_refetch: Duration,
}

#[derive(Default)]
struct KeySet {
    keys: HashMap<String, Arc<DecodingKey>>,
    /// Fresh until (no refetch before, unless a `kid` is missing).
    fresh_until: Option<Instant>,
    /// Used until (while refetches fail).
    usable_until: Option<Instant>,
    /// The last fetch attempt, successful or not.
    last_fetch: Option<Instant>,
}

impl KeySet {
    fn fresh(&self, now: Instant) -> bool {
        self.fresh_until.is_some_and(|t| now < t)
    }

    fn usable(&self, now: Instant) -> bool {
        self.usable_until.is_some_and(|t| now < t)
    }

    fn fetched_within(&self, now: Instant, d: Duration) -> bool {
        self.last_fetch.is_some_and(|t| now.duration_since(t) < d)
    }
}

impl std::fmt::Debug for GoogleKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GoogleKeys").field("url", &self.url).finish()
    }
}

impl GoogleKeys {
    pub fn new(url: Option<&str>) -> Self {
        GoogleKeys {
            url: url.unwrap_or(GOOGLE_JWKS_URL).to_string(),
            // A default client would have no timeout and follow redirects:
            // fail loudly instead (it only fails without a TLS backend).
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(FETCH_TIMEOUT)
                .build()
                .expect("build the Google JWKS HTTP client"),
            state: Arc::default(),
            fetching: Arc::new(tokio::sync::Mutex::new(())),
            min_refetch: MIN_REFETCH,
        }
    }

    /// Mark the held key set stale but still usable (tests).
    #[cfg(test)]
    pub fn expire_for_test(&self) {
        let mut s = self.lock();
        let now = Instant::now();
        s.fresh_until = Some(now);
        s.last_fetch = None;
    }

    /// With another refetch interval (tests).
    #[cfg(test)]
    pub fn with_min_refetch(mut self, d: Duration) -> Self {
        self.min_refetch = d;
        self
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, KeySet> {
        lock_state(&self.state)
    }

    /// The key for `kid`: from a fresh key set, else after a (single-flight)
    /// refetch. A key that is stale but still usable is returned at once
    /// while another request refetches, so valid traffic does not queue
    /// behind a slow fetch; only `kid` misses (and the request doing the
    /// fetch) wait for it.
    pub async fn key(&self, kid: &str) -> Result<Arc<DecodingKey>, KeyError> {
        let stale = {
            let s = self.lock();
            let now = Instant::now();
            match s.keys.get(kid) {
                Some(k) if s.fresh(now) => return Ok(k.clone()),
                Some(k) if s.usable(now) => Some(k.clone()),
                _ => None,
            }
        };
        let flight = match (stale, self.fetching.clone().try_lock_owned()) {
            (_, Ok(g)) => g,
            (Some(k), Err(_)) => return Ok(k),
            (None, Err(_)) => self.fetching.clone().lock_owned().await,
        };
        // Another request may have fetched while this one waited.
        let refetch = {
            let s = self.lock();
            let now = Instant::now();
            match s.keys.get(kid) {
                Some(k) if s.fresh(now) => return Ok(k.clone()),
                // Stale: refetch, unless an attempt just failed.
                Some(_) => !s.fetched_within(now, self.min_refetch),
                // A miss: refetch at most every `min_refetch`.
                None => !s.fetched_within(now, self.min_refetch),
            }
        };
        if refetch {
            self.refresh(flight).await;
        } else {
            drop(flight);
        }
        let s = self.lock();
        let now = Instant::now();
        if !s.usable(now) {
            return Err(KeyError::Unavailable);
        }
        s.keys.get(kid).cloned().ok_or(KeyError::Unknown)
    }

    /// Fetch the key set now (startup warm-up). Returns how many keys it holds.
    pub async fn warm(&self) -> Result<usize, String> {
        let flight = self.fetching.clone().lock_owned().await;
        self.refresh(flight).await;
        let s = self.lock();
        if s.usable(Instant::now()) && !s.keys.is_empty() {
            Ok(s.keys.len())
        } else {
            Err(format!("could not fetch the Google signing keys from {}", self.url))
        }
    }

    /// Fetch and store the key set. The fetch runs in a detached task that
    /// holds `flight` (the single-flight guard) until it has stored its
    /// result, so a request dropped mid-fetch (a caller hanging up) neither
    /// cancels it nor lets another fetch start early.
    async fn refresh(&self, flight: tokio::sync::OwnedMutexGuard<()>) {
        lock_state(&self.state).last_fetch = Some(Instant::now());
        let (http, url, state) = (self.http.clone(), self.url.clone(), self.state.clone());
        let task = tokio::spawn(async move {
            let fetched = fetch(&http, &url).await;
            let now = Instant::now();
            let mut s = lock_state(&state);
            s.last_fetch = Some(now);
            match fetched {
                Ok((keys, max_age)) => {
                    s.keys = keys;
                    s.fresh_until = Some(now + max_age);
                    s.usable_until = Some(now + max_age + STALE_GRACE);
                }
                Err(e) => tracing::warn!(url = %url, error = %e, "Google JWKS fetch failed"),
            }
            drop(s);
            drop(flight);
        });
        let _ = task.await;
    }
}

fn lock_state(state: &std::sync::Mutex<KeySet>) -> std::sync::MutexGuard<'_, KeySet> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

async fn fetch(http: &reqwest::Client, url: &str) -> Result<(HashMap<String, Arc<DecodingKey>>, Duration), String> {
    let mut resp = http.get(url).send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }
    let max_age = resp
        .headers()
        .get(header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .and_then(max_age)
        .map(|d| d.clamp(MIN_MAX_AGE, MAX_MAX_AGE))
        .unwrap_or(DEFAULT_MAX_AGE);
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        if body.len() + chunk.len() > MAX_JWKS_BYTES {
            return Err(format!("the JWKS is larger than {MAX_JWKS_BYTES} bytes"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok((parse_jwks(&body)?, max_age))
}

/// `max-age=<secs>` from a `Cache-Control` value.
pub fn max_age(cc: &str) -> Option<Duration> {
    cc.split(',').find_map(|d| {
        let (k, v) = d.trim().split_once('=')?;
        k.trim()
            .eq_ignore_ascii_case("max-age")
            .then(|| v.trim().trim_matches('"').parse::<u64>().ok())
            .flatten()
            .map(Duration::from_secs)
    })
}

#[derive(Deserialize)]
struct Jwks {
    keys: Vec<serde_json::Value>,
}

/// The RS256 signing keys of a JWKS document, by `kid`. Keys of other
/// types or algorithms, or for encryption, are skipped.
pub fn parse_jwks(body: &[u8]) -> Result<HashMap<String, Arc<DecodingKey>>, String> {
    let doc: Jwks = serde_json::from_slice(body).map_err(|e| format!("the JWKS is not valid: {e}"))?;
    let mut keys = HashMap::new();
    // Skipped entries do not count toward MAX_KEYS (the body is capped).
    for k in &doc.keys {
        if keys.len() >= MAX_KEYS {
            break;
        }
        let s = |f: &str| k.get(f).and_then(|v| v.as_str());
        if s("kty") != Some("RSA")
            || !matches!(s("alg"), None | Some("RS256"))
            || !matches!(s("use"), None | Some("sig"))
        {
            continue;
        }
        let (Some(kid), Some(n), Some(e)) = (s("kid"), s("n"), s("e")) else {
            continue;
        };
        if kid.is_empty() {
            continue;
        }
        if let Ok(key) = DecodingKey::from_rsa_components(n, e) {
            keys.insert(kid.to_string(), Arc::new(key));
        }
    }
    if keys.is_empty() {
        return Err("the JWKS holds no RS256 signing key".into());
    }
    Ok(keys)
}
