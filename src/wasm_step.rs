//! `kind: wasm` on the local runtime (plan item 2.2): run a compiled module
//! with the shared `noetl-wasm-host`.
//!
//! - The module is a `.wasm` file, or WebAssembly text in a `.wat` file.
//!   Its compile is cached for the process by path and sha256, so an edited
//!   file recompiles and replaces the old one.
//! - The rendered `input` is passed to the `entry` export (default `run`) as
//!   JSON bytes, through the linear-memory ABI: `alloc(len) -> ptr` and
//!   `run(ptr, len) -> i64`, which packs the output's `(ptr << 32) | len`.
//! - Guardrails come from `NOETL_WASM_FUEL`, `NOETL_WASM_TIMEOUT_MS` and
//!   `NOETL_WASM_MAX_MEMORY_MB`, with the host's defaults.
//! - No host capabilities are granted. `noetl.event_publish`,
//!   `noetl.result_put` and `noetl.object_put` return "denied" (status 3);
//!   `noetl.emit` links but its values are discarded. A module that imports
//!   anything else fails to instantiate.

use anyhow::{Context, Result};
use noetl_wasm_host::{NullCapabilities, PluginKey, WasmPluginHost};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

/// Largest module file read (64 MiB).
const MAX_MODULE_BYTES: u64 = 64 << 20;

/// One compiled host per module path, holding the current digest. Modules
/// are compiled and invoked outside the map lock, so a slow module never
/// blocks another one; an edited file (new digest) replaces the entry.
type Hosts = Mutex<HashMap<String, (String, Arc<WasmPluginHost>)>>;

fn hosts() -> &'static Hosts {
    static HOSTS: OnceLock<Hosts> = OnceLock::new();
    HOSTS.get_or_init(Default::default)
}

/// Load (or reuse) the module `bytes` known as `name`, then call `entry`
/// with `input`. Blocking.
pub fn run_bytes(name: &str, bytes: &[u8], entry: &str, input: &[u8]) -> Result<Vec<u8>> {
    let digest = crate::bundle::sha256_hex(bytes);
    let key = PluginKey::new(name, 0, digest.clone());
    let cached = hosts()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(name)
        .filter(|(d, _)| *d == digest)
        .map(|(_, h)| h.clone());
    let host = match cached {
        Some(h) => h,
        None => {
            let mut h = WasmPluginHost::new().context("starting the wasm host")?;
            h.load(&key, bytes).context("compiling the wasm module")?;
            let h = Arc::new(h);
            hosts()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(name.to_string(), (digest, h.clone()));
            h
        }
    };
    host.invoke_bytes_with_entry(&key, input, Box::new(NullCapabilities), entry)
        .with_context(|| format!("running export `{entry}`"))
}

/// Read a module file, refusing anything over [`MAX_MODULE_BYTES`] or
/// that isn't a regular file. Only a `.wat` file may be WebAssembly text;
/// anything else must start with the wasm magic, so a mistyped path never
/// has its text parsed (and quoted in an error) as WAT.
pub fn read_module(path: &Path) -> Result<Vec<u8>> {
    use std::io::Read;
    let meta = std::fs::metadata(path).with_context(|| format!("opening wasm module {}", path.display()))?;
    if !meta.is_file() {
        anyhow::bail!("wasm module {} is not a regular file", path.display());
    }
    let f = std::fs::File::open(path).with_context(|| format!("opening wasm module {}", path.display()))?;
    let mut bytes = Vec::new();
    f.take(MAX_MODULE_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading wasm module {}", path.display()))?;
    if bytes.len() as u64 > MAX_MODULE_BYTES {
        anyhow::bail!("wasm module {} is larger than 64 MiB", path.display());
    }
    let is_wat = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("wat"));
    if !is_wat && !bytes.starts_with(b"\0asm") {
        anyhow::bail!(
            "{} is not a wasm module (no \\0asm header); WebAssembly text must use the .wat extension",
            path.display()
        );
    }
    Ok(bytes)
}

/// A step result from module output: JSON as is, else UTF-8 text as a
/// string, else `{"output_b64": ...}`.
pub fn output_to_json(out: &[u8]) -> serde_json::Value {
    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(out) {
        return v;
    }
    match std::str::from_utf8(out) {
        Ok(s) => serde_json::Value::String(s.to_string()),
        Err(_) => {
            use base64::Engine;
            serde_json::json!({ "output_b64": base64::engine::general_purpose::STANDARD.encode(out) })
        }
    }
}

/// Read and run the module file `module`. Blocking.
pub fn run_file(module: &Path, entry: &str, input: &[u8]) -> Result<serde_json::Value> {
    let bytes = read_module(module)?;
    let out = run_bytes(&module.display().to_string(), &bytes, entry, input)
        .with_context(|| format!("wasm module {}", module.display()))?;
    Ok(output_to_json(&out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_shapes() {
        assert_eq!(output_to_json(br#"{"a":1}"#), serde_json::json!({"a": 1}));
        assert_eq!(output_to_json(b"plain text"), serde_json::json!("plain text"));
        assert_eq!(output_to_json(&[0xff, 0x00]), serde_json::json!({"output_b64": "/wA="}));
    }

    #[test]
    fn only_wat_files_may_be_text() {
        let d = tempfile::tempdir().unwrap();
        let env = d.path().join(".env");
        std::fs::write(&env, "SECRET=hunter2\n").unwrap();
        let e = read_module(&env).unwrap_err().to_string();
        assert!(e.contains("not a wasm module") && !e.contains("hunter2"), "{e}");
        assert!(read_module(d.path())
            .unwrap_err()
            .to_string()
            .contains("not a regular file"));
        let wat = d.path().join("m.wat");
        std::fs::write(&wat, "(module)").unwrap();
        assert!(read_module(&wat).is_ok());
    }
}
