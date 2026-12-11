//! The on-disk compiled-module cache: a second host loads what the first
//! compiled, and only files this user wrote privately are trusted.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Instant;

use noetl_wasm_host::{PluginKey, PluginLimits, WasmPluginHost, ECHO_PLUGIN_WAT};

fn key() -> PluginKey {
    PluginKey::new("system/echo", 1, "sha-e")
}

fn host(dir: &Path) -> WasmPluginHost {
    let mut h = WasmPluginHost::with_limits(PluginLimits::default()).unwrap();
    h.enable_disk_cache(dir).unwrap();
    h
}

fn cache_files(dir: &Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "cwasm"))
        .collect()
}

#[test]
fn a_second_host_loads_the_compiled_module_from_disk() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("wasm");

    let t = Instant::now();
    let mut cold = host(&dir);
    cold.load(&key(), ECHO_PLUGIN_WAT).unwrap();
    let cold_t = t.elapsed();
    assert_eq!((cold.compiles(), cold.disk_hits()), (1, 0));
    assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
    let files = cache_files(&dir);
    assert_eq!(files.len(), 1, "{files:?}");
    assert_eq!(
        std::fs::metadata(&files[0]).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let t = Instant::now();
    let mut warm = host(&dir);
    warm.load(&key(), ECHO_PLUGIN_WAT).unwrap();
    let warm_t = t.elapsed();
    assert_eq!((warm.compiles(), warm.disk_hits()), (0, 1));
    assert_eq!(warm.invoke_bytes(&key(), b"hello").unwrap(), b"hello");
    eprintln!("cold load {cold_t:?}, warm load {warm_t:?}");
}

#[test]
fn a_group_readable_or_foreign_cache_file_is_ignored() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("wasm");
    host(&dir).load(&key(), ECHO_PLUGIN_WAT).unwrap();
    let file = cache_files(&dir).remove(0);

    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    let mut h = host(&dir);
    h.load(&key(), ECHO_PLUGIN_WAT).unwrap();
    assert_eq!((h.compiles(), h.disk_hits()), (1, 0), "0644 file must not be trusted");
    // The recompile rewrote it privately.
    assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);

    // A symlink in place of the file is not followed.
    let elsewhere = tmp.path().join("elsewhere.cwasm");
    std::fs::rename(&file, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &file).unwrap();
    let mut h = host(&dir);
    h.load(&key(), ECHO_PLUGIN_WAT).unwrap();
    assert_eq!(
        (h.compiles(), h.disk_hits()),
        (1, 0),
        "symlinked entry must not be trusted"
    );
}

#[test]
fn a_corrupt_cache_file_is_recompiled() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("wasm");
    host(&dir).load(&key(), ECHO_PLUGIN_WAT).unwrap();
    let file = cache_files(&dir).remove(0);
    std::fs::write(&file, b"not a compiled module").unwrap();
    let mut h = host(&dir);
    h.load(&key(), ECHO_PLUGIN_WAT).unwrap();
    assert_eq!((h.compiles(), h.disk_hits()), (1, 0));
    assert_eq!(h.invoke_bytes(&key(), b"x").unwrap(), b"x");
}

#[test]
fn an_open_cache_directory_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("wasm");
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut h = WasmPluginHost::with_limits(PluginLimits::default()).unwrap();
    let err = h.enable_disk_cache(&dir).unwrap_err();
    assert!(err.contains("0700"), "{err}");
    let link = tmp.path().join("link");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::os::unix::fs::symlink(&dir, &link).unwrap();
    let mut h = WasmPluginHost::with_limits(PluginLimits::default()).unwrap();
    assert!(h.enable_disk_cache(&link).is_err(), "a symlinked directory is refused");
}

#[test]
fn engine_settings_change_the_cache_key() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("wasm");
    host(&dir).load(&key(), ECHO_PLUGIN_WAT).unwrap();
    // Fuel off compiles different code, so it must not reuse the entry.
    let mut h = WasmPluginHost::with_limits(PluginLimits {
        fuel: None,
        ..PluginLimits::default()
    })
    .unwrap();
    h.enable_disk_cache(&dir).unwrap();
    h.load(&key(), ECHO_PLUGIN_WAT).unwrap();
    assert_eq!((h.compiles(), h.disk_hits()), (1, 0));
    assert_eq!(cache_files(&dir).len(), 2);
}

#[test]
fn cold_vs_warm_for_the_reference_materializer() {
    const WASM: &[u8] = include_bytes!("fixtures/reference_materializer.wasm");
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("wasm");
    let k = PluginKey::new("system/reference-materializer", 1, "sha-rm");
    let t = Instant::now();
    let mut cold = host(&dir);
    cold.load(&k, WASM).unwrap();
    let cold_t = t.elapsed();
    let t = Instant::now();
    let mut warm = host(&dir);
    warm.load(&k, WASM).unwrap();
    let warm_t = t.elapsed();
    assert_eq!((cold.compiles(), warm.compiles(), warm.disk_hits()), (1, 0, 1));
    eprintln!(
        "reference_materializer ({} bytes): cold {cold_t:?}, warm {warm_t:?}",
        WASM.len()
    );
}

#[test]
fn a_directory_swapped_after_open_is_not_used() {
    // The host holds the checked directory open, so renaming it away and
    // planting another directory at the same path does not redirect loads.
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("wasm");
    host(&dir).load(&key(), ECHO_PLUGIN_WAT).unwrap();
    let mut h = host(&dir);
    std::fs::rename(&dir, tmp.path().join("moved")).unwrap();
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("planted.cwasm"), b"x").unwrap();
    h.load(&key(), ECHO_PLUGIN_WAT).unwrap();
    assert_eq!(
        (h.compiles(), h.disk_hits()),
        (0, 1),
        "loaded from the directory it checked"
    );
}

#[test]
fn concurrent_writers_do_not_corrupt_the_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("wasm");
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| host(&dir).load(&key(), ECHO_PLUGIN_WAT).unwrap());
        }
    });
    let leftovers: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .filter(|n| n.to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    let mut h = host(&dir);
    h.load(&key(), ECHO_PLUGIN_WAT).unwrap();
    assert_eq!((h.compiles(), h.disk_hits()), (0, 1));
    assert_eq!(h.invoke_bytes(&key(), b"ok").unwrap(), b"ok");
}
