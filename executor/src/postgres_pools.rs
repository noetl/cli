//! Postgres connection pools shared across `kind: postgres` steps.
//!
//! One process-wide noetl-tools [`PostgresTool`] built with
//! [`PostgresTool::with_pool_cache`]; every postgres dispatch runs a clone of
//! it (clones share the cache), so the steps of a run, and the runs of a
//! long-lived process, reuse connection pools instead of opening one per step.
//!
//! # Keys
//!
//! noetl-tools keys each pool by a SHA-256 of the resolved connection
//! parameters, password and TLS options included, so two credentials never
//! share a pool.  This module never sees, keys by or logs a connection string
//! or password: it only counts and clears.
//!
//! # Bounds
//!
//! At most `NOETL_PG_POOL_MAX` pools (default [`DEFAULT_MAX_POOLS`]; least
//! recently used evicted first), each dropped once unused for
//! `NOETL_PG_POOL_IDLE_SECS` seconds (default [`DEFAULT_IDLE_SECS`]; `0` = no
//! idle expiry; at most [`MAX_IDLE_SECS`], one year, larger values are capped
//! with a warning).  Both are read once per process, at the start of the
//! first run (for `noetl serve` / `noetl subscribe`, when the command
//! starts); later changes to the environment have no effect.  An invalid
//! value falls back to the default with a warning on stderr.
//!
//! Idle expiry is lazy, not a timer: noetl-tools drops expired pools whenever
//! the cache is next used (a lookup by the next postgres step in this
//! process, or [`pool_count`]).  A long-lived command also runs
//! [`spawn_idle_sweeper`], which touches the cache every
//! `min(NOETL_PG_POOL_IDLE_SECS, 60)` seconds so idle pools are dropped even
//! when no postgres step runs.
//!
//! "Dropped" means removed from the cache: its idle connections close at
//! once, connections checked out by a running step close when returned.
//!
//! # Session state
//!
//! A connection taken from a reused pool may have served an earlier step.
//! From noetl-tools 6.2.1 on, the tool resets its session on recycle, so
//! settings (the `search_path` set from `schema:`), temporary tables and
//! open transactions do not carry over.
//!
//! # Lifetime
//!
//! Every run holds a [`RunGuard`] ([`begin_run`]).  When the last guard in
//! the process drops (also on an error or a panic unwinding through the run)
//! every pool is dropped: a `noetl run` keeps its pools for exactly as long
//! as it runs.  A long-lived command (`noetl serve`, `noetl subscribe`) holds
//! a guard of its own for its lifetime, so its pools survive from run to run,
//! bounded only by the size limit and the idle TTL.
//!
//! # Runtimes
//!
//! A pool's connections are driven by tasks on the tokio runtime that opened
//! them, so a pool must not outlive that runtime or be used from another.
//! [`PgPools::begin_run`] records the current runtime (if any) when an active
//! period starts; a guard begun on a different runtime while guards are
//! active first drops every pool (dropped, not closed: a step still holding
//! a connection keeps it until it returns it) and records the new runtime.
//!
//! Overlapping runs on different tokio runtimes in one process are
//! **unsupported** for embedders.  The switch above only keeps a pool from
//! being used across runtimes; it does not make overlapping runs work well:
//! each switch empties the cache (so the runs keep reopening pools), and a
//! step of the earlier runtime may still be holding a connection whose pool
//! was dropped under it.  Run one runtime's runs at a time (the `noetl`
//! commands always do).

use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use noetl_tools::tools::PostgresTool;

/// Default `NOETL_PG_POOL_MAX`.
pub const DEFAULT_MAX_POOLS: usize = 16;
/// Default `NOETL_PG_POOL_IDLE_SECS`.
pub const DEFAULT_IDLE_SECS: u64 = 300;
/// Largest `NOETL_PG_POOL_IDLE_SECS` (one year); larger values are capped.
pub const MAX_IDLE_SECS: u64 = 31_536_000;

/// A pool cache plus the count of runs using it.
pub struct PgPools {
    tool: PostgresTool,
    idle_ttl: Option<Duration>,
    state: Mutex<RunState>,
}

/// The runs holding a guard, and the runtime of the current active period.
#[derive(Default)]
struct RunState {
    active_runs: usize,
    runtime: Option<tokio::runtime::Id>,
}

/// The id of the tokio runtime this thread is in, if any.
fn current_runtime() -> Option<tokio::runtime::Id> {
    tokio::runtime::Handle::try_current().ok().map(|h| h.id())
}

impl PgPools {
    /// A cache holding at most `max_pools` pools, dropping pools idle for
    /// longer than `idle_ttl` (`None`: never).
    pub fn new(max_pools: usize, idle_ttl: Option<Duration>) -> Self {
        PgPools {
            tool: PostgresTool::with_pool_cache(max_pools, idle_ttl),
            idle_ttl,
            state: Mutex::new(RunState::default()),
        }
    }

    /// A clone of the tool; clones share this cache.
    pub fn tool(&self) -> PostgresTool {
        self.tool.clone()
    }

    /// The idle TTL this cache was built with (`None`: no idle expiry).
    pub fn idle_ttl(&self) -> Option<Duration> {
        self.idle_ttl
    }

    /// Number of cached pools (noetl-tools drops expired ones first).
    pub fn pool_count(&self) -> usize {
        self.tool.pool_count()
    }

    /// Drop every pool (idle connections close; checked-out ones close when
    /// returned).
    pub fn clear(&self) {
        self.tool.clear_pools();
    }

    /// Start a run (see the module docs): the pools are cleared when the
    /// last guard of this cache drops, and when this guard is begun on
    /// another tokio runtime than the active period's.
    pub fn begin_run(&self) -> RunGuard<'_> {
        let current = current_runtime();
        let mut st = self.state();
        if st.active_runs > 0 && st.runtime != current {
            // Pools opened on another runtime must not be used from this one.
            self.clear();
        }
        st.runtime = current;
        st.active_runs += 1;
        RunGuard { pools: self }
    }

    /// Runs currently holding a guard.
    pub fn active_runs(&self) -> usize {
        self.state().active_runs
    }

    fn state(&self) -> MutexGuard<'_, RunState> {
        // Nothing panics while holding the lock; a poisoned state is still valid.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A run's hold on a [`PgPools`]; see [`PgPools::begin_run`].
#[must_use = "the pools are cleared when the last run guard drops"]
pub struct RunGuard<'a> {
    pools: &'a PgPools,
}

impl std::fmt::Debug for RunGuard<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("postgres_pools::RunGuard")
    }
}

impl Drop for RunGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.pools.state();
        st.active_runs = st.active_runs.saturating_sub(1);
        // Cleared under the lock, so a run starting now cannot pick up a pool
        // that is being dropped.
        if st.active_runs == 0 {
            st.runtime = None;
            self.pools.clear();
        }
    }
}

/// `(max_pools, idle_ttl)` from `NOETL_PG_POOL_MAX` / `NOETL_PG_POOL_IDLE_SECS`
/// read through `env`, plus a warning for each value that was invalid and
/// replaced by its default.  `NOETL_PG_POOL_MAX` must be a whole number >= 1;
/// `NOETL_PG_POOL_IDLE_SECS` a whole number of seconds, `0` meaning no idle
/// expiry, capped at [`MAX_IDLE_SECS`] (with a warning).  Blank counts as
/// unset.
pub fn settings_from(env: &dyn Fn(&str) -> Option<String>) -> (usize, Option<Duration>, Vec<String>) {
    let mut warnings = Vec::new();
    let get = |k: &str| env(k).filter(|v| !v.trim().is_empty());
    let max = match get("NOETL_PG_POOL_MAX") {
        None => DEFAULT_MAX_POOLS,
        Some(v) => match v.trim().parse::<usize>() {
            Ok(n) if n >= 1 => n,
            _ => {
                warnings.push(format!(
                    "NOETL_PG_POOL_MAX must be a whole number >= 1; using the default {DEFAULT_MAX_POOLS}"
                ));
                DEFAULT_MAX_POOLS
            }
        },
    };
    let idle = match get("NOETL_PG_POOL_IDLE_SECS") {
        None => DEFAULT_IDLE_SECS,
        Some(v) => match v.trim().parse::<u64>() {
            Ok(n) if n > MAX_IDLE_SECS => {
                warnings.push(format!(
                    "NOETL_PG_POOL_IDLE_SECS must be at most {MAX_IDLE_SECS} seconds (1 year); using \
                     {MAX_IDLE_SECS}"
                ));
                MAX_IDLE_SECS
            }
            Ok(n) => n,
            Err(_) => {
                warnings.push(format!(
                    "NOETL_PG_POOL_IDLE_SECS must be a whole number of seconds (0 = no idle expiry); using the \
                     default {DEFAULT_IDLE_SECS}"
                ));
                DEFAULT_IDLE_SECS
            }
        },
    };
    let ttl = (idle > 0).then(|| Duration::from_secs(idle));
    (max, ttl, warnings)
}

/// The process-wide pools, built on first use from the environment.
pub fn shared() -> &'static PgPools {
    static SHARED: OnceLock<PgPools> = OnceLock::new();
    SHARED.get_or_init(|| {
        let (max, ttl, warnings) = settings_from(&|k| std::env::var(k).ok());
        for w in warnings {
            eprintln!("warning: {w}");
        }
        PgPools::new(max, ttl)
    })
}

/// [`PgPools::begin_run`] on the process-wide pools.
pub fn begin_run() -> RunGuard<'static> {
    shared().begin_run()
}

/// [`PgPools::pool_count`] of the process-wide pools.
pub fn pool_count() -> usize {
    shared().pool_count()
}

/// Longest interval between two background sweeps.
const MAX_SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// Stops the background sweep when dropped; see [`spawn_idle_sweeper`].
#[must_use = "the sweep stops when the guard drops"]
#[derive(Debug)]
pub struct SweeperGuard(Option<tokio::task::JoinHandle<()>>);

impl Drop for SweeperGuard {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}

/// For long-lived commands (`noetl serve`, `noetl subscribe`): a background
/// task on the current tokio runtime that touches the process-wide cache
/// every `min(idle TTL, 60 s)`, so pools idle past `NOETL_PG_POOL_IDLE_SECS`
/// are dropped even when no postgres step runs (expiry is otherwise lazy).
/// Does nothing when idle expiry is off or outside a runtime.  The task stops
/// when the returned guard drops.
pub fn spawn_idle_sweeper() -> SweeperGuard {
    let Some(ttl) = shared().idle_ttl() else {
        return SweeperGuard(None);
    };
    let Ok(rt) = tokio::runtime::Handle::try_current() else {
        return SweeperGuard(None);
    };
    let every = ttl.min(MAX_SWEEP_INTERVAL);
    SweeperGuard(Some(rt.spawn(async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await; // the first tick completes at once
        loop {
            tick.tick().await;
            // noetl-tools drops expired pools before counting.
            let _ = pool_count();
        }
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn settings_default_and_parse() {
        let none = |_: &str| None;
        let (max, ttl, w) = settings_from(&none);
        assert_eq!(
            (max, ttl),
            (DEFAULT_MAX_POOLS, Some(Duration::from_secs(DEFAULT_IDLE_SECS)))
        );
        assert!(w.is_empty());

        let env: HashMap<&str, &str> = [("NOETL_PG_POOL_MAX", " 4 "), ("NOETL_PG_POOL_IDLE_SECS", "0")]
            .into_iter()
            .collect();
        let (max, ttl, w) = settings_from(&|k| env.get(k).map(|v| v.to_string()));
        assert_eq!((max, ttl), (4, None));
        assert!(w.is_empty());

        for (k, v) in [
            ("NOETL_PG_POOL_MAX", "0"),
            ("NOETL_PG_POOL_MAX", "many"),
            ("NOETL_PG_POOL_IDLE_SECS", "-1"),
            ("NOETL_PG_POOL_IDLE_SECS", "5m"),
        ] {
            let (max, ttl, w) = settings_from(&|key| (key == k).then(|| v.to_string()));
            assert_eq!(
                (max, ttl),
                (DEFAULT_MAX_POOLS, Some(Duration::from_secs(DEFAULT_IDLE_SECS)))
            );
            assert_eq!(w.len(), 1, "{k}={v}");
            assert!(w[0].starts_with(k), "{w:?}");
        }
        let blank = |_: &str| Some("  ".to_string());
        assert_eq!(settings_from(&blank).2.len(), 0);

        // The idle TTL is capped at one year.
        let at_cap = MAX_IDLE_SECS.to_string();
        let (_, ttl, w) = settings_from(&|k| (k == "NOETL_PG_POOL_IDLE_SECS").then(|| at_cap.clone()));
        assert_eq!(ttl, Some(Duration::from_secs(MAX_IDLE_SECS)));
        assert!(w.is_empty(), "{w:?}");
        for v in [(MAX_IDLE_SECS + 1).to_string(), u64::MAX.to_string()] {
            let (max, ttl, w) = settings_from(&|k| (k == "NOETL_PG_POOL_IDLE_SECS").then(|| v.clone()));
            assert_eq!(
                (max, ttl),
                (DEFAULT_MAX_POOLS, Some(Duration::from_secs(MAX_IDLE_SECS)))
            );
            assert_eq!(w.len(), 1, "{v}");
            assert!(w[0].starts_with("NOETL_PG_POOL_IDLE_SECS"), "{w:?}");
        }
    }

    #[test]
    fn the_last_run_guard_clears_the_pools() {
        let pools = PgPools::new(4, None);
        let outer = pools.begin_run();
        let inner = pools.begin_run();
        assert_eq!(pools.active_runs(), 2);
        drop(inner);
        assert_eq!(pools.active_runs(), 1);
        drop(outer);
        assert_eq!(pools.active_runs(), 0);
        assert_eq!(pools.pool_count(), 0);
    }

    /// The runtime bookkeeping only.  That the switch also drops the cached
    /// pools is checked in `tools_bridge`
    /// (`a_guard_from_another_runtime_drops_the_cached_pools`), whose test
    /// helpers can put a pool in the cache without a server.  The background
    /// sweeper has no unit test: noetl-tools drops expired pools inside
    /// `pool_count` itself, so a test could not tell a sweep from the lazy
    /// expiry of its own check.
    #[test]
    fn a_guard_from_another_runtime_starts_a_new_period() {
        let pools = PgPools::new(4, None);
        let rt_a = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let rt_b = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let outer = rt_a.block_on(async { pools.begin_run() });
        assert_eq!(pools.state().runtime, Some(rt_a.handle().id()));
        let inner = rt_a.block_on(async { pools.begin_run() });
        assert_eq!(pools.state().runtime, Some(rt_a.handle().id()));
        let other = rt_b.block_on(async { pools.begin_run() });
        assert_eq!(pools.state().runtime, Some(rt_b.handle().id()));
        assert_eq!(pools.active_runs(), 3);
        drop((outer, inner, other));
        assert_eq!(pools.active_runs(), 0);
        assert_eq!(pools.state().runtime, None);
    }

    #[test]
    fn a_panicking_run_still_releases_its_guard() {
        let pools = PgPools::new(4, None);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _run = pools.begin_run();
            panic!("step blew up");
        }));
        assert!(r.is_err());
        assert_eq!(pools.active_runs(), 0);
    }
}
