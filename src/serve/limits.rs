//! Per-route rate and concurrency limits for webhook routes
//! (`expose.webhook.rate_limit`). The buckets live in memory, per instance.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use axum::http::HeaderMap;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Highest `per_minute` / `per_caller_per_minute`.
pub const MAX_PER_MINUTE: u64 = 600_000;
/// Highest `burst` / `per_caller_burst`.
pub const MAX_BURST: u64 = 100_000;
/// Highest `max_concurrent` of one route.
pub const MAX_ROUTE_CONCURRENCY: usize = 1024;
/// Callers tracked per route; past it, callers whose bucket is full again
/// are forgotten first (then all of them).
pub const MAX_TRACKED_CALLERS: usize = 10_000;
/// Highest `--trust-proxy`.
pub const MAX_TRUSTED_PROXIES: u64 = 10;
/// Route limit states kept (one per route and `rate_limit` seen); past it,
/// the ones with no run going are dropped.
const MAX_ROUTE_STATES: usize = 4096;

/// `expose.webhook.rate_limit`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct RateLimit {
    /// Route-wide requests per minute (checked after auth).
    pub per_minute: Option<u64>,
    pub burst: u64,
    /// Requests per minute of one caller address (checked before auth and
    /// before the body is read).
    pub per_caller_per_minute: Option<u64>,
    pub per_caller_burst: u64,
    /// Runs of this route at once (within `--max-concurrent`).
    pub max_concurrent: Option<usize>,
}

/// A token bucket over a millisecond clock the caller passes in.
#[derive(Debug, Clone)]
pub struct Bucket {
    tokens: f64,
    last_ms: u64,
}

impl Bucket {
    pub fn full(burst: u64, now_ms: u64) -> Self {
        Bucket {
            tokens: burst as f64,
            last_ms: now_ms,
        }
    }

    fn refill(&mut self, per_minute: u64, burst: u64, now_ms: u64) {
        let elapsed = now_ms.saturating_sub(self.last_ms) as f64;
        self.tokens = (self.tokens + elapsed * per_minute as f64 / 60_000.0).min(burst as f64);
        self.last_ms = self.last_ms.max(now_ms);
    }

    /// Take one token, or `Err(seconds until one is there)` (at least 1).
    pub fn take(&mut self, per_minute: u64, burst: u64, now_ms: u64) -> Result<(), u64> {
        self.refill(per_minute, burst, now_ms);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            return Ok(());
        }
        let wait_ms = (1.0 - self.tokens) * 60_000.0 / per_minute.max(1) as f64;
        Err(((wait_ms / 1000.0).ceil() as u64).max(1))
    }

    fn is_full(&mut self, per_minute: u64, burst: u64, now_ms: u64) -> bool {
        self.refill(per_minute, burst, now_ms);
        self.tokens >= burst as f64
    }
}

struct RouteLimits {
    bucket: Bucket,
    callers: HashMap<Option<IpAddr>, Bucket>,
    slots: Option<Arc<Semaphore>>,
    slots_max: usize,
}

impl RouteLimits {
    fn new(cfg: &RateLimit, now_ms: u64) -> Self {
        RouteLimits {
            bucket: Bucket::full(cfg.burst, now_ms),
            callers: HashMap::new(),
            slots: cfg.max_concurrent.map(|n| Arc::new(Semaphore::new(n))),
            slots_max: cfg.max_concurrent.unwrap_or(0),
        }
    }
}

/// Why a request was limited.
#[derive(Debug, PartialEq, Eq)]
pub enum Limited {
    /// A bucket is empty: retry after this many seconds.
    Rate(u64),
    /// The route's `max_concurrent` runs are going.
    Busy,
}

/// The limit state of every route, keyed by route and `rate_limit`: a
/// route whose `rate_limit` changed (a rescan) starts over with full
/// buckets and an empty `max_concurrent`, while requests still holding the
/// older catalog keep using the older state (no flapping between the two).
pub struct Limits {
    epoch: Instant,
    routes: Mutex<HashMap<(String, RateLimit), RouteLimits>>,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            epoch: Instant::now(),
            routes: Mutex::new(HashMap::new()),
        }
    }
}

impl Limits {
    pub fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    fn with<T>(&self, route: &str, cfg: &RateLimit, now_ms: u64, f: impl FnOnce(&mut RouteLimits) -> T) -> T {
        let mut routes = self.routes.lock().unwrap();
        let key = (route.to_string(), cfg.clone());
        if !routes.contains_key(&key) && routes.len() >= MAX_ROUTE_STATES {
            routes.retain(|_, r| r.slots.as_ref().is_some_and(|s| s.available_permits() < r.slots_max));
        }
        let r = routes.entry(key).or_insert_with(|| RouteLimits::new(cfg, now_ms));
        f(r)
    }

    /// The per-caller bucket of `caller` (when the route sets one).
    pub fn check_caller(
        &self,
        route: &str,
        cfg: &RateLimit,
        caller: Option<IpAddr>,
        now_ms: u64,
    ) -> Result<(), Limited> {
        let Some(per_minute) = cfg.per_caller_per_minute else {
            return Ok(());
        };
        let burst = cfg.per_caller_burst;
        self.with(route, cfg, now_ms, |r| {
            if !r.callers.contains_key(&caller) && r.callers.len() >= MAX_TRACKED_CALLERS {
                r.callers.retain(|_, b| !b.is_full(per_minute, burst, now_ms));
                if r.callers.len() >= MAX_TRACKED_CALLERS {
                    tracing::warn!(route = ?route, "too many webhook callers tracked; forgetting them all");
                    r.callers.clear();
                }
            }
            r.callers
                .entry(caller)
                .or_insert_with(|| Bucket::full(burst, now_ms))
                .take(per_minute, burst, now_ms)
                .map_err(Limited::Rate)
        })
    }

    /// The route-wide bucket (when the route sets one).
    pub fn check_route(&self, route: &str, cfg: &RateLimit, now_ms: u64) -> Result<(), Limited> {
        let Some(per_minute) = cfg.per_minute else {
            return Ok(());
        };
        self.with(route, cfg, now_ms, |r| {
            r.bucket.take(per_minute, cfg.burst, now_ms).map_err(Limited::Rate)
        })
    }

    /// One of the route's `max_concurrent` run slots, held until the run
    /// really ends (`Ok(None)`: the route sets no limit).
    pub fn route_slot(&self, route: &str, cfg: &RateLimit) -> Result<Option<OwnedSemaphorePermit>, Limited> {
        let now_ms = self.now_ms();
        // Taken under the lock (it never waits), so a state dropped at the
        // cap cannot hand out a second semaphore for the same route.
        self.with(route, cfg, now_ms, |r| match &r.slots {
            None => Ok(None),
            Some(s) => s.clone().try_acquire_owned().map(Some).map_err(|_| Limited::Busy),
        })
    }
}

/// The caller's address: the socket peer, or with `--trust-proxy N` the
/// `N`th `X-Forwarded-For` entry from the right (what the `N` proxies in
/// front saw), falling back to the peer when there are fewer entries.
/// IPv6 addresses count per `/64`.
pub fn caller_ip(peer: Option<IpAddr>, headers: &HeaderMap, trusted_proxies: usize) -> Option<IpAddr> {
    let ip = if trusted_proxies == 0 {
        peer
    } else {
        // Read from the right: entries a client wrote itself are further left.
        let values: Vec<&str> = headers
            .get_all("x-forwarded-for")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        values
            .iter()
            .rev()
            .flat_map(|v| v.rsplit(','))
            .nth(trusted_proxies - 1)
            .and_then(|h| parse_hop(h.trim()))
            .or(peer)
    };
    ip.map(|ip| match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => {
                let s = v6.segments();
                IpAddr::V6(std::net::Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
            }
        },
        v4 => v4,
    })
}

/// One `X-Forwarded-For` entry: an address, maybe with a port.
fn parse_hop(h: &str) -> Option<IpAddr> {
    h.parse::<IpAddr>()
        .ok()
        .or_else(|| h.parse::<std::net::SocketAddr>().ok().map(|s| s.ip()))
}
