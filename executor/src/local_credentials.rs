//! Local credential store for the CLI local runtime.
//!
//! Local mode has no server-side keychain, so a playbook's credential alias
//! resolves here, in order:
//!
//! 1. the environment variable [`env_var`]`(alias)` —
//!    `NOETL_CREDENTIAL_<ALIAS>`, when set to a non-blank value;
//! 2. the file `<credentials dir>/<alias>` ([`credentials_dir`]), which must
//!    not be readable by group or others (mode `600`).
//!
//! The playbook always names the alias; neither source is an ambient default.
//!
//! A value from either source that starts with `gsm://` is a Google Secret
//! Manager reference (`gsm://projects/<project>/secrets/<name>/versions/<v>`
//! or `gsm://<project>/<name>`): [`resolve`] fetches that secret through
//! Application Default Credentials and returns its payload (trimmed) instead,
//! so every consumer of [`resolve`] (postgres, http bearer, agent sessions,
//! `google_oauth`, ...) can keep its credential in Secret Manager.  One level
//! only; fetched values are cached in memory, never on disk.  See
//! [`crate::gsm_credentials`].
//! Files are written by `noetl credential set|google`, which create them with
//! the right modes.
//!
//! A `google_oauth` credential is a JSON document holding a refresh token;
//! [`google_access_token`] exchanges it for a short-lived access token, cached
//! in-process until shortly before it expires, so the refresh token never
//! enters playbook variables or step results.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Default Google OAuth token endpoint.
pub const GOOGLE_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";

/// Environment variable backing `alias`: `NOETL_CREDENTIAL_` + the alias
/// upper-cased, every non-alphanumeric character replaced by `_`
/// (`gmail-work` → `NOETL_CREDENTIAL_GMAIL_WORK`).
pub fn env_var(alias: &str) -> String {
    let suffix: String = alias
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("NOETL_CREDENTIAL_{}", suffix)
}

/// Directory holding credential files: `$NOETL_CREDENTIALS_DIR`, else
/// `$XDG_CONFIG_HOME/noetl/credentials`, else `~/.config/noetl/credentials`.
pub fn credentials_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("NOETL_CREDENTIALS_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(config.join("noetl").join("credentials"))
}

/// An alias may only contain ASCII letters, digits, `-`, `_` and `.`, and may
/// not start with `.`, so it can never name a path outside the store.
pub fn validate_alias(alias: &str) -> Result<()> {
    let ok = !alias.is_empty()
        && !alias.starts_with('.')
        && alias
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if ok {
        Ok(())
    } else {
        anyhow::bail!(
            "invalid credential alias `{}`: use letters, digits, `-`, `_`, `.` (not leading)",
            alias
        )
    }
}

/// Resolve `alias` to its secret value (trimmed).  See the module docs for
/// the lookup order.  An alias found nowhere is an error naming both places.
/// A `gsm://` value is dereferenced from Secret Manager (this blocks the
/// calling thread on a cache miss for up to ~30 s overall plus at most 1 s of
/// runtime shutdown; see the `gsm_credentials` timeouts).
pub fn resolve(alias: &str) -> Result<String> {
    resolve_with(alias, &crate::gsm_credentials::fetch)
}

/// [`resolve`] with the Secret Manager fetcher injected (tests).
///
/// Every returned value is registered with the run's
/// [`crate::secret_scrubber`] ([`register_credential_value`]): the final,
/// dereferenced value, never the `gsm://` reference text.
pub(crate) fn resolve_with(alias: &str, fetcher: crate::gsm_credentials::Fetcher<'_>) -> Result<String> {
    let value = lookup(alias)?;
    if !crate::gsm_credentials::is_reference(&value) {
        register_credential_value(&value);
        return Ok(value);
    }
    let fetched = crate::gsm_credentials::dereference_with(alias, &value, fetcher)?;
    let fetched = fetched.trim();
    if fetched.is_empty() {
        // `value` parsed in `dereference_with`; show only its canonical form.
        let shown = crate::gsm_credentials::parse_reference(&value)
            .map(|r| r.to_string())
            .unwrap_or_default();
        anyhow::bail!("credential `{}`: Secret Manager secret `{}` is empty", alias, shown);
    }
    register_credential_value(fetched);
    Ok(fetched.to_string())
}

/// Register a resolved credential value with the run's
/// [`crate::secret_scrubber`] (a no-op outside a run):
///
/// - the whole value;
/// - for a JSON document (postgres fields, `{"type": .., "data": {..}}`,
///   `google_oauth`, ...), every scalar leaf whose OWN key names a secret
///   ([`is_sensitive_key`]: password, secret, token, api_key, ...) — a wrapper
///   key such as `credentials` / `secrets` / `data` does not make everything
///   under it sensitive — and the password of any string leaf that is a DSN or
///   a URL with `user:password@`.  Hosts, users and database names are NOT
///   registered: scrubbing them would wreck ordinary output;
/// - for a DSN (`postgres://user:pass@host/db`, libpq `key=value`) or any URL
///   carrying `user:password@`, its password.
pub fn register_credential_value(value: &str) {
    if !crate::secret_scrubber::is_active() {
        return;
    }
    register_credential_value_with(value, &crate::secret_scrubber::register);
}

/// [`register_credential_value`], owned by `guard` only (a
/// [`crate::secret_scrubber::begin_pinned`] guard held for a command's
/// lifetime, for example).
pub fn register_credential_value_for(guard: &crate::secret_scrubber::RunGuard, value: &str) {
    register_credential_value_with(value, &|v| guard.register(v));
}

fn register_credential_value_with(value: &str, register: &dyn Fn(&str)) {
    register(value);
    let trimmed = value.trim();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        if let Ok(mut doc) = serde_json::from_str::<serde_json::Value>(trimmed) {
            register_json_leaves(&doc, false, register);
            // Best effort: wipe the parsed copies of the leaves.
            zeroize_json(&mut doc);
        }
    } else {
        register_embedded_passwords(trimmed, register);
    }
}

/// `sensitive`: the leaf's own key (or, for array items, the array's key)
/// names a secret.
fn register_json_leaves(v: &serde_json::Value, sensitive: bool, register: &dyn Fn(&str)) {
    match v {
        serde_json::Value::String(s) => {
            if sensitive {
                register(s);
            }
            register_embedded_passwords(s, register);
        }
        serde_json::Value::Number(n) if sensitive => register(&zeroize::Zeroizing::new(n.to_string())),
        serde_json::Value::Array(items) => items.iter().for_each(|i| register_json_leaves(i, sensitive, register)),
        serde_json::Value::Object(m) => m
            .iter()
            .for_each(|(k, v)| register_json_leaves(v, is_sensitive_key(k), register)),
        _ => {}
    }
}

/// Overwrite every string (keys excluded: a map key cannot be borrowed
/// mutably) of a parsed credential document before it drops.
fn zeroize_json(v: &mut serde_json::Value) {
    use zeroize::Zeroize as _;
    match v {
        serde_json::Value::String(s) => s.zeroize(),
        serde_json::Value::Array(items) => items.iter_mut().for_each(zeroize_json),
        serde_json::Value::Object(m) => m.values_mut().for_each(zeroize_json),
        _ => {}
    }
}

/// The password of a postgres DSN (and the DSN itself), or of any URL with
/// `user:password@` userinfo, when `s` is one.
fn register_embedded_passwords(s: &str, register: &dyn Fn(&str)) {
    if let Some(password) = crate::tools_bridge::pg_dsn_password(s) {
        register(s);
        register(&password);
    }
    if let Some(password) = url_userinfo_password(s) {
        register(s);
        register(&password);
        let decoded = percent_decode(&password);
        if *decoded != *password {
            register(&decoded);
        }
    }
}

/// The password in `scheme://user:password@host...`, any scheme.
pub(crate) fn url_userinfo_password(s: &str) -> Option<zeroize::Zeroizing<String>> {
    let s = s.trim();
    let (scheme, rest) = s.split_once("://")?;
    if scheme.is_empty()
        || !scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    let (userinfo, _host) = authority.rsplit_once('@')?;
    let (_user, password) = userinfo.split_once(':')?;
    (!password.is_empty()).then(|| zeroize::Zeroizing::new(password.to_string()))
}

/// `%XX`-decode `s` (invalid UTF-8 replaced).  The buffer is sized up front
/// (decoding never grows it) and zeroized when dropped.
fn percent_decode(s: &str) -> zeroize::Zeroizing<String> {
    let bytes = s.as_bytes();
    let mut out = zeroize::Zeroizing::new(Vec::with_capacity(bytes.len()));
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
    zeroize::Zeroizing::new(String::from_utf8_lossy(&out).into_owned())
}

/// The words of a key: split on non-alphanumerics and lower-to-upper case
/// changes, lower-cased (`clientSecret` -> `client`, `secret`).
fn key_words(key: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for c in key.chars() {
        if !c.is_alphanumeric() {
            if !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
            prev_lower = false;
            continue;
        }
        if c.is_uppercase() && prev_lower && !cur.is_empty() {
            words.push(std::mem::take(&mut cur));
        }
        prev_lower = c.is_lowercase() || c.is_ascii_digit();
        cur.extend(c.to_lowercase());
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

/// Whether a credential JSON key names a secret, by its own words
/// (normalized: lower-case, split on `_`, `-`, `.`, spaces and camelCase):
///
/// - a word `password`, `passwd`, `pass`, `pwd`, `passphrase`, `passcode`,
///   `pin`, `otp`, `secret`, `token`, `jwt`, `apikey`, `authorization`,
///   `bearer`, `session`, `cookie`, `signature`, `assertion` or `dsn`, or
///   `key` as a whole word (`key`, `private_key`, `access_key`, `secret_key`,
///   `key_data`; not `monkey`), or `api` + `key`, `connection` + `string`;
/// - `credential` / `credentials` as the whole key or its LAST word
///   (`client_credentials`; not `credential_name`, `my_credentials_list`);
/// - plurals of those words (a trailing `s`: `tokens`, `passwords`,
///   `secrets`, `api_keys`, `keys`): a leaf under such a key holding a string
///   or an array of strings is registered item by item, while an OBJECT under
///   it is a wrapper whose own keys decide;
/// - `auth` as the whole key, and `auth_header` / `authorization_header`
///   (the header value);
/// - but never when the LAST word marks public metadata (`token_uri`,
///   `token_type`, `private_key_id`, `key_file`, `session_name`,
///   `token_endpoint`, `token_ttl`, `session_timeout`, `secret_version`,
///   `session_mode`, `auth_token_header`, `token_audience`, `token_user`,
///   `key_algorithm`, `secret_region`, ...), nor for `ssl` / `tls` + `key`
///   (`ssl_key`, libpq's `sslkey`: the path of a key file).
pub fn is_sensitive_key(key: &str) -> bool {
    let words = key_words(key);
    let Some(last) = words.last() else {
        return false;
    };
    const PUBLIC_LAST: &[&str] = &[
        "uri",
        "url",
        "uris",
        "urls",
        "type",
        "id",
        "ids",
        "path",
        "paths",
        "file",
        "files",
        "name",
        "expiry",
        "expires",
        "in",
        "at",
        "scope",
        "scopes",
        "endpoint",
        "endpoints",
        "ttl",
        "timeout",
        "duration",
        "version",
        "versions",
        "mode",
        "policy",
        "header",
        "headers",
        "format",
        "algorithm",
        "alg",
        "region",
        "location",
        "domain",
        "audience",
        "issuer",
        "prefix",
        "length",
        "encoding",
        "host",
        "port",
        "user",
        "username",
    ];
    // `auth` alone and the header VALUE keys (`auth_header`,
    // `authorization_header`) hold the credential itself; `auth_token_header`
    // and friends name a header and stay public.
    if matches!(
        words.iter().map(String::as_str).collect::<Vec<_>>().as_slice(),
        ["auth"] | ["auth" | "authorization", "header"]
    ) {
        return true;
    }
    if PUBLIC_LAST.contains(&last.as_str()) || words.len() == 1 && matches!(last.as_str(), "type" | "kind") {
        return false;
    }
    if matches!(last.as_str(), "credential" | "credentials") {
        return true;
    }
    // A word or its plural (`tokens`, `api_keys`).
    let has = |w: &str| words.iter().any(|x| x == w || x.strip_suffix('s') == Some(w));
    // libpq `sslkey` / `ssl_key`, `tls_key`: the path of a key file.
    if (has("ssl") || has("tls")) && last == "key" {
        return false;
    }
    const WORDS: &[&str] = &[
        "password",
        "passwd",
        "pass",
        "pwd",
        "passphrase",
        "passcode",
        "pin",
        "otp",
        "secret",
        "token",
        "jwt",
        "apikey",
        "authorization",
        "bearer",
        "session",
        "cookie",
        "signature",
        "assertion",
        "dsn",
        "key",
        "connectionstring",
    ];
    WORDS.iter().any(|w| has(w)) || (has("connection") && has("string")) || (has("conn") && has("str"))
}

/// Whether `alias` is set in the local store (a non-blank
/// `NOETL_CREDENTIAL_<ALIAS>`, or an existing credentials file), without
/// reading the value.  An invalid alias is never set.
pub fn is_set(alias: &str) -> bool {
    if validate_alias(alias).is_err() {
        return false;
    }
    if std::env::var(env_var(alias))
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false)
    {
        return true;
    }
    credentials_dir().map(|d| d.join(alias).exists()).unwrap_or(false)
}

/// The stored value of `alias` (trimmed), before any `gsm://` dereference.
fn lookup(alias: &str) -> Result<String> {
    validate_alias(alias)?;
    let var = env_var(alias);
    if let Some(v) = std::env::var(&var)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
    {
        return Ok(v);
    }
    let path = credentials_dir().map(|d| d.join(alias));
    if let Some(path) = path.as_deref().filter(|p| p.exists()) {
        check_private(path)?;
        let value =
            std::fs::read_to_string(path).with_context(|| format!("reading credential file {}", path.display()))?;
        let value = value.trim().to_string();
        if value.is_empty() {
            anyhow::bail!("credential file {} is empty", path.display());
        }
        return Ok(value);
    }
    anyhow::bail!(
        "credential alias `{}` is not set or empty; local mode reads ${} or the file {}",
        alias,
        var,
        path.map(|p| p.display().to_string())
            .unwrap_or_else(|| "<no credentials dir: HOME unset>".to_string())
    )
}

/// Refuse a credential file that group or others can read.
#[cfg(unix)]
fn check_private(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path)
        .with_context(|| format!("reading {}", path.display()))?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        anyhow::bail!(
            "credential file {} is readable by others (mode {:o}); run: chmod 600 {}",
            path.display(),
            mode & 0o777,
            path.display()
        );
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_private(_path: &Path) -> Result<()> {
    Ok(())
}

/// Write `value` as credential `alias` (directory `700`, file `600`),
/// replacing any existing one.  Returns the file path.
pub fn store(alias: &str, value: &str) -> Result<PathBuf> {
    validate_alias(alias)?;
    let dir = credentials_dir().context("cannot locate the credentials dir (HOME unset)")?;
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let path = dir.join(alias);
    let tmp = dir.join(format!(".{}.tmp", alias));
    {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&tmp)
            .with_context(|| format!("writing {}", tmp.display()))?;
        file.write_all(value.trim().as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, &path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(path)
}

/// One stored credential, without its value.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredCredential {
    pub alias: String,
    /// `google_oauth` for a Google refresh-token credential, `gsm` for a
    /// Secret Manager reference (not resolved by `list`), else `secret`.
    pub kind: String,
    pub mode: u32,
}

/// Credentials in the store, sorted by alias.  Values are never returned.
pub fn list() -> Result<Vec<StoredCredential>> {
    let Some(dir) = credentials_dir().filter(|d| d.is_dir()) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&dir)? {
        let entry = entry?;
        let alias = entry.file_name().to_string_lossy().to_string();
        if validate_alias(&alias).is_err() || !entry.file_type()?.is_file() {
            continue;
        }
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            entry.metadata()?.permissions().mode() & 0o777
        };
        #[cfg(not(unix))]
        let mode = 0;
        let content = std::fs::read_to_string(entry.path()).ok();
        let kind = match content.as_deref().map(str::trim) {
            Some(v) if crate::gsm_credentials::is_reference(v) => "gsm".to_string(),
            Some(v) if is_google_oauth(v) => "google_oauth".to_string(),
            _ => "secret".to_string(),
        };
        out.push(StoredCredential { alias, kind, mode });
    }
    out.sort_by(|a, b| a.alias.cmp(&b.alias));
    Ok(out)
}

/// A Google OAuth refresh-token credential, as `noetl credential google`
/// writes it.  `Debug` redacts `client_secret` and `refresh_token` (serde
/// output is unchanged).
#[derive(Clone, Serialize, Deserialize)]
pub struct GoogleOauthCredential {
    #[serde(rename = "type")]
    pub kind: String,
    pub client_id: String,
    pub client_secret: String,
    pub refresh_token: String,
    #[serde(default = "default_token_uri")]
    pub token_uri: String,
    #[serde(default)]
    pub scopes: Vec<String>,
    /// The account the token belongs to, when known — for `list` / humans.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}

impl std::fmt::Debug for GoogleOauthCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GoogleOauthCredential")
            .field("kind", &self.kind)
            .field("client_id", &self.client_id)
            .field("client_secret", &"<redacted>")
            .field("refresh_token", &"<redacted>")
            .field("token_uri", &self.token_uri)
            .field("scopes", &self.scopes)
            .field("account", &self.account)
            .finish()
    }
}

fn default_token_uri() -> String {
    GOOGLE_TOKEN_URI.to_string()
}

/// Whether `value` is a `google_oauth` credential document.
pub fn is_google_oauth(value: &str) -> bool {
    serde_json::from_str::<GoogleOauthCredential>(value)
        .map(|c| c.kind == "google_oauth")
        .unwrap_or(false)
}

fn token_cache() -> &'static Mutex<HashMap<String, (String, Instant)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (String, Instant)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Exchange the `google_oauth` credential `alias` for an access token.
///
/// Tokens are cached per alias until 60 s before they expire, so an agent
/// calling a Gmail tool many times in one run refreshes once.
pub async fn google_access_token(alias: &str) -> Result<String> {
    if let Some((token, until)) = token_cache().lock().unwrap().get(alias).cloned() {
        if Instant::now() < until {
            // Cached across runs: register it with this run too.
            crate::secret_scrubber::register(&token);
            return Ok(token);
        }
    }
    let raw = resolve(alias)?;
    let cred: GoogleOauthCredential = serde_json::from_str(&raw)
        .ok()
        .filter(|c: &GoogleOauthCredential| c.kind == "google_oauth")
        .with_context(|| {
            format!(
                "credential `{}` is not a google_oauth credential; create it with: noetl credential google {} --client-secret-file <file>",
                alias, alias
            )
        })?;

    let response = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?
        .post(&cred.token_uri)
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", cred.client_id.as_str()),
            ("client_secret", cred.client_secret.as_str()),
            ("refresh_token", cred.refresh_token.as_str()),
        ])
        .send()
        .await
        .with_context(|| format!("refreshing google_oauth credential `{}`", alias))?;
    let status = response.status();
    let body: serde_json::Value = response.json().await.unwrap_or_default();
    if !status.is_success() {
        let error = body["error"].as_str().unwrap_or("unknown_error");
        let hint = if error == "invalid_grant" {
            format!(
                " — the refresh token was revoked or expired; re-authorize with: noetl credential google {} --client-secret-file <file>",
                alias
            )
        } else {
            String::new()
        };
        anyhow::bail!(
            "google token refresh for `{}` failed with {}: {}{}",
            alias,
            status.as_u16(),
            error,
            hint
        );
    }
    let token = body["access_token"]
        .as_str()
        .filter(|t| !t.is_empty())
        .context("google token response has no access_token")?
        .to_string();
    crate::secret_scrubber::register(&token);
    let ttl = body["expires_in"].as_u64().unwrap_or(3600).saturating_sub(60);
    token_cache().lock().unwrap().insert(
        alias.to_string(),
        (token.clone(), Instant::now() + Duration::from_secs(ttl)),
    );
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each test gets its own store directory through NOETL_CREDENTIALS_DIR.
    /// Tests that touch it run serially via this lock (env is process-wide).
    fn with_store<T>(name: &str, f: impl FnOnce(&Path) -> T) -> T {
        static LOCK: Mutex<()> = Mutex::new(());
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("noetl-creds-{}-{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&dir);
        std::env::set_var("NOETL_CREDENTIALS_DIR", &dir);
        let out = f(&dir);
        std::env::remove_var("NOETL_CREDENTIALS_DIR");
        let _ = std::fs::remove_dir_all(&dir);
        out
    }

    #[test]
    fn env_var_normalises_alias() {
        assert_eq!(env_var("gmail-work.2"), "NOETL_CREDENTIAL_GMAIL_WORK_2");
    }

    #[test]
    fn aliases_cannot_escape_the_store() {
        for bad in ["", "../x", ".hidden", "a/b", "a b", "x\0"] {
            assert!(validate_alias(bad).is_err(), "{bad:?} accepted");
        }
        assert!(validate_alias("gmail-work").is_ok());
    }

    #[test]
    fn store_then_resolve_round_trips_with_private_modes() {
        with_store("roundtrip", |dir| {
            let path = store("lc-test-rt", "  s3cret \n").unwrap();
            assert_eq!(resolve("lc-test-rt").unwrap(), "s3cret");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
                assert_eq!(std::fs::metadata(dir).unwrap().permissions().mode() & 0o777, 0o700);
            }
            let listed = list().unwrap();
            assert_eq!(listed.len(), 1);
            assert_eq!(listed[0].alias, "lc-test-rt");
            assert_eq!(listed[0].kind, "secret");
        });
    }

    #[test]
    fn env_var_wins_over_file() {
        with_store("envwins", |_| {
            store("lc-test-env", "from-file").unwrap();
            std::env::set_var("NOETL_CREDENTIAL_LC_TEST_ENV", "from-env");
            let got = resolve("lc-test-env").unwrap();
            std::env::remove_var("NOETL_CREDENTIAL_LC_TEST_ENV");
            assert_eq!(got, "from-env");
        });
    }

    #[cfg(unix)]
    #[test]
    fn world_readable_file_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        with_store("worldread", |_| {
            let path = store("lc-test-open", "x").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            let err = resolve("lc-test-open").unwrap_err().to_string();
            assert!(err.contains("chmod 600"), "{err}");
        });
    }

    #[test]
    fn missing_alias_names_both_sources() {
        with_store("missing", |_| {
            let err = resolve("lc-test-missing").unwrap_err().to_string();
            assert!(err.contains("NOETL_CREDENTIAL_LC_TEST_MISSING"), "{err}");
            assert!(err.contains("lc-test-missing"), "{err}");
        });
    }

    fn fake_gsm(
        expect: &'static str,
        value: &'static str,
    ) -> impl Fn(
        &crate::gsm_credentials::SecretRef,
    ) -> Result<crate::gsm_credentials::SecretValue, crate::gsm_credentials::GsmError> {
        move |r| {
            assert_eq!(r.canonical(), expect);
            Ok(crate::gsm_credentials::SecretValue::new(value.to_string()))
        }
    }

    #[test]
    fn gsm_reference_in_env_var_is_dereferenced_and_trimmed() {
        with_store("gsm-env", |_| {
            std::env::set_var("NOETL_CREDENTIAL_LC_TEST_GSM_ENV", " gsm://lc-env-proj/api_token \n");
            let fetcher = fake_gsm("projects/lc-env-proj/secrets/api_token/versions/latest", "tok-123\n");
            let got = resolve_with("lc-test-gsm-env", &fetcher);
            std::env::remove_var("NOETL_CREDENTIAL_LC_TEST_GSM_ENV");
            assert_eq!(got.unwrap(), "tok-123");
        });
    }

    #[test]
    fn gsm_reference_in_file_is_dereferenced_and_listed_as_gsm() {
        with_store("gsm-file", |_| {
            store("lc-test-gsm-file", "gsm://projects/lc-file-proj/secrets/db/versions/3").unwrap();
            store("lc-test-plain-file", "plain").unwrap();
            let fetcher = fake_gsm("projects/lc-file-proj/secrets/db/versions/3", "from-gsm");
            assert_eq!(resolve_with("lc-test-gsm-file", &fetcher).unwrap(), "from-gsm");
            // Plain values never reach the fetcher.
            assert_eq!(
                resolve_with("lc-test-plain-file", &|_| unreachable!()).unwrap(),
                "plain"
            );
            let listed = list().unwrap();
            let kinds: Vec<(&str, &str)> = listed.iter().map(|c| (c.alias.as_str(), c.kind.as_str())).collect();
            assert_eq!(
                kinds,
                vec![("lc-test-gsm-file", "gsm"), ("lc-test-plain-file", "secret")]
            );
        });
    }

    #[test]
    fn gsm_errors_name_alias_and_reference_only() {
        with_store("gsm-err", |_| {
            std::env::set_var("NOETL_CREDENTIAL_LC_TEST_GSM_ERR", "gsm://lc-err-proj/s");
            let err = resolve_with("lc-test-gsm-err", &|_| {
                Err(crate::gsm_credentials::GsmError::PermissionDenied)
            })
            .unwrap_err()
            .to_string();
            const MARKER: &str = "LCLEAKMARKER-91c2";
            std::env::set_var(
                "NOETL_CREDENTIAL_LC_TEST_GSM_ERR",
                format!("gsm://lc-err-proj/{MARKER}/.."),
            );
            let bad_err = resolve_with("lc-test-gsm-err", &|_| unreachable!()).unwrap_err();
            for text in [format!("{bad_err}"), format!("{bad_err:?}"), format!("{bad_err:#}")] {
                assert!(!text.contains(MARKER), "malformed reference echoed: {text}");
            }
            let bad = bad_err.to_string();
            std::env::set_var("NOETL_CREDENTIAL_LC_TEST_GSM_ERR", "gsm://lc-err-proj/empty");
            let empty = resolve_with(
                "lc-test-gsm-err",
                &fake_gsm("projects/lc-err-proj/secrets/empty/versions/latest", " \n"),
            )
            .unwrap_err()
            .to_string();
            std::env::remove_var("NOETL_CREDENTIAL_LC_TEST_GSM_ERR");
            assert!(
                err.contains("lc-test-gsm-err") && err.contains("roles/secretmanager.secretAccessor"),
                "{err}"
            );
            assert!(
                bad.contains("lc-test-gsm-err") && bad.contains("expected gsm://"),
                "{bad}"
            );
            assert!(empty.contains("is empty"), "{empty}");
        });
    }

    #[test]
    fn gsm_postgres_dsn_flows_through_to_the_connection() {
        with_store("gsm-pg", |_| {
            let dsn = "postgresql://app:s3cret@db.internal:5433/orders";
            std::env::set_var("NOETL_CREDENTIAL_LC_TEST_GSM_PG", "gsm://lc-pg-proj/orders_dsn");
            let fetcher = fake_gsm("projects/lc-pg-proj/secrets/orders_dsn/versions/latest", dsn);
            let raw = resolve_with("lc-test-gsm-pg", &fetcher);
            std::env::remove_var("NOETL_CREDENTIAL_LC_TEST_GSM_PG");
            let raw = raw.unwrap();
            let got = crate::tools_bridge::postgres_connection_string(
                &crate::tools_bridge::PgConnFields::default(),
                None,
                Some(("lc-test-gsm-pg", raw.as_str())),
                &|_| None,
            )
            .unwrap();
            assert_eq!(got, dsn);
        });
    }

    // ---- secret value scrubber registration ----

    #[test]
    fn resolved_values_are_registered_with_the_scrubber() {
        use crate::secret_scrubber::{begin_run, scrub_str, test_lock};
        let _s = test_lock();
        with_store("scrub", |_| {
            let _g = begin_run();
            // gsm://: the dereferenced value, not the reference.
            std::env::set_var("NOETL_CREDENTIAL_LC_SCRUB_GSM", "gsm://lc-scrub-proj/api");
            let fetcher = fake_gsm(
                "projects/lc-scrub-proj/secrets/api/versions/latest",
                "gsm-value-31337\n",
            );
            assert_eq!(resolve_with("lc-scrub-gsm", &fetcher).unwrap(), "gsm-value-31337");
            std::env::remove_var("NOETL_CREDENTIAL_LC_SCRUB_GSM");
            assert_eq!(scrub_str("failed: gsm-value-31337"), "failed: [REDACTED]");

            // A postgres JSON credential: the password, not host / user / db.
            let doc = r#"{"type": "postgres", "data": {"host": "db.internal", "user": "app_user",
                "password": "pg-json-pass", "database": "orders"}}"#;
            std::env::set_var("NOETL_CREDENTIAL_LC_SCRUB_PG", doc);
            resolve("lc-scrub-pg").unwrap();
            std::env::remove_var("NOETL_CREDENTIAL_LC_SCRUB_PG");
            assert_eq!(
                scrub_str("app_user@db.internal/orders pw=pg-json-pass"),
                "app_user@db.internal/orders pw=[REDACTED]"
            );

            // google_oauth: client_secret and refresh_token, not token_uri.
            let doc = serde_json::json!({
                "type": "google_oauth", "client_id": "client-id-public", "client_secret": "cs-secret-9",
                "refresh_token": "rt-secret-9", "token_uri": GOOGLE_TOKEN_URI,
            })
            .to_string();
            std::env::set_var("NOETL_CREDENTIAL_LC_SCRUB_GOOGLE", &doc);
            resolve("lc-scrub-google").unwrap();
            std::env::remove_var("NOETL_CREDENTIAL_LC_SCRUB_GOOGLE");
            assert_eq!(
                scrub_str(&format!("client-id-public cs-secret-9 rt-secret-9 {GOOGLE_TOKEN_URI}")),
                format!("client-id-public [REDACTED] [REDACTED] {GOOGLE_TOKEN_URI}")
            );

            // A DSN: the whole DSN and its password.
            std::env::set_var(
                "NOETL_CREDENTIAL_LC_SCRUB_DSN",
                "postgresql://app:dsn-pass-77@db.internal:5432/orders",
            );
            resolve("lc-scrub-dsn").unwrap();
            std::env::remove_var("NOETL_CREDENTIAL_LC_SCRUB_DSN");
            assert_eq!(scrub_str("auth failed for dsn-pass-77"), "auth failed for [REDACTED]");
            assert_eq!(scrub_str("db.internal:5432"), "db.internal:5432");
        });
    }

    #[test]
    fn google_oauth_debug_is_redacted_and_serde_is_unchanged() {
        let doc = serde_json::json!({
            "type": "google_oauth", "client_id": "cid-public", "client_secret": "cs-dbg-secret",
            "refresh_token": "rt-dbg-secret", "token_uri": GOOGLE_TOKEN_URI, "scopes": [],
        });
        let cred: GoogleOauthCredential = serde_json::from_value(doc.clone()).unwrap();
        let dbg = format!("{cred:?}");
        assert!(
            dbg.contains("cid-public") && !dbg.contains("cs-dbg-secret") && !dbg.contains("rt-dbg-secret"),
            "{dbg}"
        );
        assert_eq!(serde_json::to_value(&cred).unwrap(), doc);
    }

    #[test]
    fn sensitive_keys() {
        for k in [
            "password",
            "db_password",
            "passwd",
            "pass",
            "db-pass",
            "client_secret",
            "clientSecret",
            "refresh_token",
            "access_token",
            "token",
            "private_key",
            "access_key",
            "secret_key",
            "key",
            "api_key",
            "apiKey",
            "apikey",
            "credential",
            "credentials",
            "Authorization",
            "bearer",
            "session",
            "cookie",
            "dsn",
            "connection_string",
            "connectionString",
            "tokens",
            "passwords",
            "secrets",
            "api_keys",
            "keys",
            "refresh_tokens",
            "connection_strings",
            "auth",
            "Auth",
            "auth_header",
            "authHeader",
            "authorization_header",
            "jwt",
            "id_jwt",
            "pin",
            "card_pin",
            "passcode",
            "otp",
            "otp_seed",
            "signature",
            "request_signature",
            "assertion",
            "client_assertion",
            "client_credential",
            "client_credentials",
            "clientCredentials",
        ] {
            assert!(is_sensitive_key(k), "{k}");
        }
        for k in [
            "host",
            "user",
            "username",
            "database",
            "db",
            "account",
            "type",
            "kind",
            "token_uri",
            "token_type",
            "private_key_id",
            "key_file",
            "client_id",
            "monkey",
            "keyboard",
            "passport",
            "credential_name",
            "my_credentials_list",
            "private",
            "secrets_manager_url",
            "data",
            "token_endpoint",
            "tokenEndpoint",
            "token_ttl",
            "session_timeout",
            "token_duration",
            "ssl_key",
            "sslkey",
            "ssl_key_file",
            "tls_key",
            "key_path",
            "spin",
            "signature_method_type",
            "client_assertion_type",
            "credentials_path",
            "secret_version",
            "secret_versions",
            "session_mode",
            "password_policy",
            "auth_token_header",
            "token_headers",
            "key_format",
            "key_algorithm",
            "jwt_alg",
            "secret_region",
            "secret_location",
            "session_domain",
            "token_audience",
            "token_issuer",
            "token_prefix",
            "key_length",
            "key_encoding",
            "secret_host",
            "session_port",
            "token_user",
            "token_username",
        ] {
            assert!(!is_sensitive_key(k), "{k}");
        }
    }

    #[test]
    fn only_leaves_with_a_sensitive_own_key_are_registered() {
        use crate::secret_scrubber::{begin_run, scrub_str, test_lock};
        let _s = test_lock();
        let _g = begin_run();
        let doc = serde_json::json!({
            "credentials": {
                "host": "db-host-public",
                "user": "app-user-public",
                "db": "orders-db-public",
                "account": "acct-public-123",
                "token_uri": "https://oauth.example.test/token",
                "password": "own-key-password",
                "nested": {"api_key": "nested-api-key-1", "region": "region-public"},
                "pins": {"pin_password": 123456789},
            },
            "secrets": ["listed-secret-item-1", "listed-secret-item-2"],
            "tokens": "plural-token-leaf",
            "api_keys": ["plural-api-key-1"],
            "private": {"note": "private-wrapper-note"},
            "wrapper": {"secrets": {"region": "secrets-wrapper-region"}},
            "data": {"endpoint": "https://svc:url-pass-42@svc.example.test/x"},
        })
        .to_string();
        register_credential_value(&doc);
        for public in [
            "db-host-public",
            "app-user-public",
            "orders-db-public",
            "acct-public-123",
            "https://oauth.example.test/token",
            "region-public",
            "private-wrapper-note",
            "secrets-wrapper-region",
        ] {
            assert_eq!(scrub_str(public), public, "{public} was registered");
        }
        // A plural sensitive key holding strings / arrays of strings is a leaf:
        // its items are registered.  (`credentials` above holds an OBJECT, a
        // wrapper: only its own sensitive keys are.)
        for secret in [
            "own-key-password",
            "nested-api-key-1",
            "123456789",
            "url-pass-42",
            "listed-secret-item-1",
            "listed-secret-item-2",
            "plural-token-leaf",
            "plural-api-key-1",
        ] {
            assert_eq!(scrub_str(&format!("<{secret}>")), "<[REDACTED]>", "{secret}");
        }
    }

    #[test]
    fn new_sensitive_words_and_public_suffixes_drive_registration() {
        use crate::secret_scrubber::{begin_run, scrub_str, test_lock};
        let _s = test_lock();
        let _g = begin_run();
        let doc = serde_json::json!({
            "client_credentials": "compound-client-cred",
            "jwt": "eyJ.jwt-leaf-value.sig",
            "pin": 98765432,
            "passcode": "passcode-leaf-1",
            "otp": "otp-leaf-12345",
            "signature": "sig-leaf-abcdef",
            "client_assertion": "assertion-leaf-xyz",
            "token_endpoint": "https://idp.example.test/oauth/token",
            "token_ttl": 3600000,
            "session_timeout": "timeout-public-9",
            "ssl_key": "/etc/ssl/private/client-key.pem",
            "sslkey": "/etc/ssl/private/libpq-key.pem",
            "ssl_key_file": "/etc/ssl/private/file-key.pem",
        })
        .to_string();
        register_credential_value(&doc);
        for secret in [
            "compound-client-cred",
            "eyJ.jwt-leaf-value.sig",
            "98765432",
            "passcode-leaf-1",
            "otp-leaf-12345",
            "sig-leaf-abcdef",
            "assertion-leaf-xyz",
        ] {
            assert_eq!(scrub_str(&format!("<{secret}>")), "<[REDACTED]>", "{secret}");
        }
        for public in [
            "https://idp.example.test/oauth/token",
            "3600000",
            "timeout-public-9",
            "/etc/ssl/private/client-key.pem",
            "/etc/ssl/private/libpq-key.pem",
            "/etc/ssl/private/file-key.pem",
        ] {
            assert_eq!(scrub_str(public), public, "{public} was registered");
        }
    }

    #[test]
    fn public_metadata_next_to_a_secret_word_is_not_registered() {
        use crate::secret_scrubber::{begin_run, scrub_str, test_lock};
        let _s = test_lock();
        let _g = begin_run();
        let doc = serde_json::json!({
            "secret_version": "latest",
            "session_mode": "transaction",
            "auth_token_header": "Authorization",
            "token_audience": "https://api.example.test/aud",
            "token_user": "svc-account",
            "auth": "bare-auth-secret-1",
            "auth_header": "Bearer header-secret-2",
        })
        .to_string();
        register_credential_value(&doc);
        for public in [
            "latest",
            "transaction",
            "Authorization",
            "https://api.example.test/aud",
            "svc-account",
        ] {
            assert_eq!(scrub_str(public), public, "{public} was registered");
        }
        assert_eq!(scrub_str("<bare-auth-secret-1>"), "<[REDACTED]>");
        assert_eq!(scrub_str("<Bearer header-secret-2>"), "<[REDACTED]>");
    }

    #[test]
    fn url_userinfo_passwords_of_any_scheme_are_registered() {
        use crate::secret_scrubber::{begin_run, scrub_str, test_lock};
        let _s = test_lock();
        let _g = begin_run();
        register_credential_value("https://svc-user:https-pass%2F99@api.example.test/v1");
        assert_eq!(scrub_str("pw https-pass%2F99"), "pw [REDACTED]");
        assert_eq!(scrub_str("pw https-pass/99"), "pw [REDACTED]");
        assert_eq!(
            scrub_str("svc-user at api.example.test"),
            "svc-user at api.example.test"
        );
        assert_eq!(
            url_userinfo_password("amqp://u:amqp-secret@h:5672/")
                .as_deref()
                .map(String::as_str),
            Some("amqp-secret")
        );
        assert_eq!(url_userinfo_password("https://user@h/x"), None);
        assert_eq!(url_userinfo_password("https://h/x?u=a:b@c"), None);
        assert_eq!(url_userinfo_password("not a url"), None);
    }

    // ---- resolve from every runtime context ----

    /// A fetcher that goes through the real private-runtime thread (the part
    /// that used to call `block_in_place`) and returns a value derived from
    /// the reference.
    fn private_runtime_fetcher(
        r: &crate::gsm_credentials::SecretRef,
    ) -> Result<crate::gsm_credentials::SecretValue, crate::gsm_credentials::GsmError> {
        let secret = r.secret().to_string();
        crate::gsm_credentials::on_private_runtime(move || async move {
            tokio::task::yield_now().await;
            Ok(crate::gsm_credentials::SecretValue::new(format!("value-of-{secret}")))
        })
    }

    /// Resolve a fresh `gsm://` alias (unique secret, so never a cache hit)
    /// through [`private_runtime_fetcher`] and check the value.
    fn resolve_in_context(tag: &str) {
        let alias = format!("lc-ctx-{tag}");
        let var = env_var(&alias);
        std::env::set_var(&var, format!("gsm://lc-ctx-proj/{tag}"));
        let got = resolve_with(&alias, &private_runtime_fetcher);
        std::env::remove_var(&var);
        assert_eq!(got.unwrap(), format!("value-of-{tag}"));
    }

    fn multi_thread_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn resolve_from_a_plain_thread() {
        with_store("ctx-plain", |_| resolve_in_context("plain_thread"));
    }

    #[test]
    fn resolve_from_a_multi_thread_runtime_task() {
        with_store("ctx-mt", |_| {
            multi_thread_runtime()
                .block_on(async { tokio::spawn(async { resolve_in_context("mt_task") }).await })
                .unwrap()
        });
    }

    #[test]
    fn resolve_from_a_current_thread_runtime() {
        with_store("ctx-ct", |_| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async { resolve_in_context("ct_task") })
        });
    }

    /// `block_in_place` panics here even though the runtime flavour is
    /// MultiThread: the regression this guards against.
    #[test]
    fn resolve_from_a_local_set_inside_a_multi_thread_runtime() {
        with_store("ctx-localset", |_| {
            multi_thread_runtime().block_on(async {
                tokio::task::LocalSet::new()
                    .run_until(async {
                        tokio::task::spawn_local(async { resolve_in_context("localset") })
                            .await
                            .unwrap()
                    })
                    .await
            })
        });
    }

    #[test]
    fn resolve_from_spawn_blocking() {
        with_store("ctx-blocking", |_| {
            multi_thread_runtime()
                .block_on(async { tokio::task::spawn_blocking(|| resolve_in_context("spawn_blocking")).await })
                .unwrap()
        });
    }

    /// The local runner's pattern (src/playbook_runner.rs): block_in_place +
    /// Handle::block_on around the tool dispatch.
    #[test]
    fn resolve_from_block_in_place_block_on() {
        with_store("ctx-bip", |_| {
            multi_thread_runtime()
                .block_on(async {
                    tokio::spawn(async {
                        tokio::task::block_in_place(|| {
                            tokio::runtime::Handle::current().block_on(async { resolve_in_context("block_in_place") })
                        })
                    })
                    .await
                })
                .unwrap()
        });
    }

    #[tokio::test]
    async fn google_refresh_exchanges_and_caches() {
        use wiremock::matchers::{body_string_contains, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains("grant_type=refresh_token"))
            .and(body_string_contains("refresh_token=rt-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "at-1", "expires_in": 3599, "token_type": "Bearer"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let doc = serde_json::json!({
            "type": "google_oauth", "client_id": "cid", "client_secret": "cs",
            "refresh_token": "rt-1", "token_uri": format!("{}/token", server.uri()),
        })
        .to_string();
        assert!(is_google_oauth(&doc));
        std::env::set_var("NOETL_CREDENTIAL_LC_TEST_GOOGLE", &doc);
        let first = google_access_token("lc-test-google").await.unwrap();
        let second = google_access_token("lc-test-google").await.unwrap();
        std::env::remove_var("NOETL_CREDENTIAL_LC_TEST_GOOGLE");
        assert_eq!(first, "at-1");
        assert_eq!(second, "at-1", "second call must come from the cache");
    }

    #[tokio::test]
    async fn google_invalid_grant_says_how_to_fix() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": "invalid_grant", "error_description": "Token has been expired or revoked."
            })))
            .mount(&server)
            .await;
        let doc = serde_json::json!({
            "type": "google_oauth", "client_id": "cid", "client_secret": "cs",
            "refresh_token": "rt-bad", "token_uri": server.uri(),
        })
        .to_string();
        std::env::set_var("NOETL_CREDENTIAL_LC_TEST_GOOGLE_BAD", &doc);
        let err = google_access_token("lc-test-google-bad").await.unwrap_err().to_string();
        std::env::remove_var("NOETL_CREDENTIAL_LC_TEST_GOOGLE_BAD");
        assert!(
            err.contains("invalid_grant") && err.contains("noetl credential google"),
            "{err}"
        );
        assert!(
            !err.contains("rt-bad") && !err.contains("cs\""),
            "secrets leaked: {err}"
        );
    }

    #[tokio::test]
    async fn plain_secret_is_not_a_google_credential() {
        std::env::set_var("NOETL_CREDENTIAL_LC_TEST_PLAIN", "sk-plain");
        let err = google_access_token("lc-test-plain").await.unwrap_err().to_string();
        std::env::remove_var("NOETL_CREDENTIAL_LC_TEST_PLAIN");
        assert!(err.contains("not a google_oauth credential"), "{err}");
    }
}
