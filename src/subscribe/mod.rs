//! `noetl subscribe` — run a `kind: Subscription` listener standalone in local
//! mode (RFC #90 Phase 6, §5.3).
//!
//! No Kubernetes, no NATS-dispatch server is required for the listening
//! itself: this reuses the **same** `SourceClient` poll + header-directive
//! engine + store-and-forward spool engine the in-cluster worker runtime uses
//! (`noetl_tools::tools::source` + `noetl_tools::spool`), and emits the **same**
//! `ExecutorEvent` envelope — to a local `FileEventSink` (JSONL) — so a local
//! run produces a replayable event-sourced log identical in shape to the
//! in-cluster / Cloud Run trail.  Per RFC §5.3 a received message either runs
//! the target playbook **in-process** (the pure-local default, via
//! `PlaybookRunner`) or POSTs `/api/execute` when `--dispatch server` is set.
//!
//! Secret values ([`noetl_executor::secret_scrubber`]): each dispatched
//! message runs in its own scrubbing scope, and its error is scrubbed inside
//! that scope before any event, dead letter or log line is built from it.
//! The `--credential` file's content is registered for the command's lifetime
//! (source build / poll errors, every log line and the JSONL trail are
//! scrubbed with it).  NOT scrubbed, by design: the inbound messages
//! themselves — the spool keeps them raw because replay needs the original
//! message.  Do not put secrets in messages; name a credential alias in the
//! playbook instead.

mod dispatch;
mod runtime;
mod sink;
mod spec;
mod spool;

#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use noetl_events::EventSink;

use dispatch::{Dispatcher, LocalDispatcher, ServerDispatcher};
use runtime::{LocalRuntime, StopWhen};
use sink::{FileEventSink, LocalIdGen};
use spec::parse_spec;

/// Parsed `noetl subscribe` invocation (built from the clap subcommand).
#[derive(Debug, Clone)]
pub struct SubscribeArgs {
    /// Path to a `kind: Subscription` YAML spec.
    pub reference: String,
    /// Dispatch model: `local` (in-process) or `server` (`POST /api/execute`).
    pub dispatch: String,
    /// Server URL for `--dispatch server` (defaults to the resolved base URL).
    pub server_url: Option<String>,
    /// JSONL event-sink path (defaults to `./<name>-events.jsonl`).
    pub events: Option<PathBuf>,
    /// Override the spool dir (`local_disk` backend path).
    pub spool_dir: Option<String>,
    /// Base dir for resolving relative `dispatch.playbook` refs (defaults to
    /// the spec's directory).
    pub playbook_dir: Option<PathBuf>,
    /// Local credential JSON file injected for the source's `auth:` alias.
    pub credential: Option<PathBuf>,
    /// Stop after N handled messages (`0` = run continuously).
    pub max_messages: u64,
    /// Drain the source once then exit.
    pub once: bool,
    /// Verbose dispatch output.
    pub verbose: bool,
    /// Serve exposed playbooks (MCP + agents) alongside the subscription.
    pub serve: Option<crate::serve::ServeConfig>,
}

/// Entry point dispatched from `main`.
pub async fn run(args: SubscribeArgs) -> Result<()> {
    // Postgres pools outlive each dispatched run while the listener is up
    // (bounded by NOETL_PG_POOL_MAX / NOETL_PG_POOL_IDLE_SECS), as in
    // `noetl serve` (idle ones swept about once a minute); dropped when it
    // stops.
    let _pg_pools = noetl_executor::postgres_pools::begin_run();
    let _pg_sweeper = noetl_executor::postgres_pools::spawn_idle_sweeper();
    // A long-lived listener needs its diagnostics visible: install a tracing
    // subscriber (stderr) honoring `RUST_LOG` (default `info`).  A no-op if
    // the process already installed one.  Every line goes through the secret
    // value scrubber.
    crate::scrub_log::init_stderr();
    noetl_executor::secret_scrubber::install_panic_hook();

    // The signal stops the subscription and the served routes together, so the
    // two drains overlap instead of adding up.  Handlers go in before any setup.
    let signalled = crate::signals::shutdown_signal();

    // 1. Load + parse the subscription spec.
    let spec_path = PathBuf::from(&args.reference);
    let yaml_str = std::fs::read_to_string(&spec_path)
        .with_context(|| format!("read subscription spec {}", spec_path.display()))?;
    let yaml: serde_yaml::Value =
        serde_yaml::from_str(&yaml_str).with_context(|| format!("parse subscription YAML {}", spec_path.display()))?;

    let sub_name = yaml
        .get("metadata")
        .and_then(|m| m.get("name"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| {
            spec_path
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "subscription".to_string())
        });

    let parsed = parse_spec(&yaml, &sub_name, args.spool_dir.as_deref())?;

    // 2. Build the local FileEventSink (the replayable trail).
    let events_path = args
        .events
        .clone()
        .unwrap_or_else(|| PathBuf::from(format!("{}-events.jsonl", slug(&sub_name))));
    let sink: Arc<dyn EventSink> = Arc::new(FileEventSink::create(&events_path, true).context("create event sink")?);

    // 3. Build the dispatcher per the RFC §5.3 local dispatch model.
    let ids = Arc::new(LocalIdGen::new());
    let dispatcher: Arc<dyn Dispatcher> = match args.dispatch.as_str() {
        "server" => {
            let url = args
                .server_url
                .clone()
                .context("--dispatch server requires --server-url")?;
            Arc::new(ServerDispatcher::new(url))
        }
        "local" => {
            let playbook_dir = args.playbook_dir.clone().unwrap_or_else(|| {
                spec_path
                    .parent()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("."))
            });
            Arc::new(LocalDispatcher::new(playbook_dir, args.verbose, ids.clone()))
        }
        other => anyhow::bail!("unknown --dispatch '{other}' (use 'local' or 'server')"),
    };

    // 4. Resolve a local credential for the source's auth alias (no server
    // call).  `LocalRuntime::new` registers its content with the secret value
    // scrubber for the command's lifetime (a pinned guard).
    let credential = match (&parsed.auth_alias, &args.credential) {
        (Some(alias), Some(file)) => {
            let json =
                std::fs::read_to_string(file).with_context(|| format!("read credential file {}", file.display()))?;
            Some((alias.clone(), json))
        }
        _ => None,
    };

    // 5. Stop condition.
    let stop = if args.once {
        StopWhen::OneDrain
    } else if args.max_messages > 0 {
        StopWhen::Handled(args.max_messages)
    } else {
        StopWhen::Never
    };

    eprintln!(
        "🔔 noetl subscribe — {} (source: {})",
        sub_name, parsed.source_cfg.source
    );
    eprintln!("   dispatch : {}", dispatcher.label());
    eprintln!("   events   : {}", events_path.display());
    if parsed.spool.buffers() {
        eprintln!(
            "   spool    : local_disk {} (mode: {})",
            parsed.spool.path.as_deref().unwrap_or("?"),
            parsed.spool.mode.as_str()
        );
    }

    // 6. Run with a Ctrl-C / SIGTERM shutdown.  With `--serve`, the MCP /
    // agent listener runs for the daemon's lifetime and stops with it.
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let stop_tx = Arc::new(stop_tx);
    // With `--serve`, the subscription starts only once the server is bound
    // and its startup checks (`--serve-strict`) passed. A server that stops
    // on its own later (an error, a panic) stops the subscription too.
    let server_done = Arc::new(tokio::sync::Notify::new());
    let mut signalled = Box::pin(signalled);
    let server = match args.serve.clone() {
        None => None,
        Some(cfg) => {
            let mut rx = stop_rx.clone();
            let done = NotifyOnDrop(server_done.clone());
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let h = tokio::spawn(async move {
                let _done = done;
                let r = crate::serve::serve_ready(
                    cfg,
                    async move {
                        let _ = rx.changed().await;
                    },
                    Some(ready_tx),
                )
                .await;
                if let Err(e) = &r {
                    // Logged now (scrubbed), not only when the daemon exits.
                    tracing::error!(error = %format!("{e:#}"), "serve stopped with an error; stopping the subscription");
                }
                r
            });
            tokio::select! {
                ready = ready_rx => {
                    if ready.is_err() {
                        return join_server(h)
                            .await
                            .and_then(|()| Err(anyhow::anyhow!("serve stopped before it was ready")));
                    }
                }
                _ = &mut signalled => {
                    let _ = stop_tx.send(true);
                    return join_server(h).await;
                }
            }
            Some(h)
        }
    };
    let rt = LocalRuntime::new(parsed, sink, dispatcher, ids, credential, stop);
    let summary = rt
        .run({
            let stop_tx = stop_tx.clone();
            let served = server.is_some();
            async move {
                tokio::select! {
                    _ = signalled => {}
                    _ = server_done.notified(), if served => {}
                }
                let _ = stop_tx.send(true);
            }
        })
        .await;
    let _ = stop_tx.send(true);
    let served = match server {
        None => Ok(()),
        Some(h) => join_server(h).await,
    };
    let summary = summary?;

    eprintln!(
        "✓ subscription stopped — received={} dispatched={} spooled={} replayed={} failed={} pending_spooled={}",
        summary.received,
        summary.dispatched,
        summary.spooled,
        summary.replayed,
        summary.failed,
        summary.pending_spooled,
    );
    eprintln!("  event-sourced trail: {}", events_path.display());
    served
}

/// Wakes the subscription when the server task ends, also by a panic.
struct NotifyOnDrop(Arc<tokio::sync::Notify>);

impl Drop for NotifyOnDrop {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

async fn join_server(h: tokio::task::JoinHandle<Result<()>>) -> Result<()> {
    match h.await {
        Ok(r) => r.context("serve stopped with an error"),
        Err(e) => Err(anyhow::anyhow!("serve task failed: {e}")),
    }
}

fn slug(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_alphanumeric() || c == '-' { c } else { '_' })
        .collect()
}
