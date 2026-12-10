//! Host observability hooks. The worker installs one that records its
//! Prometheus metrics and scrubs error text for logs. Without one, the host
//! records nothing and logs errors as they are.

use std::sync::OnceLock;

/// Callbacks the host makes while loading and invoking modules. Every method
/// has a no-op default.
pub trait HostObserver: Send + Sync {
    /// A load phase finished: `"compile"` or `"fetch"`, in seconds.
    fn plugin_load(&self, _phase: &str, _secs: f64) {}
    /// A guardrail stopped a module: `"fuel"`, `"timeout"` or `"memory"`.
    fn limit_trip(&self, _limit: &str) {}
    /// Redact an error message before it is logged.
    fn scrub(&self, msg: &str) -> String {
        msg.to_string()
    }
}

struct Noop;
impl HostObserver for Noop {}

static OBSERVER: OnceLock<Box<dyn HostObserver>> = OnceLock::new();

/// Install the process-wide observer. Only the first call takes effect, and
/// it returns `false` if one was already installed.
pub fn set_observer(o: Box<dyn HostObserver>) -> bool {
    OBSERVER.set(o).is_ok()
}

pub(crate) fn observer() -> &'static dyn HostObserver {
    OBSERVER.get().map(|b| b.as_ref()).unwrap_or(&Noop)
}
