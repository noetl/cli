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
//! (and the `+`-for-space form variant; for a value holding `*` or `~`, also
//! the `application/x-www-form-urlencoded` form, which keeps `*` and encodes
//! `~`), and the base64 of the value in the
//! standard and URL-safe alphabets, padded and unpadded.  A value longer than
//! [`ENCODED_FORMS_MAX_LEN`] (512 bytes) — typically a whole credential
//! document, whose sensitive leaves are registered on their own — keeps only
//! its plain and JSON-escaped forms: its encoded forms would bloat the matcher
//! and nobody puts a whole document in a URL or a header.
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
//! lazily, only after a NEW form is stored, a form is evicted or the poisoned
//! state changes: re-registering a known value merely adds owners, so the
//! credential resolves of a busy run do not rebuild it).  Scrubbing finds every occurrence of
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
//! [`scrub_json_text`] never trusts the parse alone: parsing loses
//! information (a duplicate key keeps only its last value, an integer beyond
//! `u64` becomes a float that prints differently), so the RAW text is
//! scrubbed as text first.  The structural result is returned only when it
//! changed something and its serialization holds no registered form;
//! otherwise the text-scrubbed string is (possibly invalid JSON, never a
//! leak).
//!
//! # Hygiene
//!
//! Values are stored only inside [`zeroize::Zeroizing`] buffers (wiped when
//! their last owner drops), are never logged, never persisted, and the
//! registry / guard `Debug` output is redacted.  Derived forms are built in
//! buffers sized up front (so growth does not leave stale copies behind) and
//! held in `Zeroizing` until stored.
//!
//! Best effort only — residual copies that are NOT wiped: the matching
//! automaton's own copy of the forms (dropped when the registry changes and
//! the last in-flight scrub using it finishes); the caller's copies of a value
//! (a resolved credential string, an HTTP response body, a parsed JSON
//! document's object keys, the intermediate strings built while a postgres
//! DSN is parsed for its password); and allocator / OS copies (freed heap pages,
//! swap).  Zeroizing reduces the window, it does not make memory secret.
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

    /// Drop entries no live guard owns (zeroized as they drop); true when
    /// something was dropped.
    fn evict_unowned(&mut self) -> bool {
        let before = self.entries.len();
        self.entries.retain(|e| !e.owners.is_empty());
        if self.entries.len() != before {
            self.total_bytes = self.entries.iter().map(|e| e.form.len()).sum();
            true
        } else {
            false
        }
    }

    /// Store one form for `owners`.  `Some(true)` when the stored forms
    /// changed (a new entry, possibly after evicting unowned ones), `Some(false)`
    /// when the form was already stored (only owners were added), `None` when
    /// it cannot be honoured (anything evicted is reported by the poisoning
    /// that follows).
    fn insert(&mut self, form: &str, owners: &[GuardId]) -> Option<bool> {
        if form.is_empty() {
            return Some(false);
        }
        if let Some(e) = self.entries.iter_mut().find(|e| e.form.as_str() == form) {
            for o in owners {
                if !e.owners.contains(o) {
                    e.owners.push(*o);
                }
            }
            return Some(false);
        }
        if self.entries.len() >= MAX_ENTRIES || self.total_bytes + form.len() > MAX_TOTAL_BYTES {
            self.evict_unowned();
            if self.entries.len() >= MAX_ENTRIES || self.total_bytes + form.len() > MAX_TOTAL_BYTES {
                return None;
            }
        }
        self.total_bytes += form.len();
        self.entries.push(Entry {
            form: Zeroizing::new(form.to_string()),
            owners: owners.to_vec(),
        });
        Some(true)
    }
}

/// Above this many bytes of forms the matcher is a (contiguous) NFA: a DFA's
/// build time and memory grow far faster with the pattern size, and a few
/// credential documents would already make a huge one.
const DFA_MAX_BYTES: usize = 4 * 1024;

/// Values longer than this (in bytes, after trimming) are stored without
/// their percent-encoded and base64 forms (see the module docs).
pub const ENCODED_FORMS_MAX_LEN: usize = 512;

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

    /// Whether a registration this guard owns did not fit (it poisons every
    /// scrub until the guard drops). Unlike [`is_poisoned`], another guard's
    /// overflow does not count.
    pub fn is_poisoned(&self) -> bool {
        registry().guards.iter().any(|g| g.id == self.id && g.poisoned)
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        let mut reg = registry();
        let id = self.id;
        let was_poisoned = reg.guards.iter().any(|g| g.id == id && g.poisoned);
        reg.guards.retain(|g| g.id != id);
        for e in reg.entries.iter_mut() {
            e.owners.retain(|o| *o != id);
        }
        // `Zeroizing` wipes each buffer as it drops.
        let evicted = reg.evict_unowned();
        if reg.entries.is_empty() {
            reg.entries.shrink_to_fit();
        }
        // The matcher only depends on the stored forms and the poisoned
        // state: leave the cached snapshot alone when neither changed.
        if evicted || was_poisoned {
            reg.changed();
        }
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

/// Whether the scrubber is poisoned (a registration exceeded its capacity):
/// every scrub returns [`CAPACITY_EXCEEDED`] until the owning guards drop.
pub fn is_poisoned() -> bool {
    is_scrubbing() && registry().poisoned()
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
    // Escaping grows a char to at most 6 bytes (`\u00XX`): sized up front.
    let mut json = Zeroizing::new(Vec::with_capacity(trimmed.len() * 6 + 2));
    if serde_json::to_writer(&mut *json, trimmed).is_ok() {
        if let Ok(escaped) = std::str::from_utf8(&json[1..json.len() - 1]) {
            forms.push(Zeroizing::new(escaped.to_string()));
        }
    }
    if trimmed.len() > ENCODED_FORMS_MAX_LEN {
        return Some(forms);
    }
    forms.push(percent_encode(trimmed, Pct::Rfc3986, true));
    forms.push(percent_encode(trimmed, Pct::Rfc3986, false));
    forms.push(percent_encode(trimmed, Pct::Plus, true));
    // `serde_urlencoded` (and HTML forms) keep `*` and encode `~`: only then
    // does this differ from the `+` variant above.
    if trimmed.contains(['*', '~']) {
        forms.push(percent_encode(trimmed, Pct::Form, true));
    }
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
                let (mut ok, mut added) = (true, false);
                for f in &forms {
                    match reg.insert(f, &owners) {
                        Some(new) => added |= new,
                        None => ok = false,
                    }
                }
                if !ok {
                    reg.poison(&owners)
                } else {
                    // Only owners added: the cached matcher is still exact.
                    if added {
                        reg.changed();
                    }
                    false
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
        let mut pair = Zeroizing::new(String::with_capacity(user.len() + 1 + password.len()));
        pair.push_str(user);
        pair.push(':');
        pair.push_str(password);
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

/// Percent-encoding variants.
#[derive(Clone, Copy)]
enum Pct {
    /// RFC 3986: unreserved characters (`A-Za-z0-9-._~`) kept.
    Rfc3986,
    /// RFC 3986 with `+` for a space.
    Plus,
    /// `application/x-www-form-urlencoded` as `serde_urlencoded` writes it:
    /// `A-Za-z0-9*-._` kept, `+` for a space (so `~` is encoded).
    Form,
}

/// `s` percent-encoded per `mode`, with upper- or lower-case hex digits.  The
/// buffer is sized for the worst case (every byte `%XX`) so it never
/// reallocates and leaves a stale partial copy behind.
fn percent_encode(s: &str, mode: Pct, upper: bool) -> Zeroizing<String> {
    const UPPER: &[u8; 16] = b"0123456789ABCDEF";
    const LOWER: &[u8; 16] = b"0123456789abcdef";
    let hex = if upper { UPPER } else { LOWER };
    let mut out = Zeroizing::new(String::with_capacity(s.len() * 3));
    for b in s.bytes() {
        let keep = match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' => true,
            b'~' => !matches!(mode, Pct::Form),
            b'*' => matches!(mode, Pct::Form),
            _ => false,
        };
        if keep {
            out.push(b as char);
        } else if b == b' ' && !matches!(mode, Pct::Rfc3986) {
            out.push('+');
        } else {
            out.push('%');
            out.push(hex[usize::from(b >> 4)] as char);
            out.push(hex[usize::from(b & 0xF)] as char);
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
                Cow::Borrowed(b) if std::ptr::eq(b, text.as_str()) => value.clone(),
                other => J::String(other.into_owned()),
            }
        }
        J::Null => J::Null,
        J::Array(items) => J::Array(items.iter().map(|v| scrub_json_with(snap, v)).collect()),
        J::Object(map) => J::Object(scrub_object(snap, map)),
    }
}

/// Scrub an object's keys and values; renamed keys that collide get `_2`,
/// `_3`, .. so no value is dropped.
fn scrub_object(
    snap: &Snapshot,
    map: &serde_json::Map<String, serde_json::Value>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut out = serde_json::Map::new();
    let mut renamed = Vec::new();
    for (k, v) in map {
        let v = scrub_json_with(snap, v);
        match scrub_with(snap, k) {
            Cow::Borrowed(b) if std::ptr::eq(b, k.as_str()) => {
                out.insert(k.clone(), v);
            }
            other => renamed.push((other.into_owned(), v)),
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

/// Compact JSON text of `value`, scrubbed structurally BEFORE serializing.
pub fn scrub_json_to_string(value: &serde_json::Value) -> String {
    scrub_json(value).to_string()
}

/// Whether scrubbing `value` structurally would change anything (no clone).
fn json_has_match(snap: &Snapshot, value: &serde_json::Value) -> bool {
    use serde_json::Value as J;
    let hit = |s: &str| !matches!(scrub_with(snap, s), Cow::Borrowed(b) if std::ptr::eq(b, s));
    match value {
        J::String(s) => hit(s),
        J::Number(_) | J::Bool(_) => hit(&value.to_string()),
        J::Null => false,
        J::Array(items) => items.iter().any(|v| json_has_match(snap, v)),
        J::Object(map) => map.iter().any(|(k, v)| hit(k) || json_has_match(snap, v)),
    }
}

/// Scrub text that may hold a JSON document (see the module docs, "JSON").
///
/// 1. The RAW text is scrubbed as text.  Nothing found and no `\` escape
///    (which could decode into a registered form): the text is returned
///    borrowed, without parsing.
/// 2. Text that is not a JSON object / array / string literal, or does not
///    parse, or whose
///    parsed document holds no registered form: the text-scrubbed raw text
///    (borrowed when step 1 found nothing).  This covers what a parse loses
///    — a duplicate key's earlier value, an integer beyond `u64`.
/// 3. Otherwise the document is scrubbed structurally and re-serialized;
///    should that text still hold a registered form, it is scrubbed as text
///    too.
pub fn scrub_json_text(text: &str) -> Cow<'_, str> {
    let Some(snap) = current() else {
        return Cow::Borrowed(text);
    };
    if snap.poisoned {
        return Cow::Borrowed(CAPACITY_EXCEEDED);
    }
    let plain = scrub_with(&snap, text);
    if matches!(plain, Cow::Borrowed(_)) && !text.contains('\\') {
        return plain;
    }
    let t = text.trim_start();
    // A single JSON string literal (`"a\u002db"`) may hide a form behind
    // escapes too.
    if !(t.starts_with('{') || t.starts_with('[') || t.starts_with('"')) {
        return plain;
    }
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
        return plain;
    };
    if !json_has_match(&snap, &v) {
        return plain;
    }
    let out = scrub_json_with(&snap, &v).to_string();
    match scrub_with(&snap, &out) {
        Cow::Borrowed(b) if std::ptr::eq(b, out.as_str()) => Cow::Owned(out),
        other => Cow::Owned(other.into_owned()),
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
    if !is_scrubbing() {
        return err;
    }
    let text = format!("{err:#}");
    match scrub_str(&text) {
        Cow::Borrowed(b) if std::ptr::eq(b, text.as_str()) => err,
        other => anyhow::anyhow!(other.into_owned()),
    }
}

/// What the panic hook prints instead of the message when the registry lock
/// is busy (it never waits for it).
pub const PANIC_WITHHELD: &str = "[REDACTED: panic message withheld, secret scrubber busy]";

/// The snapshot for a context that must not block (the panic hook):
/// `Some(None)` on the fast path, `Some(Some(_))` with a snapshot (built under
/// the lock and not cached when none is cached), `None` when the registry
/// lock is held elsewhere.
fn try_snapshot() -> Option<Option<Arc<Snapshot>>> {
    if !SCRUBBING.load(Ordering::SeqCst) {
        return Some(None);
    }
    let reg = match REGISTRY.try_lock() {
        Ok(reg) => reg,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return None,
    };
    if let Some(s) = &reg.snapshot {
        return Some(Some(s.clone()));
    }
    let poisoned = reg.poisoned();
    let forms: Vec<Zeroizing<String>> = if poisoned {
        Vec::new()
    } else {
        reg.entries.iter().map(|e| e.form.clone()).collect()
    };
    drop(reg);
    Some(Some(Arc::new(build_snapshot(poisoned, &forms))))
}

/// Install (once per process) a panic hook that prints the panic message
/// scrubbed instead of the default hook's raw text: `thread '<name>'
/// panicked at <location>:\n<payload>`.  With `RUST_BACKTRACE` set (not `0`)
/// a captured backtrace is printed too, scrubbed; otherwise the default
/// hook's hint is.  The hook never blocks on the registry lock: while another
/// thread holds it, the message is replaced by [`PANIC_WITHHELD`].
pub fn install_panic_hook() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::panic::set_hook(Box::new(|info| {
            use std::io::Write as _;
            let thread = std::thread::current();
            let name = thread.name().unwrap_or("<unnamed>");
            // Never block here: the panicking thread (or another one) may hold
            // the registry lock.  When it is busy the message is withheld.
            let Some(snap) = try_snapshot() else {
                let location = info
                    .location()
                    .map(|l| format!(" at {}:{}:{}", l.file(), l.line(), l.column()))
                    .unwrap_or_default();
                let _ = std::io::stderr()
                    .write_all(format!("\nthread '{name}' panicked{location}:\n{PANIC_WITHHELD}\n").as_bytes());
                return;
            };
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
            let out = match &snap {
                None => Cow::Borrowed(text.as_str()),
                Some(snap) => scrub_with(snap, &text),
            };
            let _ = std::io::stderr().write_all(out.as_bytes());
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

    /// The matcher scrubs use now.  It is built lazily by whichever thread
    /// scrubs first after a change, which may be a parallel test that never
    /// takes `test_lock` (any `scrub_str` on an error path), so "no rebuild"
    /// is checked by the identity of the cached snapshot, not by counting
    /// builds.
    fn matcher() -> Arc<Snapshot> {
        snapshot()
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
        assert!(g.is_poisoned());
        let bystander = begin_pinned();
        assert!(!bystander.is_poisoned(), "another guard's overflow is not this one's");
        drop(bystander);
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
    fn json_text_scrubs_what_the_parse_loses() {
        let _l = test_lock();
        let _g = begin_run();
        register(TOKEN);
        // Duplicate keys: the parse keeps only the last value.
        let dup = format!("{{\"token\":\"{TOKEN}\",\"token\":\"x\"}}");
        let out = scrub_json_text(&dup);
        assert!(!out.contains(TOKEN), "{out}");
        assert_eq!(out, "{\"token\":\"[REDACTED]\",\"token\":\"x\"}");
        // Duplicate keys plus a structural hit elsewhere: still nothing left.
        let mixed = format!("{{\"token\":\"{TOKEN}\",\"token\":\"x\",\"echo\":\"{TOKEN}\"}}");
        let out = scrub_json_text(&mixed);
        assert!(!out.contains(TOKEN), "{out}");
        // An integer beyond u64 (prints differently once parsed).
        const BIG: &str = "123456789012345678901234";
        register(BIG);
        for doc in [
            format!("{{\"n\": {BIG}}}"),
            format!("[{BIG}, 1]"),
            format!("{{\"n\": {BIG}, \"s\": \"{BIG}\"}}"),
            format!("{{\"s\": \"id {BIG}\"}}"),
        ] {
            let out = scrub_json_text(&doc);
            assert!(!out.contains(BIG), "{doc} -> {out}");
            assert!(out.contains(REDACTED) || !out.contains("1234567890"), "{doc} -> {out}");
        }
        // As plain text.
        assert_eq!(scrub_json_text(&format!("n={BIG}")), "n=[REDACTED]");
        // Invalid JSON is scrubbed as text.
        let bad = format!("{{\"a\": {TOKEN}, oops");
        assert_eq!(scrub_json_text(&bad), "{\"a\": [REDACTED], oops");
        // A JSON escape that decodes into the secret (not in the raw text).
        let escaped = format!("{{\"e\":\"{}\\u002d{}\"}}", &TOKEN[..3], &TOKEN[4..]);
        assert!(!escaped.contains(TOKEN));
        let out = scrub_json_text(&escaped);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&out).unwrap(),
            json!({"e": REDACTED})
        );
        // A single JSON string literal hiding the secret behind an escape.
        let literal = format!("  \"{}\\u002d{}\"", &TOKEN[..3], &TOKEN[4..]);
        assert!(!literal.contains(TOKEN));
        let out = scrub_json_text(&literal);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&out).unwrap(),
            json!(REDACTED)
        );
        // Unchanged text stays borrowed (and keeps its formatting), with or
        // without a JSON escape.
        for clean in [
            "{ \"clean\" : 1 }",
            "[1, 2]",
            "{\"q\": \"a\\nb\"}",
            "\"a\\nb\"",
            "plain words",
        ] {
            assert!(
                matches!(scrub_json_text(clean), Cow::Borrowed(b) if b == clean),
                "{clean}"
            );
        }
    }

    #[test]
    fn form_urlencoded_variant_is_registered_for_star_and_tilde() {
        let _l = test_lock();
        let _g = begin_run();
        register("star*tilde~ secret");
        // serde_urlencoded: `*` kept, `~` encoded, space as `+`.
        assert_eq!(scrub_str("q=star*tilde%7E+secret&x"), "q=[REDACTED]&x");
        // The RFC 3986 forms are still there.
        assert_eq!(scrub_str("q=star%2Atilde~%20secret"), "q=[REDACTED]");
        assert_eq!(scrub_str("q=star%2Atilde~+secret"), "q=[REDACTED]");
        // Without `*` / `~` the variant equals the `+` one: not added (a
        // same-length value, so the base64 forms behave alike).
        assert_eq!(
            forms_of("star*tilde~ secret").unwrap().len(),
            forms_of("starXtildeY secret").unwrap().len() + 1
        );
        assert_eq!(
            &*percent_encode("a*b~c d/", Pct::Form, true),
            "a*b%7Ec+d%2F",
            "serde_urlencoded's set"
        );
        assert_eq!(&*percent_encode("a*b~c d/", Pct::Rfc3986, false), "a%2ab~c%20d%2f");
    }

    #[test]
    fn is_poisoned_reports_the_capacity_state() {
        let _l = test_lock();
        assert!(!is_poisoned());
        let g = begin_run();
        register(TOKEN);
        assert!(!is_poisoned());
        register(&"z".repeat(MAX_VALUE_LEN + 1));
        assert!(is_poisoned());
        drop(g);
        assert!(!is_poisoned());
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
    fn reregistering_a_known_value_does_not_rebuild_the_matcher() {
        let _l = test_lock();
        // Pinned guards: other tests' free registrations (which would add
        // forms to an ambient guard) cannot rebuild the matcher meanwhile.
        let run = begin_pinned();
        run.register(TOKEN);
        run.register_basic_auth("svc-user", "hunter22pw");
        assert_eq!(scrub_str(TOKEN), REDACTED);
        let built = matcher();
        // Every credential resolve registers again: owners only.
        for _ in 0..50 {
            run.register(TOKEN);
            run.register_basic_auth("svc-user", "hunter22pw");
            assert_eq!(scrub_str(&format!("x {TOKEN}")), "x [REDACTED]");
        }
        assert!(Arc::ptr_eq(&matcher(), &built), "re-registration rebuilt the matcher");
        // A second, overlapping run re-registering the same value: still no
        // rebuild, and dropping it evicts nothing (the first run owns it too).
        {
            let other = begin_pinned();
            other.register(TOKEN);
            assert_eq!(scrub_str(TOKEN), REDACTED);
        }
        assert_eq!(scrub_str(TOKEN), REDACTED);
        assert!(
            Arc::ptr_eq(&matcher(), &built),
            "a guard drop without eviction rebuilt the matcher"
        );
        // A new value does rebuild.
        run.register("brand-new-secret");
        assert_eq!(scrub_str("brand-new-secret"), REDACTED);
        assert!(!Arc::ptr_eq(&matcher(), &built), "a new value kept the old matcher");
        drop(run);
        assert_eq!(entries(), 0);
    }

    #[test]
    fn large_values_skip_the_encoded_forms() {
        use base64::engine::general_purpose::STANDARD;
        let _l = test_lock();
        let _g = begin_run();
        let small = "s".repeat(ENCODED_FORMS_MAX_LEN - 1) + "/";
        let large = "l".repeat(ENCODED_FORMS_MAX_LEN) + "/";
        register(&small);
        let n = entries();
        register(&large);
        // Plain and JSON-escaped (identical here) only.
        assert_eq!(entries(), n + 1);
        assert_eq!(scrub_str(&STANDARD.encode(&small)), REDACTED);
        assert_eq!(scrub_str(&format!("<{large}>")), "<[REDACTED]>");
        let encoded = STANDARD.encode(&large);
        assert_eq!(scrub_str(&encoded), encoded);
    }

    /// A ~40 KB credential document (a service-account style JSON with many
    /// fields) registered whole and leaf by leaf, re-registered on every
    /// resolve, then scrubbed many times: builds once, stays fast.
    #[test]
    fn large_credential_document_perf_sanity() {
        let _l = test_lock();
        let g = begin_pinned();
        let mut doc = serde_json::Map::new();
        for i in 0..400 {
            doc.insert(
                format!("field_{i:03}"),
                json!(format!("value-{i:03}-{}", "q".repeat(80))),
            );
        }
        doc.insert(
            "private_key".into(),
            json!(format!("-----BEGIN KEY-----{}", "K".repeat(1600))),
        );
        let text = serde_json::Value::Object(doc.clone()).to_string();
        assert!(text.len() > 38 * 1024, "{}", text.len());
        let private_key = doc["private_key"].as_str().unwrap().to_string();
        let start = std::time::Instant::now();
        let mut built: Option<Arc<Snapshot>> = None;
        for _ in 0..100 {
            g.register(&text);
            g.register(&private_key);
            let out = scrub_str(&format!("leaked: {private_key} / {text}")).into_owned();
            assert_eq!(out, "leaked: [REDACTED] / [REDACTED]");
            // Built once (on the first pass), then reused.
            let now = matcher();
            if let Some(first) = &built {
                assert!(Arc::ptr_eq(first, &now), "re-registration rebuilt the matcher");
            }
            built = Some(now);
        }
        let took = start.elapsed();
        assert!(took < std::time::Duration::from_secs(5), "took {took:?}");
        // The document keeps plain + JSON-escaped forms only; the key (1.6 KB)
        // also skips its encoded forms.
        assert!(entries() <= 4, "{}", entries());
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

    /// A panic while another thread holds the registry lock neither
    /// deadlocks the hook nor prints the raw message.
    #[test]
    fn panic_hook_does_not_block_on_a_held_lock() {
        const CHILD: &str = "NOETL_SCRUBBER_PANIC_BUSY_CHILD";
        if std::env::var_os(CHILD).is_some() {
            install_panic_hook();
            let _g = begin_run();
            register(TOKEN);
            let held = registry();
            let r = std::thread::spawn(|| panic!("leaking {TOKEN} while busy")).join();
            drop(held);
            assert!(r.is_err());
            std::process::exit(7);
        }
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "secret_scrubber::tests::panic_hook_does_not_block_on_a_held_lock",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("RUST_BACKTRACE", "0")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            if std::time::Instant::now() > deadline {
                let _ = child.kill();
                panic!("the panic hook deadlocked on the registry lock");
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let out = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(out.status.code(), Some(7), "{stderr}");
        assert!(stderr.contains("panicked at "), "{stderr}");
        assert!(stderr.contains(PANIC_WITHHELD), "{stderr}");
        assert!(!stderr.contains(TOKEN) && !stdout.contains(TOKEN), "{stderr}\n{stdout}");
    }
}
