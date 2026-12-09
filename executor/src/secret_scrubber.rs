//! Run-level secret **value** scrubber for the local runtime.
//!
//! Key-name redaction (a `password` / `token` field masked wherever it
//! appears) misses a secret that comes back under an unrelated key — an
//! endpoint that echoes its bearer token as `{"echo": "<token>"}`, a scalar
//! result, or an error message that quotes a resolved credential.  This module
//! closes that gap by value: every secret the runtime resolves or mints during
//! a run is registered here, and the runtime replaces each occurrence with
//! [`REDACTED`] before it persists or prints anything.
//!
//! # Scope: one registry per set of active runs
//!
//! [`begin_run`] returns a [`RunGuard`].  Registration ([`register`] and
//! friends) is a no-op unless at least one guard is alive.  The registry is
//! process-wide and **shared by all currently active runs**: two concurrent
//! `noetl serve` tasks scrub each other's values as well as their own
//! (over-scrubbing, never under-scrubbing).  When the **last** active guard
//! drops, the registry is cleared and every stored buffer is zeroized, so no
//! value outlives the runs that resolved it.
//!
//! Long-lived processes (`noetl serve`, `noetl subscribe`) therefore take a
//! guard per task / per dispatched message — never for the process lifetime —
//! and scrub results inside that guard, before the guard drops and before the
//! result is stored, returned or logged.  Scrubbing after the last guard has
//! dropped is a cheap no-op.
//!
//! # What is registered
//!
//! [`register`] trims the value (credentials are trimmed on resolve) and also
//! keeps the untrimmed form when it differs, plus these derived forms when they
//! differ from the value: the JSON-escaped form (a `serde_json` string without
//! its quotes), the percent-encoded form (and its `+`-for-space form variant),
//! and the standard base64 of the value.  [`register_basic_auth`] adds the
//! base64 of `user:password`, the form a `Basic` header carries.
//!
//! Skipped, by design:
//!
//! - values shorter than [`MIN_SECRET_LEN`] (6) characters after trimming:
//!   scrubbing very short strings would wreck ordinary output;
//! - whitespace-only values;
//! - values longer than [`MAX_VALUE_LEN`] (64 KiB): bounded memory and scan
//!   cost; such blobs are not credentials in practice;
//! - anything past [`MAX_ENTRIES`] stored forms (the registry stops growing).
//!
//! Replacement is longest-first, so a long secret that contains a shorter one
//! is removed whole.
//!
//! # Hygiene
//!
//! Values are stored only inside [`zeroize::Zeroizing`] buffers (wiped on drop
//! and when the registry is cleared), are never logged, never persisted, and
//! the registry / guard `Debug` output is redacted.
//!
//! # Not covered
//!
//! In-memory data flowing between steps is not scrubbed (a later step may
//! legitimately need a value an earlier one returned); scrubbing happens at
//! persistence and display boundaries only.  A secret transformed some other
//! way (hashed, truncated, split, re-encoded beyond the forms above) is not
//! recognised.

use std::borrow::Cow;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};

use base64::Engine as _;
use zeroize::Zeroizing;

/// The text that replaces a registered secret.
pub const REDACTED: &str = "[REDACTED]";
/// Values shorter than this (in characters, after trimming) are not registered.
pub const MIN_SECRET_LEN: usize = 6;
/// Values longer than this (in bytes) are not registered.
pub const MAX_VALUE_LEN: usize = 64 * 1024;
/// Maximum number of stored forms (values plus derived forms).
pub const MAX_ENTRIES: usize = 1024;

struct Registry {
    /// Live [`RunGuard`]s.
    active: usize,
    /// Stored forms, longest first, no duplicates.
    entries: Vec<Zeroizing<String>>,
    /// The cap was hit since the registry was last cleared (warned once).
    capped: bool,
}

impl std::fmt::Debug for Registry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registry")
            .field("active", &self.active)
            .field("entries", &format_args!("<{} redacted>", self.entries.len()))
            .finish()
    }
}

static REGISTRY: Mutex<Registry> = Mutex::new(Registry {
    active: 0,
    entries: Vec::new(),
    capped: false,
});

/// Number of stored forms, read without the lock for the no-secret fast path.
static ENTRY_COUNT: AtomicUsize = AtomicUsize::new(0);

fn registry() -> MutexGuard<'static, Registry> {
    REGISTRY.lock().unwrap_or_else(|e| e.into_inner())
}

/// Keeps the registry alive for one run.  See the module docs.
#[must_use = "the registry is cleared when the last guard drops"]
pub struct RunGuard {
    _private: (),
}

impl std::fmt::Debug for RunGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RunGuard(<redacted>)")
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        let mut reg = registry();
        reg.active = reg.active.saturating_sub(1);
        if reg.active == 0 {
            // `Zeroizing` wipes each buffer as it drops.
            reg.entries.clear();
            reg.entries.shrink_to_fit();
            reg.capped = false;
            ENTRY_COUNT.store(0, Ordering::SeqCst);
        }
    }
}

/// Start (or join) the scrubbing scope.  Values registered while any guard is
/// alive stay registered until the last one drops.
pub fn begin_run() -> RunGuard {
    registry().active += 1;
    RunGuard { _private: () }
}

/// Whether a scrubbing scope is open (registration is not a no-op).
pub fn is_active() -> bool {
    registry().active > 0
}

/// A redacted view of the registry for diagnostics: `active` guards and the
/// number of stored forms, never the values.
pub fn debug_summary() -> String {
    format!("{:?}", *registry())
}

/// Register a secret value and its derived forms (see the module docs).
/// A no-op without an active [`RunGuard`].
pub fn register(value: &str) {
    let mut reg = registry();
    if reg.active == 0 {
        return;
    }
    register_locked(&mut reg, value);
}

/// Register a basic-auth credential: `password` (as [`register`] does) and
/// the base64 of `user:password`, the payload of a `Basic` header.
pub fn register_basic_auth(user: &str, password: &str) {
    let mut reg = registry();
    if reg.active == 0 {
        return;
    }
    register_locked(&mut reg, password);
    if qualifies(password.trim()) {
        let pair = Zeroizing::new(format!("{user}:{password}"));
        let b64 = Zeroizing::new(base64::engine::general_purpose::STANDARD.encode(pair.as_bytes()));
        insert(&mut reg, &b64);
    }
}

fn qualifies(trimmed: &str) -> bool {
    !trimmed.is_empty() && trimmed.len() <= MAX_VALUE_LEN && trimmed.chars().count() >= MIN_SECRET_LEN
}

fn register_locked(reg: &mut Registry, value: &str) {
    let trimmed = value.trim();
    if !qualifies(trimmed) {
        return;
    }
    insert(reg, trimmed);
    if trimmed.len() != value.len() && value.len() <= MAX_VALUE_LEN {
        insert(reg, value);
    }
    if let Ok(json) = serde_json::to_string(trimmed).map(Zeroizing::new) {
        insert(reg, &json[1..json.len() - 1]);
    }
    let pct = Zeroizing::new(percent_encode(trimmed, false));
    insert(reg, &pct);
    let form = Zeroizing::new(percent_encode(trimmed, true));
    insert(reg, &form);
    let b64 = Zeroizing::new(base64::engine::general_purpose::STANDARD.encode(trimmed.as_bytes()));
    insert(reg, &b64);
}

/// Store one form: skip duplicates, keep longest-first order, honour the cap.
fn insert(reg: &mut Registry, form: &str) {
    if form.is_empty() || reg.entries.iter().any(|e| e.as_str() == form) {
        return;
    }
    if reg.entries.len() >= MAX_ENTRIES {
        if !reg.capped {
            reg.capped = true;
            tracing::warn!(
                max = MAX_ENTRIES,
                "secret scrubber is full; further values this run are not scrubbed"
            );
        }
        return;
    }
    let at = reg.entries.partition_point(|e| e.len() >= form.len());
    reg.entries.insert(at, Zeroizing::new(form.to_string()));
    ENTRY_COUNT.store(reg.entries.len(), Ordering::SeqCst);
}

/// RFC 3986 percent-encoding (unreserved characters kept), or the
/// `application/x-www-form-urlencoded` variant (`+` for a space).
fn percent_encode(s: &str, form: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            b' ' if form => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// `text` with every registered form replaced by [`REDACTED`].  Borrowed
/// (no allocation) when nothing is registered or nothing matches.
pub fn scrub_str(text: &str) -> Cow<'_, str> {
    if ENTRY_COUNT.load(Ordering::SeqCst) == 0 || text.is_empty() {
        return Cow::Borrowed(text);
    }
    let reg = registry();
    scrub_with(&reg.entries, text)
}

fn scrub_with<'a>(entries: &[Zeroizing<String>], text: &'a str) -> Cow<'a, str> {
    let mut out: Cow<'a, str> = Cow::Borrowed(text);
    for e in entries {
        if e.len() <= out.len() && out.contains(e.as_str()) {
            out = Cow::Owned(out.replace(e.as_str(), REDACTED));
        }
    }
    out
}

/// [`scrub_str`] into an owned `String`, reusing `text` when nothing matched.
pub fn scrub_string(text: String) -> String {
    match scrub_str(&text) {
        Cow::Borrowed(_) => text,
        Cow::Owned(s) => s,
    }
}

/// A copy of `value` with every string, and every object key, scrubbed at any
/// depth.
pub fn scrub_json(value: &serde_json::Value) -> serde_json::Value {
    if ENTRY_COUNT.load(Ordering::SeqCst) == 0 {
        return value.clone();
    }
    let reg = registry();
    scrub_json_with(&reg.entries, value)
}

fn scrub_json_with(entries: &[Zeroizing<String>], value: &serde_json::Value) -> serde_json::Value {
    use serde_json::Value as J;
    match value {
        J::String(s) => J::String(scrub_with(entries, s).into_owned()),
        J::Array(items) => J::Array(items.iter().map(|v| scrub_json_with(entries, v)).collect()),
        J::Object(map) => J::Object(
            map.iter()
                .map(|(k, v)| (scrub_with(entries, k).into_owned(), scrub_json_with(entries, v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// The whole `{:#}` chain of `err`, scrubbed.
pub fn scrub_error_text(err: &anyhow::Error) -> String {
    scrub_string(format!("{err:#}"))
}

/// `err` itself when its `{:#}` chain contains no registered form; otherwise
/// a new error whose message is the scrubbed chain (the original, with its
/// cause chain, is dropped so nothing can print it later).
pub fn scrub_error(err: anyhow::Error) -> anyhow::Error {
    if ENTRY_COUNT.load(Ordering::SeqCst) == 0 {
        return err;
    }
    let text = format!("{err:#}");
    match scrub_str(&text) {
        Cow::Borrowed(_) => err,
        Cow::Owned(s) => anyhow::anyhow!(s),
    }
}

/// Test-only lock: the registry is process-wide, so tests that open a scope
/// and assert on what is (not) scrubbed run one at a time.  Other crates'
/// tests use it through [`test_lock`].
#[doc(hidden)]
pub fn test_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const TOKEN: &str = "tok-SCRUB-1a2b3c4d";

    fn entries() -> usize {
        ENTRY_COUNT.load(Ordering::SeqCst)
    }

    #[test]
    fn replaces_a_registered_value_everywhere() {
        let _l = test_lock();
        let _g = begin_run();
        register(TOKEN);
        assert_eq!(scrub_str(&format!("a {TOKEN} b {TOKEN}")), "a [REDACTED] b [REDACTED]");
    }

    #[test]
    fn registration_without_a_guard_is_a_noop() {
        let _l = test_lock();
        register(TOKEN);
        assert_eq!(entries(), 0);
        assert!(matches!(scrub_str(TOKEN), Cow::Borrowed(_)));
    }

    #[test]
    fn derived_forms_are_scrubbed() {
        let _l = test_lock();
        let _g = begin_run();
        let secret = "p@ss w\"rd/+=1";
        register(secret);
        let json_escaped = serde_json::to_string(secret).unwrap();
        let json_escaped = &json_escaped[1..json_escaped.len() - 1];
        let b64 = base64::engine::general_purpose::STANDARD.encode(secret);
        for form in [
            secret.to_string(),
            json_escaped.to_string(),
            "p%40ss%20w%22rd%2F%2B%3D1".to_string(),
            "p%40ss+w%22rd%2F%2B%3D1".to_string(),
            b64,
        ] {
            let out = scrub_str(&format!("x={form};")).into_owned();
            assert_eq!(out, "x=[REDACTED];", "form {form:?} survived");
        }
        // A JSON document carrying the secret as a string stays valid JSON.
        let doc = json!({"echo": secret}).to_string();
        let scrubbed = scrub_str(&doc).into_owned();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&scrubbed).unwrap(),
            json!({"echo": "[REDACTED]"})
        );
    }

    #[test]
    fn basic_auth_pair_is_scrubbed() {
        let _l = test_lock();
        let _g = begin_run();
        register_basic_auth("svc-user", "hunter22pw");
        let header = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode("svc-user:hunter22pw")
        );
        assert_eq!(scrub_str(&header), "Basic [REDACTED]");
        assert_eq!(scrub_str("pw=hunter22pw"), "pw=[REDACTED]");
        // The user name alone is not a secret.
        assert_eq!(scrub_str("svc-user"), "svc-user");
    }

    #[test]
    fn longest_first() {
        let _l = test_lock();
        let _g = begin_run();
        register("abcdef");
        register("abcdef-and-more-secret");
        assert_eq!(
            scrub_str("[abcdef-and-more-secret] [abcdef]"),
            "[[REDACTED]] [[REDACTED]]"
        );
    }

    #[test]
    fn short_and_blank_values_are_skipped_and_values_are_trimmed() {
        let _l = test_lock();
        let _g = begin_run();
        register("abc12");
        register("   \t\n ");
        register("");
        assert_eq!(entries(), 0);
        assert_eq!(scrub_str("abc12"), "abc12");
        register("  padded-secret \n");
        assert_eq!(scrub_str("[padded-secret]"), "[[REDACTED]]");
        assert_eq!(scrub_str("<  padded-secret \n>"), "<[REDACTED]>");
    }

    #[test]
    fn oversized_values_are_skipped() {
        let _l = test_lock();
        let _g = begin_run();
        let big = "x".repeat(MAX_VALUE_LEN + 1);
        register(&big);
        assert_eq!(entries(), 0);
    }

    #[test]
    fn json_strings_and_keys_are_scrubbed_at_any_depth() {
        let _l = test_lock();
        let _g = begin_run();
        register(TOKEN);
        let v = json!({
            "n": 1,
            "echo": TOKEN,
            TOKEN: "keyed",
            "nested": [{"deep": format!("Bearer {TOKEN}")}, true, null],
        });
        assert_eq!(
            scrub_json(&v),
            json!({
                "n": 1,
                "echo": "[REDACTED]",
                "[REDACTED]": "keyed",
                "nested": [{"deep": "Bearer [REDACTED]"}, true, null],
            })
        );
    }

    #[test]
    fn cap_stops_growth() {
        let _l = test_lock();
        let _g = begin_run();
        for i in 0..(MAX_ENTRIES * 2) {
            register(&format!("cap-secret-{i:06}"));
        }
        assert_eq!(entries(), MAX_ENTRIES);
        // The first values stay scrubbed; the overflow does not.
        assert_eq!(scrub_str("cap-secret-000000"), REDACTED);
        let last = format!("cap-secret-{:06}", MAX_ENTRIES * 2 - 1);
        assert_eq!(scrub_str(&last), last);
    }

    #[test]
    fn no_match_returns_borrowed() {
        let _l = test_lock();
        assert!(matches!(scrub_str("nothing registered"), Cow::Borrowed(_)));
        let _g = begin_run();
        register(TOKEN);
        assert!(matches!(scrub_str("no secret in here"), Cow::Borrowed(_)));
        assert!(matches!(scrub_str(TOKEN), Cow::Owned(_)));
    }

    #[test]
    fn registry_clears_when_the_last_guard_drops() {
        let _l = test_lock();
        let a = begin_run();
        let b = begin_run();
        register(TOKEN);
        drop(a);
        // Another run is still active: its values stay registered.
        assert_eq!(scrub_str(TOKEN), REDACTED);
        drop(b);
        assert_eq!(entries(), 0);
        assert!(!is_active());
        assert_eq!(scrub_str(TOKEN), TOKEN);
    }

    #[test]
    fn concurrent_guards_share_and_clear() {
        let _l = test_lock();
        let handles: Vec<_> = (0..8)
            .map(|i| {
                std::thread::spawn(move || {
                    let _g = begin_run();
                    register(&format!("thread-secret-{i}"));
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    scrub_str(&format!("thread-secret-{i}")).into_owned()
                })
            })
            .collect();
        for h in handles {
            assert_eq!(h.join().unwrap(), REDACTED);
        }
        assert_eq!(entries(), 0);
        assert!(!is_active());
    }

    #[test]
    fn errors_are_scrubbed_through_the_whole_chain() {
        let _l = test_lock();
        let _g = begin_run();
        register(TOKEN);
        let err = anyhow::anyhow!("server said {TOKEN}").context("calling the api");
        assert_eq!(scrub_error_text(&err), "calling the api: server said [REDACTED]");
        let scrubbed = scrub_error(err);
        for text in [format!("{scrubbed}"), format!("{scrubbed:#}"), format!("{scrubbed:?}")] {
            assert!(!text.contains(TOKEN), "{text}");
        }
        // An error without a secret is returned as-is (chain intact).
        let clean = scrub_error(anyhow::anyhow!("root").context("outer"));
        assert_eq!(clean.chain().count(), 2);
    }

    #[test]
    fn debug_output_is_redacted() {
        let _l = test_lock();
        let g = begin_run();
        register(TOKEN);
        let summary = debug_summary();
        assert!(!summary.contains(TOKEN) && summary.contains("redacted"), "{summary}");
        let guard = format!("{g:?}");
        assert!(!guard.contains(TOKEN), "{guard}");
    }
}
