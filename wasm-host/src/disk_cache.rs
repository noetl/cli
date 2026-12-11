//! On-disk cache of compiled modules (plan item 2.5).
//!
//! The first use of a module still compiles it with Cranelift. The compiled
//! code is then written to the cache directory, and later processes load it
//! with `Module::deserialize` instead of compiling it again.
//!
//! Deserializing runs native code from disk, so the cache only loads what
//! this user wrote. The checks are made on open file descriptors, so a
//! rename or symlink swap anywhere on the path cannot change what is loaded
//! after it was checked:
//!
//! - The directory is opened once, with `O_DIRECTORY | O_NOFOLLOW`, and
//!   `fstat` must show a directory owned by the current user with no group or
//!   other permissions (0700). It is created that way. If it fails, the
//!   cache is off. Every later file operation uses `openat`/`renameat`
//!   relative to that descriptor, so the directory's ancestors don't matter
//!   after that.
//! - A cache file is opened with `O_NOFOLLOW`, and `fstat` must show a
//!   regular file owned by the current user, mode 0600. The bytes are read
//!   from that descriptor and deserialized from memory. Any other file is
//!   ignored and the module is compiled again.
//! - Files are written under a random temporary name (`O_CREAT | O_EXCL |
//!   O_NOFOLLOW`, mode 0600), synced, then renamed into place.
//! - The file name is the sha256 of the module bytes, this crate's version,
//!   and wasmtime's precompile compatibility hash. That hash covers
//!   wasmtime's own version, the target triple, Cranelift and ISA flags (CPU
//!   features), and tunables such as fuel and epoch instrumentation. A file
//!   built by a different wasmtime, target or configuration therefore gets a
//!   different name, and wasmtime also checks its own header when it
//!   deserializes.
//! - Kubernetes volumes mounted with `fsGroup` get group bits, so the cache
//!   stays off there unless the directory is made 0700.
//!
//! Unix only. On other platforms the cache stays off.

use sha2::{Digest, Sha256};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use wasmtime::{Engine, Module};

/// Largest cache file read (512 MiB).
const MAX_ENTRY_BYTES: u64 = 512 << 20;

/// Feeds `Hash` output into a sha256, so the key is stable across processes.
struct ShaHasher(Sha256);

impl Hasher for ShaHasher {
    fn finish(&self) -> u64 {
        0
    }
    fn write(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }
}

/// The default cache directory: `NOETL_WASM_CACHE_DIR`, else
/// `$XDG_CACHE_HOME/noetl/wasm`, else `~/.cache/noetl/wasm`. `None` when
/// `NOETL_WASM_CACHE_DIR` is `off` or empty, or no home is known. Whether a
/// caller enables the cache by default is the caller's choice.
pub fn default_dir() -> Option<PathBuf> {
    default_dir_from(|k| std::env::var_os(k))
}

fn default_dir_from(get: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    if let Some(v) = get("NOETL_WASM_CACHE_DIR") {
        let s = v.to_string_lossy();
        if s.is_empty() || s.eq_ignore_ascii_case("off") {
            return None;
        }
        return Some(PathBuf::from(v));
    }
    if let Some(x) = get("XDG_CACHE_HOME").filter(|x| !x.is_empty()) {
        return Some(PathBuf::from(x).join("noetl").join("wasm"));
    }
    get("HOME")
        .filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".cache").join("noetl").join("wasm"))
}

/// The cache file name for `bytes` compiled by `engine`.
fn entry_name(engine: &Engine, bytes: &[u8]) -> String {
    let mut h = ShaHasher(Sha256::new());
    h.write(b"noetl-wasm-cache/v1\0");
    h.write(env!("CARGO_PKG_VERSION").as_bytes());
    h.write(b"\0");
    engine.precompile_compatibility_hash().hash(&mut h);
    h.write(b"\0");
    h.write(&Sha256::digest(bytes));
    let key: String = h.0.finalize().iter().map(|b| format!("{b:02x}")).collect();
    format!("{key}.cwasm")
}

#[cfg(unix)]
mod imp {
    use super::*;
    use std::ffi::CString;
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    fn private_to_me(meta: &std::fs::Metadata) -> bool {
        // SAFETY: geteuid has no preconditions and cannot fail.
        let me = unsafe { libc::geteuid() };
        meta.uid() == me && meta.mode() & 0o077 == 0
    }

    fn cstr(s: &[u8]) -> std::io::Result<CString> {
        CString::new(s).map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in path"))
    }

    /// A compiled-module cache directory, held open by descriptor.
    #[derive(Debug, Clone)]
    pub(crate) struct DiskCache {
        dir: PathBuf,
        fd: Arc<OwnedFd>,
    }

    impl DiskCache {
        /// Create `dir` (mode 0700) if needed, open it and check it. An
        /// error says why the cache is off.
        pub(crate) fn open(dir: &Path) -> Result<Self, String> {
            use std::os::unix::fs::DirBuilderExt;
            if std::fs::symlink_metadata(dir).is_err() {
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(dir)
                    .map_err(|e| format!("creating {}: {e}", dir.display()))?;
            }
            let c = cstr(dir.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
            // SAFETY: `c` is a valid NUL-terminated path.
            let raw = unsafe {
                libc::open(
                    c.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if raw < 0 {
                return Err(format!(
                    "{} is not a directory, or is a symlink ({})",
                    dir.display(),
                    std::io::Error::last_os_error()
                ));
            }
            // SAFETY: `raw` is a descriptor we just opened and now own.
            let fd = unsafe { OwnedFd::from_raw_fd(raw) };
            let meta = File::from(fd.try_clone().map_err(|e| e.to_string())?)
                .metadata()
                .map_err(|e| format!("{}: {e}", dir.display()))?;
            if !meta.is_dir() || !private_to_me(&meta) {
                return Err(format!(
                    "{} must be a directory owned by the current user with mode 0700",
                    dir.display()
                ));
            }
            Ok(Self {
                dir: dir.to_path_buf(),
                fd: Arc::new(fd),
            })
        }

        fn openat(&self, name: &str, flags: libc::c_int, mode: libc::c_uint) -> std::io::Result<File> {
            let c = cstr(name.as_bytes())?;
            // SAFETY: valid directory descriptor and NUL-terminated name.
            let raw = unsafe { libc::openat(self.fd.as_raw_fd(), c.as_ptr(), flags | libc::O_CLOEXEC, mode) };
            if raw < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: `raw` is a descriptor we just opened and now own.
            Ok(unsafe { File::from_raw_fd(raw) })
        }

        fn unlinkat(&self, name: &str) {
            if let Ok(c) = cstr(name.as_bytes()) {
                // SAFETY: valid directory descriptor and NUL-terminated name.
                unsafe { libc::unlinkat(self.fd.as_raw_fd(), c.as_ptr(), 0) };
            }
        }

        /// A compiled module for `bytes`, if a trusted cache file exists.
        pub(crate) fn get(&self, engine: &Engine, bytes: &[u8]) -> Option<Module> {
            let name = entry_name(engine, bytes);
            let shown = self.dir.join(&name);
            let mut f = match self.openat(&name, libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK, 0) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
                Err(e) => {
                    tracing::warn!(path = %shown.display(), error = %e, "ignoring a wasm cache entry that cannot be opened (a symlink?)");
                    return None;
                }
            };
            let meta = f.metadata().ok()?;
            if !meta.is_file() || !private_to_me(&meta) {
                tracing::warn!(path = %shown.display(), "ignoring a wasm cache entry that is not a regular 0600 file owned by this user");
                return None;
            }
            let mut data = Vec::new();
            if (&mut f).take(MAX_ENTRY_BYTES + 1).read_to_end(&mut data).is_err() || data.len() as u64 > MAX_ENTRY_BYTES
            {
                tracing::warn!(path = %shown.display(), "ignoring an unreadable or oversized wasm cache entry");
                return None;
            }
            // SAFETY: the bytes were read from a descriptor that `fstat` shows
            // is a regular file owned by this user with mode 0600, opened
            // without following symlinks, relative to a 0700 directory owned
            // by this user that we hold open. That rules out other users, not
            // other code running as this user: anything that can write a
            // chosen file here as this uid can run native code through this
            // load. The trust boundary is the uid, so the cache is opt-in and
            // must stay off where untrusted code (for example a bundle allowed
            // a file-writing tool) runs as the same user. wasmtime also checks
            // the header and engine compatibility.
            match unsafe { Module::deserialize(engine, &data) } {
                Ok(m) => Some(m),
                Err(e) => {
                    tracing::warn!(path = %shown.display(), error = %e, "ignoring an unusable wasm cache entry");
                    None
                }
            }
        }

        /// Write `module` (compiled from `bytes`) to the cache. Failures are
        /// logged and otherwise ignored.
        pub(crate) fn put(&self, engine: &Engine, bytes: &[u8], module: &Module) {
            if let Err(e) = self.try_put(engine, bytes, module) {
                tracing::warn!(dir = %self.dir.display(), error = %e, "could not write the wasm cache");
            }
        }

        fn try_put(&self, engine: &Engine, bytes: &[u8], module: &Module) -> std::io::Result<()> {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let name = entry_name(engine, bytes);
            let data = module.serialize().map_err(std::io::Error::other)?;
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let tmp = format!(
                ".{name}.{}.{}.{nanos:x}.tmp",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            );
            let mut f = self.openat(
                &tmp,
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
                0o600,
            )?;
            let written = f.write_all(&data).and_then(|_| f.sync_all());
            drop(f);
            let renamed = written.and_then(|_| {
                let (a, b) = (cstr(tmp.as_bytes())?, cstr(name.as_bytes())?);
                // SAFETY: valid directory descriptor and NUL-terminated names.
                let r = unsafe { libc::renameat(self.fd.as_raw_fd(), a.as_ptr(), self.fd.as_raw_fd(), b.as_ptr()) };
                if r < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
            if renamed.is_err() {
                self.unlinkat(&tmp);
            }
            renamed
        }
    }
}

#[cfg(not(unix))]
mod imp {
    use super::*;

    #[derive(Debug, Clone)]
    pub(crate) struct DiskCache;

    impl DiskCache {
        pub(crate) fn open(dir: &Path) -> Result<Self, String> {
            Err(format!("{}: the compiled-module cache is Unix only", dir.display()))
        }
        pub(crate) fn get(&self, _: &Engine, _: &[u8]) -> Option<Module> {
            None
        }
        pub(crate) fn put(&self, _: &Engine, _: &[u8], _: &Module) {}
    }
}

pub(crate) use imp::DiskCache;

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn default_dir_order() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| OsString::from(v))
        };
        assert_eq!(
            default_dir_from(env(&[("NOETL_WASM_CACHE_DIR", "/c"), ("HOME", "/h")])),
            Some(PathBuf::from("/c"))
        );
        assert_eq!(
            default_dir_from(env(&[("NOETL_WASM_CACHE_DIR", "off"), ("HOME", "/h")])),
            None
        );
        assert_eq!(
            default_dir_from(env(&[("XDG_CACHE_HOME", "/x"), ("HOME", "/h")])),
            Some(PathBuf::from("/x/noetl/wasm"))
        );
        assert_eq!(
            default_dir_from(env(&[("HOME", "/h")])),
            Some(PathBuf::from("/h/.cache/noetl/wasm"))
        );
        assert_eq!(default_dir_from(env(&[])), None);
    }
}
