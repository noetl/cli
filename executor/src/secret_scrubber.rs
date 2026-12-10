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
//! # Scope and ownership
//!
//! [`begin_run`] returns a [`RunGuard`].  Every value registered through the
//! free functions ([`register`], [`register_basic_auth`]) is **owned** by every
//! run guard alive at that moment, and is dropped (zeroized) as soon as none of
//! its owners is alive any more — not only when the last guard of the process
//! drops — so a busy `noetl serve` whose runs overlap never accumulates old
//! tokens.  Registration is a no-op when no run guard is alive.
//!
//! The registry is process-wide, and scrubbing applies every registered value:
//! two concurrent runs scrub each other's values as well as their own
//! (over-scrubbing, never under-scrubbing).
//!
//! [`begin_pinned`] returns a guard that owns only what is registered through
//! it ([`RunGuard::register`]); free registrations do not attach to it.  A
//! long-lived command uses it for a value it holds for its whole lifetime (the
//! `noetl subscribe --credential` file) without pinning every run's values.
//!
//! Long-lived processes (`noetl serve`, `noetl subscribe`) take a run guard per
//! task / per dispatched message and scrub results inside that guard, before
//! it drops and before the result is stored, returned or logged.
//!
//! # What is registered
//!
//! [`register`] trims the value (credentials are trimmed on resolve) and also
//! keeps the untrimmed form when it differs, plus these derived forms when they
//! differ from the value: the JSON-escaped form (a `serde_json` string without
//! its quotes), the percent-encoded form with upper- and lower-case hex digits
//! (and the `+`-for-space form variant), and the base64 of the value in the
//! standard and URL-safe alphabets, padded and unpadded.
//! [`register_basic_auth`] adds the base64 of `user:password`, the form a
//! `Basic` header carries.
//!
//! Skipped, by design: values shorter than [`MIN_SECRET_LEN`] (6) characters
//! after trimming (scrubbing very short strings would wreck ordinary output)
//! and whitespace-only values.
//!
//! # Matching
//!
//! All stored forms are compiled into one Aho-Corasick automaton (rebuilt
//! lazily after the registry changes).  Scrubbing finds every occurrence of
//! every form in the ORIGINAL text — overlapping ones included — merges
//! overlapping ranges and replaces each merged range once, so two secrets that
//! overlap (`abcdefXYZ` and `XYZ123456` in `abcdefXYZ123456`) leave a single
//! marker and no fragment, and the inserted marker is never rescanned.  A match
//! lying entirely inside an existing [`REDACTED`] marker is ignored, so
//! scrubbing is idempotent.  The scan runs on a snapshot (`Arc`) taken from
//! the registry; no lock is held while a large output is scrubbed.
//!
//! # Fail closed
//!
//! A registration that cannot be honoured — a value longer than
//! [`MAX_VALUE_LEN`] (1 MiB), more than [`MAX_ENTRIES`] stored forms or more
//! than [`MAX_TOTAL_BYTES`] of them — does not silently leave the value
//! unscrubbed: it **poisons** the scrubber for as long as an owning guard
//! lives.  While poisoned, [`scrub_str`], [`scrub_json`] and [`scrub_error`]
//! return the fixed text [`CAPACITY_EXCEEDED`] instead of their input.  One
//! warning (never carrying the value) is logged when a guard becomes poisoned.
//!
//! # JSON
//!
//! [`scrub_json`] works on the structure: strings are scrubbed, a number or
//! bool whose canonical text contains a registered form becomes a string,
//! object keys are scrubbed and kept unique (`[REDACTED]`, `[REDACTED]_2`, ..)
//! without dropping values.  Sinks that write JSON text use
//! [`scrub_json_to_string`] / [`scrub_json_text`]: scrubbing serialized JSON
//! as text could produce invalid JSON (`{"echo":[REDACTED]}`).
//!
//! # Hygiene
//!
//! Values are stored only inside [`zeroize::Zeroizing`] buffers (wiped when
//! their last owner drops), are never logged, never persisted, and the
//! registry / guard `Debug` output is redacted.  The matching automaton holds
//! its own copy of the forms, which is not zeroized; it is dropped when the
//! registry changes and the last in-flight scrub using it finishes.
//!
//! # Not covered
//!
//! In-memory data flowing between steps is not scrubbed (a later step may
//! legitimately need a value an earlier one returned); scrubbing happens at
//! persistence and display boundaries only.  A secret transformed some other
//! way (hashed, truncated, split, re-encoded beyond the forms above) is not
//! recognised.

use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use aho_corasick::{AhoCorasick, MatchKind};
use base64::Engine as _;
use zeroize::Zeroizing;

/// The text that replaces a registered secret.
pub const REDACTED: &str = "[REDACTED]";
/// What every scrub returns while the scrubber is poisoned (see the module
/// docs, "Fail closed").
pub const CAPACITY_EXCEEDED: &str = "[REDACTED: secret scrubber capacity exceeded]";
/// Values shorter than this (in characters, after trimming) are not registered.
pub const MIN_SECRET_LEN: usize = 6;
/// A value longer than this (in bytes, after trimming) poisons the scrubber.
pub const MAX_VALUE_LEN: usize = 1024 * 1024;
/// Maximum number of stored forms (values plus derived forms).
pub const MAX_ENTRIES: usize = 4096;
/// Maximum total size of the stored forms, in bytes.
pub const MAX_TOTAL_BYTES: usize = 32 * 1024 * 1024;

type GuardId = u64;

struct Entry {
    form: Zeroizing<String>,
    /// Live guards owning this form; the entry is dropped when this empties.
    owners: Vec<GuardId>,
}

struct GuardInfo {
    id: GuardId,
    /// Free registrations attach to it ([`begin_run`]), or not ([`begin_pinned`]).
    ambient: bool,
    /// A registration it owns could not be honoured.
    poisoned: bool,
}

/// What a scrub runs against: built from the registry, then used without the
/// registry lock.
struct Snapshot {
    poisoned: bool,
    matcher: Option<AhoCorasick>,
}

struct Registry {
    next_id: GuardId,
    guards: Vec<GuardInfo>,
    entries: Vec<Entry>,
    total_bytes: usize,
    /// `None` after a change; rebuilt on the next scrub.
    snapshot: Option<Arc<Snapshot>>,
    /// Bumped on every change, so a snapshot built from older forms is not
    /// cached.
    generation: u64,
}

impl std::fmt::Debug for Registry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registry")
            .field("active", &self.guards.len())
            .field("poisoned", &self.poisoned())
            .field("entries", &format_args!("<{} redacted>", self.entries.len()))
            .finish()
    }
}

impl Registry {
    fn poisoned(&self) -> bool {
        self.guards.iter().any(|g| g.poisoned)
    }

    /// Mark the scrub state changed: drop the snapshot, update the fast path.
    fn changed(&mut self) {
        self.snapshot = None;
        self.generation = self.generation.wrapping_add(1);
        SCRUBBING.store(!self.entries.is_empty() || self.poisoned(), Ordering::SeqCst);
    }

    fn ambient_owners(&self) -> Vec<GuardId> {
        self.guards.iter().filter(|g| g.ambient).map(|g| g.id).collect()
    }

    /// Poison `owners`; true when at least one was not poisoned before.
    fn poison(&mut self, owners: &[GuardId]) -> bool {
        let mut newly = false;
        for g in self.guards.iter_mut().filter(|g| owners.contains(&g.id)) {
            newly |= !g.poisoned;
            g.poisoned = true;
        }
        self.changed();
        newly
    }

    /// Drop entries no live guard owns (zeroized as they drop).
    fn evict_unowned(&mut self) {
        let before = self.entries.len();
        self.entries.retain(|e| !e.owners.is_empty());
        if self.entries.len() != before {
            self.total_bytes = self.entries.iter().map(|e| e.form.len()).sum();
        }
    }

    /// Store one form for `owners`.  `false` when it cannot be honoured.
    fn insert(&mut self, form: &str, owners: &[GuardId]) -> bool {
        if form.is_empty() {
            return true;
        }
        if let Some(e) = self.entries.iter_mut().find(|e| e.form.as_str() == form) {
            for o in owners {
                if !e.owners.contains(o) {
                    e.owners.push(*o);
                }
            }
            return true;
        }
        if self.entries.len() >= MAX_ENTRIES || self.total_bytes + form.len() > MAX_TOTAL_BYTES {
            self.evict_unowned();
            if self.entries.len() >= MAX_ENTRIES || self.total_bytes + form.len() > MAX_TOTAL_BYTES {
                return false;
            }
        }
        self.total_bytes += form.len();
        self.entries.push(Entry {
            form: Zeroizing::new(form.to_string()),
            owners: owners.to_vec(),
        });
        true
    }
}

/// Above this many bytes of forms the matcher is a (contiguous) NFA: a DFA's
/// build time and memory grow far faster with the pattern size.
const DFA_MAX_BYTES: usize = 64 * 1024;

fn build_snapshot(poisoned: bool, forms: &[Zeroizing<String>]) -> Snapshot {
    use aho_corasick::AhoCorasickKind;
    if poisoned || forms.is_empty() {
        return Snapshot {
            poisoned,
            matcher: None,
        };
    }
    let total: usize = forms.iter().map(|f| f.len()).sum();
    let kind = if total <= DFA_MAX_BYTES {
        AhoCorasickKind::DFA
    } else {
        AhoCorasickKind::ContiguousNFA
    };
    // Standard semantics: required for overlapping iteration, which reports
    // every occurrence of every form.
    match AhoCorasick::builder()
        .match_kind(MatchKind::Standard)
        .kind(Some(kind))
        .build(forms.iter().map(|f| f.as_bytes()))
    {
        Ok(ac) => Snapshot {
            poisoned: false,
            matcher: Some(ac),
        },
        // Cannot build the matcher: fail closed.
        Err(_) => Snapshot {
            poisoned: true,
            matcher: None,
        },
    }
}

/// The snapshot to scrub with.  The matcher is built OUTSIDE the registry
/// lock (from a zeroizing copy of the forms) and cached unless the registry
/// changed meanwhile.
fn snapshot() -> Arc<Snapshot> {
    let (generation, poisoned, forms) = {
        let reg = registry();
        if let Some(s) = &reg.snapshot {
            return s.clone();
        }
        let forms: Vec<Zeroizing<String>> = if reg.poisoned() {
            Vec::new()
        } else {
            reg.entries.iter().map(|e| e.form.clone()).collect()
        };
        (reg.generation, reg.poisoned(), forms)
    };
    let snap = Arc::new(build_snapshot(poisoned, &forms));
    drop(forms);
    let mut reg = registry();
    if reg.generation == generation {
        reg.snapshot = Some(snap.clone());
    }
    snap
}

static REGISTRY: Mutex<Registry> = Mutex::new(Registry {
    next_id: 1,
    guards: Vec::new(),
    entries: Vec::new(),
    total_bytes: 0,
    snapshot: None,
    generation: 0,
});

/// Whether anything is registered or the scrubber is poisoned: the lock-free
/// fast path of every scrub.
static SCRUBBING: AtomicBool = AtomicBool::new(false);

fn registry() -> MutexGuard<'static, Registry> {
    REGISTRY.lock().unwrap_or_else(|e| e.into_inner())
}

/// Owns the values registered while it lives.  See the module docs.
#[must_use = "registered values are dropped when their last owning guard drops"]
pub struct RunGuard {
    id: GuardId,
}

impl std::fmt::Debug for RunGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RunGuard(<redacted>)")
    }
}

impl RunGuard {
    /// Register `value` (and its derived forms) owned by this guard only.
    /// Works for a [`begin_pinned`] guard too.
    pub fn register(&self, value: &str) {
        register_for(Some(&[self.id]), value);
    }

    /// [`register_basic_auth`] owned by this guard only.
    pub fn register_basic_auth(&self, user: &str, password: &str) {
        register_basic_auth_for(Some(&[self.id]), user, password);
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        let mut reg = registry();
        reg.guards.retain(|g| g.id != self.id);
        let id = self.id;
        for e in reg.entries.iter_mut() {
            e.owners.retain(|o| *o != id);
        }
        // `Zeroizing` wipes each buffer as it drops.
        reg.evict_unowned();
        if reg.entries.is_empty() {
            reg.entries.shrink_to_fit();
        }
        reg.changed();
    }
}

fn new_guard(ambient: bool) -> RunGuard {
    let mut reg = registry();
    let id = reg.next_id;
    reg.next_id += 1;
    reg.guards.push(GuardInfo {
        id,
        ambient,
        poisoned: false,
    });
    RunGuard { id }
}

/// Start a run scope: values registered through the free functions while the
/// guard lives are owned by it (and by every other run guard alive then).
pub fn begin_run() -> RunGuard {
    new_guard(true)
}

/// A guard that owns only what is registered through [`RunGuard::register`].
pub fn begin_pinned() -> RunGuard {
    new_guard(false)
}

/// Whether a run scope is open (free registration is not a no-op).
pub fn is_active() -> bool {
    registry().guards.iter().any(|g| g.ambient)
}

/// Whether any scrub currently changes text (something is registered, or the
/// scrubber is poisoned).  Lock-free.
pub fn is_scrubbing() -> bool {
    SCRUBBING.load(Ordering::SeqCst)
}

/// A redacted view of the registry for diagnostics: active guards, poisoned
/// state and the number of stored forms, never the values.
pub fn debug_summary() -> String {
    format!("{:?}", *registry())
}

/// Register a secret value and its derived forms (see the module docs), owned
/// by every live run guard.  A no-op without one.
pub fn register(value: &str) {
    register_for(None, value);
}

/// Register a basic-auth credential: `password` (as [`register`] does) and
/// the base64 of `user:password`, the payload of a `Basic` header.
pub fn register_basic_auth(user: &str, password: &str) {
    register_basic_auth_for(None, user, password);
}

fn qualifies(trimmed: &str) -> bool {
    !trimmed.is_empty() && trimmed.chars().count() >= MIN_SECRET_LEN
}

/// The forms of `value` to store; `None` when it is too large to honour.
fn forms_of(value: &str) -> Option<Vec<Zeroizing<String>>> {
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
    let trimmed = value.trim();
    if !qualifies(trimmed) {
        return Some(Vec::new());
    }
    if trimmed.len() > MAX_VALUE_LEN {
        return None;
    }
    let mut forms = vec![Zeroizing::new(trimmed.to_string())];
    if trimmed.len() != value.len() && value.len() <= MAX_VALUE_LEN {
        forms.push(Zeroizing::new(value.to_string()));
    }
    if let Ok(json) = serde_json::to_string(trimmed).map(Zeroizing::new) {
        forms.push(Zeroizing::new(json[1..json.len() - 1].to_string()));
    }
    forms.push(Zeroizing::new(percent_encode(trimmed, false, true)));
    forms.push(Zeroizing::new(percent_encode(trimmed, false, false)));
    forms.push(Zeroizing::new(percent_encode(trimmed, true, true)));
    for engine in [&STANDARD, &URL_SAFE, &STANDARD_NO_PAD, &URL_SAFE_NO_PAD] {
        forms.push(Zeroizing::new(engine.encode(trimmed.as_bytes())));
    }
    Some(forms)
}

/// Store `forms` for `owners` (`None`: every live run guard).  Logs one
/// warning, outside the lock, when this poisons a guard.
fn store(owners: Option<&[GuardId]>, forms: Option<Vec<Zeroizing<String>>>) {
    let newly_poisoned = {
        let mut reg = registry();
        let owners: Vec<GuardId> = match owners {
            Some(o) => o
                .iter()
                .copied()
                .filter(|id| reg.guards.iter().any(|g| g.id == *id))
                .collect(),
            None => reg.ambient_owners(),
        };
        if owners.is_empty() {
            return;
        }
        match forms {
            Some(forms) if forms.is_empty() => return,
            Some(forms) => {
                let mut ok = true;
                for f in &forms {
                    ok &= reg.insert(f, &owners);
                }
                if ok {
                    reg.changed();
                    false
                } else {
                    reg.poison(&owners)
                }
            }
            None => reg.poison(&owners),
        }
    };
    if newly_poisoned {
        tracing::warn!(
            max_value_bytes = MAX_VALUE_LEN,
            max_entries = MAX_ENTRIES,
            max_total_bytes = MAX_TOTAL_BYTES,
            "a secret could not be registered with the value scrubber; scrubbed output is \
             replaced entirely until the run ends (fail closed)"
        );
    }
}

fn register_for(owners: Option<&[GuardId]>, value: &str) {
    store(owners, forms_of(value));
}

fn register_basic_auth_for(owners: Option<&[GuardId]>, user: &str, password: &str) {
    register_for(owners, password);
    if qualifies(password.trim()) {
        let pair = Zeroizing::new(format!("{user}:{password}"));
        let forms = if pair.len() > MAX_VALUE_LEN {
            None
        } else {
            Some(vec![Zeroizing::new(
                base64::engine::general_purpose::STANDARD.encode(pair.as_bytes()),
            )])
        };
        store(owners, forms);
    }
}

/// RFC 3986 percent-encoding (unreserved characters kept), or the
/// `application/x-www-form-urlencoded` variant (`+` for a space), with upper-
/// or lower-case hex digits.
fn percent_encode(s: &str, form: bool, upper: bool) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            b' ' if form => out.push('+'),
            _ if upper => {
                let _ = write!(out, "%{b:02X}");
            }
            _ => {
                let _ = write!(out, "%{b:02x}");
            }
        }
    }
    out
}

/// The current snapshot, or `None` on the fast path (nothing to scrub).
fn current() -> Option<Arc<Snapshot>> {
    if !SCRUBBING.load(Ordering::SeqCst) {
        return None;
    }
    Some(snapshot())
}

/// Byte ranges of `text` to replace: every occurrence of every form, merged
/// where they overlap, minus matches lying wholly inside an existing marker.
fn ranges(matcher: &AhoCorasick, text: &str) -> Vec<(usize, usize)> {
    let markers: Vec<(usize, usize)> = if text.contains(REDACTED) {
        text.match_indices(REDACTED).map(|(i, m)| (i, i + m.len())).collect()
    } else {
        Vec::new()
    };
    let inside_marker = |s: usize, e: usize| {
        let i = markers.partition_point(|m| m.0 <= s);
        i > 0 && markers[i - 1].1 >= e
    };
    // Overlapping matches arrive in increasing END order, so a new match can
    // only extend or swallow the most recent merged ranges.
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for m in matcher.find_overlapping_iter(text) {
        let (mut s, e) = (m.start(), m.end());
        if inside_marker(s, e) {
            continue;
        }
        while let Some(&(ls, le)) = merged.last() {
            if le > s {
                s = s.min(ls);
                merged.pop();
            } else {
                break;
            }
        }
        merged.push((s, e));
    }
    merged
}

fn scrub_with<'a>(snap: &Snapshot, text: &'a str) -> Cow<'a, str> {
    if snap.poisoned {
        return Cow::Borrowed(CAPACITY_EXCEEDED);
    }
    let Some(matcher) = &snap.matcher else {
        return Cow::Borrowed(text);
    };
    if text.is_empty() {
        return Cow::Borrowed(text);
    }
    let ranges = ranges(matcher, text);
    if ranges.is_empty() {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for (s, e) in ranges {
        // Forms are valid UTF-8, so matches start and end on char boundaries.
        out.push_str(&text[at..s]);
        out.push_str(REDACTED);
        at = e;
    }
    out.push_str(&text[at..]);
    Cow::Owned(out)
}

/// `text` with every registered form replaced by [`REDACTED`] (or
/// [`CAPACITY_EXCEEDED`] while poisoned).  Borrowed (no allocation) when
/// nothing is registered or nothing matches.
pub fn scrub_str(text: &str) -> Cow<'_, str> {
    match current() {
        None => Cow::Borrowed(text),
        Some(snap) => scrub_with(&snap, text),
    }
}

/// [`scrub_str`] into an owned `String`, reusing `text` when nothing matched.
pub fn scrub_string(text: String) -> String {
    match scrub_str(&text) {
        Cow::Borrowed(b) if std::ptr::eq(b, text.as_str()) => text,
        other => other.into_owned(),
    }
}

/// A structurally scrubbed copy of `value` (see the module docs, "JSON").
pub fn scrub_json(value: &serde_json::Value) -> serde_json::Value {
    match current() {
        None => value.clone(),
        Some(snap) if snap.poisoned => serde_json::Value::String(CAPACITY_EXCEEDED.to_string()),
        Some(snap) => scrub_json_with(&snap, value),
    }
}

fn scrub_json_with(snap: &Snapshot, value: &serde_json::Value) -> serde_json::Value {
    use serde_json::Value as J;
    match value {
        J::String(s) => J::String(scrub_with(snap, s).into_owned()),
        J::Number(_) | J::Bool(_) => {
            let text = value.to_string();
            match scrub_with(snap, &text) {
                Cow::Borrowed(_) => value.clone(),
                Cow::Owned(s) => J::String(s),
            }
        }
        J::Null => J::Null,
        J::Array(items) => J::Array(items.iter().map(|v| scrub_json_with(snap, v)).collect()),
        J::Object(map) => J::Object(scrub_object(snap, map, true)),
    }
}

/// Scrub an object's values, and its keys when `keys`; renamed keys that
/// collide get `_2`, `_3`, .. so no value is dropped.
fn scrub_object(
    snap: &Snapshot,
    map: &serde_json::Map<String, serde_json::Value>,
    keys: bool,
) -> serde_json::Map<String, serde_json::Value> {
    let mut out = serde_json::Map::new();
    let mut renamed = Vec::new();
    for (k, v) in map {
        let v = scrub_json_with(snap, v);
        match if keys {
            scrub_with(snap, k)
        } else {
            Cow::Borrowed(k.as_str())
        } {
            Cow::Borrowed(_) => {
                out.insert(k.clone(), v);
            }
            Cow::Owned(new_key) => renamed.push((new_key, v)),
        }
    }
    for (key, v) in renamed {
        let mut candidate = key.clone();
        let mut n = 2;
        while out.contains_key(&candidate) {
            candidate = format!("{key}_{n}");
            n += 1;
        }
        out.insert(candidate, v);
    }
    out
}

/// [`scrub_json`] of an object, scrubbing its values at any depth but keeping
/// its own (top-level) keys — for maps keyed by playbook-author text such as
/// step names.  A non-object is scrubbed as [`scrub_json`] does.
pub fn scrub_json_values(value: &serde_json::Value) -> serde_json::Value {
    match (current(), value) {
        (None, _) => value.clone(),
        (Some(snap), _) if snap.poisoned => serde_json::Value::String(CAPACITY_EXCEEDED.to_string()),
        (Some(snap), serde_json::Value::Object(map)) => serde_json::Value::Object(scrub_object(&snap, map, false)),
        (Some(snap), other) => scrub_json_with(&snap, other),
    }
}

/// Compact JSON text of `value`, scrubbed structurally BEFORE serializing.
pub fn scrub_json_to_string(value: &serde_json::Value) -> String {
    scrub_json(value).to_string()
}

/// Pretty JSON text of `value`, scrubbed structurally before serializing.
pub fn scrub_json_to_string_pretty(value: &serde_json::Value) -> String {
    serde_json::to_string_pretty(&scrub_json(value)).unwrap_or_default()
}

/// Scrub text that may hold a JSON document: an object or array is parsed,
/// scrubbed structurally and re-serialized (only when something changed, so
/// clean text keeps its formatting); anything else is scrubbed as text.
pub fn scrub_json_text(text: &str) -> Cow<'_, str> {
    let Some(snap) = current() else {
        return Cow::Borrowed(text);
    };
    if snap.poisoned {
        return Cow::Borrowed(CAPACITY_EXCEEDED);
    }
    let t = text.trim_start();
    if t.starts_with('{') || t.starts_with('[') {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(text) {
            let scrubbed = scrub_json_with(&snap, &v);
            return if scrubbed == v {
                Cow::Borrowed(text)
            } else {
                Cow::Owned(scrubbed.to_string())
            };
        }
    }
    scrub_with(&snap, text)
}

/// The whole `{:#}` chain of `err`, scrubbed.
pub fn scrub_error_text(err: &anyhow::Error) -> String {
    scrub_string(format!("{err:#}"))
}

/// `err` itself when its `{:#}` chain contains no registered form; otherwise
/// a new error whose message is the scrubbed chain (the original, with its
/// cause chain, is dropped so nothing can print it later).
pub fn scrub_error(err: anyhow::Error) -> anyhow::Error {
    if !is_scrubbing() {
        return err;
    }
    let text = format!("{err:#}");
    match scrub_str(&text) {
        Cow::Borrowed(b) if std::ptr::eq(b, text.as_str()) => err,
        other => anyhow::anyhow!(other.into_owned()),
    }
}

/// Install (once per process) a panic hook that prints the panic message
/// scrubbed instead of the default hook's raw text: `thread '<name>'
/// panicked at <location>:\n<payload>`.  With `RUST_BACKTRACE` set (not `0`)
/// a captured backtrace is printed too, scrubbed; otherwise the default
/// hook's hint is.
pub fn install_panic_hook() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::panic::set_hook(Box::new(|info| {
            use std::io::Write as _;
            let thread = std::thread::current();
            let name = thread.name().unwrap_or("<unnamed>");
            let mut text = format!("\nthread '{name}' {info}\n");
            let backtrace = std::env::var("RUST_BACKTRACE").map(|v| v != "0").unwrap_or(false);
            if backtrace {
                text.push_str(&format!(
                    "stack backtrace:\n{}\n",
                    std::backtrace::Backtrace::force_capture()
                ));
            } else {
                text.push_str("note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n");
            }
            let _ = std::io::stderr().write_all(scrub_str(&text).as_bytes());
        }));
    });
}

/// Test-only lock: the registry is process-wide, so tests that open a scope
/// and assert on what is (not) scrubbed run one at a time.  Other crates'
/// tests reach it through the `test-util` feature.
#[cfg(any(test, feature = "test-util"))]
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
        registry().entries.len()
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
        assert!(!is_scrubbing());
        assert!(matches!(scrub_str(TOKEN), Cow::Borrowed(_)));
    }

    #[test]
    fn derived_forms_are_scrubbed() {
        use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
        let _l = test_lock();
        let _g = begin_run();
        // Bytes chosen so the base64 alphabets differ (`+/` vs `-_`) and
        // padding is present.
        let secret = "p@ss w\"rd/+=1\u{fb}\u{ff}?!";
        register(secret);
        let json_escaped = serde_json::to_string(secret).unwrap();
        let json_escaped = &json_escaped[1..json_escaped.len() - 1];
        let mut forms = vec![
            secret.to_string(),
            json_escaped.to_string(),
            "p%40ss%20w%22rd%2F%2B%3D1%C3%BB%C3%BF%3F%21".to_string(),
            "p%40ss%20w%22rd%2f%2b%3d1%c3%bb%c3%bf%3f%21".to_string(),
            "p%40ss+w%22rd%2F%2B%3D1%C3%BB%C3%BF%3F%21".to_string(),
        ];
        for engine in [&STANDARD, &URL_SAFE, &STANDARD_NO_PAD, &URL_SAFE_NO_PAD] {
            forms.push(engine.encode(secret));
        }
        assert_ne!(forms[5], forms[6], "alphabets must differ for this test");
        assert_ne!(forms[5], forms[7], "padding must differ for this test");
        for form in forms {
            let out = scrub_str(&format!("x={form};")).into_owned();
            assert_eq!(out, "x=[REDACTED];", "form {form:?} survived");
        }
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
    fn contained_values_are_removed_whole() {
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
    fn overlapping_secrets_leave_one_marker_and_no_fragment() {
        let _l = test_lock();
        let _g = begin_run();
        register("abcdefXYZ");
        register("XYZ123456");
        assert_eq!(scrub_str("<abcdefXYZ123456>"), "<[REDACTED]>");
        // Registration order does not matter.
        let _h = begin_run();
        register("QRS999999");
        register("mnopqrQRS");
        assert_eq!(scrub_str("mnopqrQRS999999!"), "[REDACTED]!");
        // Adjacent (non-overlapping) secrets stay two markers.
        assert_eq!(scrub_str("abcdefXYZXYZ123456"), "[REDACTED][REDACTED]");
    }

    #[test]
    fn the_marker_is_stable() {
        let _l = test_lock();
        let _g = begin_run();
        // A registered value that is part of the marker text.
        register("REDACTED");
        register(TOKEN);
        let once = scrub_str(&format!("a {TOKEN} b")).into_owned();
        assert_eq!(once, "a [REDACTED] b");
        assert_eq!(scrub_str(&once), once, "rescanning the marker changed it");
        // The bare word outside a marker is still scrubbed.
        assert_eq!(scrub_str("REDACTED"), REDACTED);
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
    fn non_ascii_text_is_scrubbed_on_char_boundaries() {
        let _l = test_lock();
        let _g = begin_run();
        register("пароль-секрет");
        assert_eq!(scrub_str("ключ=пароль-секрет; ünïcode"), "ключ=[REDACTED]; ünïcode");
    }

    #[test]
    fn oversized_value_fails_closed_while_its_owner_lives() {
        let _l = test_lock();
        let outer = begin_run();
        register(TOKEN);
        {
            let g = begin_run();
            let big = "x".repeat(MAX_VALUE_LEN + 1);
            register(&big);
            assert_eq!(scrub_str("anything at all"), CAPACITY_EXCEEDED);
            assert_eq!(scrub_json(&json!({"a": 1})), json!(CAPACITY_EXCEEDED));
            assert_eq!(scrub_json_values(&json!({"step": "ok"})), json!(CAPACITY_EXCEEDED));
            assert_eq!(scrub_json_text("{\"a\":1}"), CAPACITY_EXCEEDED);
            assert_eq!(scrub_error(anyhow::anyhow!("boom")).to_string(), CAPACITY_EXCEEDED);
            assert_eq!(scrub_error_text(&anyhow::anyhow!("boom")), CAPACITY_EXCEEDED);
            assert!(debug_summary().contains("poisoned: true"));
            drop(g);
        }
        // `outer` also owned the oversized registration (it was live then).
        assert_eq!(scrub_str("anything"), CAPACITY_EXCEEDED);
        drop(outer);
        assert_eq!(scrub_str("anything"), "anything");
        assert!(!is_scrubbing());
    }

    #[test]
    fn a_value_at_the_limit_is_accepted() {
        let _l = test_lock();
        let _g = begin_run();
        let big = "y".repeat(MAX_VALUE_LEN);
        register(&big);
        assert_eq!(scrub_str(&format!("<{big}>")), "<[REDACTED]>");
        assert_eq!(scrub_str("unrelated"), "unrelated");
    }

    #[test]
    fn entry_cap_fails_closed() {
        let _l = test_lock();
        let g = begin_run();
        // Each value yields the value plus its distinct base64 forms.
        let mut i = 0;
        while !debug_summary().contains("poisoned: true") {
            register(&format!("cap-secret-{i:08}"));
            i += 1;
            assert!(i < MAX_ENTRIES * 2, "cap never reached");
        }
        assert!(entries() <= MAX_ENTRIES);
        assert_eq!(scrub_str("cap-secret-00000000"), CAPACITY_EXCEEDED);
        drop(g);
        assert_eq!(entries(), 0);
        assert_eq!(scrub_str("cap-secret-00000000"), "cap-secret-00000000");
    }

    #[test]
    fn pinned_guard_owns_only_its_own_values() {
        let _l = test_lock();
        let pinned = begin_pinned();
        assert!(!is_active(), "a pinned guard does not open a run scope");
        register("free-before-run");
        assert_eq!(entries(), 0);
        pinned.register("pinned-secret-1");
        {
            let _run = begin_run();
            register("run-secret-123");
            assert_eq!(scrub_str("pinned-secret-1 run-secret-123"), "[REDACTED] [REDACTED]");
        }
        // The run's value is gone; the pinned one stays.
        assert_eq!(scrub_str("pinned-secret-1 run-secret-123"), "[REDACTED] run-secret-123");
        drop(pinned);
        assert_eq!(entries(), 0);
    }

    #[test]
    fn entries_drop_when_their_owners_are_gone_even_if_other_guards_live() {
        let _l = test_lock();
        // A busy server: runs overlap, so some guard is always alive.
        let mut previous = begin_run();
        register("first-run-token");
        for i in 0..5 {
            let next = begin_run();
            drop(previous);
            register(&format!("run-{i}-token-xyz"));
            previous = next;
        }
        assert_eq!(scrub_str("first-run-token"), "first-run-token");
        assert_eq!(scrub_str("run-3-token-xyz"), "run-3-token-xyz");
        assert_eq!(scrub_str("run-4-token-xyz"), REDACTED);
        drop(previous);
        assert_eq!(entries(), 0);
    }

    #[test]
    fn json_is_scrubbed_structurally() {
        let _l = test_lock();
        let _g = begin_run();
        register(TOKEN);
        register("123456");
        let v = json!({
            "n": 1,
            "pin": 123456,
            "big": 99123456,
            "echo": TOKEN,
            TOKEN: "keyed",
            "nested": [{"deep": format!("Bearer {TOKEN}")}, true, null],
        });
        assert_eq!(
            scrub_json(&v),
            json!({
                "n": 1,
                "pin": "[REDACTED]",
                "big": "99[REDACTED]",
                "echo": "[REDACTED]",
                "[REDACTED]": "keyed",
                "nested": [{"deep": "Bearer [REDACTED]"}, true, null],
            })
        );
        // Serialized output stays valid JSON (text replacement would not).
        let text = scrub_json_to_string(&json!({"echo": 123456}));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&text).unwrap(),
            json!({"echo": "[REDACTED]"})
        );
        let pretty = scrub_json_to_string_pretty(&json!({"echo": 123456}));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&pretty).unwrap(),
            json!({"echo": "[REDACTED]"})
        );
        // scrub_json_text: JSON documents structurally, other text as text.
        let doc = scrub_json_text("{\"echo\": 123456}").into_owned();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&doc).unwrap(),
            json!({"echo": "[REDACTED]"})
        );
        assert_eq!(scrub_json_text("pin 123456"), "pin [REDACTED]");
        assert!(matches!(scrub_json_text("{\"clean\": 1}"), Cow::Borrowed(_)));
    }

    #[test]
    fn colliding_keys_stay_unique_and_values_are_kept() {
        let _l = test_lock();
        let _g = begin_run();
        register("key-secret-aaa");
        register("key-secret-bbb");
        let v = json!({
            "key-secret-aaa": 1,
            "key-secret-bbb": 2,
            "[REDACTED]": 0,
            "plain": 3,
        });
        let out = scrub_json(&v);
        let obj = out.as_object().unwrap();
        assert_eq!(obj.len(), 4, "{out}");
        assert_eq!(obj["[REDACTED]"], json!(0));
        assert_eq!(obj["plain"], json!(3));
        let mut renamed = vec![obj["[REDACTED]_2"].clone(), obj["[REDACTED]_3"].clone()];
        renamed.sort_by_key(|v| v.as_i64());
        assert_eq!(renamed, vec![json!(1), json!(2)]);
        // Deterministic.
        assert_eq!(scrub_json(&v), out);
        // scrub_json_values keeps the top-level keys.
        assert_eq!(
            scrub_json_values(&json!({"key-secret-aaa": {"key-secret-bbb": "key-secret-aaa"}})),
            json!({"key-secret-aaa": {"[REDACTED]": "[REDACTED]"}})
        );
    }

    #[test]
    fn large_text_with_many_forms_is_fast() {
        let _l = test_lock();
        let _g = begin_run();
        for i in 0..200 {
            // 200 values x 3 distinct forms (value, padded / unpadded base64).
            register(&format!("perf-secret-{i:05}-abcdefghij"));
        }
        let forms = entries();
        assert!(forms >= 500, "{forms}");
        let mut text = "lorem ipsum dolor sit amet ".repeat(40_000);
        text.truncate(1024 * 1024 - 100);
        text.push_str(" perf-secret-00042-abcdefghij end");
        let start = std::time::Instant::now();
        let out = scrub_str(&text);
        let took = start.elapsed();
        assert!(out.ends_with(" [REDACTED] end"));
        // Generous: debug builds of the matcher are slow, but a per-form
        // rescan of the text would take far longer than this.
        assert!(took < std::time::Duration::from_secs(5), "took {took:?}");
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
        // `b` owns it too.
        assert_eq!(scrub_str(TOKEN), REDACTED);
        drop(b);
        assert_eq!(entries(), 0);
        assert!(!is_active());
        assert_eq!(scrub_str(TOKEN), TOKEN);
    }

    #[test]
    fn concurrent_guards_share_and_clear() {
        let _l = test_lock();
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let _g = begin_run();
                    register(&format!("thread-secret-{i}"));
                    barrier.wait();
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

    /// The panic hook prints the panic message scrubbed.  Runs the panic in a
    /// child process (this test binary, filtered to this test) so the real
    /// hook writes to a captured stderr.
    #[test]
    fn panic_hook_scrubs_the_message() {
        const CHILD: &str = "NOETL_SCRUBBER_PANIC_CHILD";
        if std::env::var_os(CHILD).is_some() {
            install_panic_hook();
            let _g = begin_run();
            register(TOKEN);
            panic!("leaking {TOKEN} in a panic");
        }
        for backtrace in ["0", "1"] {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "secret_scrubber::tests::panic_hook_scrubs_the_message",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("RUST_BACKTRACE", backtrace)
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(!out.status.success());
            assert!(stderr.contains("leaking [REDACTED] in a panic"), "{stderr}");
            assert!(!stderr.contains(TOKEN) && !stdout.contains(TOKEN), "{stderr}\n{stdout}");
            if backtrace == "1" {
                assert!(stderr.contains("stack backtrace:"), "{stderr}");
            }
        }
    }
}
