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
//! When ADC carries a quota project (`GOOGLE_CLOUD_QUOTA_PROJECT`, else the
//! `quota_project_id` of the ADC file), it is sent as `x-goog-user-project`,
//! as user credentials require for direct REST calls ([`adc_quota_project`]).
//!
//! Values are kept in memory only, in a process-wide cache keyed by the
//! canonical `projects/../secrets/../versions/..` name (so the long and short
//! forms share entries), for `NOETL_GSM_CACHE_TTL_SECS` seconds (default
//! 300, at most [`MAX_CACHE_TTL`] = 86400; `0` disables the cache).  Expired
//! entries are purged on every cache access and the cache holds at most
//! [`MAX_CACHE_ENTRIES`] entries (oldest evicted first).  Values are never
//! written to disk, never logged, never part of an error, and print as
//! `<redacted>` in `Debug`.
//!
//! Errors name the alias and the *canonical, validated* reference only.  A
//! value that fails to parse is never echoed (it may be a mistyped secret):
//! the error shows the accepted syntax instead.  Errors never echo a response
//! body or server message either (error bodies can carry secrets), and every
//! response body is capped at [`MAX_RESPONSE_BYTES`] while it is read, before
//! it is classified or decoded.  For a 403 only `error.status` and the
//! `error.details[].reason` codes are read, and only compared against a fixed
//! allowlist to pick a fixed hint (API disabled, quota project, token scope,
//! security policy, missing role); neither they nor any message are ever
//! echoed.
//!
//! **Blocking:** a cache miss fetches on a dedicated OS thread with its own
//! short-lived runtime, and the caller simply joins that thread.  So
//! [`dereference`] (and `local_credentials::resolve`) block the *calling
//! thread* until the fetch finishes, bounded by the timeouts (10 s for the
//! token, 15 s per request, 30 s overall).  This is safe from any context: a
//! plain thread, a current- or multi-thread runtime task, a `LocalSet`,
//! `spawn_blocking`, or `block_in_place` + `block_on`.  The known trade-off:
//! called from an async task, it holds that executor thread for the duration
//! of the fetch.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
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

/// Largest accepted [`CACHE_TTL_ENV`]: 24 hours.  A larger value is an error.
pub const MAX_CACHE_TTL: Duration = Duration::from_secs(86_400);

/// Most entries the in-memory cache holds; beyond this the oldest entry is
/// evicted.
pub const MAX_CACHE_ENTRIES: usize = 256;

/// Largest response body read from Secret Manager (payloads are at most
/// 64 KiB, so anything far larger is not a well-formed `:access` response).
/// Applies to success and error responses alike.
pub const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// The production Secret Manager endpoint.  Deliberately not configurable.
const SECRET_MANAGER_BASE_URL: &str = "https://secretmanager.googleapis.com";

/// Per-request timeout for the `:access` call.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// TCP/TLS connect timeout for the `:access` call.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Upper bound on obtaining the ADC access token (the provider chain may
/// probe an unreachable metadata server).
const TOKEN_TIMEOUT: Duration = Duration::from_secs(10);
/// Upper bound on one whole fetch (ADC token + request).
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the private runtime may wait for leftover background tasks once
/// the fetch has finished.
const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

/// Environment variable naming the quota project explicitly.
const QUOTA_PROJECT_ENV: &str = "GOOGLE_CLOUD_QUOTA_PROJECT";
/// Header carrying the quota project on a REST call.
const QUOTA_PROJECT_HEADER: &str = "x-goog-user-project";
/// Largest ADC file read when looking for `quota_project_id`.
const MAX_ADC_FILE_BYTES: u64 = 64 * 1024;
/// The gcloud ADC file name inside the gcloud config directory.
const ADC_FILE_NAME: &str = "application_default_credentials.json";

const EXPECTED_FORMS: &str =
    "expected gsm://projects/<project>/secrets/<name>/versions/<version|latest> or gsm://<project>/<name>";

/// Whether a credential value (after trimming) is a Secret Manager reference.
pub fn is_reference(value: &str) -> bool {
    value.trim_start().starts_with(GSM_PREFIX)
}

/// A parsed, validated Secret Manager reference.  Not secret.
///
/// The fields are private: a `SecretRef` only comes from [`parse_reference`]
/// or [`SecretRef::new`], both of which validate every segment, so one can
/// never name anything but a single `.../versions/<v>:access` URL.  A struct
/// literal does not compile outside this module:
///
/// ```compile_fail
/// let r = noetl_executor::gsm_credentials::SecretRef {
///     project: "p".to_string(),
///     secret: "s?x=1".to_string(),
///     version: "latest".to_string(),
/// };
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SecretRef {
    project: String,
    secret: String,
    /// `latest` or a decimal version number.
    version: String,
}

impl SecretRef {
    /// A reference from its segments, validated like [`parse_reference`].
    /// The error never echoes the segments.
    pub fn new(project: &str, secret: &str, version: &str) -> Result<Self> {
        if !segments_valid(project, secret, version) {
            return Err(malformed_reference());
        }
        Ok(Self {
            project: project.to_string(),
            secret: secret.to_string(),
            version: version.to_string(),
        })
    }

    pub fn project(&self) -> &str {
        &self.project
    }

    pub fn secret(&self) -> &str {
        &self.secret
    }

    /// `latest` or a decimal version number.
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Re-check every segment (defence in depth before building a URL).
    fn is_valid(&self) -> bool {
        segments_valid(&self.project, &self.secret, &self.version)
    }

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

fn segments_valid(project: &str, secret: &str, version: &str) -> bool {
    valid_project(project) && valid_secret(secret) && valid_version(version)
}

/// The parse error.  Deliberately does not include the rejected text: a
/// value that is not a valid reference may be a mistyped secret.
fn malformed_reference() -> anyhow::Error {
    anyhow::anyhow!("invalid Secret Manager reference (value not shown): {}", EXPECTED_FORMS)
}

/// Parse a `gsm://` reference (surrounding whitespace is ignored).
///
/// Accepts exactly the two forms in the module docs; any other shape, an
/// empty segment, or a character outside a segment's alphabet (so `/`, `?`,
/// `#`, `%`, `@`, whitespace and `..` can never reach the request URL) is an
/// error naming the expected forms, never the input.
pub fn parse_reference(reference: &str) -> Result<SecretRef> {
    let reference = reference.trim();
    let rest = reference.strip_prefix(GSM_PREFIX).ok_or_else(malformed_reference)?;
    let parts: Vec<&str> = rest.split('/').collect();
    match parts.as_slice() {
        ["projects", project, "secrets", secret, "versions", version] => SecretRef::new(project, secret, version),
        [project, secret] => SecretRef::new(project, secret, "latest"),
        _ => Err(malformed_reference()),
    }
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
    /// Obtaining the ADC access token took longer than its own timeout.
    AdcTimeout,
    /// 401 / UNAUTHENTICATED.
    Unauthorized,
    /// 403 / PERMISSION_DENIED (missing role, or a reason not on the allowlist).
    PermissionDenied,
    /// 403 with reason SERVICE_DISABLED: the Secret Manager API is not enabled.
    ApiDisabled,
    /// 403 with reason USER_PROJECT_DENIED: no usable quota project for
    /// user ADC.
    QuotaProject,
    /// 403 with reason ACCESS_TOKEN_SCOPE_INSUFFICIENT: the ADC token lacks
    /// the cloud-platform scope.
    TokenScope,
    /// 403 with reason SECURITY_POLICY_VIOLATED: an organization security
    /// policy (for example a VPC Service Controls perimeter) blocked the call.
    PolicyDenied,
    /// 404 / NOT_FOUND.
    NotFound,
    /// FAILED_PRECONDITION: the version is disabled or destroyed.
    VersionUnavailable,
    /// 429 / 5xx: retry later.
    Transient(u16),
    /// Any other non-success status (redirects are not followed).
    Status(u16),
    Timeout,
    Connect,
    Transport,
    /// The response body exceeds [`MAX_RESPONSE_BYTES`].
    ResponseTooLarge,
    /// A 200 response that is not a well-formed `:access` body.
    MalformedResponse,
    /// The payload is not valid UTF-8.
    NotUtf8,
    /// A reference failed re-validation before its URL was built.
    InvalidReference,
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
            GsmError::AdcTimeout => write!(
                f,
                "no Application Default Credentials (no access token within {} s; none are configured \
                 or the metadata server is unreachable): {}",
                TOKEN_TIMEOUT.as_secs(),
                ADC_ADVICE
            ),
            GsmError::Unauthorized => f.write_str(
                "Secret Manager rejected the access token (401: invalid or expired); refresh it with `gcloud auth application-default login`",
            ),
            GsmError::PermissionDenied => f.write_str(
                "permission denied (403): grant roles/secretmanager.secretAccessor on the secret (and enable the Secret Manager API on the project)",
            ),
            GsmError::ApiDisabled => f.write_str(
                "permission denied (403): the Secret Manager API is not enabled; enable secretmanager.googleapis.com \
                 on the project (`gcloud services enable secretmanager.googleapis.com --project <project>`; with user \
                 credentials this may be the ADC quota project rather than the secret's project)",
            ),
            GsmError::QuotaProject => f.write_str(
                "permission denied (403): the user credentials have no usable quota project (the ADC \
                 quota project is sent automatically when one is configured); run `gcloud auth \
                 application-default set-quota-project <project>` or set GOOGLE_CLOUD_QUOTA_PROJECT \
                 (you need serviceusage.services.use on that project)",
            ),
            GsmError::TokenScope => f.write_str(
                "permission denied (403): the ADC access token lacks the cloud-platform scope; re-run \
                 `gcloud auth application-default login`",
            ),
            GsmError::PolicyDenied => f.write_str(
                "permission denied (403): blocked by an organization security policy such as a VPC \
                 Service Controls perimeter; ask the project administrator",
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
            GsmError::ResponseTooLarge => write!(
                f,
                "Secret Manager response exceeds {} bytes; not read",
                MAX_RESPONSE_BYTES
            ),
            GsmError::MalformedResponse => f.write_str("Secret Manager returned a malformed response"),
            GsmError::NotUtf8 => f.write_str("the secret payload is not valid UTF-8 text"),
            GsmError::InvalidReference => f.write_str("internal error: refusing an unvalidated Secret Manager reference"),
            GsmError::Internal => f.write_str("internal error: the Secret Manager fetch could not run"),
        }
    }
}

impl std::error::Error for GsmError {}

/// Classify the text of a noetl-tools `GcpAuth` token error.
///
/// noetl-tools reports a provider-chain failure (no credentials found) as
/// `Failed to initialize GCP auth: ...` and a failure of found credentials to
/// yield a token as `Failed to get GCP token: ...`.  Only that fixed prefix
/// is inspected; the rest of the message is never shown.  Anything else is a
/// token failure.
pub(crate) fn classify_token_error(message: &str) -> GsmError {
    if message.contains("Failed to initialize GCP auth") {
        GsmError::NoAdc
    } else {
        GsmError::AdcToken
    }
}

fn classify_transport(e: &reqwest::Error) -> GsmError {
    if e.is_timeout() {
        GsmError::Timeout
    } else if e.is_connect() {
        GsmError::Connect
    } else {
        GsmError::Transport
    }
}

/// The specific 403 for the first `error.details[].reason` on the fixed
/// allowlist, else the generic [`GsmError::PermissionDenied`].  Reasons are
/// only compared, never kept or shown.
fn classify_forbidden(reasons: &[&str]) -> GsmError {
    reasons
        .iter()
        .find_map(|reason| match *reason {
            "SERVICE_DISABLED" => Some(GsmError::ApiDisabled),
            "USER_PROJECT_DENIED" => Some(GsmError::QuotaProject),
            "ACCESS_TOKEN_SCOPE_INSUFFICIENT" => Some(GsmError::TokenScope),
            "SECURITY_POLICY_VIOLATED" => Some(GsmError::PolicyDenied),
            _ => None,
        })
        .unwrap_or(GsmError::PermissionDenied)
}

fn classify_status(code: u16, body: &[u8]) -> GsmError {
    // Only `error.status` and `error.details[].reason` are read, and only
    // compared against known codes; never a message.
    let json = serde_json::from_slice::<serde_json::Value>(body).unwrap_or_default();
    let error = &json["error"];
    let status = error["status"].as_str().unwrap_or_default();
    let reasons: Vec<&str> = error["details"]
        .as_array()
        .map(|details| details.iter().filter_map(|d| d["reason"].as_str()).collect())
        .unwrap_or_default();
    match (code, status) {
        (401, _) | (_, "UNAUTHENTICATED") => GsmError::Unauthorized,
        (403, _) | (_, "PERMISSION_DENIED") => classify_forbidden(&reasons),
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

/// Read at most `cap + 1` bytes of the body: a declared `Content-Length`
/// above `cap` is rejected before reading, and a body that streams past
/// `cap` is rejected as soon as it does.  Runs before the status is looked at.
async fn read_capped(mut response: reqwest::Response, cap: usize) -> Result<Vec<u8>, GsmError> {
    if response.content_length().is_some_and(|n| n > cap as u64) {
        return Err(GsmError::ResponseTooLarge);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| classify_transport(&e))? {
        let room = (cap + 1).saturating_sub(body.len());
        body.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if body.len() > cap {
            return Err(GsmError::ResponseTooLarge);
        }
    }
    Ok(body)
}

/// Knobs of [`access_secret`] that differ between production and tests.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AccessOptions {
    /// Refuse plain-`http` URLs (production); tests talk to an http mock.
    pub(crate) https_only: bool,
    /// Own timeout on obtaining the token.
    pub(crate) token_timeout: Duration,
}

impl AccessOptions {
    pub(crate) const PRODUCTION: AccessOptions = AccessOptions {
        https_only: true,
        token_timeout: TOKEN_TIMEOUT,
    };
}

/// `{base_url}/v1/{canonical}:access`, after re-validating `secret`.
fn access_url(base_url: &str, secret: &SecretRef) -> Result<String, GsmError> {
    if !secret.is_valid() {
        return Err(GsmError::InvalidReference);
    }
    Ok(format!(
        "{}/v1/{}:access",
        base_url.trim_end_matches('/'),
        secret.canonical()
    ))
}

/// `GET {base_url}/v1/{canonical}:access` with the token `token` yields,
/// plus `x-goog-user-project` when `quota_project` yields a valid project id
/// (anything else is silently not sent).
///
/// The production path calls this with the fixed endpoint, ADC,
/// [`adc_quota_project`] and [`AccessOptions::PRODUCTION`]; tests point it at
/// a local mock server.  Redirects are never followed.
pub(crate) async fn access_secret<T, Fut, Q>(
    base_url: &str,
    token: T,
    quota_project: Q,
    secret: &SecretRef,
    options: AccessOptions,
) -> Result<SecretValue, GsmError>
where
    T: FnOnce() -> Fut,
    Fut: Future<Output = Result<String, GsmError>>,
    Q: FnOnce() -> Option<String>,
{
    // Validate before a token is minted.
    let url = access_url(base_url, secret)?;
    let token = tokio::time::timeout(options.token_timeout, token())
        .await
        .map_err(|_| GsmError::AdcTimeout)??;
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .https_only(options.https_only)
        .build()
        .map_err(|_| GsmError::Internal)?;
    let mut request = client.get(url).bearer_auth(token);
    if let Some(project) = quota_project().filter(|p| valid_project(p)) {
        request = request.header(QUOTA_PROJECT_HEADER, project);
    }
    let response = request.send().await.map_err(|e| classify_transport(&e))?;
    let status = response.status();
    let body = read_capped(response, MAX_RESPONSE_BYTES).await?;
    if !status.is_success() {
        return Err(classify_status(status.as_u16(), &body));
    }
    decode_access_body(&body)
}

/// Run `make()`'s future on a dedicated OS thread with its own short-lived
/// current-thread runtime, and wait for it.  Works inside or outside a tokio
/// runtime; blocks the calling thread until the future finishes (bounded by
/// [`FETCH_TIMEOUT`], plus at most [`RUNTIME_SHUTDOWN_TIMEOUT`] for leftover
/// background tasks).
///
/// The wait is a plain `JoinHandle::join`, whatever the caller's context: no
/// `block_in_place` (it panics on a current-thread runtime, and inside a
/// `LocalSet` even when the runtime is multi-threaded), and no runtime-flavour
/// detection.  The trade-off: when called from an async task the executor
/// thread is blocked for the duration of the fetch, so other tasks scheduled
/// on that thread wait too.  The fetch itself never needs the caller's
/// runtime, so this cannot deadlock.
pub(crate) fn on_private_runtime<T, F, Fut>(make: F) -> Result<T, GsmError>
where
    T: Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = Result<T, GsmError>>,
{
    let handle = std::thread::Builder::new()
        .name("noetl-gsm-fetch".to_string())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| GsmError::Internal)?;
            let out = runtime.block_on(async move {
                tokio::time::timeout(FETCH_TIMEOUT, make())
                    .await
                    .unwrap_or(Err(GsmError::Timeout))
            });
            runtime.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT);
            out
        })
        .map_err(|_| GsmError::Internal)?;
    handle.join().map_err(|_| GsmError::Internal)?
}

/// The ADC quota project, if one is configured and valid:
/// `GOOGLE_CLOUD_QUOTA_PROJECT`, else `quota_project_id` from the ADC file.
/// Anything missing, unreadable or invalid yields `None`; nothing is ever
/// reported, so the file's contents never reach an error or a log.
pub(crate) fn adc_quota_project() -> Option<String> {
    let env = |name: &str| std::env::var_os(name).map(std::path::PathBuf::from);
    quota_project_from(std::env::var(QUOTA_PROJECT_ENV).ok().as_deref(), || {
        let path = adc_file_path(
            env("GOOGLE_APPLICATION_CREDENTIALS"),
            env("CLOUDSDK_CONFIG"),
            default_gcloud_config_dir(),
        )?;
        read_quota_project_id(&path)
    })
}

/// The first valid of the explicit `env_value` and the one `from_file`
/// yields (only consulted when the explicit one is missing or invalid).
fn quota_project_from(env_value: Option<&str>, from_file: impl FnOnce() -> Option<String>) -> Option<String> {
    env_value
        .map(str::trim)
        .filter(|p| valid_project(p))
        .map(str::to_string)
        .or_else(|| from_file().filter(|p| valid_project(p)))
}

/// The ADC file: `GOOGLE_APPLICATION_CREDENTIALS`, else the gcloud ADC file
/// in `CLOUDSDK_CONFIG`, else in the default gcloud config directory.  Empty
/// values count as unset.
fn adc_file_path(
    credentials: Option<std::path::PathBuf>,
    cloudsdk_config: Option<std::path::PathBuf>,
    default_config_dir: Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    let set = |p: Option<std::path::PathBuf>| p.filter(|p| !p.as_os_str().is_empty());
    set(credentials).or_else(|| {
        set(cloudsdk_config)
            .or_else(|| set(default_config_dir))
            .map(|d| d.join(ADC_FILE_NAME))
    })
}

/// `$HOME/.config/gcloud` (`%APPDATA%\gcloud` on Windows).
fn default_gcloud_config_dir() -> Option<std::path::PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("APPDATA").map(std::path::PathBuf::from);
    #[cfg(not(windows))]
    let base = std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config"));
    base.filter(|b| !b.as_os_str().is_empty()).map(|b| b.join("gcloud"))
}

/// `quota_project_id` from the JSON file at `path` (at most
/// [`MAX_ADC_FILE_BYTES`] read), unvalidated; `None` on any failure.
fn read_quota_project_id(path: &std::path::Path) -> Option<String> {
    use std::io::Read as _;
    let mut raw = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_ADC_FILE_BYTES + 1)
        .read_to_end(&mut raw)
        .ok()?;
    if raw.len() as u64 > MAX_ADC_FILE_BYTES {
        return None;
    }
    quota_project_id_from_json(&raw)
}

fn quota_project_id_from_json(raw: &[u8]) -> Option<String> {
    let json: serde_json::Value = serde_json::from_slice(raw).ok()?;
    json.get("quota_project_id")?.as_str().map(str::to_string)
}

static FETCHES: AtomicU64 = AtomicU64::new(0);

/// How many times [`fetch`] has gone to Secret Manager in this process
/// (cache hits do not count).  For diagnostics and the live test.
pub fn fetch_count() -> u64 {
    FETCHES.load(Ordering::SeqCst)
}

/// Fetch `secret` from Secret Manager with Application Default Credentials.
///
/// Synchronous: it runs on its own thread and runtime (a fresh [`GcpAuth`]
/// and HTTP client per call, nothing kept across runtimes) and blocks the
/// calling thread for up to the timeouts (10 s for the token, 15 s per
/// request, 30 s overall).  HTTPS only, no redirects.  Not cached;
/// [`dereference`] adds the cache.
pub fn fetch(secret: &SecretRef) -> Result<SecretValue, GsmError> {
    FETCHES.fetch_add(1, Ordering::SeqCst);
    let secret = secret.clone();
    on_private_runtime(move || async move {
        let auth = GcpAuth::new();
        access_secret(
            SECRET_MANAGER_BASE_URL,
            || async {
                auth.get_default_token()
                    .await
                    .map_err(|e| classify_token_error(&e.to_string()))
            },
            adc_quota_project,
            &secret,
            AccessOptions::PRODUCTION,
        )
        .await
    })
}

#[derive(Debug)]
struct CacheEntry {
    value: SecretValue,
    expires: Instant,
    /// Insertion order, for evicting the oldest entry.
    seq: u64,
}

/// In-memory cache of fetched values with an injectable clock.  Expired
/// entries are dropped on every `get`/`put`; at most [`MAX_CACHE_ENTRIES`]
/// are kept.
#[derive(Debug, Default)]
pub(crate) struct Cache {
    entries: HashMap<String, CacheEntry>,
    next_seq: u64,
}

impl Cache {
    fn purge_expired(&mut self, now: Instant) {
        self.entries.retain(|_, e| now < e.expires);
    }

    /// The live entry for `key` at `now`, if any (purging expired entries).
    pub(crate) fn get(&mut self, key: &str, now: Instant) -> Option<SecretValue> {
        self.purge_expired(now);
        self.entries.get(key).map(|e| e.value.clone())
    }

    /// Store `value` until `now + ttl`.  A zero `ttl`, or one whose expiry
    /// does not fit in an `Instant`, stores nothing and drops any old entry.
    pub(crate) fn put(&mut self, key: &str, value: SecretValue, now: Instant, ttl: Duration) {
        self.purge_expired(now);
        let expires = match now.checked_add(ttl) {
            Some(expires) if !ttl.is_zero() => expires,
            _ => {
                self.entries.remove(key);
                return;
            }
        };
        let seq = self.next_seq;
        self.next_seq += 1;
        self.entries.insert(key.to_string(), CacheEntry { value, expires, seq });
        while self.entries.len() > MAX_CACHE_ENTRIES {
            let oldest = self.entries.iter().min_by_key(|(_, e)| e.seq).map(|(k, _)| k.clone());
            match oldest {
                Some(k) => {
                    self.entries.remove(&k);
                }
                None => break,
            }
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

fn global_cache() -> &'static Mutex<Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Cache::default()))
}

/// The cache TTL from the raw value of [`CACHE_TTL_ENV`]: a whole number of
/// seconds from 0 to [`MAX_CACHE_TTL`].  The error does not echo a value
/// that is not a number.
pub(crate) fn cache_ttl_from(raw: Option<&str>) -> Result<Duration> {
    let Some(v) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(DEFAULT_CACHE_TTL);
    };
    let secs = v.parse::<u64>().map_err(|_| {
        anyhow::anyhow!(
            "{} must be a whole number of seconds from 0 to {} (0 disables the Secret Manager cache)",
            CACHE_TTL_ENV,
            MAX_CACHE_TTL.as_secs()
        )
    })?;
    if secs > MAX_CACHE_TTL.as_secs() {
        anyhow::bail!(
            "{} is {} seconds, above the maximum of {} (24 hours)",
            CACHE_TTL_ENV,
            secs,
            MAX_CACHE_TTL.as_secs()
        );
    }
    Ok(Duration::from_secs(secs))
}

/// Signature of a fetcher: the real [`fetch`], or a test stand-in.
pub(crate) type Fetcher<'a> = &'a dyn Fn(&SecretRef) -> Result<SecretValue, GsmError>;

/// Dereference the reference `reference` held by credential `alias` with the
/// real fetcher.  See [`dereference_with`].
pub fn dereference(alias: &str, reference: &str) -> Result<String> {
    dereference_with(alias, reference, &fetch)
}

/// Dereference once with the process-wide cache and the TTL from
/// [`CACHE_TTL_ENV`].  See [`dereference_in`].
pub(crate) fn dereference_with(alias: &str, reference: &str, fetcher: Fetcher<'_>) -> Result<String> {
    let ttl_raw = std::env::var(CACHE_TTL_ENV).ok();
    dereference_in(alias, reference, ttl_raw.as_deref(), fetcher, global_cache())
}

/// Parse `reference`, serve it from `cache` when live, else call `fetcher`
/// and cache the result.  Errors name `alias` and, once it has parsed, the
/// canonical reference; never the raw value.  The returned value is not
/// trimmed and never followed if it is itself a `gsm://` reference.
pub(crate) fn dereference_in(
    alias: &str,
    reference: &str,
    ttl_raw: Option<&str>,
    fetcher: Fetcher<'_>,
    cache: &Mutex<Cache>,
) -> Result<String> {
    let secret = parse_reference(reference).map_err(|e| anyhow::anyhow!("credential `{}`: {}", alias, e))?;
    let ttl = cache_ttl_from(ttl_raw).map_err(|e| anyhow::anyhow!("credential `{}` ({}): {}", alias, secret, e))?;
    let key = secret.canonical();
    if !ttl.is_zero() {
        if let Some(hit) = lock(cache).get(&key, Instant::now()) {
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
    lock(cache).put(&key, value, Instant::now(), ttl);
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

    const TEST_OPTS: AccessOptions = AccessOptions {
        https_only: false,
        token_timeout: Duration::from_secs(5),
    };

    fn r(p: &str, s: &str, v: &str) -> SecretRef {
        SecretRef::new(p, s, v).unwrap()
    }

    fn b64(s: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(s)
    }

    async fn ok_token() -> Result<String, GsmError> {
        Ok("test-token".to_string())
    }

    fn no_quota() -> Option<String> {
        None
    }

    fn fresh_cache() -> Mutex<Cache> {
        Mutex::new(Cache::default())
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
        let short = parse_reference("gsm://my-project/api_token").unwrap();
        assert_eq!(short, r("my-project", "api_token", "latest"));
        assert_eq!(
            (short.project(), short.secret(), short.version()),
            ("my-project", "api_token", "latest")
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
            "gsm://user@my-project/s",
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

    /// Malformed values of every shape carry a marker standing in for a
    /// secret; no rendering of the parse error, nor of the dereference error
    /// wrapping it, may contain it (or any other part of the input).
    #[test]
    fn malformed_reference_errors_never_echo_the_value() {
        let shapes = [
            format!("gsm://p/s?token={MARKER}"),
            format!("gsm://p/s#{MARKER}"),
            format!("gsm://p/s/{MARKER}"),
            format!("gsm://projects/p/secrets/s/versions/latest/{MARKER}"),
            format!("gsm://p/s {MARKER}"),
            format!("gsm://p/{MARKER} tail"),
            format!("gsm://p/s\n{MARKER}"),
            format!("gsm://user:{MARKER}@p/s"),
            format!("gsm://{MARKER}%2Fx/s"),
            format!("gsm:/{MARKER}"),
        ];
        for bad in &shapes {
            let err = parse_reference(bad).unwrap_err();
            let wrapped = dereference_in("redact-alias", bad, None, &|_| unreachable!(), &fresh_cache()).unwrap_err();
            for text in [
                format!("{err}"),
                format!("{err:?}"),
                format!("{err:#}"),
                format!("{wrapped}"),
                format!("{wrapped:?}"),
                format!("{wrapped:#}"),
            ] {
                assert!(!text.contains(MARKER), "{bad:?} leaked: {text}");
                assert!(!text.contains("token="), "{bad:?} leaked: {text}");
                assert!(text.contains("gsm://<project>/<name>"), "{text}");
            }
            assert!(format!("{wrapped}").contains("redact-alias"));
        }
    }

    #[test]
    fn secret_ref_constructor_validates() {
        assert_eq!(r("p", "s", "3").canonical(), "projects/p/secrets/s/versions/3");
        for (p, s, v) in [
            ("p/x", "s", "latest"),
            ("p", "s?x=1", "latest"),
            ("p", "s", "latest#f"),
            ("p", "s", "1/../2"),
            ("..", "s", "latest"),
            ("", "s", "latest"),
            ("p", "", "latest"),
            ("p", "s", ""),
            ("p", &format!("s{MARKER} "), "latest"),
        ] {
            let err = SecretRef::new(p, s, v).unwrap_err();
            assert!(!format!("{err:#}").contains(MARKER), "{err:#}");
        }
    }

    /// Even a `SecretRef` built around the constructor (only possible inside
    /// this module) is re-validated before any URL or token exists.
    #[tokio::test]
    async fn unvalidated_ref_is_rejected_before_any_request() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        for (p, s, v) in [
            ("p", "s?x=1", "latest"),
            ("p/../q", "s", "latest"),
            ("p", "s", "latest/../../x"),
        ] {
            let forged = SecretRef {
                project: p.into(),
                secret: s.into(),
                version: v.into(),
            };
            assert_eq!(access_url(&server.uri(), &forged), Err(GsmError::InvalidReference));
            let err = access_secret(
                &server.uri(),
                || async { panic!("no token may be minted for an invalid reference") },
                no_quota,
                &forged,
                TEST_OPTS,
            )
            .await
            .unwrap_err();
            assert_eq!(err, GsmError::InvalidReference);
        }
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
    fn expired_entries_are_removed_not_just_hidden() {
        let mut cache = Cache::default();
        let t0 = Instant::now();
        cache.put("short", SecretValue::new(MARKER.into()), t0, Duration::from_secs(5));
        cache.put("long", SecretValue::new("keep".into()), t0, Duration::from_secs(60));
        assert_eq!(cache.len(), 2);
        // A get for another key purges the expired one.
        assert!(cache.get("long", t0 + Duration::from_secs(6)).is_some());
        assert_eq!(cache.len(), 1);
        assert!(!format!("{cache:?}").contains(MARKER));
        // A put purges too.
        cache.put(
            "other",
            SecretValue::new("x".into()),
            t0 + Duration::from_secs(61),
            Duration::from_secs(5),
        );
        assert_eq!(cache.len(), 1);
        assert!(cache.get("long", t0 + Duration::from_secs(61)).is_none());
    }

    #[test]
    fn cache_is_capped_and_evicts_oldest() {
        let mut cache = Cache::default();
        let t0 = Instant::now();
        for i in 0..(MAX_CACHE_ENTRIES + 10) {
            cache.put(
                &format!("k{i}"),
                SecretValue::new(format!("v{i}")),
                t0,
                Duration::from_secs(60),
            );
        }
        assert_eq!(cache.len(), MAX_CACHE_ENTRIES);
        for i in 0..10 {
            assert!(cache.get(&format!("k{i}"), t0).is_none(), "k{i} should be evicted");
        }
        assert!(cache.get("k10", t0).is_some());
        assert!(cache.get(&format!("k{}", MAX_CACHE_ENTRIES + 9), t0).is_some());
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
    fn overflowing_ttl_does_not_panic() {
        let mut cache = Cache::default();
        let t0 = Instant::now();
        cache.put("k", SecretValue::new("v".into()), t0, Duration::MAX);
        cache.put("k2", SecretValue::new("v".into()), t0, Duration::from_secs(u64::MAX));
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn cache_ttl_parsing() {
        assert_eq!(cache_ttl_from(None).unwrap(), DEFAULT_CACHE_TTL);
        assert_eq!(cache_ttl_from(Some(" ")).unwrap(), DEFAULT_CACHE_TTL);
        assert_eq!(cache_ttl_from(Some("0")).unwrap(), Duration::ZERO);
        assert_eq!(cache_ttl_from(Some("60")).unwrap(), Duration::from_secs(60));
        assert_eq!(cache_ttl_from(Some("86400")).unwrap(), MAX_CACHE_TTL);
        let err = cache_ttl_from(Some("5m")).unwrap_err().to_string();
        assert!(err.contains(CACHE_TTL_ENV), "{err}");
        let err = cache_ttl_from(Some("86401")).unwrap_err().to_string();
        assert!(err.contains(CACHE_TTL_ENV) && err.contains("86400"), "{err}");
        let err = cache_ttl_from(Some(&u64::MAX.to_string())).unwrap_err().to_string();
        assert!(err.contains("maximum of 86400"), "{err}");
    }

    /// A TTL of u64::MAX used to panic on `Instant + Duration` after a
    /// successful fetch; now it is rejected up front, naming the variable,
    /// the alias and the canonical reference, and nothing is fetched.
    #[test]
    fn ttl_errors_name_variable_alias_and_canonical_ref() {
        let max = u64::MAX.to_string();
        for raw in [max.as_str(), "86401", "abc"] {
            let err = dereference_in(
                "ttl-alias",
                " gsm://ttl-proj/s ",
                Some(raw),
                &|_| unreachable!("no fetch with an invalid TTL"),
                &fresh_cache(),
            )
            .unwrap_err()
            .to_string();
            assert!(
                err.contains(CACHE_TTL_ENV)
                    && err.contains("ttl-alias")
                    && err.contains("gsm://projects/ttl-proj/secrets/s/versions/latest"),
                "{err}"
            );
        }
    }

    #[test]
    fn long_and_short_forms_share_a_cache_entry() {
        use std::sync::atomic::AtomicUsize;
        let calls = AtomicUsize::new(0);
        let fetcher = |s: &SecretRef| {
            calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(s.canonical(), "projects/cache-share/secrets/s/versions/latest");
            Ok(SecretValue::new("shared".into()))
        };
        let cache = fresh_cache();
        let a = dereference_in("a", "gsm://cache-share/s", None, &fetcher, &cache).unwrap();
        let b = dereference_in(
            "b",
            "gsm://projects/cache-share/secrets/s/versions/latest",
            None,
            &fetcher,
            &cache,
        )
        .unwrap();
        assert_eq!((a.as_str(), b.as_str()), ("shared", "shared"));
        assert_eq!(calls.load(Ordering::SeqCst), 1, "second form must hit the cache");
    }

    #[test]
    fn fetched_reference_is_not_followed() {
        let fetcher = |s: &SecretRef| {
            assert_eq!(s.secret(), "outer");
            Ok(SecretValue::new("gsm://no-follow/inner".into()))
        };
        assert_eq!(
            dereference_in("a", "gsm://no-follow/outer", None, &fetcher, &fresh_cache()).unwrap(),
            "gsm://no-follow/inner"
        );
    }

    #[test]
    fn errors_are_not_cached_and_name_alias_and_ref() {
        let cache = fresh_cache();
        let err = dereference_in(
            "my-alias",
            "gsm://err-nocache/s",
            None,
            &|_| Err(GsmError::NotFound),
            &cache,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("my-alias") && err.contains("gsm://projects/err-nocache/secrets/s/versions/latest"),
            "{err}"
        );
        let ok = dereference_in(
            "my-alias",
            "gsm://err-nocache/s",
            None,
            &|_| Ok(SecretValue::new("v".into())),
            &cache,
        );
        assert_eq!(ok.unwrap(), "v");
    }

    #[test]
    fn malformed_reference_error_names_alias() {
        let err = dereference_in("pg-main", "gsm://bad/../x", None, &|_| unreachable!(), &fresh_cache())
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

    // ---- token errors ----

    /// The exact texts noetl-tools 6.1.3 `GcpAuth` produces (wrapped in its
    /// `ToolError::Auth` display prefix).
    #[test]
    fn token_error_classification() {
        for msg in [
            "Failed to initialize GCP auth: no credentials found",
            "Authentication error: Failed to initialize GCP auth: could not find default credentials",
        ] {
            assert_eq!(classify_token_error(msg), GsmError::NoAdc, "{msg}");
        }
        for msg in [
            "Failed to get GCP token: invalid_grant",
            "Authentication error: Failed to get GCP token: request failed",
            "Authentication error: GCP provider not initialized",
            "",
        ] {
            assert_eq!(classify_token_error(msg), GsmError::AdcToken, "{msg}");
        }
    }

    #[tokio::test]
    async fn token_that_never_completes_times_out_with_adc_advice() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let opts = AccessOptions {
            https_only: false,
            token_timeout: Duration::from_millis(50),
        };
        let err = access_secret(
            &server.uri(),
            std::future::pending::<Result<String, GsmError>>,
            no_quota,
            &r("p", "s", "1"),
            opts,
        )
        .await
        .unwrap_err();
        assert_eq!(err, GsmError::AdcTimeout);
        let text = err.to_string();
        assert!(
            text.contains("no Application Default Credentials")
                && text.contains("gcloud auth application-default login")
                && !text.contains("retry"),
            "{text}"
        );
    }

    // ---- HTTP ----

    async fn access(server: &MockServer, secret: &SecretRef) -> Result<SecretValue, GsmError> {
        access_secret(&server.uri(), ok_token, no_quota, secret, TEST_OPTS).await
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
        let err = access_secret(
            &server.uri(),
            || async { Err(GsmError::NoAdc) },
            no_quota,
            &r("p", "s", "1"),
            TEST_OPTS,
        )
        .await
        .unwrap_err();
        assert_eq!(err, GsmError::NoAdc);
        let text = err.to_string();
        assert!(
            text.contains("gcloud auth application-default login") && text.contains("GOOGLE_APPLICATION_CREDENTIALS"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn https_only_refuses_plain_http() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let opts = AccessOptions {
            https_only: true,
            ..TEST_OPTS
        };
        let err = access_secret(&server.uri(), ok_token, no_quota, &r("p", "s", "1"), opts)
            .await
            .unwrap_err();
        assert_eq!(err, GsmError::Transport);
        let production = std::hint::black_box(AccessOptions::PRODUCTION);
        assert!(production.https_only);
        assert_eq!(production.token_timeout, TOKEN_TIMEOUT);
    }

    #[tokio::test]
    async fn redirects_are_not_followed() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/projects/p/secrets/s/versions/1:access"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", format!("{}/elsewhere", server.uri())))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/elsewhere"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "payload": {"data": b64(b"followed")}
            })))
            .expect(0)
            .mount(&server)
            .await;
        let err = access(&server, &r("p", "s", "1")).await.unwrap_err();
        assert_eq!(err, GsmError::Status(302));
    }

    /// The `x-goog-user-project` header the mock received on its one request.
    async fn sent_quota_header<Q: FnOnce() -> Option<String>>(quota: Q) -> Option<String> {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/projects/p/secrets/s/versions/1:access"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "payload": {"data": b64(b"v")}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let got = access_secret(&server.uri(), ok_token, quota, &r("p", "s", "1"), TEST_OPTS)
            .await
            .unwrap();
        assert_eq!(got.expose(), "v");
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        requests[0]
            .headers
            .get(QUOTA_PROJECT_HEADER)
            .map(|v| v.to_str().unwrap().to_string())
    }

    #[tokio::test]
    async fn quota_project_is_sent_as_user_project_header() {
        assert_eq!(
            sent_quota_header(|| Some("billing-proj".to_string())).await.as_deref(),
            Some("billing-proj")
        );
    }

    #[tokio::test]
    async fn no_quota_project_sends_no_header() {
        assert_eq!(sent_quota_header(no_quota).await, None);
    }

    #[tokio::test]
    async fn invalid_quota_project_is_not_sent() {
        for bad in [
            "",
            "bad project",
            "p\r\nx-evil: 1",
            "../x",
            "p/q",
            &"a".repeat(129),
            "proj\u{e9}",
        ] {
            let bad = bad.to_string();
            assert_eq!(sent_quota_header(move || Some(bad)).await, None);
        }
    }

    #[test]
    fn quota_project_discovery_order_and_validation() {
        let file = || Some("from-file".to_string());
        assert_eq!(quota_project_from(Some("from-env"), file).as_deref(), Some("from-env"));
        assert_eq!(
            quota_project_from(Some(" from-env \n"), file).as_deref(),
            Some("from-env")
        );
        assert_eq!(quota_project_from(None, file).as_deref(), Some("from-file"));
        assert_eq!(quota_project_from(Some(""), file).as_deref(), Some("from-file"));
        assert_eq!(
            quota_project_from(Some("bad value"), file).as_deref(),
            Some("from-file")
        );
        assert_eq!(quota_project_from(None, || Some("bad/value".into())), None);
        assert_eq!(quota_project_from(None, || None), None);
        // The file is not consulted when the explicit value is valid.
        assert_eq!(
            quota_project_from(Some("from-env"), || unreachable!()).as_deref(),
            Some("from-env")
        );
    }

    #[test]
    fn adc_file_path_precedence() {
        use std::path::PathBuf;
        let p = |s: &str| Some(PathBuf::from(s));
        assert_eq!(
            adc_file_path(p("/k.json"), p("/cfg"), p("/home/.config/gcloud")),
            p("/k.json")
        );
        assert_eq!(
            adc_file_path(None, p("/cfg"), p("/home/.config/gcloud")),
            Some(PathBuf::from("/cfg").join(ADC_FILE_NAME))
        );
        assert_eq!(
            adc_file_path(p(""), p(""), p("/home/.config/gcloud")),
            Some(PathBuf::from("/home/.config/gcloud").join(ADC_FILE_NAME))
        );
        assert_eq!(adc_file_path(None, None, None), None);
    }

    #[test]
    fn quota_project_id_is_read_from_the_adc_file() {
        let dir = std::env::temp_dir().join(format!("noetl-gsm-adc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, body: &[u8]| {
            let path = dir.join(name);
            std::fs::write(&path, body).unwrap();
            path
        };
        let good = write(
            "good.json",
            br#"{"type":"authorized_user","client_secret":"LEAKMARKER","quota_project_id":"qp-1"}"#,
        );
        assert_eq!(read_quota_project_id(&good).as_deref(), Some("qp-1"));
        let none = write("none.json", br#"{"type":"authorized_user"}"#);
        assert_eq!(read_quota_project_id(&none), None);
        let not_string = write("num.json", br#"{"quota_project_id": 7}"#);
        assert_eq!(read_quota_project_id(&not_string), None);
        let garbage = write("garbage.json", b"not json LEAKMARKER");
        assert_eq!(read_quota_project_id(&garbage), None);
        let huge = write("huge.json", &vec![b' '; MAX_ADC_FILE_BYTES as usize + 1]);
        assert_eq!(read_quota_project_id(&huge), None);
        assert_eq!(read_quota_project_id(&dir.join("missing.json")), None);
        assert_eq!(read_quota_project_id(&dir), None);
        let _ = std::fs::remove_dir_all(&dir);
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

    /// A 403 shaped like the real API's: `error.status` plus an ErrorInfo
    /// detail carrying `reason`, metadata and a message with a marker.
    fn forbidden(reasons: &[&str]) -> ResponseTemplate {
        let details: Vec<serde_json::Value> = reasons
            .iter()
            .map(|reason| {
                serde_json::json!({
                    "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                    "reason": reason,
                    "domain": "googleapis.com",
                    "metadata": {"service": "secretmanager.googleapis.com", "consumer": format!("projects/{MARKER}")}
                })
            })
            .collect();
        ResponseTemplate::new(403).set_body_json(serde_json::json!({
            "error": {
                "code": 403,
                "status": "PERMISSION_DENIED",
                "message": format!("denied {MARKER}"),
                "details": details
            }
        }))
    }

    const REASONS: [&str; 4] = [
        "SERVICE_DISABLED",
        "USER_PROJECT_DENIED",
        "ACCESS_TOKEN_SCOPE_INSUFFICIENT",
        "SECURITY_POLICY_VIOLATED",
    ];

    #[tokio::test]
    async fn forbidden_reason_service_disabled() {
        let e = respond(forbidden(&["SERVICE_DISABLED"])).await.unwrap_err();
        assert_eq!(e, GsmError::ApiDisabled);
        let t = e.to_string();
        assert!(
            t.contains("secretmanager.googleapis.com") && t.contains("gcloud services enable"),
            "{t}"
        );
    }

    #[tokio::test]
    async fn forbidden_reason_user_project_denied() {
        let e = respond(forbidden(&["USER_PROJECT_DENIED"])).await.unwrap_err();
        assert_eq!(e, GsmError::QuotaProject);
        let t = e.to_string();
        assert!(
            t.contains("gcloud auth application-default set-quota-project <project>")
                && t.contains("GOOGLE_CLOUD_QUOTA_PROJECT")
                && t.contains("sent automatically")
                && t.contains("serviceusage.services.use"),
            "{t}"
        );
    }

    #[tokio::test]
    async fn forbidden_reason_token_scope_insufficient() {
        let e = respond(forbidden(&["ACCESS_TOKEN_SCOPE_INSUFFICIENT"]))
            .await
            .unwrap_err();
        assert_eq!(e, GsmError::TokenScope);
        let t = e.to_string();
        assert!(
            t.contains("cloud-platform") && t.contains("gcloud auth application-default login"),
            "{t}"
        );
    }

    #[tokio::test]
    async fn forbidden_reason_security_policy_violated() {
        let e = respond(forbidden(&["SECURITY_POLICY_VIOLATED"])).await.unwrap_err();
        assert_eq!(e, GsmError::PolicyDenied);
        let t = e.to_string();
        assert!(
            t.contains("organization security policy")
                && t.contains("ask the project administrator")
                && !t.contains("secretAccessor"),
            "{t}"
        );
    }

    #[tokio::test]
    async fn forbidden_other_reasons_fall_back_to_role_hint() {
        for reasons in [vec!["IAM_PERMISSION_DENIED"], vec![MARKER], vec![]] {
            let e = respond(forbidden(&reasons)).await.unwrap_err();
            assert_eq!(e, GsmError::PermissionDenied, "{reasons:?}");
            assert!(e.to_string().contains("roles/secretmanager.secretAccessor"));
        }
        // Unknown reasons are skipped; the first allowlisted one decides.
        assert_eq!(
            respond(forbidden(&["SOMETHING_ELSE", "USER_PROJECT_DENIED"]))
                .await
                .unwrap_err(),
            GsmError::QuotaProject
        );
        // Malformed `details` shapes never break classification.
        for body in [
            serde_json::json!({"error": {"status": "PERMISSION_DENIED", "details": "SERVICE_DISABLED"}}),
            serde_json::json!({"error": {"status": "PERMISSION_DENIED", "details": [{"reason": 7}, "x"]}}),
            serde_json::json!({"error": {"details": [{"metadata": {"reason": "SERVICE_DISABLED"}}]}}),
        ] {
            assert_eq!(
                respond(ResponseTemplate::new(403).set_body_json(body))
                    .await
                    .unwrap_err(),
                GsmError::PermissionDenied
            );
        }
    }

    /// No 403 error, in any formatting or wrapping, carries the reason codes,
    /// the server message, or the detail metadata.
    #[tokio::test]
    async fn forbidden_errors_never_echo_reasons_or_messages() {
        let mut cases: Vec<Vec<&str>> = REASONS.iter().map(|r| vec![*r]).collect();
        cases.push(vec![MARKER]);
        for reasons in cases {
            let err = respond(forbidden(&reasons)).await.unwrap_err();
            let fetcher = move |_: &SecretRef| Err(err.clone());
            let wrapped =
                dereference_in("reason-alias", "gsm://reason-redact/s", None, &fetcher, &fresh_cache()).unwrap_err();
            for text in [format!("{wrapped}"), format!("{wrapped:#}"), format!("{wrapped:?}")] {
                assert!(!text.contains(MARKER), "leaked: {text}");
                for reason in REASONS {
                    assert!(!text.contains(reason), "reason echoed: {text}");
                }
                assert!(!text.contains("consumer") && !text.contains("ErrorInfo"), "{text}");
            }
        }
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

    /// Oversized bodies with a declared Content-Length are rejected before
    /// reading, for success and error statuses alike.
    #[tokio::test]
    async fn oversized_body_with_content_length_is_rejected() {
        let big = format!(
            "{{\"payload\":{{\"data\":\"{}\"}},\"m\":\"{MARKER}\"}}",
            "A".repeat(MAX_RESPONSE_BYTES)
        );
        for code in [200u16, 500] {
            let err = respond(ResponseTemplate::new(code).set_body_string(big.clone()))
                .await
                .unwrap_err();
            assert_eq!(err, GsmError::ResponseTooLarge, "status {code}");
            assert!(!err.to_string().contains(MARKER));
        }
        // Exactly at the cap is still read (and then judged on content).
        let at_cap = "x".repeat(MAX_RESPONSE_BYTES);
        assert_eq!(
            respond(ResponseTemplate::new(200).set_body_string(at_cap))
                .await
                .unwrap_err(),
            GsmError::MalformedResponse
        );
    }

    /// A chunked body (no Content-Length) that streams past the cap is cut
    /// off once it does, for success and error statuses alike.  The server
    /// would send 8 MiB; the client stops after the cap.
    #[tokio::test]
    async fn oversized_streamed_body_is_cut_off() {
        for status in ["200 OK", "500 Internal Server Error"] {
            let uri = chunked_server(status, 8 * MAX_RESPONSE_BYTES);
            let err = access_secret(&uri, ok_token, no_quota, &r("p", "s", "1"), TEST_OPTS)
                .await
                .unwrap_err();
            assert_eq!(err, GsmError::ResponseTooLarge, "{status}");
        }
    }

    /// A one-shot HTTP/1.1 server on a std thread answering with a chunked
    /// body of `total` bytes of `{`.
    fn chunked_server(status: &'static str, total: usize) -> String {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else { return };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            while reader.read_line(&mut line).map(|n| n > 0).unwrap_or(false) {
                if line == "\r\n" {
                    break;
                }
                line.clear();
            }
            let mut out = stream;
            let head = format!("HTTP/1.1 {status}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n");
            if out.write_all(head.as_bytes()).is_err() {
                return;
            }
            let chunk = vec![b'{'; 64 * 1024];
            let mut sent = 0;
            while sent < total {
                let frame = format!("{:x}\r\n", chunk.len());
                if out.write_all(frame.as_bytes()).is_err()
                    || out.write_all(&chunk).is_err()
                    || out.write_all(b"\r\n").is_err()
                {
                    return;
                }
                sent += chunk.len();
            }
            let _ = out.write_all(b"0\r\n\r\n");
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn connect_failure_is_classified() {
        // Port 9 on localhost: nothing listens there in the test environment.
        let err = access_secret("http://127.0.0.1:9", ok_token, no_quota, &r("p", "s", "1"), TEST_OPTS)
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
            let err = access_secret(&uri, ok_token, no_quota, &r("p", "s", "latest"), TEST_OPTS)
                .await
                .unwrap_err();
            let fetcher = move |_: &SecretRef| Err(err.clone());
            let wrapped =
                dereference_in("redact-alias", "gsm://redact-test/s", None, &fetcher, &fresh_cache()).unwrap_err();
            for text in [format!("{wrapped}"), format!("{wrapped:#}"), format!("{wrapped:?}")] {
                assert!(!text.contains(MARKER), "leaked: {text}");
                assert!(text.contains("redact-alias"), "{text}");
            }
        }
    }

    // ---- private runtime ----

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
        let got = on_private_runtime(move || async move {
            access_secret(&uri, ok_token, no_quota, &r("p", "s", "7"), TEST_OPTS).await
        })
        .unwrap();
        assert_eq!(got.expose(), MARKER);
        assert!(!format!("{got:?}").contains(MARKER));
    }

    #[test]
    fn private_runtime_outside_any_runtime() {
        let got = on_private_runtime(|| async { Ok::<_, GsmError>(5) }).unwrap();
        assert_eq!(got, 5);
    }

    /// A background task left running by the fetch cannot hold the caller
    /// beyond the shutdown timeout.
    #[test]
    fn stuck_background_task_does_not_extend_the_wait() {
        let start = Instant::now();
        let got = on_private_runtime(|| async {
            // A blocking task (like a stuck DNS lookup) that outlives the
            // fetch; dropping the runtime would otherwise wait for it.
            drop(tokio::task::spawn_blocking(|| {
                std::thread::sleep(Duration::from_secs(6))
            }));
            Ok::<_, GsmError>(1)
        })
        .unwrap();
        assert_eq!(got, 1);
        assert!(start.elapsed() < Duration::from_secs(4), "{:?}", start.elapsed());
    }
}
