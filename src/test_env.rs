//! Test-only: set environment variables for one test, serialized with every
//! other test that touches the process environment or the secret scrubber's
//! process-wide registry, and restore the previous values on drop.

use std::ffi::OsString;

/// Holds the shared test lock while the variables are set.
pub(crate) struct EnvScope {
    saved: Vec<(String, Option<OsString>)>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl EnvScope {
    pub(crate) fn set(vars: &[(&str, &str)]) -> Self {
        let lock = noetl_executor::secret_scrubber::test_lock();
        let saved = vars
            .iter()
            .map(|(k, v)| {
                let old = std::env::var_os(k);
                std::env::set_var(k, v);
                (k.to_string(), old)
            })
            .collect();
        Self { saved, _lock: lock }
    }
}

impl Drop for EnvScope {
    fn drop(&mut self) {
        for (k, old) in self.saved.drain(..) {
            match old {
                Some(v) => std::env::set_var(&k, v),
                None => std::env::remove_var(&k),
            }
        }
    }
}
