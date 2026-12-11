//! Where a local run spends its time (`noetl run --profile`).
//!
//! Off by default and then free: every [`span`] is one relaxed atomic load.
//! When [`enable`]d, a span records the **exclusive** time of its phase on
//! the current thread: time spent in a nested span is charged to the nested
//! phase, not to its parent, so the phases add up to no more than the run.
//! Whatever no span covers (routing, context bookkeeping, output) is the
//! remainder, "runner other", in [`Report`].
//!
//! The counters are process-wide.  They suit one run at a time, which is
//! what `noetl run` does; `noetl serve` and `noetl subscribe` never enable
//! profiling.
//!
//! A span must be dropped on the thread that created it, innermost first
//! (a plain guard in a scope does that).  A span directly nested in a span of
//! the same phase adds its time but not a second call.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// A profiled phase of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Reading the playbook file.
    Read,
    /// Parse, validation and the local preflight.
    Preflight,
    /// Template rendering (the CLI's renderer).
    Render,
    /// `when:` guards and conditions.
    Conditions,
    /// Tool calls: noetl-tools dispatch (network, database, processes, the
    /// tool's own work and any `retry:` backoff), agent turns, GCS sinks and
    /// auth token requests.  File and DuckDB sinks, credential store and
    /// Secret Manager lookups are in "runner other".
    ToolIo,
}

impl Phase {
    /// Every phase, in report order.
    pub const ALL: [Phase; 5] = [
        Phase::Read,
        Phase::Preflight,
        Phase::Render,
        Phase::Conditions,
        Phase::ToolIo,
    ];

    /// The report label.
    pub fn label(self) -> &'static str {
        match self {
            Phase::Read => "read",
            Phase::Preflight => "parse + validate",
            Phase::Render => "render",
            Phase::Conditions => "conditions",
            Phase::ToolIo => "tool I/O",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

static ENABLED: AtomicBool = AtomicBool::new(false);
static NANOS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
static CALLS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

thread_local! {
    /// Open spans on this thread: phase, start, time already charged to
    /// nested spans, and whether it counts as a call (not nested in a span
    /// of the same phase).
    static OPEN: RefCell<Vec<(Phase, Instant, u64, bool)>> = const { RefCell::new(Vec::new()) };
}

/// Turn profiling on for this process and zero the counters.
pub fn enable() {
    reset();
    ENABLED.store(true, Relaxed);
}

/// Is profiling on?
pub fn is_enabled() -> bool {
    ENABLED.load(Relaxed)
}

/// Zero the counters.
pub fn reset() {
    for i in 0..NANOS.len() {
        NANOS[i].store(0, Relaxed);
        CALLS[i].store(0, Relaxed);
    }
}

/// A span over one phase; it records when dropped.  A no-op when profiling
/// is off.
#[must_use = "a span measures until it is dropped"]
pub struct Span(bool);

/// Start measuring `phase` on this thread.
pub fn span(phase: Phase) -> Span {
    if !is_enabled() {
        return Span(false);
    }
    OPEN.with(|o| {
        let mut open = o.borrow_mut();
        let counted = open.last().is_none_or(|top| top.0 != phase);
        open.push((phase, Instant::now(), 0, counted));
    });
    Span(true)
}

impl Drop for Span {
    fn drop(&mut self) {
        if !self.0 {
            return;
        }
        OPEN.with(|o| {
            let mut open = o.borrow_mut();
            if let Some((phase, start, nested, counted)) = open.pop() {
                let total = start.elapsed().as_nanos() as u64;
                NANOS[phase.index()].fetch_add(total.saturating_sub(nested), Relaxed);
                if counted {
                    CALLS[phase.index()].fetch_add(1, Relaxed);
                }
                if let Some(parent) = open.last_mut() {
                    parent.2 += total;
                }
            }
        });
    }
}

/// The counters for a run that took `total`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub total: Duration,
    /// Per phase: exclusive time and number of spans.
    pub phases: Vec<(Phase, Duration, u64)>,
}

impl Report {
    /// Snapshot the counters for a run of `total`.
    pub fn snapshot(total: Duration) -> Self {
        let phases = Phase::ALL
            .iter()
            .map(|p| {
                (
                    *p,
                    Duration::from_nanos(NANOS[p.index()].load(Relaxed)),
                    CALLS[p.index()].load(Relaxed),
                )
            })
            .collect();
        Report { total, phases }
    }

    /// What no phase covers: routing, context bookkeeping, output.
    pub fn other(&self) -> Duration {
        let covered: Duration = self.phases.iter().map(|(_, d, _)| *d).sum();
        self.total.saturating_sub(covered)
    }

    /// The human-readable table `noetl run --profile` prints on stderr.
    pub fn render(&self) -> String {
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        let pct = |d: Duration| {
            if self.total.is_zero() {
                0.0
            } else {
                100.0 * d.as_secs_f64() / self.total.as_secs_f64()
            }
        };
        let mut out = format!("profile: {:.2} ms in the run\n", ms(self.total));
        for (phase, d, calls) in &self.phases {
            out.push_str(&format!(
                "  {:<17}{:>9.2} ms {:>5.1} %  {:>6} call(s)\n",
                phase.label(),
                ms(*d),
                pct(*d),
                calls
            ));
        }
        let other = self.other();
        out.push_str(&format!(
            "  {:<17}{:>9.2} ms {:>5.1} %\n",
            "runner other",
            ms(other),
            pct(other)
        ));
        out
    }
}
