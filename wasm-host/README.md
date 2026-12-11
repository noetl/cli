# noetl-wasm-host

This crate is the wasmtime host for NoETL plug-in modules. It was moved out of
noetl-worker (`src/plugin.rs`, worker da6f0d0) so that the CLI's local runtime
and the worker share one host and one wasmtime pin (27).

It provides:

- `WasmPluginHost`: compiles modules, caches them by `(path, version, digest)`,
  evicts other versions (hot reload), and offers `invoke`,
  `invoke_bytes`, `invoke_bytes_with`, `invoke_bytes_with_entry` and `ensure_loaded[_by_ref]`.
- `PluginLimits`: fuel, a wall-clock deadline and a linear-memory cap, set by
  `NOETL_WASM_FUEL`, `NOETL_WASM_TIMEOUT_MS` and `NOETL_WASM_MAX_MEMORY_MB`.
- Capabilities: a module may import only `noetl.emit`, `noetl.event_publish`,
  `noetl.result_put` and `noetl.object_put`. `NullCapabilities` denies all
  of them, and `BufferingCapabilities` records them as `CapIntent`s.
- `PluginSource` and `MapPluginSource`.
- `HostObserver` and `set_observer`: hooks for metrics (`plugin_load`,
  `limit_trip`) and for scrubbing error text in logs. By default they do
  nothing.

- An opt-in on-disk cache of compiled modules (0.2.0):
  `enable_disk_cache(dir)`, with `disk_cache::default_dir()` reading
  `NOETL_WASM_CACHE_DIR` (`off` disables it), then `$XDG_CACHE_HOME/noetl/wasm`,
  then `~/.cache/noetl/wasm`. Only 0600 files owned by this user, in a
  0700 directory owned by this user, are loaded. The checks are made on
  open descriptors (see `src/disk_cache.rs`). These checks keep out other
  users, not other code running as the same user: a cache entry is native
  code, so anything that can write a file there as this uid can run code
  outside the wasm sandbox. Leave the cache off (it is off unless
  `enable_disk_cache` is called) wherever untrusted playbooks or bundles
  run as the same user, and never share a cache directory across trust
  domains (for example a volume mounted into pods of different tenants).

These stay in the worker: `HttpPluginSource`, `WasmDispatcher`,
`apply_intents` and the TTL resolver, because they depend on the control
plane.

## Worker migration (not done here)

1. Depend on `noetl-wasm-host = "0.2"`, using a path or git source until it
   is published. Drop the direct `wasmtime` dependency, so that
   `wasm-plugin = ["dep:noetl-wasm-host"]`.
2. Replace the host half of `src/plugin.rs` with
   `pub use noetl_wasm_host::*;`. Keep `HttpPluginSource`, `WasmDispatcher`,
   `apply_intents`, `flush_unlocked` and `resolve_ttl`.
   - The dispatcher reads the host's private `cache` field, so change
     those calls:
     - `is_warm`: `self.host.cache.keys().any(..)` becomes
       `self.host.is_loaded_any(path, version)`.
     - `resolve_key`: `self.host.cache.contains_key(key)` becomes
       `self.host.is_loaded(key)`.
3. At boot, install an observer with `noetl_wasm_host::set_observer(...)`.
   It should map:
   - `plugin_load(phase, secs)` to `metrics::record_plugin_load`;
   - `limit_trip(limit)` to `metrics::record_plugin_limit_trip`;
   - `scrub(msg)` to `scrub::scrub_urls_in_text`, the `&str` scrubber.

   The host reports `"compile"`, `"deserialize"` (a disk-cache hit) and `"fetch"` load timings (the fetch timing
   is taken around `PluginSource::resolve`) and every guardrail trip.
4. Delete the worker's copies of the tests that moved here.
   - In `src/plugin.rs`, delete every host-only unit test. That includes
     `loads_and_runs_a_real_rust_compiled_plugin`,
     `version_bump_hot_swaps_behavior` and
     `republish_same_version_hot_reloads_through_ensure_loaded_by_ref`.
     The full list is the set of tests in this crate's `src/lib.rs`.
     Then delete the helpers only they used: `RecordingCapabilities`,
     `MATERIALISER_WAT` and `TRANSFORM_PLUS_ONE_WAT`.
   - In `tests/wasm_guardrails.rs`, delete every case except
     `the_dispatch_path_surfaces_the_trip_as_an_error`. Then remove what
     that case no longer uses, or clippy `-D warnings` will fail:
     - the `host()` helper (keep `key()`);
     - the imports `WasmPluginHost`, `DEFAULT_PLUGIN_*` and
       `ECHO_PLUGIN_WAT`;
     - the constants `SPIN_AT_START_WAT`, `BALLOON_WAT` and `SPIN_I32_WAT`.

   Keep in the worker:
   - the fixture `tests/fixtures/reference_materializer.wasm`. The
     dispatcher tests and `warm_compiles_into_cache_so_dispatch_is_a_hit`
     `include_bytes!` it.
   - `RepublishSource`, which
     `resolve_key_reuses_within_ttl_and_re_resolves_after` uses.
   - These tests:
     - `the_dispatch_path_surfaces_the_trip_as_an_error`
     - `http_source_*`, `dispatcher_*` and `warm_*`
     - `run_by_ref_reports_a_missing_module`
     - `resolve_key_reuses_within_ttl_and_re_resolves_after`
     - `result_payload_passthrough_json_or_wraps_binary`
     - `apply_intents_flushes_to_the_control_plane`
     - `invoke_bytes_echo_preserves_an_arrow_ipc_buffer`, which needs
       noetl-tools

## Publishing

Nothing published depends on this crate yet. When `noetl` starts depending
on it (plan item 2.2):

- the dependency needs `version = "0.2.0"` next to `path`;
- `release.yml` needs a `cargo publish -p noetl-wasm-host` step, with the
  usual already-published check, before the root crate is published.
