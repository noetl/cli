# Plug-in test fixtures

`reference_materializer.wasm` is copied byte for byte from noetl/worker
`tests/fixtures/` (worker da6f0d0). It is the hand-written Rust reference
plug-in (`plugins/reference-materializer` in noetl/worker), compiled to
`wasm32-unknown-unknown`. To rebuild it there:

    cd plugins/reference-materializer
    cargo build --release --target wasm32-unknown-unknown

`tests::loads_and_runs_a_real_rust_compiled_plugin` uses it. The test shows
that a real compiled plug-in, not just WAT, runs on the host through the
linear-memory ABI and the `noetl.object_put` capability.
