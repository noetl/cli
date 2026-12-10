//! Process shutdown signals shared by the long-running commands
//! (`noetl serve`, `noetl subscribe`).

use std::future::Future;

/// A future that resolves on Ctrl-C (SIGINT) or SIGTERM (the K8s / Cloud Run
/// termination shape), so the same drain-on-shutdown contract holds locally
/// and when containerised.
///
/// The handlers are installed **when this function is called**, not when the
/// future is first polled: call it before startup work (binding, resuming a
/// task store) and a signal that arrives meanwhile is kept for the future
/// instead of killing the process.  Must be called inside a Tokio runtime.
/// Where a handler cannot be installed, that signal keeps its default action.
pub fn shutdown_signal() -> impl Future<Output = ()> + Send + 'static {
    #[cfg(unix)]
    let (mut int, mut term) = {
        use tokio::signal::unix::{signal, SignalKind};
        (
            signal(SignalKind::interrupt()).ok(),
            signal(SignalKind::terminate()).ok(),
        )
    };
    async move {
        #[cfg(unix)]
        {
            async fn next(s: &mut Option<tokio::signal::unix::Signal>) {
                match s {
                    Some(s) => {
                        s.recv().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            }
            if int.is_none() && term.is_none() {
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
            tokio::select! {
                _ = next(&mut int) => {}
                _ = next(&mut term) => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

// SIGTERM handling is tested end to end in `tests/serve_shutdown.rs`, against the
// real binary: a unit test would raise the signal in the shared test process.
