//! The NoETL WASM plug-in host.
//!
//! It was moved from noetl-worker's `src/plugin.rs` so that the CLI's local
//! runtime and the worker can share one host and one wasmtime pin. The
//! behaviour is unchanged:
//!
//! - **Load and compile** a module (WAT or wasm bytes) and cache it by
//!   `(path, version, digest)`. A new version or digest is a new key, so it
//!   compiles fresh, and the old one can be evicted (hot reload).
//! - **Capability imports.** A module may import only the host functions this
//!   `Linker` registers (`noetl.emit`, `noetl.event_publish`,
//!   `noetl.result_put`, `noetl.object_put`). An ungranted import fails at
//!   instantiation. [`NullCapabilities`] denies every call.
//! - **Invoke** `run(i32) -> i32` ([`WasmPluginHost::invoke`]), or the
//!   linear-memory ABI `alloc` + `run(ptr, len) -> i64`
//!   ([`WasmPluginHost::invoke_bytes`]).
//! - **Guardrails** on every call: fuel, a wall-clock deadline (epoch
//!   interruption) and a linear-memory cap ([`PluginLimits`], `NOETL_WASM_*`).
//!
//! Observability goes through [`HostObserver`] (see [`set_observer`]).
//! Worker-only pieces stay in the worker: the HTTP plug-in source, the
//! dispatcher, and flushing capability intents to the control plane.
//! History: noetl/ai-meta#105 (System Worker Pool + WASM Plug-in ADR).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;

pub mod disk_cache;
mod observe;
use observe::observer;
pub use observe::{set_observer, HostObserver};
use wasmtime::{Caller, Engine, Linker, Module, Store, Trap};

/// Default instruction budget per invocation (wasmtime fuel; roughly one unit
/// per WebAssembly instruction). Generous: a few seconds of straight-line CPU,
/// orders of magnitude above what the orchestrate drive or a compiled playbook
/// spends per call. Override with `NOETL_WASM_FUEL`.
pub const DEFAULT_PLUGIN_FUEL: u64 = 10_000_000_000;
/// Default wall-clock deadline per invocation. Override with
/// `NOETL_WASM_TIMEOUT_MS`.
pub const DEFAULT_PLUGIN_TIMEOUT: Duration = Duration::from_secs(30);
/// Default cap on a plug-in's linear memory (1 GiB; wasm32's own ceiling is
/// 4 GiB). Override with `NOETL_WASM_MAX_MEMORY_MB`.
pub const DEFAULT_PLUGIN_MAX_MEMORY: usize = 1 << 30;
/// Granularity of the wall-clock deadline: one engine epoch per tick.
const EPOCH_TICK: Duration = Duration::from_millis(10);

/// Guardrails on every plug-in invocation, so a module that loops, spins or
/// balloons is stopped by the host instead of holding a worker thread (and
/// the dispatcher lock) forever.
///
/// - **fuel**: an instruction budget. Deterministic: the same module and input
///   trip at the same point on every host.
/// - **timeout**: a wall-clock deadline, enforced by wasmtime epoch
///   interruption. Catches what fuel cannot price, such as a slow host call.
/// - **max_memory_bytes**: a cap on linear-memory growth. Growth past it fails
///   (the guest sees `memory.grow` return -1, which a Rust guest turns into an
///   abort) and the invocation is reported as a memory-limit failure.
///
/// Each limit is `None` when disabled. Defaults are on ([`Default`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PluginLimits {
    pub fuel: Option<u64>,
    pub timeout: Option<Duration>,
    pub max_memory_bytes: Option<usize>,
}

impl Default for PluginLimits {
    fn default() -> Self {
        Self {
            fuel: Some(DEFAULT_PLUGIN_FUEL),
            timeout: Some(DEFAULT_PLUGIN_TIMEOUT),
            max_memory_bytes: Some(DEFAULT_PLUGIN_MAX_MEMORY),
        }
    }
}

impl PluginLimits {
    /// Every guardrail off: the pre-guardrail behaviour. Tests and benchmarks
    /// only; a deployment opts out per limit with `0` in its env var.
    pub fn unlimited() -> Self {
        Self {
            fuel: None,
            timeout: None,
            max_memory_bytes: None,
        }
    }

    /// Limits from the environment, defaulting each one that is unset:
    ///
    /// | Variable | Unit | Default | `0` / `off` |
    /// |---|---|---|---|
    /// | `NOETL_WASM_FUEL` | fuel units | 10 000 000 000 | metering off |
    /// | `NOETL_WASM_TIMEOUT_MS` | milliseconds | 30 000 | no deadline |
    /// | `NOETL_WASM_MAX_MEMORY_MB` | MiB | 1024 | no cap |
    ///
    /// An unparseable value keeps the default (and is logged): a typo must not
    /// silently remove a guardrail.
    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// [`from_env`](Self::from_env) over an arbitrary lookup (testable).
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        fn read(get: &dyn Fn(&str) -> Option<String>, var: &str, default: Option<u64>) -> Option<u64> {
            let Some(raw) = get(var) else { return default };
            let v = raw.trim().to_ascii_lowercase();
            if v.is_empty() {
                return default;
            }
            if matches!(v.as_str(), "0" | "off" | "none" | "unlimited") {
                return None;
            }
            match v.replace('_', "").parse::<u64>() {
                Ok(n) => Some(n),
                Err(_) => {
                    tracing::warn!(var, value = %raw, "unparseable WASM limit; keeping the default");
                    default
                }
            }
        }
        let d = Self::default();
        Self {
            fuel: read(&get, "NOETL_WASM_FUEL", d.fuel),
            timeout: read(&get, "NOETL_WASM_TIMEOUT_MS", d.timeout.map(|t| t.as_millis() as u64))
                .map(Duration::from_millis),
            max_memory_bytes: read(
                &get,
                "NOETL_WASM_MAX_MEMORY_MB",
                d.max_memory_bytes.map(|b| (b >> 20) as u64),
            )
            .map(|mb| (mb as usize).saturating_mul(1 << 20)),
        }
    }

    /// Epoch ticks for the wall-clock deadline (at least one).
    fn deadline_ticks(timeout: Duration) -> u64 {
        let tick = EPOCH_TICK.as_millis().max(1);
        (timeout.as_millis().div_ceil(tick) as u64).max(1)
    }
}

/// Advance `engine`'s epoch every [`EPOCH_TICK`] on a background thread, for as
/// long as the engine lives (the thread holds only a weak handle and exits when
/// the last host drops it).
fn spawn_epoch_ticker(engine: &Engine) {
    let weak = engine.weak();
    let spawned = std::thread::Builder::new()
        .name("wasm-epoch".into())
        .spawn(move || loop {
            std::thread::sleep(EPOCH_TICK);
            match weak.upgrade() {
                Some(engine) => engine.increment_epoch(),
                None => break,
            }
        });
    if let Err(e) = spawned {
        // Without the ticker the deadline never fires; fuel still bounds CPU.
        tracing::error!(error = %observer().scrub(&e.to_string()), "could not start the WASM epoch ticker; wall-clock limit inactive");
    }
}

/// The canonical reference plug-in, in WebAssembly text. It imports the single
/// granted capability (`noetl.emit`), calls it once as an observable side
/// effect, and returns its input doubled — the smallest program that exercises
/// every host mechanic. Real system plug-ins replace this; the import/export
/// shape is the contract they honor.
pub const REFERENCE_PLUGIN_WAT: &str = r#"
(module
  ;; Capability import — the host grants exactly this and nothing else.
  (import "noetl" "emit" (func $emit (param i32)))
  ;; Entry point the host invokes per claim.
  (func (export "run") (param $input i32) (result i32)
    (call $emit (i32.const 42))                       ;; observable capability effect
    (i32.mul (local.get $input) (i32.const 2))))
"#;

/// Catalog identity of one plug-in version — the hot-reload cache key. A version
/// bump (or a digest change at the same version) is a distinct key, so the new
/// module compiles fresh and the old one can evict.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PluginKey {
    /// Catalog path of the plug-in playbook, e.g. `system/materialiser`.
    pub path: String,
    /// Catalog version — monotonically bumped on replacement.
    pub version: u32,
    /// Content digest of the compiled module — guards against a stale cache when
    /// a module is republished without a version bump.
    pub digest: String,
}

impl PluginKey {
    pub fn new(path: impl Into<String>, version: u32, digest: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            version,
            digest: digest.into(),
        }
    }
}

/// The NoETL capability ring — the host functions a system plug-in may call.
///
/// A plug-in reaches the outside world ONLY through these; the host implements
/// the actual write (server API, result store, object store) so placement,
/// scrub, audit, and RBAC stay enforced. This is why plug-ins target
/// `wasm32-wasip1` for the toolchain but are NOT granted raw WASI fs/net — that
/// would bypass the [data-access boundary](https://github.com/noetl/noetl/blob/main/agents/rules/data-access-boundary.md).
///
/// Each method takes a borrowed key/payload (read out of the plug-in's linear
/// memory by the host) and returns a result the host maps to a status code the
/// plug-in sees. The real worker impl wraps `ControlPlaneClient` + the object
/// store; tests use a recording impl.
pub trait HostCapabilities: Send {
    /// Publish an event envelope (the `noetl.event_publish` import).
    fn event_publish(&mut self, payload: &[u8]) -> Result<(), String>;
    /// Store a result payload at a logical-URI key (the `noetl.result_put`
    /// import) — `key` is the §8 Resource Locator.
    fn result_put(&mut self, key: &str, payload: &[u8]) -> Result<(), String>;
    /// Write a buffer (Arrow Feather, …) to object store at a physical key
    /// (the `noetl.object_put` import).
    fn object_put(&mut self, key: &str, payload: &[u8]) -> Result<(), String>;
}

/// Deny-by-default capabilities — every call fails. A plug-in invoked without an
/// explicit capability impl cannot reach any host function, so forgetting to
/// wire capabilities fails closed rather than silently succeeding.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullCapabilities;

impl HostCapabilities for NullCapabilities {
    fn event_publish(&mut self, _: &[u8]) -> Result<(), String> {
        Err("no capabilities granted to this invocation".into())
    }
    fn result_put(&mut self, _: &str, _: &[u8]) -> Result<(), String> {
        Err("no capabilities granted to this invocation".into())
    }
    fn object_put(&mut self, _: &str, _: &[u8]) -> Result<(), String> {
        Err("no capabilities granted to this invocation".into())
    }
}

/// Host-side state for one plug-in invocation: the granted capability sink plus
/// the Round-1 `noetl.emit` scratch. A fresh `HostState` is built per invocation
/// so no state leaks between claims.
pub struct HostState {
    /// Values the plug-in emitted through `noetl.emit`, in call order.
    pub emitted: Vec<i32>,
    /// The capability ring this invocation may call. Deny-by-default.
    caps: Box<dyn HostCapabilities>,
    /// Linear-memory cap for this invocation ([`PluginLimits::max_memory_bytes`]).
    max_memory: Option<usize>,
    /// Set when a growth request was refused by `max_memory`, so the failure
    /// that follows is reported as a memory-limit trip, not a generic trap.
    memory_refused: bool,
}

impl Default for HostState {
    fn default() -> Self {
        Self {
            emitted: Vec::new(),
            caps: Box::new(NullCapabilities),
            max_memory: None,
            memory_refused: false,
        }
    }
}

impl wasmtime::ResourceLimiter for HostState {
    fn memory_growing(&mut self, _current: usize, desired: usize, _maximum: Option<usize>) -> anyhow::Result<bool> {
        match self.max_memory {
            Some(max) if desired > max => {
                self.memory_refused = true;
                Ok(false)
            }
            _ => Ok(true),
        }
    }

    fn table_growing(&mut self, _current: usize, _desired: usize, _maximum: Option<usize>) -> anyhow::Result<bool> {
        Ok(true)
    }
}

// Host-function status codes returned to the plug-in across the boundary.
const CAP_OK: i32 = 0;
const CAP_ERR_NO_MEMORY: i32 = 1;
const CAP_ERR_BOUNDS: i32 = 2;
const CAP_ERR_DENIED: i32 = 3;

/// Borrow a byte range out of a plug-in's linear memory, bounds-checked.
fn slice_guest(data: &[u8], ptr: i32, len: i32) -> Result<&[u8], i32> {
    let start = ptr as usize;
    let end = start.checked_add(len as usize).ok_or(CAP_ERR_BOUNDS)?;
    data.get(start..end).ok_or(CAP_ERR_BOUNDS)
}

/// Fetch the plug-in's exported `memory`, copy out an owned key (UTF-8) + payload
/// from the given linear-memory ranges, releasing the borrow before the
/// capability call. Returns a status code on any failure.
fn read_key_and_payload(
    caller: &mut Caller<'_, HostState>,
    key_ptr: i32,
    key_len: i32,
    data_ptr: i32,
    data_len: i32,
) -> Result<(String, Vec<u8>), i32> {
    let mem = caller
        .get_export("memory")
        .and_then(|e| e.into_memory())
        .ok_or(CAP_ERR_NO_MEMORY)?;
    let data = mem.data(&*caller);
    let key = std::str::from_utf8(slice_guest(data, key_ptr, key_len)?)
        .map_err(|_| CAP_ERR_BOUNDS)?
        .to_owned();
    let payload = slice_guest(data, data_ptr, data_len)?.to_vec();
    Ok((key, payload))
}

/// `noetl.event_publish(ptr, len) -> status` — publish an event envelope.
fn host_event_publish(mut caller: Caller<'_, HostState>, ptr: i32, len: i32) -> i32 {
    let payload = {
        let mem = match caller.get_export("memory").and_then(|e| e.into_memory()) {
            Some(m) => m,
            None => return CAP_ERR_NO_MEMORY,
        };
        let data = mem.data(&caller);
        match slice_guest(data, ptr, len) {
            Ok(b) => b.to_vec(),
            Err(code) => return code,
        }
    };
    match caller.data_mut().caps.event_publish(&payload) {
        Ok(()) => CAP_OK,
        Err(_) => CAP_ERR_DENIED,
    }
}

/// `noetl.result_put(key_ptr, key_len, data_ptr, data_len) -> status`.
fn host_result_put(mut caller: Caller<'_, HostState>, key_ptr: i32, key_len: i32, data_ptr: i32, data_len: i32) -> i32 {
    let (key, payload) = match read_key_and_payload(&mut caller, key_ptr, key_len, data_ptr, data_len) {
        Ok(kp) => kp,
        Err(code) => return code,
    };
    match caller.data_mut().caps.result_put(&key, &payload) {
        Ok(()) => CAP_OK,
        Err(_) => CAP_ERR_DENIED,
    }
}

/// `noetl.object_put(key_ptr, key_len, data_ptr, data_len) -> status`.
fn host_object_put(mut caller: Caller<'_, HostState>, key_ptr: i32, key_len: i32, data_ptr: i32, data_len: i32) -> i32 {
    let (key, payload) = match read_key_and_payload(&mut caller, key_ptr, key_len, data_ptr, data_len) {
        Ok(kp) => kp,
        Err(code) => return code,
    };
    match caller.data_mut().caps.object_put(&key, &payload) {
        Ok(()) => CAP_OK,
        Err(_) => CAP_ERR_DENIED,
    }
}

/// The outcome of one plug-in invocation.
#[derive(Debug, PartialEq, Eq)]
pub struct PluginOutcome {
    /// The `run` export's return value.
    pub output: i32,
    /// Values emitted through granted capabilities during the call.
    pub emitted: Vec<i32>,
}

/// Errors loading or invoking a plug-in.
#[derive(Debug, thiserror::Error)]
pub enum PluginError {
    #[error("compile failed for {path}: {source}")]
    Compile {
        path: String,
        #[source]
        source: anyhow::Error,
    },
    #[error("instantiate failed for {path} (likely an ungranted capability import): {source}")]
    Instantiate {
        path: String,
        #[source]
        source: anyhow::Error,
    },
    #[error("module {0} is not loaded")]
    NotLoaded(String),
    #[error("module is missing the required `{0}` export")]
    MissingExport(String),
    #[error("linear-memory access failed: {0}")]
    Memory(String),
    #[error("invocation trapped: {0}")]
    Invoke(#[source] anyhow::Error),
    #[error("{path}: fuel exhausted after {fuel} units (NOETL_WASM_FUEL); the module was stopped")]
    FuelExhausted { path: String, fuel: u64 },
    #[error("{path}: wall-clock limit of {ms} ms exceeded (NOETL_WASM_TIMEOUT_MS); the module was stopped")]
    Timeout { path: String, ms: u64 },
    #[error(
        "{path}: linear memory would exceed {limit_bytes} bytes (NOETL_WASM_MAX_MEMORY_MB); the module was stopped"
    )]
    MemoryLimit { path: String, limit_bytes: usize },
    #[error("plug-in source error: {0}")]
    Source(String),
}

/// The wasmtime host that loads, caches, hot-reloads, and invokes system
/// plug-in modules. One host serves the whole system worker pool process;
/// modules are shared across claims, instances are per-invocation.
pub struct WasmPluginHost {
    engine: Engine,
    linker: Linker<HostState>,
    cache: HashMap<PluginKey, Module>,
    compiles: u64,
    disk: Option<disk_cache::DiskCache>,
    disk_hits: u64,
    limits: PluginLimits,
}

impl WasmPluginHost {
    /// Build a host with the limits from the environment
    /// ([`PluginLimits::from_env`]; safe defaults when unset).
    pub fn new() -> Result<Self, PluginError> {
        Self::with_limits(PluginLimits::from_env())
    }

    /// Build a host with explicit invocation guardrails.
    pub fn with_limits(limits: PluginLimits) -> Result<Self, PluginError> {
        let mut config = wasmtime::Config::new();
        // Fuel metering instruments compiled code, so it is compiled in only
        // when a budget is set; epoch checks likewise.
        config.consume_fuel(limits.fuel.is_some());
        config.epoch_interruption(limits.timeout.is_some());
        let engine = Engine::new(&config).map_err(|e| PluginError::Compile {
            path: "<engine>".into(),
            source: e,
        })?;
        if limits.timeout.is_some() {
            spawn_epoch_ticker(&engine);
        }
        tracing::info!(
            fuel = ?limits.fuel,
            timeout_ms = ?limits.timeout.map(|t| t.as_millis() as u64),
            max_memory_bytes = ?limits.max_memory_bytes,
            "WASM plug-in host guardrails"
        );
        let mut linker = Linker::new(&engine);
        // The capability ring. wasmtime resolves a module's imports against the
        // names registered here; an import the host did NOT register fails
        // `instantiate`, so a plug-in cannot reach a capability it was not
        // granted — enforced structurally, not by an auditable runtime check.
        linker
            .func_wrap("noetl", "emit", |mut caller: Caller<'_, HostState>, value: i32| {
                caller.data_mut().emitted.push(value);
            })
            .map_err(|e| PluginError::Instantiate {
                path: "<linker:noetl.emit>".into(),
                source: e,
            })?;

        // The materialiser capability ring (noetl/ai-meta#105 Round 3). A plug-in
        // reaches the platform only through these; the host impl
        // ([`HostCapabilities`]) does the real write so the data-access boundary
        // holds. A module that imports one of these gets it; a module that
        // imports a host function NOT registered here fails `instantiate`.
        linker
            .func_wrap("noetl", "event_publish", host_event_publish)
            .and_then(|l| l.func_wrap("noetl", "result_put", host_result_put))
            .and_then(|l| l.func_wrap("noetl", "object_put", host_object_put))
            .map_err(|e| PluginError::Instantiate {
                path: "<linker:noetl.capabilities>".into(),
                source: e,
            })?;

        Ok(Self {
            engine,
            linker,
            cache: HashMap::new(),
            compiles: 0,
            disk: None,
            disk_hits: 0,
            limits,
        })
    }

    /// Use the on-disk compiled-module cache in `dir` (see [`disk_cache`]).
    /// If the directory fails its checks, the cache stays off and the reason
    /// is returned.
    pub fn enable_disk_cache(&mut self, dir: &std::path::Path) -> Result<(), String> {
        self.disk = Some(disk_cache::DiskCache::open(dir)?);
        Ok(())
    }

    /// Modules loaded from the on-disk cache instead of being compiled.
    pub fn disk_hits(&self) -> u64 {
        self.disk_hits
    }

    /// The guardrails every invocation runs under.
    pub fn limits(&self) -> PluginLimits {
        self.limits
    }

    /// A fresh per-invocation store with the guardrails armed.
    fn new_store(&self, mut state: HostState) -> Result<Store<HostState>, PluginError> {
        state.max_memory = self.limits.max_memory_bytes;
        state.memory_refused = false;
        let mut store = Store::new(&self.engine, state);
        store.limiter(|s| s as &mut dyn wasmtime::ResourceLimiter);
        if let Some(fuel) = self.limits.fuel {
            store.set_fuel(fuel).map_err(PluginError::Invoke)?;
        }
        if let Some(timeout) = self.limits.timeout {
            store.set_epoch_deadline(PluginLimits::deadline_ticks(timeout));
            store.epoch_deadline_trap();
        }
        Ok(store)
    }

    /// Turn a wasmtime error into the guardrail that caused it, if any;
    /// otherwise `fallback`. Reports every trip through
    /// [`HostObserver::limit_trip`].
    fn classify(
        &self,
        key: &PluginKey,
        store: &Store<HostState>,
        err: anyhow::Error,
        fallback: impl FnOnce(anyhow::Error) -> PluginError,
    ) -> PluginError {
        let path = key.path.clone();
        let (limit, e) = if store.data().memory_refused {
            (
                "memory",
                PluginError::MemoryLimit {
                    path,
                    limit_bytes: self.limits.max_memory_bytes.unwrap_or(0),
                },
            )
        } else {
            match err.downcast_ref::<Trap>() {
                Some(Trap::OutOfFuel) => (
                    "fuel",
                    PluginError::FuelExhausted {
                        path,
                        fuel: self.limits.fuel.unwrap_or(0),
                    },
                ),
                Some(Trap::Interrupt) => (
                    "timeout",
                    PluginError::Timeout {
                        path,
                        ms: self.limits.timeout.map(|t| t.as_millis() as u64).unwrap_or(0),
                    },
                ),
                _ => return fallback(err),
            }
        };
        observer().limit_trip(limit);
        tracing::warn!(plugin = %key.path, version = key.version, limit, error = %observer().scrub(&e.to_string()), "WASM plug-in stopped by a host guardrail");
        e
    }

    /// Fuel spent so far in `store` (debug observability; `None` when metering is off).
    fn fuel_spent(&self, store: &Store<HostState>) -> Option<u64> {
        let budget = self.limits.fuel?;
        store.get_fuel().ok().map(|left| budget.saturating_sub(left))
    }

    /// Number of compilations performed. A cache hit does not increment it — the
    /// observable that proves repeated claims of an unchanged plug-in reuse the
    /// compiled module.
    pub fn compiles(&self) -> u64 {
        self.compiles
    }

    /// `true` if `key` is loaded.
    pub fn is_loaded(&self, key: &PluginKey) -> bool {
        self.cache.contains_key(key)
    }

    /// Whether any digest of `path@version` is compiled and cached. This is
    /// the warm check for a dispatcher that knows only `(path, version)`.
    pub fn is_loaded_any(&self, path: &str, version: u32) -> bool {
        self.cache.keys().any(|k| k.path == path && k.version == version)
    }

    /// Load and compile a plug-in if not already cached. `source` is WAT text or
    /// wasm bytes (in production, the catalog-stored compiled module for `key`).
    /// Idempotent: a second load of the same key is a no-op.
    pub fn load(&mut self, key: &PluginKey, source: impl AsRef<[u8]>) -> Result<(), PluginError> {
        if self.cache.contains_key(key) {
            return Ok(());
        }
        let source = source.as_ref();
        if let Some(disk) = &self.disk {
            let t = Instant::now();
            if let Some(module) = disk.get(&self.engine, source) {
                observer().plugin_load("deserialize", t.elapsed().as_secs_f64());
                self.cache.insert(key.clone(), module);
                self.disk_hits += 1;
                return Ok(());
            }
        }
        // Cranelift JIT compile — the dominant one-time cold-start cost
        // (noetl/ai-meta#130): a ~1.6MB module compiles in fractions of a
        // second on a fast host, multiples of that on a constrained worker
        // node.  Boot-warmup pays it once at startup so the first real dispatch
        // is a cache hit.
        let t = Instant::now();
        let module = Module::new(&self.engine, source).map_err(|e| PluginError::Compile {
            path: key.path.clone(),
            source: e,
        })?;
        observer().plugin_load("compile", t.elapsed().as_secs_f64());
        if let Some(disk) = &self.disk {
            disk.put(&self.engine, source, &module);
        }
        self.cache.insert(key.clone(), module);
        self.compiles += 1;
        Ok(())
    }

    /// Evict every cached version of `path` except `keep` — the hot-reload step
    /// after a catalog version bump installs the new module.
    pub fn evict_other_versions(&mut self, path: &str, keep: &PluginKey) {
        self.cache.retain(|k, _| k.path != path || k == keep);
    }

    /// Number of cached modules (test/observability aid).
    pub fn cached_len(&self) -> usize {
        self.cache.len()
    }

    /// Ensure the module for `key` is loaded, fetching its bytes from `source`
    /// on a cache miss. This is the catalog-driven load path: `key` is the
    /// catalog identity `(path, version, digest)`, and `source` is the plug-in
    /// library (the catalog). A hit neither fetches nor recompiles, so repeated
    /// claims of an unchanged plug-in are cheap; a version bump is a new key, so
    /// the next claim fetches + compiles the new module — the hot-reload path.
    pub async fn ensure_loaded(&mut self, key: &PluginKey, source: &dyn PluginSource) -> Result<(), PluginError> {
        if self.cache.contains_key(key) {
            return Ok(());
        }
        let bytes = source.fetch(key).await?;
        self.load(key, bytes)
    }

    /// Ensure the module for `(path, version)` is loaded when the digest is not
    /// known up front — the dispatch path. Resolves `(digest, bytes)` from the
    /// `source` (the registry is the digest authority), keys the compile cache
    /// by the resolved digest, and returns the full [`PluginKey`] to invoke
    /// with. A version bump resolves a new digest → a new key → fresh compile
    /// (the hot-reload path); a repeat claim at an unchanged digest reuses the
    /// cached module.
    pub async fn ensure_loaded_by_ref(
        &mut self,
        path: &str,
        version: u32,
        source: &dyn PluginSource,
    ) -> Result<PluginKey, PluginError> {
        // Fetch the module bytes from the catalog source.  Timed for the
        // cold-start attribution (noetl/ai-meta#130) — this HTTP GET runs on
        // every dispatch (the digest is resolved from the body), but it is the
        // small part of the cold cost; the `compile` phase dominates.
        let t = Instant::now();
        let (digest, bytes) = source.resolve(path, version).await?;
        observer().plugin_load("fetch", t.elapsed().as_secs_f64());
        let key = PluginKey::new(path, version, digest);
        if !self.cache.contains_key(&key) {
            self.load(&key, bytes)?;
        }
        Ok(key)
    }

    /// Invoke the plug-in's `run(i32) -> i32` export in a fresh store, returning
    /// its result plus whatever it emitted through granted capabilities. A new
    /// [`Store`] per call keeps invocations isolated — no state leaks between
    /// claims.
    pub fn invoke(&self, key: &PluginKey, input: i32) -> Result<PluginOutcome, PluginError> {
        let module = self
            .cache
            .get(key)
            .ok_or_else(|| PluginError::NotLoaded(format!("{}@{}", key.path, key.version)))?;
        let mut store = self.new_store(HostState::default())?;
        let instance = match self.linker.instantiate(&mut store, module) {
            Ok(i) => i,
            Err(e) => {
                return Err(self.classify(key, &store, e, |source| PluginError::Instantiate {
                    path: key.path.clone(),
                    source,
                }))
            }
        };
        let run = instance
            .get_typed_func::<i32, i32>(&mut store, "run")
            .map_err(|_| PluginError::MissingExport("run".into()))?;
        let output = match run.call(&mut store, input) {
            Ok(o) => o,
            Err(e) => return Err(self.classify(key, &store, e, PluginError::Invoke)),
        };
        let emitted = std::mem::take(&mut store.data_mut().emitted);
        Ok(PluginOutcome { output, emitted })
    }

    /// Invoke a plug-in over the **byte data-plane ABI** — the contract real
    /// data plug-ins (the materialiser, transforms) use to move Arrow IPC /
    /// Feather buffers across the boundary **without JSON serialization**.
    ///
    /// The production pattern (per the Arrow-on-Wasm design): the module exports
    /// an allocator, the host asks it for a block, writes the input buffer
    /// straight into the module's linear memory, and passes `(ptr, len)`:
    ///
    /// 1. `alloc(len) -> in_ptr` — the module hands back an isolated block (the
    ///    host never writes to an arbitrary offset).
    /// 2. host copies `input` into linear memory at `in_ptr` (one memcpy into
    ///    the sandbox — no encode/decode; the plug-in reads the Arrow buffers in
    ///    place).
    /// 3. `run(in_ptr, len) -> packed` where `packed = (out_ptr << 32) | out_len`.
    /// 4. host reads `out_len` bytes from `out_ptr`.
    ///
    /// Arrow `RecordBatch` / Feather bytes transit intact; the plug-in reads them
    /// as Arrow buffers via pointers + lengths. Cross-*network* plug-ins use Arrow
    /// Flight instead; this is the in-process path.
    pub fn invoke_bytes(&self, key: &PluginKey, input: &[u8]) -> Result<Vec<u8>, PluginError> {
        self.invoke_bytes_with(key, input, Box::new(NullCapabilities))
    }

    /// Invoke the byte data-plane ABI with an explicit capability ring — what a
    /// real plug-in invocation uses. `caps` is moved into the per-call store, so
    /// the plug-in's `noetl.object_put` / `result_put` / `event_publish` imports
    /// route to it. The materialiser passes an impl wrapping `ControlPlaneClient`
    /// + the object store; deny-by-default ([`NullCapabilities`]) otherwise.
    pub fn invoke_bytes_with(
        &self,
        key: &PluginKey,
        input: &[u8],
        caps: Box<dyn HostCapabilities>,
    ) -> Result<Vec<u8>, PluginError> {
        self.invoke_bytes_with_entry(key, input, caps, "run")
    }

    /// Like [`invoke_bytes_with`](Self::invoke_bytes_with) but invokes a named
    /// guest export `entry` rather than the default `run`. The worker-driven
    /// orchestrator dispatches `system/orchestrate` via its `run_state` export
    /// (noetl/ai-meta#108) — the data-plane ABI (`alloc` + `entry(ptr,len)->packed`)
    /// is identical, only the export name differs.
    pub fn invoke_bytes_with_entry(
        &self,
        key: &PluginKey,
        input: &[u8],
        caps: Box<dyn HostCapabilities>,
        entry: &str,
    ) -> Result<Vec<u8>, PluginError> {
        let module = self
            .cache
            .get(key)
            .ok_or_else(|| PluginError::NotLoaded(format!("{}@{}", key.path, key.version)))?;
        let mut store = self.new_store(HostState {
            caps,
            ..HostState::default()
        })?;
        let instance = match self.linker.instantiate(&mut store, module) {
            Ok(i) => i,
            Err(e) => {
                return Err(self.classify(key, &store, e, |source| PluginError::Instantiate {
                    path: key.path.clone(),
                    source,
                }))
            }
        };
        let memory = instance
            .get_memory(&mut store, "memory")
            .ok_or_else(|| PluginError::MissingExport("memory".into()))?;
        let alloc = instance
            .get_typed_func::<i32, i32>(&mut store, "alloc")
            .map_err(|_| PluginError::MissingExport("alloc".into()))?;
        let run = instance
            .get_typed_func::<(i32, i32), i64>(&mut store, entry)
            .map_err(|_| PluginError::MissingExport(entry.into()))?;

        let len = i32::try_from(input.len())
            .map_err(|_| PluginError::Memory(format!("input {} bytes exceeds i32", input.len())))?;
        let in_ptr = match alloc.call(&mut store, len) {
            Ok(p) => p,
            Err(e) => return Err(self.classify(key, &store, e, PluginError::Invoke)),
        };
        memory
            .write(&mut store, in_ptr as usize, input)
            .map_err(|e| PluginError::Memory(e.to_string()))?;

        let packed = match run.call(&mut store, (in_ptr, len)) {
            Ok(p) => p,
            Err(e) => return Err(self.classify(key, &store, e, PluginError::Invoke)),
        };
        tracing::debug!(plugin = %key.path, version = key.version, entry, fuel_spent = ?self.fuel_spent(&store), "WASM plug-in invocation");
        let out_ptr = ((packed >> 32) & 0xffff_ffff) as usize;
        let out_len = (packed & 0xffff_ffff) as usize;

        let mut out = vec![0u8; out_len];
        memory
            .read(&store, out_ptr, &mut out)
            .map_err(|e| PluginError::Memory(e.to_string()))?;
        Ok(out)
    }
}

/// Reference data-plane plug-in (WAT): a bump allocator + a `run` that copies
/// the input buffer through **unchanged** — the identity transform that proves
/// an Arrow buffer survives the boundary byte-for-byte. Real plug-ins replace
/// `run`'s body; the `memory` + `alloc` + `run(ptr,len)->packed` exports are the
/// data-plane contract.
pub const ECHO_PLUGIN_WAT: &str = r#"
(module
  (memory (export "memory") 1)
  (global $bump (mut i32) (i32.const 1024))
  (func $alloc (export "alloc") (param $n i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $bump))
    (global.set $bump (i32.add (global.get $bump) (local.get $n)))
    (local.get $p))
  (func (export "run") (param $ptr i32) (param $len i32) (result i64)
    (local $out i32) (local $i i32)
    (local.set $out (call $alloc (local.get $len)))
    (local.set $i (i32.const 0))
    (block $done (loop $loop
      (br_if $done (i32.ge_u (local.get $i) (local.get $len)))
      (i32.store8 (i32.add (local.get $out) (local.get $i))
                  (i32.load8_u (i32.add (local.get $ptr) (local.get $i))))
      (local.set $i (i32.add (local.get $i) (i32.const 1)))
      (br $loop)))
    (i64.or (i64.shl (i64.extend_i32_u (local.get $out)) (i64.const 32))
            (i64.extend_i32_u (local.get $len)))))
"#;

/// The plug-in library a [`WasmPluginHost`] loads modules from — the catalog.
/// A miss in the host cache fetches the compiled module bytes for a
/// `(path, version, digest)` key. The worker's live impl is an HTTP client to
/// the server's plug-in registry; [`MapPluginSource`] is the in-memory source
/// used in tests and local runs.
#[async_trait]
pub trait PluginSource: Send + Sync {
    /// Fetch the module bytes (wasm or WAT) for a fully-identified `key`
    /// (digest known) — the hot-reload cache-keyed path.
    async fn fetch(&self, key: &PluginKey) -> Result<Vec<u8>, PluginError>;

    /// Resolve a module by `(path, version)` when the digest is **not** known —
    /// the dispatch path, where a command carries only `{path, version}` (the
    /// registry is the digest authority, per the WASM dispatch convention).
    /// Returns `(digest, bytes)`; the host keys its compile cache by the
    /// resolved digest.
    async fn resolve(&self, path: &str, version: u32) -> Result<(String, Vec<u8>), PluginError>;
}

/// An in-memory [`PluginSource`] — the plug-in library backed by a map. Counts
/// fetches so a caller can confirm cache hits avoid the source.
#[derive(Default)]
pub struct MapPluginSource {
    modules: HashMap<PluginKey, Vec<u8>>,
    fetches: std::sync::atomic::AtomicU64,
}

impl MapPluginSource {
    /// Register a module's bytes under its catalog key.
    pub fn insert(&mut self, key: PluginKey, bytes: impl Into<Vec<u8>>) {
        self.modules.insert(key, bytes.into());
    }

    /// Number of `fetch` calls served — a cache hit on the host should not
    /// increment this.
    pub fn fetches(&self) -> u64 {
        self.fetches.load(std::sync::atomic::Ordering::Relaxed)
    }
}

#[async_trait]
impl PluginSource for MapPluginSource {
    async fn fetch(&self, key: &PluginKey) -> Result<Vec<u8>, PluginError> {
        self.fetches.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.modules
            .get(key)
            .cloned()
            .ok_or_else(|| PluginError::NotLoaded(format!("{}@{} not in source", key.path, key.version)))
    }

    async fn resolve(&self, path: &str, version: u32) -> Result<(String, Vec<u8>), PluginError> {
        self.fetches.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.modules
            .iter()
            .find(|(k, _)| k.path == path && k.version == version)
            .map(|(k, bytes)| (k.digest.clone(), bytes.clone()))
            .ok_or_else(|| PluginError::NotLoaded(format!("{path}@{version} not in source")))
    }
}

/// A capability call a plug-in made, buffered during the **synchronous** wasm
/// invocation for the dispatcher to apply (flush) afterwards via the **async**
/// control plane / object store. This keeps the plug-in run fast and sync while
/// the I/O stays async — the local-first split. Applying the intents is the next
/// Round-5 step (`event_publish` → emit, `result_put` → result store,
/// `object_put` → the Feather tier).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapIntent {
    EventPublish { payload: Vec<u8> },
    ResultPut { key: String, payload: Vec<u8> },
    ObjectPut { key: String, payload: Vec<u8> },
}

/// Production [`HostCapabilities`] — records each capability call as a
/// [`CapIntent`] into a shared sink the dispatcher drains after the invocation.
#[derive(Clone, Default)]
pub struct BufferingCapabilities {
    sink: Arc<Mutex<Vec<CapIntent>>>,
}

impl BufferingCapabilities {
    pub fn new() -> Self {
        Self::default()
    }

    /// A handle to the intent sink the dispatcher reads after `invoke`.
    pub fn sink(&self) -> Arc<Mutex<Vec<CapIntent>>> {
        self.sink.clone()
    }
}

impl HostCapabilities for BufferingCapabilities {
    fn event_publish(&mut self, payload: &[u8]) -> Result<(), String> {
        self.sink.lock().unwrap().push(CapIntent::EventPublish {
            payload: payload.to_vec(),
        });
        Ok(())
    }
    fn result_put(&mut self, key: &str, payload: &[u8]) -> Result<(), String> {
        self.sink.lock().unwrap().push(CapIntent::ResultPut {
            key: key.to_string(),
            payload: payload.to_vec(),
        });
        Ok(())
    }
    fn object_put(&mut self, key: &str, payload: &[u8]) -> Result<(), String> {
        self.sink.lock().unwrap().push(CapIntent::ObjectPut {
            key: key.to_string(),
            payload: payload.to_vec(),
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host() -> WasmPluginHost {
        WasmPluginHost::new().expect("host builds")
    }

    #[test]
    fn loads_and_invokes_reference_plugin() {
        let mut h = host();
        let key = PluginKey::new("system/reference", 1, "sha-1");
        h.load(&key, REFERENCE_PLUGIN_WAT).unwrap();
        let out = h.invoke(&key, 21).unwrap();
        // run returns input*2 ...
        assert_eq!(out.output, 42);
        // ... and emitted 42 through the granted capability.
        assert_eq!(out.emitted, vec![42]);
    }

    #[test]
    fn cache_hit_does_not_recompile() {
        let mut h = host();
        let key = PluginKey::new("system/reference", 1, "sha-1");
        h.load(&key, REFERENCE_PLUGIN_WAT).unwrap();
        h.load(&key, REFERENCE_PLUGIN_WAT).unwrap();
        h.load(&key, REFERENCE_PLUGIN_WAT).unwrap();
        assert_eq!(h.compiles(), 1, "same key must compile once");
        // The cached module still invokes.
        assert_eq!(h.invoke(&key, 5).unwrap().output, 10);
    }

    #[test]
    fn version_bump_hot_swaps_behavior() {
        // v2 emits a different value and triples instead of doubles.
        const V2_WAT: &str = r#"
            (module
              (import "noetl" "emit" (func $emit (param i32)))
              (func (export "run") (param $x i32) (result i32)
                (call $emit (i32.const 99))
                (i32.mul (local.get $x) (i32.const 3))))
        "#;
        let mut h = host();
        let v1 = PluginKey::new("system/reference", 1, "sha-1");
        let v2 = PluginKey::new("system/reference", 2, "sha-2");

        h.load(&v1, REFERENCE_PLUGIN_WAT).unwrap();
        h.load(&v2, V2_WAT).unwrap();
        assert_eq!(h.compiles(), 2);
        assert_eq!(h.cached_len(), 2);

        // Both versions coexist and behave per their own code.
        assert_eq!(
            h.invoke(&v1, 10).unwrap(),
            PluginOutcome {
                output: 20,
                emitted: vec![42]
            }
        );
        assert_eq!(
            h.invoke(&v2, 10).unwrap(),
            PluginOutcome {
                output: 30,
                emitted: vec![99]
            }
        );

        // Hot-reload: install v2, evict v1 — clean swap, no restart.
        h.evict_other_versions("system/reference", &v2);
        assert!(!h.is_loaded(&v1));
        assert!(h.is_loaded(&v2));
        assert_eq!(h.cached_len(), 1);
        assert!(matches!(h.invoke(&v1, 1), Err(PluginError::NotLoaded(_))));
    }

    #[test]
    fn ungranted_capability_import_is_rejected() {
        // A plug-in that imports a host function the ring does NOT grant.
        const ROGUE_WAT: &str = r#"
            (module
              (import "noetl" "exfiltrate" (func $x (param i32)))
              (func (export "run") (param i32) (result i32)
                (call $x (i32.const 1)) (i32.const 0)))
        "#;
        let mut h = host();
        let key = PluginKey::new("system/rogue", 1, "sha-r");
        // It compiles fine (well-formed wasm) ...
        h.load(&key, ROGUE_WAT).unwrap();
        // ... but cannot instantiate: the ungranted import is unresolved, so the
        // capability ring blocks it by construction.
        assert!(matches!(h.invoke(&key, 0), Err(PluginError::Instantiate { .. })));
    }

    #[test]
    fn missing_run_export_is_reported() {
        const NO_RUN_WAT: &str = r#"(module (func (export "other") (result i32) (i32.const 0)))"#;
        let mut h = host();
        let key = PluginKey::new("system/no_run", 1, "sha-n");
        h.load(&key, NO_RUN_WAT).unwrap();
        assert!(matches!(h.invoke(&key, 0), Err(PluginError::MissingExport(_))));
    }

    #[test]
    fn invoking_unloaded_plugin_errors() {
        let h = host();
        let key = PluginKey::new("system/absent", 1, "sha-a");
        assert!(matches!(h.invoke(&key, 0), Err(PluginError::NotLoaded(_))));
    }

    // --- Round 2: the byte data-plane ABI (alloc-export + linear memory) ---

    /// A data plug-in that adds 1 to every input byte — proves the host writes
    /// into the module's linear memory, the module reads the host-provided
    /// bytes, transforms them, and the host reads the result back.
    const TRANSFORM_PLUS_ONE_WAT: &str = r#"
        (module
          (memory (export "memory") 1)
          (global $bump (mut i32) (i32.const 1024))
          (func $alloc (export "alloc") (param $n i32) (result i32)
            (local $p i32)
            (local.set $p (global.get $bump))
            (global.set $bump (i32.add (global.get $bump) (local.get $n)))
            (local.get $p))
          (func (export "run") (param $ptr i32) (param $len i32) (result i64)
            (local $out i32) (local $i i32)
            (local.set $out (call $alloc (local.get $len)))
            (local.set $i (i32.const 0))
            (block $done (loop $loop
              (br_if $done (i32.ge_u (local.get $i) (local.get $len)))
              (i32.store8 (i32.add (local.get $out) (local.get $i))
                          (i32.add (i32.load8_u (i32.add (local.get $ptr) (local.get $i)))
                                   (i32.const 1)))
              (local.set $i (i32.add (local.get $i) (i32.const 1)))
              (br $loop)))
            (i64.or (i64.shl (i64.extend_i32_u (local.get $out)) (i64.const 32))
                    (i64.extend_i32_u (local.get $len)))))
    "#;

    #[test]
    fn invoke_bytes_transforms_through_linear_memory() {
        let mut h = host();
        let key = PluginKey::new("system/transform", 1, "sha-t");
        h.load(&key, TRANSFORM_PLUS_ONE_WAT).unwrap();
        let out = h.invoke_bytes(&key, &[1, 2, 3, 254]).unwrap();
        // each byte +1, wrapping at the 8-bit store (254 -> 255).
        assert_eq!(out, vec![2, 3, 4, 255]);
    }

    #[test]
    fn invoke_bytes_handles_empty_input() {
        let mut h = host();
        let key = PluginKey::new("system/echo", 1, "sha-e");
        h.load(&key, ECHO_PLUGIN_WAT).unwrap();
        assert_eq!(h.invoke_bytes(&key, &[]).unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn invoke_bytes_requires_the_memory_abi_exports() {
        // The Round-1 reference plug-in has `run` but no `alloc`/`memory` data
        // ABI — invoke_bytes must report the missing export, not misbehave.
        let mut h = host();
        let key = PluginKey::new("system/reference", 1, "sha-1");
        h.load(&key, REFERENCE_PLUGIN_WAT).unwrap();
        assert!(matches!(
            h.invoke_bytes(&key, &[1, 2, 3]),
            Err(PluginError::MissingExport(_))
        ));
    }

    // --- Round 3: the materialiser capability ring + catalog-source loading ---

    /// A recording capability ring — captures `(op, key, payload)` per call so a
    /// test can assert what a plug-in invoked. Backed by an `Arc<Mutex<…>>` the
    /// test keeps a handle to after the caps are moved into the store.
    /// `(method, arg-string, payload-bytes)` recorded per host-capability call.
    type RecordedCalls = std::sync::Arc<std::sync::Mutex<Vec<(String, String, Vec<u8>)>>>;

    #[derive(Clone, Default)]
    struct RecordingCapabilities {
        calls: RecordedCalls,
    }
    impl HostCapabilities for RecordingCapabilities {
        fn event_publish(&mut self, p: &[u8]) -> Result<(), String> {
            self.calls
                .lock()
                .unwrap()
                .push(("event_publish".into(), String::new(), p.to_vec()));
            Ok(())
        }
        fn result_put(&mut self, k: &str, p: &[u8]) -> Result<(), String> {
            self.calls
                .lock()
                .unwrap()
                .push(("result_put".into(), k.into(), p.to_vec()));
            Ok(())
        }
        fn object_put(&mut self, k: &str, p: &[u8]) -> Result<(), String> {
            self.calls
                .lock()
                .unwrap()
                .push(("object_put".into(), k.into(), p.to_vec()));
            Ok(())
        }
    }

    /// A materialiser-shaped plug-in: it builds a key (`obj/k` at offset 16) and
    /// a payload (`DATA` at offset 32) in its own memory, calls
    /// `noetl.object_put`, and returns the host's status code as its 4-byte
    /// output — so the test sees both the recorded capability call and the
    /// status the plug-in observed.
    const MATERIALISER_WAT: &str = r#"
        (module
          (import "noetl" "object_put" (func $object_put (param i32 i32 i32 i32) (result i32)))
          (memory (export "memory") 1)
          (data (i32.const 16) "obj/k")
          (data (i32.const 32) "DATA")
          (global $bump (mut i32) (i32.const 1024))
          (func $alloc (export "alloc") (param $n i32) (result i32)
            (local $p i32)
            (local.set $p (global.get $bump))
            (global.set $bump (i32.add (global.get $bump) (local.get $n)))
            (local.get $p))
          (func (export "run") (param $ptr i32) (param $len i32) (result i64)
            (local $status i32) (local $out i32)
            (local.set $status
              (call $object_put (i32.const 16) (i32.const 5) (i32.const 32) (i32.const 4)))
            (local.set $out (call $alloc (i32.const 4)))
            (i32.store (local.get $out) (local.get $status))
            (i64.or (i64.shl (i64.extend_i32_u (local.get $out)) (i64.const 32))
                    (i64.extend_i32_u (i32.const 4)))))
    "#;

    #[test]
    fn plugin_calls_granted_object_put_capability() {
        let mut h = host();
        let key = PluginKey::new("system/materialiser", 1, "sha-m");
        h.load(&key, MATERIALISER_WAT).unwrap();

        let rec = RecordingCapabilities::default();
        let log = rec.calls.clone();
        let out = h.invoke_bytes_with(&key, b"ignored", Box::new(rec)).unwrap();

        // status 0 (CAP_OK) returned to the plug-in, little-endian.
        assert_eq!(out, vec![0, 0, 0, 0]);
        // The host received the exact key + payload the plug-in built in memory.
        let calls = log.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0],
            ("object_put".to_string(), "obj/k".to_string(), b"DATA".to_vec())
        );
    }

    #[test]
    fn buffering_capabilities_record_intents() {
        let mut h = host();
        let key = PluginKey::new("system/materialiser", 1, "sha-m");
        h.load(&key, MATERIALISER_WAT).unwrap();
        assert!(h.is_loaded_any("system/materialiser", 1));
        assert!(!h.is_loaded_any("system/materialiser", 2));
        let caps = BufferingCapabilities::new();
        let sink = caps.sink();
        let out = h.invoke_bytes_with(&key, b"ignored", Box::new(caps)).unwrap();
        assert_eq!(out, vec![0, 0, 0, 0]);
        assert_eq!(
            *sink.lock().unwrap(),
            vec![CapIntent::ObjectPut {
                key: "obj/k".to_string(),
                payload: b"DATA".to_vec()
            }]
        );
    }

    #[test]
    fn capabilities_deny_by_default() {
        // Same plug-in, invoked WITHOUT a capability ring (the default
        // NullCapabilities). The host function returns the denied status, which
        // the plug-in surfaces — fail closed, nothing reaches a backend.
        let mut h = host();
        let key = PluginKey::new("system/materialiser", 1, "sha-m");
        h.load(&key, MATERIALISER_WAT).unwrap();
        let out = h.invoke_bytes(&key, b"ignored").unwrap();
        assert_eq!(out, vec![3, 0, 0, 0]); // CAP_ERR_DENIED
    }

    #[tokio::test]
    async fn ensure_loaded_fetches_from_source_then_caches() {
        let mut src = MapPluginSource::default();
        let key = PluginKey::new("system/echo", 1, "sha-e");
        src.insert(key.clone(), ECHO_PLUGIN_WAT.as_bytes().to_vec());

        let mut h = host();
        h.ensure_loaded(&key, &src).await.unwrap();
        assert_eq!(src.fetches(), 1);
        assert_eq!(h.compiles(), 1);

        // Cache hit: neither the source nor the compiler is touched again.
        h.ensure_loaded(&key, &src).await.unwrap();
        assert_eq!(src.fetches(), 1, "cache hit must not fetch from the source");
        assert_eq!(h.compiles(), 1, "cache hit must not recompile");

        // The catalog-loaded module runs.
        assert_eq!(h.invoke_bytes(&key, b"hi").unwrap(), b"hi");
    }

    #[tokio::test]
    async fn ensure_loaded_reports_a_missing_module() {
        let src = MapPluginSource::default();
        let mut h = host();
        let key = PluginKey::new("system/absent", 9, "sha-x");
        assert!(matches!(
            h.ensure_loaded(&key, &src).await,
            Err(PluginError::NotLoaded(_))
        ));
    }

    /// A source that models an operator **republishing the same `path@version`
    /// with new content** while the worker runs: each `resolve` returns the
    /// next published revision (a new digest + new bytes). This is the live
    /// hot-reload trigger the dispatch path (`ensure_loaded_by_ref`) must honor
    /// without a worker restart.
    struct RepublishSource {
        revisions: Vec<(String, Vec<u8>)>,
        next: std::sync::atomic::AtomicUsize,
    }

    impl RepublishSource {
        fn new(revisions: Vec<(&str, &str)>) -> Self {
            Self {
                revisions: revisions
                    .into_iter()
                    .map(|(d, wat)| (d.to_string(), wat.as_bytes().to_vec()))
                    .collect(),
                next: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl PluginSource for RepublishSource {
        async fn fetch(&self, _key: &PluginKey) -> Result<Vec<u8>, PluginError> {
            unreachable!("ensure_loaded_by_ref resolves, never fetches")
        }

        async fn resolve(&self, _path: &str, _version: u32) -> Result<(String, Vec<u8>), PluginError> {
            // Advance to the next published revision, clamping at the last so a
            // repeat claim after the final republish stays on it (a stable
            // digest → host cache hit, the steady state).
            let i = self
                .next
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                .min(self.revisions.len() - 1);
            Ok(self.revisions[i].clone())
        }
    }

    #[tokio::test]
    async fn republish_same_version_hot_reloads_through_ensure_loaded_by_ref() {
        // Two revisions of the SAME path@version: rev A doubles + emits 42,
        // rev B triples + emits 99. Only the content (digest) differs.
        const REV_B_WAT: &str = r#"
            (module
              (import "noetl" "emit" (func $emit (param i32)))
              (func (export "run") (param $x i32) (result i32)
                (call $emit (i32.const 99))
                (i32.mul (local.get $x) (i32.const 3))))
        "#;
        let src = RepublishSource::new(vec![("sha-a", REFERENCE_PLUGIN_WAT), ("sha-b", REV_B_WAT)]);
        let mut h = host();

        // First dispatch resolves rev A → compiles → behaves as A.
        let key_a = h.ensure_loaded_by_ref("system/reference", 1, &src).await.unwrap();
        assert_eq!(key_a.digest, "sha-a");
        assert_eq!(
            h.invoke(&key_a, 10).unwrap(),
            PluginOutcome {
                output: 20,
                emitted: vec![42]
            }
        );

        // Operator republishes the SAME version with new bytes. The very next
        // dispatch resolves the new digest → a distinct cache key → fresh
        // compile → new behavior, all on the running host (no restart).
        let key_b = h.ensure_loaded_by_ref("system/reference", 1, &src).await.unwrap();
        assert_eq!(key_b.version, 1, "same version");
        assert_ne!(key_a.digest, key_b.digest, "new digest = hot-reload trigger");
        assert_eq!(h.compiles(), 2, "the republished bytes compiled fresh");
        assert_eq!(
            h.invoke(&key_b, 10).unwrap(),
            PluginOutcome {
                output: 30,
                emitted: vec![99]
            }
        );

        // Steady state: a repeat claim at the settled digest is a cache hit.
        let key_b2 = h.ensure_loaded_by_ref("system/reference", 1, &src).await.unwrap();
        assert_eq!(key_b2.digest, "sha-b");
        assert_eq!(h.compiles(), 2, "unchanged digest must not recompile");
    }

    #[test]
    fn loads_and_runs_a_real_rust_compiled_plugin() {
        // The reference plug-in is hand-written Rust compiled to
        // wasm32-unknown-unknown (`plugins/reference-materializer`) — proving a
        // REAL compiled plug-in, not just WAT, runs on the host: no_std + no
        // WASI, importing only the granted `noetl.object_put` capability, over
        // the data-plane ABI. This is the hybrid model's "reference plug-in
        // first" milestone (noetl/ai-meta#105 Round 5).
        const WASM: &[u8] = include_bytes!("../tests/fixtures/reference_materializer.wasm");
        let mut h = host();
        let key = PluginKey::new("system/reference-materializer", 1, "sha-rm");
        h.load(&key, WASM).unwrap();

        let rec = RecordingCapabilities::default();
        let log = rec.calls.clone();
        let payload = b"ARROW-FEATHER-BYTES".to_vec();
        let out = h.invoke_bytes_with(&key, &payload, Box::new(rec)).unwrap();

        // The plug-in returns the host status (0 = CAP_OK) as its 1-byte output.
        assert_eq!(out, vec![0]);
        // It wrote our exact payload to object store under its derived key,
        // through the granted capability.
        let calls = log.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "object_put");
        assert_eq!(calls[0].1, "noetl/results/reference/0/0/1.feather");
        assert_eq!(calls[0].2, payload);
    }
}
