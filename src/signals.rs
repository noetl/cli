//! Process shutdown signals shared by the long-running commands
//! (`noetl serve`, `noetl subscribe`).

/// Resolve on Ctrl-C (SIGINT) or SIGTERM (the K8s / Cloud Run termination
/// shape), so the same drain-on-shutdown contract holds locally and when
/// containerised.  Where SIGTERM cannot be installed, Ctrl-C alone is used.
pub async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Duration;

    /// SIGTERM resolves [`shutdown_signal`] (and, once its handler is
    /// installed, does not kill the process).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sigterm_resolves_the_shutdown_signal() {
        let waiting = tokio::spawn(shutdown_signal());
        // Let the task install its handler before the signal is raised.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!waiting.is_finished(), "resolved before any signal");
        nix::sys::signal::raise(nix::sys::signal::Signal::SIGTERM).expect("raise SIGTERM");
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("SIGTERM did not resolve shutdown_signal")
            .unwrap();
    }
}
