//! Google Secret Manager references in the local credential store.
//!
//! A local credential value (from `NOETL_CREDENTIAL_<ALIAS>` or the
//! credentials file) that starts with `gsm://` is not the secret itself but a
//! reference to a Secret Manager secret version:
//!
//! - `gsm://projects/<project>/secrets/<name>/versions/<version>`, where
//!   `<version>` is `latest` or a version number;
//! - `gsm://<project>/<name>`, short for `.../versions/latest`.
//!
//! [`crate::local_credentials::resolve`] dereferences it once: the secret's
//! payload replaces the credential value (a payload that itself starts with
//! `gsm://` is returned as-is, never followed).  Every segment is validated
//! strictly ([`parse_reference`]) so a reference can only ever name one
//! `.../versions/<v>:access` URL on the fixed production endpoint.
//!
//! Access goes through Application Default Credentials (noetl-tools'
//! [`GcpAuth`]: `GOOGLE_APPLICATION_CREDENTIALS`, the gcloud ADC file, or the
//! metadata server) and the Secret Manager REST API.  The endpoint is a
//! constant: no environment variable can redirect the ADC bearer token.
//!
//! Values are kept in memory only, in a process-wide cache keyed by the
//! canonical `projects/../secrets/../versions/..` name (so the long and short
//! forms share entries), for `NOETL_GSM_CACHE_TTL_SECS` seconds (default
//! 300; `0` disables the cache).  Values are never written to disk, never
//! logged, never part of an error, and print as `<redacted>` in `Debug`.
//! Errors name the reference and the alias, never a value, and never echo a
//! response body or server message (error bodies can carry secrets).

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use base64::Engine as _;
use noetl_tools::auth::GcpAuth;

/// Prefix marking a credential value as a Secret Manager reference.
pub const GSM_PREFIX: &str = "gsm://";

/// Environment variable holding the cache TTL in seconds.
pub const CACHE_TTL_ENV: &str = "NOETL_GSM_CACHE_TTL_SECS";

/// Cache TTL when [`CACHE_TTL_ENV`] is unset or blank.
pub const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(300);

/// The production Secret Manager endpoint.  Deliberately not configurable.
const SECRET_MANAGER_BASE_URL: &str = "https://secretmanager.googleapis.com";

/// Per-request timeout for the `:access` call.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// TCP/TLS connect timeout for the `:access` call.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Upper bound on one whole fetch (ADC token + request), since the ADC
/// provider chain may probe the metadata server.
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);
/// Secret Manager payloads are at most 64 KiB; anything far larger is not a
/// well-formed `:access` response.
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

const EXPECTED_FORMS: &str =
    "expected gsm://projects/<project>/secrets/<name>/versions/<version|latest> or gsm://<project>/<name>";

/// Whether a credential value (after trimming) is a Secret Manager reference.
pub fn is_reference(value: &str) -> bool {
    value.trim_start().starts_with(GSM_PREFIX)
}

/// A parsed, validated Secret Manager reference.  Not secret.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SecretRef {
    pub project: String,
    pub secret: String,
    /// `latest` or a decimal version number.
    pub version: String,
}

impl SecretRef {
    /// `projects/<project>/secrets/<name>/versions/<version>`: the resource
    /// name, and the cache key.
    pub fn canonical(&self) -> String {
        format!(
            "projects/{}/secrets/{}/versions/{}",
            self.project, self.secret, self.version
        )
    }
}

impl fmt::Display for SecretRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", GSM_PREFIX, self.canonical())
    }
}

fn valid_project(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && !s.contains("..")
        && !s.starts_with('.')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
}

fn valid_secret(s: &str) -> bool {
    (1..=255).contains(&s.len()) && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

fn valid_version(s: &str) -> bool {
    s == "latest" || ((1..=19).contains(&s.len()) && s.chars().all(|c| c.is_ascii_digit()))
}

/// Parse a `gsm://` reference (surrounding whitespace is ignored).
///
/// Accepts exactly the two forms in the module docs; any other shape, an
/// empty segment, or a character outside a segment's alphabet (so `/`, `?`,
/// `#`, `%`, whitespace and `..` can never reach the request URL) is an
/// error naming the expected forms.
pub fn parse_reference(reference: &str) -> Result<SecretRef> {
    let reference = reference.trim();
    let bad = || {
        anyhow::anyhow!(
            "invalid Secret Manager reference `{}`: {}",
            reference.escape_debug(),
            EXPECTED_FORMS
        )
    };
    let rest = reference.strip_prefix(GSM_PREFIX).ok_or_else(bad)?;
    let parts: Vec<&str> = rest.split('/').collect();
    let (project, secret, version) = match parts.as_slice() {
        ["projects", project, "secrets", secret, "versions", version] => (*project, *secret, *version),
        [project, secret] => (*project, *secret, "latest"),
        _ => return Err(bad()),
    };
    if !valid_project(project) || !valid_secret(secret) || !valid_version(version) {
        return Err(bad());
    }
    Ok(SecretRef {
        project: project.to_string(),
        secret: secret.to_string(),
        version: version.to_string(),
    })
}

/// A secret payload.  `Debug` never shows it.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretValue(String);

impl SecretValue {
    pub fn new(value: String) -> Self {
        Self(value)
    }

    /// The secret text.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// Why a fetch failed.  Every message is fixed text: no response body, no
/// server message, no value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GsmError {
    /// The ADC provider chain found no credentials.
    NoAdc,
    /// ADC was found but did not yield an access token.
    AdcToken,
    /// 401 / UNAUTHENTICATED.
    Unauthorized,
    /// 403 / PERMISSION_DENIED.
    PermissionDenied,
    /// 404 / NOT_FOUND.
    NotFound,
    /// FAILED_PRECONDITION: the version is disabled or destroyed.
    VersionUnavailable,
    /// 429 / 5xx: retry later.
    Transient(u16),
    /// Any other non-success status.
    Status(u16),
    Timeout,
    Connect,
    Transport,
    /// A 200 response that is not a well-formed `:access` body.
    MalformedResponse,
    /// The payload is not valid UTF-8.
    NotUtf8,
    /// The fetch thread or its runtime could not run.
    Internal,
}

const ADC_ADVICE: &str = "run `gcloud auth application-default login`, set GOOGLE_APPLICATION_CREDENTIALS, or run on GCP with a service account";

impl fmt::Display for GsmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GsmError::NoAdc => write!(f, "no Application Default Credentials: {}", ADC_ADVICE),
            GsmError::AdcToken => write!(
                f,
                "no Application Default Credentials (could not obtain an access token from them): {}",
                ADC_ADVICE
            ),
            GsmError::Unauthorized => f.write_str(
                "Secret Manager rejected the access token (401: invalid or expired); refresh it with `gcloud auth application-default login`",
            ),
            GsmError::PermissionDenied => f.write_str(
                "permission denied (403): grant roles/secretmanager.secretAccessor on the secret (and enable the Secret Manager API on the project)",
            ),
            GsmError::NotFound => f.write_str(
                "secret or version not found (404); Secret Manager also answers 404 for a missing project or secret you cannot see, so check the name and roles/secretmanager.secretAccessor",
            ),
            GsmError::VersionUnavailable => {
                f.write_str("the secret version is disabled or destroyed; enable it or reference another version")
            }
            GsmError::Transient(code) => write!(f, "Secret Manager is unavailable or rate-limited ({}); retry", code),
            GsmError::Status(code) => write!(f, "Secret Manager returned HTTP {}", code),
            GsmError::Timeout => f.write_str("request to Secret Manager timed out; retry"),
            GsmError::Connect => f.write_str("could not connect to Secret Manager; check the network and retry"),
            GsmError::Transport => f.write_str("request to Secret Manager failed (transport error); retry"),
            GsmError::MalformedResponse => f.write_str("Secret Manager returned a malformed response"),
            GsmError::NotUtf8 => f.write_str("the secret payload is not valid UTF-8 text"),
            GsmError::Internal => f.write_str("internal error: the Secret Manager fetch could not run"),
        }
    }
}

impl std::error::Error for GsmError {}

fn classify_transport(e: &reqwest::Error) -> GsmError {
    if e.is_timeout() {
        GsmError::Timeout
    } else if e.is_connect() {
        GsmError::Connect
    } else {
        GsmError::Transport
    }
}

fn classify_status(code: u16, body: &[u8]) -> GsmError {
    // Only `error.status` is read, and only compared against known codes.
    let status = serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v["error"]["status"].as_str().map(str::to_string))
        .unwrap_or_default();
    match (code, status.as_str()) {
        (401, _) | (_, "UNAUTHENTICATED") => GsmError::Unauthorized,
        (403, _) | (_, "PERMISSION_DENIED") => GsmError::PermissionDenied,
        (404, _) | (_, "NOT_FOUND") => GsmError::NotFound,
        (_, "FAILED_PRECONDITION") => GsmError::VersionUnavailable,
        (429, _) | (500..=599, _) | (_, "RESOURCE_EXHAUSTED") | (_, "UNAVAILABLE") => GsmError::Transient(code),
        _ => GsmError::Status(code),
    }
}

fn decode_access_body(body: &[u8]) -> Result<SecretValue, GsmError> {
    let json: serde_json::Value = serde_json::from_slice(body).map_err(|_| GsmError::MalformedResponse)?;
    let data = json["payload"]["data"].as_str().ok_or(GsmError::MalformedResponse)?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|_| GsmError::MalformedResponse)?;
    String::from_utf8(bytes)
        .map(SecretValue::new)
        .map_err(|_| GsmError::NotUtf8)
}

/// `GET {base_url}/v1/{canonical}:access` with the token `token` yields.
///
/// The production path calls this with the fixed endpoint and ADC; tests
/// point it at a local mock server.
pub(crate) async fn access_secret<T, Fut>(base_url: &str, token: T, secret: &SecretRef) -> Result<SecretValue, GsmError>
where
    T: FnOnce() -> Fut,
    Fut: Future<Output = Result<String, GsmError>>,
{
    let token = token().await?;
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
        .map_err(|_| GsmError::Internal)?;
    let url = format!("{}/v1/{}:access", base_url.trim_end_matches('/'), secret.canonical());
    let response = client
        .get(url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| classify_transport(&e))?;
    let status = response.status();
    let body = response.bytes().await.map_err(|e| classify_transport(&e))?;
    if !status.is_success() {
        return Err(classify_status(status.as_u16(), &body));
    }
    if body.len() > MAX_RESPONSE_BYTES {
        return Err(GsmError::MalformedResponse);
    }
    decode_access_body(&body)
}

/// Run `make()`'s future on a dedicated OS thread with its own short-lived
/// current-thread runtime, and wait for it.  Works inside or outside a tokio
/// runtime; blocks the calling thread until the future finishes (bounded by
/// the timeouts the future applies).
fn on_private_runtime<T, F, Fut>(make: F) -> Result<T, GsmError>
where
    T: Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = Result<T, GsmError>>,
{
    std::thread::Builder::new()
        .name("noetl-gsm-fetch".to_string())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| GsmError::Internal)?;
            runtime.block_on(async move {
                tokio::time::timeout(FETCH_TIMEOUT, make())
                    .await
                    .unwrap_or(Err(GsmError::Timeout))
            })
        })
        .map_err(|_| GsmError::Internal)?
        .join()
        .map_err(|_| GsmError::Internal)?
}

/// Fetch `secret` from Secret Manager with Application Default Credentials.
///
/// Synchronous: it runs on its own thread and runtime (a fresh [`GcpAuth`]
/// and HTTP client per call, nothing kept across runtimes) and blocks the
/// calling thread for up to the request timeouts (15 s per request, 30 s
/// overall).  Not cached; [`dereference`] adds the cache.
pub fn fetch(secret: &SecretRef) -> Result<SecretValue, GsmError> {
    let secret = secret.clone();
    on_private_runtime(move || async move {
        let auth = GcpAuth::new();
        access_secret(
            SECRET_MANAGER_BASE_URL,
            || async {
                auth.get_default_token().await.map_err(|e| {
                    // noetl-tools prefixes provider-chain failures with this
                    // text; the rest of the message is not shown.
                    if e.to_string().contains("Failed to initialize") {
                        GsmError::NoAdc
                    } else {
                        GsmError::AdcToken
                    }
                })
            },
            &secret,
        )
        .await
    })
}

/// In-memory cache of fetched values with an injectable clock.
#[derive(Debug, Default)]
pub(crate) struct Cache {
    entries: HashMap<String, (SecretValue, Instant)>,
}

impl Cache {
    /// The live entry for `key` at `now`, if any.
    pub(crate) fn get(&self, key: &str, now: Instant) -> Option<SecretValue> {
        self.entries
            .get(key)
            .filter(|(_, expires)| now < *expires)
            .map(|(v, _)| v.clone())
    }

    /// Store `value` until `now + ttl` (a zero `ttl` stores nothing and drops
    /// any old entry).
    pub(crate) fn put(&mut self, key: &str, value: SecretValue, now: Instant, ttl: Duration) {
        if ttl.is_zero() {
            self.entries.remove(key);
            return;
        }
        self.entries.insert(key.to_string(), (value, now + ttl));
    }
}

fn global_cache() -> &'static Mutex<Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Cache::default()))
}

/// The cache TTL from the raw value of [`CACHE_TTL_ENV`].
pub(crate) fn cache_ttl_from(raw: Option<&str>) -> Result<Duration> {
    match raw.map(str::trim).filter(|v| !v.is_empty()) {
        None => Ok(DEFAULT_CACHE_TTL),
        Some(v) => v.parse::<u64>().map(Duration::from_secs).map_err(|_| {
            anyhow::anyhow!(
                "{} must be a whole number of seconds (0 disables the Secret Manager cache)",
                CACHE_TTL_ENV
            )
        }),
    }
}

/// Signature of a fetcher: the real [`fetch`], or a test stand-in.
pub(crate) type Fetcher<'a> = &'a dyn Fn(&SecretRef) -> Result<SecretValue, GsmError>;

/// Dereference the reference `reference` held by credential `alias` with the
/// real fetcher.  See [`dereference_with`].
pub fn dereference(alias: &str, reference: &str) -> Result<String> {
    dereference_with(alias, reference, &fetch)
}

/// Dereference once: parse `reference`, serve it from the cache when live,
/// else call `fetcher` and cache the result.  Errors name `alias` and the
/// reference only.  The returned value is not trimmed and never followed if
/// it is itself a `gsm://` reference.
pub(crate) fn dereference_with(alias: &str, reference: &str, fetcher: Fetcher<'_>) -> Result<String> {
    let secret = parse_reference(reference).map_err(|e| anyhow::anyhow!("credential `{}`: {}", alias, e))?;
    let ttl = cache_ttl_from(std::env::var(CACHE_TTL_ENV).ok().as_deref())?;
    let key = secret.canonical();
    if !ttl.is_zero() {
        if let Some(hit) = lock(global_cache()).get(&key, Instant::now()) {
            return Ok(hit.expose().to_string());
        }
    }
    let value = fetcher(&secret).map_err(|e| {
        anyhow::anyhow!(
            "credential `{}`: reading Secret Manager secret `{}` failed: {}",
            alias,
            secret,
            e
        )
    })?;
    let out = value.expose().to_string();
    lock(global_cache()).put(&key, value, Instant::now(), ttl);
    Ok(out)
}

fn lock(cache: &Mutex<Cache>) -> std::sync::MutexGuard<'_, Cache> {
    cache.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const MARKER: &str = "LEAKMARKER-7f3a9c";

    fn r(p: &str, s: &str, v: &str) -> SecretRef {
        SecretRef {
            project: p.into(),
            secret: s.into(),
            version: v.into(),
        }
    }

    fn b64(s: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(s)
    }

    async fn ok_token() -> Result<String, GsmError> {
        Ok("test-token".to_string())
    }

    // ---- parsing ----

    #[test]
    fn parses_long_and_short_forms() {
        assert_eq!(
            parse_reference("gsm://projects/my-project/secrets/db_dsn/versions/latest").unwrap(),
            r("my-project", "db_dsn", "latest")
        );
        assert_eq!(
            parse_reference("  gsm://projects/my-project/secrets/db-dsn/versions/42 \n").unwrap(),
            r("my-project", "db-dsn", "42")
        );
        assert_eq!(
            parse_reference("gsm://my-project/api_token").unwrap(),
            r("my-project", "api_token", "latest")
        );
        assert_eq!(
            parse_reference("gsm://example.com:my-project/x").unwrap(),
            r("example.com:my-project", "x", "latest")
        );
        assert_eq!(
            parse_reference("gsm://123456789/x").unwrap().canonical(),
            "projects/123456789/secrets/x/versions/latest"
        );
    }

    #[test]
    fn rejects_malformed_references() {
        for bad in [
            "",
            "gsm://",
            "gsm:/my-project/s",
            "sm://my-project/s",
            "https://my-project/s",
            "my-project/s",
            "gsm://my-project",
            "gsm://my-project/",
            "gsm:///s",
            "gsm://my-project/s/extra",
            "gsm://../s",
            "gsm://a..b/s",
            "gsm://.hidden/s",
            "gsm://my-project/..",
            "gsm://my-project/s.x",
            "gsm://my-project/s?x=1",
            "gsm://my-project/s#frag",
            "gsm://my-project/s%2F",
            "gsm://my project/s",
            "gsm://my-project/s x",
            "gsm://my-project/s\tx",
            "gsm://projects/my-project/secrets/s",
            "gsm://projects/my-project/secrets/s/versions",
            "gsm://projects/my-project/secrets/s/versions/",
            "gsm://projects/my-project/secrets/s/versions/latest/extra",
            "gsm://projects/my-project/secrets/s/versions/v1",
            "gsm://projects/my-project/secrets/s/versions/-1",
            "gsm://projects/my-project/secrets/s/versions/latest?x",
            "gsm://projects/my-project/secret/s/versions/latest",
            "gsm://projects//secrets/s/versions/latest",
            "gsm://projects/a/b/secrets/s/versions/latest",
        ] {
            let err = parse_reference(bad).unwrap_err().to_string();
            assert!(err.contains("gsm://<project>/<name>"), "{bad:?}: {err}");
        }
        let long = format!("gsm://p/{}", "a".repeat(256));
        assert!(parse_reference(&long).is_err());
        assert!(parse_reference(&format!("gsm://p/{}", "a".repeat(255))).is_ok());
    }

    #[test]
    fn is_reference_ignores_surrounding_whitespace() {
        assert!(is_reference("  gsm://p/s"));
        assert!(!is_reference("postgresql://x"));
        assert!(!is_reference("GSM://p/s"));
    }

    // ---- cache ----

    #[test]
    fn cache_entries_expire_after_ttl() {
        let mut cache = Cache::default();
        let t0 = Instant::now();
        cache.put("k", SecretValue::new("v1".into()), t0, Duration::from_secs(10));
        assert_eq!(cache.get("k", t0 + Duration::from_secs(9)).unwrap().expose(), "v1");
        assert!(cache.get("k", t0 + Duration::from_secs(10)).is_none());
        cache.put(
            "k",
            SecretValue::new("v2".into()),
            t0 + Duration::from_secs(11),
            Duration::from_secs(10),
        );
        assert_eq!(cache.get("k", t0 + Duration::from_secs(12)).unwrap().expose(), "v2");
    }

    #[test]
    fn zero_ttl_stores_nothing() {
        let mut cache = Cache::default();
        let t0 = Instant::now();
        cache.put("k", SecretValue::new("v".into()), t0, Duration::from_secs(10));
        cache.put("k", SecretValue::new("v".into()), t0, Duration::ZERO);
        assert!(cache.get("k", t0).is_none());
    }

    #[test]
    fn cache_ttl_parsing() {
        assert_eq!(cache_ttl_from(None).unwrap(), DEFAULT_CACHE_TTL);
        assert_eq!(cache_ttl_from(Some(" ")).unwrap(), DEFAULT_CACHE_TTL);
        assert_eq!(cache_ttl_from(Some("0")).unwrap(), Duration::ZERO);
        assert_eq!(cache_ttl_from(Some("60")).unwrap(), Duration::from_secs(60));
        let err = cache_ttl_from(Some("5m")).unwrap_err().to_string();
        assert!(err.contains(CACHE_TTL_ENV), "{err}");
    }

    #[test]
    fn long_and_short_forms_share_a_cache_entry() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = AtomicUsize::new(0);
        let fetcher = |s: &SecretRef| {
            calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(s.canonical(), "projects/cache-share/secrets/s/versions/latest");
            Ok(SecretValue::new("shared".into()))
        };
        let a = dereference_with("a", "gsm://cache-share/s", &fetcher).unwrap();
        let b = dereference_with("b", "gsm://projects/cache-share/secrets/s/versions/latest", &fetcher).unwrap();
        assert_eq!((a.as_str(), b.as_str()), ("shared", "shared"));
        assert_eq!(calls.load(Ordering::SeqCst), 1, "second form must hit the cache");
    }

    #[test]
    fn fetched_reference_is_not_followed() {
        let fetcher = |s: &SecretRef| {
            assert_eq!(s.secret, "outer");
            Ok(SecretValue::new("gsm://no-follow/inner".into()))
        };
        assert_eq!(
            dereference_with("a", "gsm://no-follow/outer", &fetcher).unwrap(),
            "gsm://no-follow/inner"
        );
    }

    #[test]
    fn errors_are_not_cached_and_name_alias_and_ref() {
        let err = dereference_with("my-alias", "gsm://err-nocache/s", &|_| Err(GsmError::NotFound))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("my-alias") && err.contains("gsm://projects/err-nocache/secrets/s/versions/latest"),
            "{err}"
        );
        let ok = dereference_with("my-alias", "gsm://err-nocache/s", &|_| Ok(SecretValue::new("v".into())));
        assert_eq!(ok.unwrap(), "v");
    }

    #[test]
    fn malformed_reference_error_names_alias() {
        let err = dereference_with("pg-main", "gsm://bad/../x", &|_| unreachable!())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("pg-main") && err.contains("expected gsm://projects/"),
            "{err}"
        );
    }

    #[test]
    fn values_are_redacted_in_debug() {
        let v = SecretValue::new(MARKER.into());
        assert_eq!(format!("{v:?}"), "<redacted>");
        let mut cache = Cache::default();
        cache.put("k", v, Instant::now(), Duration::from_secs(60));
        assert!(!format!("{cache:?}").contains(MARKER));
        assert!(!format!("{cache:#?}").contains(MARKER));
        assert!(!format!("{:?}", lock(global_cache())).contains(MARKER));
    }

    // ---- HTTP ----

    async fn access(server: &MockServer, secret: &SecretRef) -> Result<SecretValue, GsmError> {
        access_secret(&server.uri(), ok_token, secret).await
    }

    async fn respond(template: ResponseTemplate) -> Result<SecretValue, GsmError> {
        let server = MockServer::start().await;
        Mock::given(method("GET")).respond_with(template).mount(&server).await;
        access(&server, &r("p", "s", "latest")).await
    }

    #[tokio::test]
    async fn success_hits_exact_path_with_bearer_token() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/projects/p/secrets/s/versions/latest:access"))
            .and(header("authorization", "Bearer test-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "name": "projects/123/secrets/s/versions/3",
                "payload": {"data": b64(b"hello-secret\n"), "dataCrc32c": "1"}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let got = access(&server, &r("p", "s", "latest")).await.unwrap();
        // Untrimmed here; local_credentials::resolve trims like any value.
        assert_eq!(got.expose(), "hello-secret\n");
    }

    #[tokio::test]
    async fn token_failure_short_circuits() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let err = access_secret(&server.uri(), || async { Err(GsmError::NoAdc) }, &r("p", "s", "1"))
            .await
            .unwrap_err();
        assert_eq!(err, GsmError::NoAdc);
        let text = err.to_string();
        assert!(
            text.contains("gcloud auth application-default login") && text.contains("GOOGLE_APPLICATION_CREDENTIALS"),
            "{text}"
        );
    }

    fn gerr(code: u16, status: &str) -> ResponseTemplate {
        ResponseTemplate::new(code).set_body_json(serde_json::json!({
            "error": {"code": code, "status": status, "message": format!("details {MARKER}")}
        }))
    }

    #[tokio::test]
    async fn status_mapping() {
        let e = respond(gerr(403, "PERMISSION_DENIED")).await.unwrap_err();
        assert_eq!(e, GsmError::PermissionDenied);
        assert!(e.to_string().contains("roles/secretmanager.secretAccessor"));
        assert_eq!(respond(gerr(404, "NOT_FOUND")).await.unwrap_err(), GsmError::NotFound);
        assert_eq!(
            respond(gerr(401, "UNAUTHENTICATED")).await.unwrap_err(),
            GsmError::Unauthorized
        );
        assert_eq!(
            respond(gerr(429, "RESOURCE_EXHAUSTED")).await.unwrap_err(),
            GsmError::Transient(429)
        );
        assert_eq!(
            respond(gerr(500, "INTERNAL")).await.unwrap_err(),
            GsmError::Transient(500)
        );
        assert_eq!(
            respond(gerr(400, "FAILED_PRECONDITION")).await.unwrap_err(),
            GsmError::VersionUnavailable
        );
        assert_eq!(
            respond(gerr(400, "INVALID_ARGUMENT")).await.unwrap_err(),
            GsmError::Status(400)
        );
        assert_eq!(
            respond(ResponseTemplate::new(418)).await.unwrap_err(),
            GsmError::Status(418)
        );
    }

    #[tokio::test]
    async fn malformed_success_bodies() {
        let raw = |b: &str| ResponseTemplate::new(200).set_body_string(b.to_string());
        let json = |v: serde_json::Value| ResponseTemplate::new(200).set_body_json(v);
        assert_eq!(respond(raw("not json")).await.unwrap_err(), GsmError::MalformedResponse);
        assert_eq!(
            respond(json(serde_json::json!({"name": "x"}))).await.unwrap_err(),
            GsmError::MalformedResponse
        );
        assert_eq!(
            respond(json(serde_json::json!({"payload": {}}))).await.unwrap_err(),
            GsmError::MalformedResponse
        );
        assert_eq!(
            respond(json(serde_json::json!({"payload": {"data": "!!notb64"}})))
                .await
                .unwrap_err(),
            GsmError::MalformedResponse
        );
        assert_eq!(
            respond(json(serde_json::json!({"payload": {"data": b64(&[0xff, 0xfe, 0x00])}})))
                .await
                .unwrap_err(),
            GsmError::NotUtf8
        );
    }

    #[tokio::test]
    async fn connect_failure_is_classified() {
        // Port 9 on localhost: nothing listens there in the test environment.
        let err = access_secret("http://127.0.0.1:9", ok_token, &r("p", "s", "1"))
            .await
            .unwrap_err();
        assert!(matches!(err, GsmError::Connect | GsmError::Transport), "{err:?}");
    }

    /// Error bodies and garbage 200 bodies carry a marker; no error text,
    /// in any formatting, may contain it.
    #[tokio::test]
    async fn errors_never_echo_response_bodies() {
        let templates = vec![
            gerr(403, "PERMISSION_DENIED"),
            gerr(404, "NOT_FOUND"),
            gerr(401, "UNAUTHENTICATED"),
            gerr(500, "INTERNAL"),
            gerr(400, "INVALID_ARGUMENT"),
            ResponseTemplate::new(400).set_body_string(MARKER),
            ResponseTemplate::new(200).set_body_string(format!("<html>{MARKER}</html>")),
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"payload": {"data": MARKER}})),
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"oops": MARKER})),
        ];
        for t in templates {
            let server = MockServer::start().await;
            Mock::given(method("GET")).respond_with(t).mount(&server).await;
            let uri = server.uri();
            let err = access_secret(&uri, ok_token, &r("p", "s", "latest")).await.unwrap_err();
            let fetcher = move |_: &SecretRef| Err(err.clone());
            let wrapped = dereference_with("redact-alias", "gsm://redact-test/s", &fetcher).unwrap_err();
            for text in [format!("{wrapped}"), format!("{wrapped:#}"), format!("{wrapped:?}")] {
                assert!(!text.contains(MARKER), "leaked: {text}");
                assert!(text.contains("redact-alias"), "{text}");
            }
        }
    }

    /// The blocking path works from inside a running runtime (both flavours).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn private_runtime_inside_multi_thread_runtime() {
        private_runtime_round_trip().await;
    }

    #[tokio::test]
    async fn private_runtime_inside_current_thread_runtime() {
        private_runtime_round_trip().await;
    }

    async fn private_runtime_round_trip() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/projects/p/secrets/s/versions/7:access"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "payload": {"data": b64(MARKER.as_bytes())}
            })))
            .mount(&server)
            .await;
        let uri = server.uri();
        let got =
            on_private_runtime(move || async move { access_secret(&uri, ok_token, &r("p", "s", "7")).await }).unwrap();
        assert_eq!(got.expose(), MARKER);
        assert!(!format!("{got:?}").contains(MARKER));
    }

    #[test]
    fn private_runtime_outside_any_runtime() {
        let got = on_private_runtime(|| async { Ok::<_, GsmError>(5) }).unwrap();
        assert_eq!(got, 5);
    }
}
