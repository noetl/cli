# `kind: wasm` on the local runtime

A step can run a compiled WebAssembly module:

```yaml
- step: score
  tool:
    kind: wasm
    module: score.wasm          # .wasm (or WebAssembly text in .wat), relative to the playbook
    entry: run                  # the export to call (default: run)
    input:                      # rendered, then passed as JSON bytes
      rows: "{{ load.rows }}"
```

## The module ABI

The ABI is the one the worker's plug-in host uses:

- `alloc(len: i32) -> i32` returns a buffer for the input.
- `<entry>(ptr: i32, len: i32) -> i64` returns `(out_ptr << 32) | out_len`.
- The module must export `memory`.

## The step result

The step result is built from the output bytes:

- JSON output becomes that value, so `{{ score.field }}` works;
- other UTF-8 output becomes a string;
- anything else becomes `{"output_b64": "..."}`.

As with other tools, a result string that holds JSON is read as JSON by
later steps. Without `input:`, the module gets zero bytes, not `null`.

A file that is not `.wat` must start with the wasm header, so a wrong path
fails with "not a wasm module" instead of being parsed as text.

## Limits

These limits apply to every call. Each failure names the limit that was hit.

| Variable | Default |
|---|---|
| `NOETL_WASM_FUEL` | 10,000,000,000 instructions |
| `NOETL_WASM_TIMEOUT_MS` | 30,000 |
| `NOETL_WASM_MAX_MEMORY_MB` | 1,024 |

Modules are compiled once per process and cached by path and sha256. An
edited file recompiles.

## Capabilities

On the local runtime, modules get no host capabilities. Calls to
`noetl.event_publish`, `noetl.result_put` and `noetl.object_put` return
"denied" (status 3). `noetl.emit` links, but the values it emits are
discarded. A module that imports anything else, such as WASI, fails to
instantiate. Granting capabilities through a bundle manifest is a separate
security change.

## The distributed form

`plugin: { path, version, entry? }` names a module in the server's plug-in
registry, and the worker runs it. The local runtime refuses that form and
points you to `--runtime distributed`. Giving both `module:` and `plugin:`
is an error.

## Not yet

- A bundle cannot carry module files yet, so `noetl compile` refuses a
  playbook with a `kind: wasm` step, and the runner refuses one found in a
  hand-built `.noetl` bundle.
- `plugin://` modules are not supported.
