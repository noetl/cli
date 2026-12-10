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
//! idle expiry).  Both are read once, when the first postgres step runs; an
//! invalid value falls back to the default with a warning on stderr.
//! Expiry is checked whenever a pool is looked up.
//!
//! # Lifetime
//!
//! Every run holds a [`RunGuard`] ([`begin_run`]).  When the last guard in
//! the process drops (also on an error or a panic unwinding through the run)
//! every pool is closed: a `noetl run` keeps its pools for exactly as long as
//! it runs.  A long-lived command (`noetl serve`, `noetl subscribe`) holds a
//! guard of its own for its lifetime, so its pools survive from run to run,
//! bounded only by the size limit and the idle TTL.

use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use noetl_tools::tools::PostgresTool;

/// Default `NOETL_PG_POOL_MAX`.
pub const DEFAULT_MAX_POOLS: usize = 16;
/// Default `NOETL_PG_POOL_IDLE_SECS`.
pub const DEFAULT_IDLE_SECS: u64 = 300;

/// A pool cache plus the count of runs using it.
pub struct PgPools {
    tool: PostgresTool,
    active_runs: Mutex<usize>,
}

impl PgPools {
    /// A cache holding at most `max_pools` pools, dropping pools idle for
    /// longer than `idle_ttl` (`None`: never).
    pub fn new(max_pools: usize, idle_ttl: Option<Duration>) -> Self {
        PgPools {
            tool: PostgresTool::with_pool_cache(max_pools, idle_ttl),
            active_runs: Mutex::new(0),
        }
    }

    /// A clone of the tool; clones share this cache.
    pub fn tool(&self) -> PostgresTool {
        self.tool.clone()
    }

    /// Number of cached pools.
    pub fn pool_count(&self) -> usize {
        self.tool.pool_count()
    }

    /// Close and forget every pool.
    pub fn clear(&self) {
        self.tool.clear_pools();
    }

    /// Start a run (see the module docs): the pools are cleared when the
    /// last guard of this cache drops.
    pub fn begin_run(&self) -> RunGuard<'_> {
        *self.runs() += 1;
        RunGuard { pools: self }
    }

    /// Runs currently holding a guard.
    pub fn active_runs(&self) -> usize {
        *self.runs()
    }

    fn runs(&self) -> std::sync::MutexGuard<'_, usize> {
        // Nothing panics while holding the lock; a poisoned count is still valid.
        self.active_runs.lock().unwrap_or_else(|e| e.into_inner())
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
        let mut runs = self.pools.runs();
        *runs = runs.saturating_sub(1);
        // Cleared under the lock, so a run starting now cannot pick up a pool
        // that is being closed.
        if *runs == 0 {
            self.pools.clear();
        }
    }
}

/// `(max_pools, idle_ttl)` from `NOETL_PG_POOL_MAX` / `NOETL_PG_POOL_IDLE_SECS`
/// read through `env`, plus a warning for each value that was invalid and
/// replaced by its default.  `NOETL_PG_POOL_MAX` must be a whole number >= 1;
/// `NOETL_PG_POOL_IDLE_SECS` a whole number of seconds, `0` meaning no idle
/// expiry.  Blank counts as unset.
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
