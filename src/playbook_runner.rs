use anyhow::{Context, Result};
#[cfg(feature = "duckdb-integration")]
use duckdb::{params, Connection};
use serde_yaml;
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
#[cfg(not(feature = "duckdb-integration"))]
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::dsl::{self, LocalPlaybook, LocalStepTool};
use noetl_orchestrate_core::playbook::{NextSpec, Step};

/// `eprintln!` through the run's secret value scrubber
/// ([`noetl_executor::secret_scrubber`]): every progress / verbose line the
/// runner prints is a display boundary, so a registered secret in a rendered
/// URL, a response preview or an error never reaches the terminal.  Outside a
/// run (no active scope) the line is printed unchanged, without a copy.
macro_rules! scrubbed_eprintln {
    ($($arg:tt)*) => {
        ::std::eprintln!(
            "{}",
            noetl_executor::secret_scrubber::scrub_str(&::std::format!($($arg)*))
        )
    };
}

/// The first `max_chars` characters of `text` AFTER scrubbing it (scrubbing
/// a truncated text could leave a secret's prefix behind), cut at a char
/// boundary; `true` when something was cut.
fn scrubbed_prefix(text: &str, max_chars: usize) -> (String, bool) {
    let scrubbed = noetl_executor::secret_scrubber::scrub_str(text);
    match scrubbed.char_indices().nth(max_chars) {
        Some((at, _)) => (scrubbed[..at].to_string(), true),
        None => (scrubbed.into_owned(), false),
    }
}

// ---------------------------------------------------------------------------
// Playbook model (plan issue #6, "one playbook language").
// ---------------------------------------------------------------------------
//
// The structure of a playbook (steps, routing, loops, `set`) is the server's
// model, `noetl_orchestrate_core::playbook`, parsed and validated by the
// server's own parser through `crate::dsl::load_local`.  What only the local
// runtime needs stays local: the typed tool configs (`Tool`, ...), the
// deprecated `case:` types and the CLI-only `executor:` block, all in
// `noetl_executor::playbook`.
pub use noetl_executor::playbook::{
    AuthConfig, CaseCondition, CmdsList, Executor, ExecutorRequires, ExecutorSpec, NextStep, RuntimeCapabilities,
    SinkFormat, SinkTarget, ThenBlock, Tool, WhenCondition,
};

/// Report a playbook's loader findings ([`LocalPlaybook::warnings`]) the way
/// `noetl run --runtime local` does, before anything runs: in strict mode
/// (`strict` or `NOETL_LOCAL_STRICT=1`) they are one `error[dialect]:` error;
/// otherwise each is a `warning[dialect]: <path>: ...` line on stderr unless
/// `quiet`. Shared by the runner and `noetl provider`.
pub(crate) fn surface_findings(
    path: &std::path::Path,
    findings: &[dsl::Finding],
    strict: bool,
    quiet: bool,
) -> Result<()> {
    use crate::local_dialect::{strict_from_env, ERROR_PREFIX, STRICT_ENV, WARNING_PREFIX};

    if findings.is_empty() {
        return Ok(());
    }
    if strict || strict_from_env() {
        let lines: Vec<String> = findings.iter().map(|f| format!("  {f}")).collect();
        anyhow::bail!(
            "{} {}: strict mode (--strict / {}=1) refuses {} construct(s) the local runtime runs differently \
             or the server does not accept:\n{}",
            ERROR_PREFIX,
            path.display(),
            STRICT_ENV,
            findings.len(),
            lines.join("\n")
        );
    }
    if !quiet {
        for f in findings {
            scrubbed_eprintln!("{} {}: {}", WARNING_PREFIX, path.display(), f);
        }
    }
    Ok(())
}

/// The one workload a run sees: the playbook's `workload:` defaults (an
/// object; anything else counts as none), shallowly overridden key by key by
/// `overrides` (`--set`, a sub-playbook's `input`). Every workload alias
/// (`k`, `workload.k`, `ctx.k`) is derived from this map.
pub(crate) fn effective_workload(
    defaults: Option<&serde_json::Value>,
    overrides: &serde_json::Map<String, serde_json::Value>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut out = match defaults {
        Some(serde_json::Value::Object(m)) => m.clone(),
        _ => serde_json::Map::new(),
    };
    for (k, v) in overrides {
        out.insert(k.clone(), v.clone());
    }
    out
}

/// Which [`preflight_local`] check refused a playbook.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreflightStage {
    /// The shared core parse and validation, the local transition shim and
    /// the local runtime's limits ([`dsl::load_local`]).
    Load,
    /// A deprecated `case:` `then:` / `else:` route the local runtime cannot
    /// run ([`case_then_errors`]).
    CaseRoutes,
    /// A fan-in join on a loop cycle ([`loop_join_errors`]).
    LoopJoins,
    /// The `executor:` block's requirements are not met by the local runtime.
    Executor,
}

/// A playbook that passed [`preflight_local`].
#[derive(Debug)]
pub struct LocalPreflight {
    pub playbook: LocalPlaybook,
    /// Non-fatal `executor:` notes (an unknown profile, a version mismatch):
    /// `Warning:` lines on `noetl run`, never refused by strict mode.
    pub executor_warnings: Vec<String>,
}

/// Most preflights [`preflight_local_cached`] keeps; past this the cache is
/// emptied and starts over (a long-lived `noetl serve` sees few playbooks).
const PREFLIGHT_CACHE_MAX: usize = 256;

/// [`preflight_local`], memoised per process by `(path, SHA-256 of the
/// content)`.  `noetl serve` and `noetl subscribe` run the same playbook
/// for every request or message, and a sub-playbook runs once per parent
/// step or loop item; each used to parse and validate it again.  The key is
/// the exact bytes read, so an edited file is a new entry and is checked
/// afresh.  The result depends on little else: the path appears in messages
/// only and the local runtime's capabilities are fixed.  The one
/// environment read, whether an MCP endpoint variable is set, can refuse a
/// playbook; only successes are cached, and the process environment does
/// not change while `serve` or `subscribe` runs, so a cached success stays
/// right.  Only successes are
/// kept: a refused playbook is re-checked, and its error re-reported, on
/// every run.  Findings are still surfaced by the caller on every run, so
/// strict mode and warnings behave as before.
pub fn preflight_local_cached(path: &std::path::Path, content: &str) -> Result<Arc<LocalPreflight>, PreflightFailure> {
    use sha2::{Digest, Sha256};
    type Key = (PathBuf, [u8; 32]);
    static CACHE: std::sync::OnceLock<Mutex<HashMap<Key, Arc<LocalPreflight>>>> = std::sync::OnceLock::new();
    let key: Key = (path.to_path_buf(), Sha256::digest(content.as_bytes()).into());
    let cache = CACHE.get_or_init(Default::default);
    if let Some(hit) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return Ok(hit.clone());
    }
    let pre = Arc::new(preflight_local(path, content)?);
    let mut map = cache.lock().unwrap_or_else(|e| e.into_inner());
    if map.len() >= PREFLIGHT_CACHE_MAX {
        map.clear();
    }
    map.insert(key, pre.clone());
    Ok(pre)
}

#[cfg(test)]
mod preflight_cache_tests {
    use super::*;

    const OK: &str = "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: {name: cache_probe, path: t/cache_probe}\nworkflow:\n  - step: start\n    tool: {kind: noop}\n";

    #[test]
    fn same_path_and_bytes_reuse_one_preflight() {
        let p = Path::new("/cache-probe/a.yaml");
        let a = preflight_local_cached(p, OK).unwrap();
        let b = preflight_local_cached(p, OK).unwrap();
        assert!(Arc::ptr_eq(&a, &b), "a repeat is served from the cache");
        let edited = format!("{OK}# edited\n");
        let c = preflight_local_cached(p, &edited).unwrap();
        assert!(!Arc::ptr_eq(&a, &c), "new bytes are checked afresh");
        let other = preflight_local_cached(Path::new("/cache-probe/b.yaml"), OK).unwrap();
        assert!(!Arc::ptr_eq(&a, &other), "the path is part of the key");
    }

    #[test]
    fn a_refusal_is_reported_on_every_run() {
        let p = Path::new("/cache-probe/bad.yaml");
        let bad = "apiVersion: noetl.io/v2\nkind: Playbook\nworkflow: 3\n";
        let first = preflight_local_cached(p, bad).unwrap_err().message;
        let again = preflight_local_cached(p, bad).unwrap_err().message;
        assert_eq!(first, again, "the same refusal, re-checked");
        // Fixing the file at the same path is checked afresh and accepted.
        assert!(preflight_local_cached(p, OK).is_ok());
    }
}

/// `tokio::task::block_in_place` for a tool call, counted as tool I/O by
/// `noetl run --profile`.
fn tool_io_block_in_place<T>(f: impl FnOnce() -> T) -> T {
    let _profile = noetl_executor::profile::span(noetl_executor::profile::Phase::ToolIo);
    tokio::task::block_in_place(f)
}

/// Why [`preflight_local`] refused a playbook.
#[derive(Debug)]
pub struct PreflightFailure {
    pub stage: PreflightStage,
    /// The error `noetl run` reports, verbatim.
    pub message: String,
    /// Every problem the failing check found, one per entry
    /// (`noetl dsl validate`).
    pub errors: Vec<String>,
    /// Loader findings collected before the refusal.
    pub warnings: Vec<dsl::Finding>,
    /// `executor:` notes (only at [`PreflightStage::Executor`]).
    pub executor_warnings: Vec<String>,
}

/// Every check `noetl run --runtime local` makes before the first step, in
/// its order, stopping at the first that fails. `noetl run` and `noetl dsl
/// validate --runtime local` both call it, so validation accepts exactly what
/// a run accepts (Codex cli-core r4 finding 3):
///
/// 1. [`dsl::load_local`]: the core parse and validation, the local
///    transition shim and the local runtime's limits (all errors at once);
/// 2. every case `then:` / `else:` route, at every depth, must route
///    somewhere, to a step of this playbook, and must not ask for `pipe`
///    ([`case_then_errors`]);
/// 3. no fan-in join on a loop cycle ([`loop_join_errors`], rulings D2);
/// 4. the `executor:` block's requirements (profile, tools, features) against
///    [`RuntimeCapabilities::local`].
///
/// Findings are returned, not printed or refused: the caller applies
/// [`surface_findings`] (strict mode) itself. `path` appears in messages only.
pub fn preflight_local(path: &std::path::Path, content: &str) -> Result<LocalPreflight, PreflightFailure> {
    use noetl_executor::capabilities::{validate_capabilities, ValidationError};

    let playbook = dsl::load_local(content).map_err(|rej| PreflightFailure {
        stage: PreflightStage::Load,
        message: format!("{}: the playbook does not load: {}", path.display(), rej),
        errors: rej.errors.clone(),
        warnings: rej.warnings.clone(),
        executor_warnings: Vec::new(),
    })?;

    let then_errors = case_then_errors(&playbook);
    if !then_errors.is_empty() {
        let lines: Vec<String> = then_errors.iter().map(|e| format!("  {e}")).collect();
        return Err(PreflightFailure {
            stage: PreflightStage::CaseRoutes,
            message: format!(
                "{}: {} problem(s) in case `then:`/`else:` blocks the local runtime cannot run:\n{}",
                path.display(),
                then_errors.len(),
                lines.join("\n")
            ),
            errors: then_errors,
            warnings: playbook.warnings,
            executor_warnings: Vec::new(),
        });
    }

    let loop_joins = loop_join_errors(&playbook.core.workflow);
    if !loop_joins.is_empty() {
        let lines: Vec<String> = loop_joins.iter().map(|e| format!("  {e}")).collect();
        return Err(PreflightFailure {
            stage: PreflightStage::LoopJoins,
            message: format!(
                "{}: {} fan-in join(s) inside a loop the local runtime refuses:\n{}",
                path.display(),
                loop_joins.len(),
                lines.join("\n")
            ),
            errors: loop_joins,
            warnings: playbook.warnings,
            executor_warnings: Vec::new(),
        });
    }

    let name = playbook.core.name();
    let report = match validate_capabilities(name, playbook.executor.as_ref(), &RuntimeCapabilities::local()) {
        Ok(r) => r,
        Err(e) => {
            return Err(PreflightFailure {
                stage: PreflightStage::Executor,
                message: e.to_string(),
                errors: vec![e.to_string()],
                warnings: playbook.warnings,
                executor_warnings: Vec::new(),
            })
        }
    };
    let errors: Vec<String> = report
        .errors
        .iter()
        .map(|err| match err {
            ValidationError::IncompatibleProfile { required } => format!(
                "Playbook '{}' requires {} runtime (executor.profile: {})\n\
                 Use: noetl run {} --runtime {}",
                name,
                required,
                required,
                path.display(),
                required,
            ),
            ValidationError::MissingTool { tool, supported } => format!(
                "Playbook '{}' requires tool '{}' which is not supported by local runtime.\n\
                 Supported tools: {:?}\n\
                 Consider using: noetl run {} --runtime distributed",
                name,
                tool,
                supported,
                path.display(),
            ),
            ValidationError::MissingFeature { feature, supported } => format!(
                "Playbook '{}' requires feature '{}' which is not supported by local runtime.\n\
                 Supported features: {:?}\n\
                 Consider using: noetl run {} --runtime distributed",
                name,
                feature,
                supported,
                path.display(),
            ),
        })
        .collect();
    if let Some(first) = errors.first() {
        // `noetl run` reports the first; validation lists them all.
        return Err(PreflightFailure {
            stage: PreflightStage::Executor,
            message: first.clone(),
            errors,
            warnings: playbook.warnings,
            executor_warnings: report.warnings,
        });
    }
    Ok(LocalPreflight {
        playbook,
        executor_warnings: report.warnings,
    })
}

/// Structured outcome of a local playbook run.
///
/// Captures status, per-step results, timing, and the final result (last
/// step's output). Designed to be serialized as JSON for programmatic
/// consumers (the noetl ↔ Codex bridge being the canonical example —
/// it pipes this envelope into a downstream `jq` filter and from there
/// into Claude's read of `outbox/{id}.result.json`).
///
/// Two output modes:
/// - **Human progress** is always written to *stderr* (eprintln) so it
///   doesn't pollute the JSON-on-stdout pipe. With `--quiet` even those
///   diagnostic lines are suppressed.
/// - **Structured outcome** is written to *stdout* as JSON when
///   `emit_json` is set. Without it, `run()` is silent on stdout.
#[derive(Debug, serde::Serialize, serde::Deserialize, Default)]
pub struct RunOutcome {
    pub status: String, // "ok" | "error"
    pub playbook_name: String,
    pub playbook_path: String,
    pub started_at: String, // RFC3339 UTC
    pub completed_at: String,
    pub duration_seconds: f64,
    pub executed_steps: Vec<String>,
    pub step_results: std::collections::BTreeMap<String, String>,
    pub final_result: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Routing mode of a `next:` block (server: `evaluator::NextMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NextMode {
    /// First matching transition wins (default).
    #[default]
    Exclusive,
    /// Every matching transition fires.
    Inclusive,
}

impl NextMode {
    /// `inclusive` (any case) is inclusive; everything else is exclusive,
    /// exactly like the server.
    pub fn parse(s: &str) -> Self {
        if s.eq_ignore_ascii_case("inclusive") {
            NextMode::Inclusive
        } else {
            NextMode::Exclusive
        }
    }
}

/// The workflow's fan-in steps, computed like the server's reduce barrier
/// (orchestrate-core `orchestrator.rs`, `build_incoming_arcs`): a step with
/// more than one *forward* upstream `next` arc is a join; an arc `u -> t`
/// where `t` reaches `u` again is a loop back-edge and does not count.
#[derive(Debug, Default)]
struct JoinPlan {
    joins: HashSet<String>,
    /// Forward-reachable steps from each step (one or more hops).
    reach: HashMap<String, HashSet<String>>,
}

/// Every `next` arc's target per step (real steps only; `end` without an
/// `end` step and unknown names are dropped).
fn arc_targets(workflow: &[Step]) -> HashMap<&str, Vec<String>> {
    let names: HashSet<&str> = workflow.iter().map(|s| s.step.as_str()).collect();
    workflow
        .iter()
        .map(|s| {
            let t: Vec<String> = match &s.next {
                None => Vec::new(),
                Some(NextSpec::Single(n)) => vec![n.clone()],
                Some(NextSpec::List(ns)) => ns.clone(),
                Some(NextSpec::Router(r)) => r.arcs.iter().map(|a| a.step.clone()).collect(),
                Some(NextSpec::Targets(ts)) => ts.iter().map(|t| t.step.clone()).collect(),
            };
            (
                s.step.as_str(),
                t.into_iter().filter(|t| names.contains(t.as_str())).collect(),
            )
        })
        .collect()
}

/// Steps reachable from `from` in one or more hops, never entering `avoid`.
fn reachable(targets: &HashMap<&str, Vec<String>>, from: &str, avoid: Option<&str>) -> HashSet<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut stack: Vec<&str> = targets[from].iter().map(String::as_str).collect();
    while let Some(n) = stack.pop() {
        if Some(n) == avoid {
            continue;
        }
        if seen.insert(n.to_string()) {
            stack.extend(targets[n].iter().map(String::as_str));
        }
    }
    seen
}

/// Shortest arc path `from -> ... -> to` (both included), if any.
fn arc_path(targets: &HashMap<&str, Vec<String>>, from: &str, to: &str) -> Option<Vec<String>> {
    let mut parent: HashMap<&str, &str> = HashMap::new();
    let mut queue = std::collections::VecDeque::from([from]);
    while let Some(n) = queue.pop_front() {
        for t in &targets[n] {
            let t = t.as_str();
            if t == from || parent.contains_key(t) {
                continue;
            }
            parent.insert(t, n);
            if t == to {
                let mut path = vec![to.to_string()];
                let mut cur = to;
                while let Some(&p) = parent.get(cur) {
                    path.push(p.to_string());
                    if p == from {
                        break;
                    }
                    cur = p;
                }
                path.reverse();
                return Some(path);
            }
            queue.push_back(t);
        }
    }
    None
}

/// The targets of `step` that can fire together: a list of names, or an
/// inclusive router / target list (mode resolved like
/// [`PlaybookRunner::evaluate_next`]).  Exclusive routing fires at most one.
fn fan_out_targets(step: &Step) -> Vec<String> {
    let step_mode = step
        .spec
        .as_ref()
        .and_then(|s| s.next_mode.as_deref())
        .map(NextMode::parse)
        .unwrap_or_default();
    let mut out: Vec<String> = match &step.next {
        Some(NextSpec::List(ns)) => ns.clone(),
        Some(NextSpec::Targets(ts)) if step_mode == NextMode::Inclusive => ts.iter().map(|t| t.step.clone()).collect(),
        Some(NextSpec::Router(r)) => {
            let mode = r
                .spec
                .as_ref()
                .and_then(|s| s.mode.as_deref())
                .map(NextMode::parse)
                .unwrap_or(step_mode);
            if mode == NextMode::Inclusive {
                r.arcs.iter().map(|a| a.step.clone()).collect()
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    };
    out.dedup();
    out
}

/// Fan-in joins on a loop cycle (rulings D2): a step two branches of one
/// fan-out reach in the same pass, where the fan-out step and the join lie on
/// one cycle.  Every arc into such a join is a loop back-edge by the server's
/// `build_incoming_arcs` test, so neither the server's reduce barrier nor
/// [`JoinPlan`] gates it: locally it would run once per arrival, and the
/// server's done/running guards make it timing-dependent.  One error per
/// join (its downstream steps, reached twice through it, are not repeated).
pub(crate) fn loop_join_errors(workflow: &[Step]) -> Vec<String> {
    let targets = arc_targets(workflow);
    let mut errors = Vec::new();
    for f in workflow {
        let fan = fan_out_targets(f);
        let fan: Vec<&String> = fan
            .iter()
            .filter(|x| x.as_str() != f.step && targets.contains_key(x.as_str()))
            .collect();
        if fan.len() < 2 {
            continue;
        }
        let f_name = f.step.as_str();
        let on_cycle_with_f =
            |t: &str| reachable(&targets, f_name, None).contains(t) && reachable(&targets, t, None).contains(f_name);
        // Per fan-out branch: what it reaches in this pass (not through `f`).
        let branches: Vec<(&String, HashSet<String>)> = fan
            .iter()
            .map(|x| {
                let mut r = reachable(&targets, x, Some(f_name));
                r.insert((*x).clone());
                r.remove(f_name);
                (*x, r)
            })
            .collect();
        let mut hit: Vec<(String, &String, &String)> = Vec::new();
        for t in workflow.iter().map(|s| s.step.as_str()) {
            let via: Vec<&String> = branches
                .iter()
                .filter(|(_, r)| r.contains(t))
                .map(|(x, _)| *x)
                .collect();
            if via.len() >= 2 && on_cycle_with_f(t) {
                hit.push((t.to_string(), via[0], via[1]));
            }
        }
        // Report the first join only: drop a hit another hit reaches.
        let firsts: Vec<&(String, &String, &String)> = hit
            .iter()
            .filter(|(t, ..)| {
                !hit.iter()
                    .any(|(u, ..)| u != t && reachable(&targets, u, Some(f_name)).contains(t))
            })
            .collect();
        for (t, x, y) in firsts {
            let cycle = match (arc_path(&targets, f_name, t), arc_path(&targets, t, f_name)) {
                (Some(a), Some(b)) => {
                    let mut c = a;
                    c.extend(b.into_iter().skip(1));
                    c.join(" -> ")
                }
                _ => format!("{f_name} -> ... -> {t}"),
            };
            errors.push(format!(
                "step '{t}' is a fan-in join inside a loop: the fan-out of step '{f_name}' reaches it through both \
                 '{x}' and '{y}' in the same pass, and '{t}' is on the cycle {cycle}. The local runtime cannot \
                 run it once per pass (it would run once per arrival), and on the server every arc into it is a \
                 loop back-edge that the reduce barrier ignores, so its behaviour there is timing-dependent. \
                 Move the join out of the loop, or make the fan-out exclusive"
            ));
        }
    }
    errors
}

impl JoinPlan {
    fn new(workflow: &[Step]) -> Self {
        let targets = arc_targets(workflow);
        let reach: HashMap<String, HashSet<String>> = targets
            .keys()
            .map(|s| (s.to_string(), reachable(&targets, s, None)))
            .collect();
        let mut incoming: HashMap<&str, HashSet<&str>> = HashMap::new();
        for (u, ts) in &targets {
            for t in ts {
                if !reach[t.as_str()].contains(*u) {
                    incoming.entry(t.as_str()).or_default().insert(u);
                }
            }
        }
        let joins = incoming
            .into_iter()
            .filter(|(_, ups)| ups.len() > 1)
            .map(|(t, _)| t.to_string())
            .collect();
        JoinPlan { joins, reach }
    }

    /// `producer -> step` is a join arrival (not a loop back-edge).
    fn is_join_arrival(&self, producer: &str, step: &str) -> bool {
        self.joins.contains(step) && !self.reach.get(step).is_some_and(|r| r.contains(producer))
    }
}

/// A join reached by a fan-out branch, waiting for the other branches.
struct PendingJoin {
    step: String,
    /// Completion tick of the upstream that delivered this arrival; the
    /// latest one wins, as the server dispatches the join from the pass of
    /// its last upstream to complete.
    tick: u64,
    /// That branch's context, with the arrival's transition applied.
    context: ExecutionContext,
}

/// Per-run fan-in bookkeeping (see [`PlaybookRunner::enter_step`]).
#[derive(Default)]
struct JoinState {
    plan: JoinPlan,
    /// `Some` while a fan-out is in progress: arrivals at joins queue here
    /// and run once, after every branch of the outermost fan-out.
    queue: Option<Vec<PendingJoin>>,
    /// Joins already dispatched: never dispatched again (server: "already
    /// done, skipping"), except through a loop back-edge.
    done: HashSet<String>,
    tick: u64,
    completed_at: HashMap<String, u64>,
}

/// One transition that fired, ready to run.
struct Transition {
    step: String,
    /// List-form target `args`: merged into the context as plain keys (no
    /// rendering), like the server's `with_params`.
    args: Option<HashMap<String, serde_json::Value>>,
    /// Router-arc `set`, already rendered against the producing step's
    /// context: `(key, value)` pairs, scope prefix still on the key, the
    /// value typed as rendered (a null stays null, codex r6 #2).
    set: Vec<(String, serde_json::Value)>,
}

/// The ONE envelope scrubber for a [`RunOutcome`] (see [`PlaybookRunner::run`]):
/// every externally serialized string is scrubbed — playbook name and path,
/// step result values and the final result (structurally when they hold a
/// JSON document, so they stay valid JSON), the error — EXCEPT step names:
/// the keys of `step_results` and the entries of `executed_steps` are
/// playbook-author text that callers look results up by, so a registered
/// value such as `postgres` never renames a `postgres_version` step.
/// `status` and the timestamps are produced by the runner.
///
/// While the scrubber is poisoned (capacity exceeded) nothing can be
/// checked, so every scrubbed string field — step result values included —
/// becomes [`CAPACITY_EXCEEDED`](noetl_executor::secret_scrubber::CAPACITY_EXCEEDED).
pub(crate) fn scrub_outcome(mut outcome: RunOutcome) -> RunOutcome {
    use noetl_executor::secret_scrubber::{self as scrubber, scrub_json_text, scrub_string};
    if !scrubber::is_scrubbing() {
        return outcome;
    }
    if scrubber::is_poisoned() {
        let cap = || scrubber::CAPACITY_EXCEEDED.to_string();
        outcome.playbook_name = cap();
        outcome.playbook_path = cap();
        for v in outcome.step_results.values_mut() {
            *v = cap();
        }
        outcome.final_result = outcome.final_result.map(|_| cap());
        outcome.error = outcome.error.map(|_| cap());
        return outcome;
    }
    // `into_owned`, never "Borrowed means unchanged": a poisoned scrub
    // returns a borrowed static, not the input.
    let text = |s: String| scrub_json_text(&s).into_owned();
    outcome.playbook_name = scrub_string(outcome.playbook_name);
    outcome.playbook_path = scrub_string(outcome.playbook_path);
    outcome.step_results = std::mem::take(&mut outcome.step_results)
        .into_iter()
        .map(|(k, v)| (k, text(v)))
        .collect();
    outcome.final_result = outcome.final_result.map(text);
    outcome.error = outcome.error.map(scrub_string);
    outcome
}

/// `--facts-out`: append the applied provider fact in a tool result (JSON
/// text) to the JSONL file.  A runtime-persisted file, so the fact is scrubbed
/// structurally by value first.
fn write_facts_out(out: &std::path::Path, data_str: &str) -> Result<()> {
    if let Ok(data) = serde_json::from_str::<serde_json::Value>(data_str) {
        let data = noetl_executor::secret_scrubber::scrub_json(&data);
        crate::provider_cli::append_applied_fact(out, &data)?;
    }
    Ok(())
}

/// A rendered sink destination (file path, duckdb db / table, GCS bucket /
/// path), refused when it holds a registered secret value: writing to a
/// `[REDACTED]`-named location instead would silently put the data somewhere
/// nobody asked for.  While the scrubber is poisoned (capacity exceeded) no
/// target can be checked, so every one is refused with a distinct error.
fn sink_target(rendered: String) -> Result<String> {
    use noetl_executor::secret_scrubber as scrubber;
    if scrubber::is_poisoned() {
        anyhow::bail!("secret scrubber capacity exceeded; refusing to write");
    }
    if scrubber::scrub_str(&rendered) != rendered.as_str() {
        // Poisoned between the check and the scrub: not a secret match.
        if scrubber::is_poisoned() {
            anyhow::bail!("secret scrubber capacity exceeded; refusing to write");
        }
        anyhow::bail!("sink target contains a secret value; refusing to write");
    }
    Ok(rendered)
}

/// Register every `NOETL_CREDENTIAL_*` environment value with the run's
/// scrubber at run start: shell steps inherit the environment and could echo
/// a credential the playbook never resolves.  A `gsm://` reference is not a
/// secret (its payload is registered when it is resolved), so it is skipped.
fn register_credential_env() {
    for (name, value) in std::env::vars_os() {
        let (Some(name), Some(value)) = (name.to_str(), value.to_str()) else {
            continue;
        };
        if name.starts_with("NOETL_CREDENTIAL_") && !noetl_executor::gsm_credentials::is_reference(value.trim()) {
            noetl_executor::local_credentials::register_credential_value(value);
        }
    }
}

pub struct PlaybookRunner {
    playbook_path: PathBuf,
    /// Workload overrides (`--set`, a sub-playbook's `input`, an agent tool
    /// call's input), merged over the playbook's `workload:` defaults into ONE
    /// effective workload ([`effective_workload`]) whose keys are bound as
    /// `k`, `workload.k` and `ctx.k` alike.
    workload_overrides: serde_json::Map<String, serde_json::Value>,
    /// A sub-playbook's view of its parent's context (local-runtime
    /// behaviour): seeded first, so the child's own workload aliases win.
    inherited: HashMap<String, String>,
    /// The parent's per-key type records (`typed`, `collections`) for the
    /// inherited keys, so a child reads an inherited string `"true"` / `"42"`
    /// or list with the parent's types (Codex r4 #1).  Each record only
    /// applies while the key still holds the text it was recorded with.
    inherited_types: InheritedTypes,
    verbose: bool,
    target: Option<String>,
    merge: bool,
    /// When true, suppress all human-readable progress output (even
    /// stderr).  JSON output on stdout via `emit_json` is unaffected.
    quiet: bool,
    /// When true, every load-time dialect warning (see [`crate::dsl`]) is an
    /// error instead, raised before any step runs.  `NOETL_LOCAL_STRICT=1`
    /// has the same effect.  Propagated to sub-playbooks.
    strict: bool,
    /// When true, after `run()` completes the runner serialises a
    /// `RunOutcome` to stdout as JSON. Combined with `quiet=true` this
    /// gives a pipeline-friendly invocation:
    ///     noetl run --runtime local foo.yaml --json
    /// → progress on stderr (or nothing in --quiet), structured JSON
    /// envelope on stdout.
    emit_json: bool,
    /// Git-backed state sink (`noetl run --facts-out <path>`): after each
    /// successful provider-step apply, the emitted `provider_fact` is appended
    /// as JSONL (sensitive identifiers masked).  `None` disables persistence.
    facts_out: Option<PathBuf>,
    /// Fan-in state of the current `run()` (reset at its start).
    joins: Mutex<JoinState>,
    /// The `steps.<name>` envelopes the last successful `run()` recorded:
    /// a parent's `kind: playbook` step reads the child's typed result from
    /// them ([`typed_step_value`]), which the text `RunOutcome` loses.
    final_envelopes: Mutex<HashMap<String, serde_json::Value>>,
    /// `noetl run x.noetl`: playbooks (this one and every sub-playbook) come
    /// from the mounted bundle, never from disk. Propagated to sub-playbooks.
    bundle: Option<Arc<crate::bundle::Mounted>>,
}

impl PlaybookRunner {
    pub fn new(playbook_path: PathBuf) -> Self {
        let bundle = crate::bundle::mounted_for(&playbook_path);
        Self {
            playbook_path,
            workload_overrides: serde_json::Map::new(),
            inherited: HashMap::new(),
            inherited_types: InheritedTypes::default(),
            verbose: false,
            target: None,
            merge: false,
            quiet: false,
            strict: false,
            emit_json: false,
            facts_out: None,
            joins: Mutex::new(JoinState::default()),
            final_envelopes: Mutex::new(HashMap::new()),
            // A path under a registered bundle (serve / subscribe) reads from it.
            bundle,
        }
    }

    /// Run from a mounted bundle (see [`crate::bundle::Mounted`]).
    pub fn with_bundle(mut self, bundle: Option<Arc<crate::bundle::Mounted>>) -> Self {
        self.bundle = bundle;
        self
    }

    pub fn with_facts_out(mut self, facts_out: Option<PathBuf>) -> Self {
        self.facts_out = facts_out;
        self
    }

    /// Workload overrides as strings (`--set k=v`). A `workload.` prefix is
    /// accepted and dropped: `k` and `workload.k` name the same workload key.
    pub fn with_variables(mut self, vars: HashMap<String, String>) -> Self {
        self.workload_overrides = vars
            .into_iter()
            .map(|(k, v)| {
                let k = k.strip_prefix("workload.").map(str::to_string).unwrap_or(k);
                (k, serde_json::Value::String(v))
            })
            .collect();
        self
    }

    /// Typed workload overrides (a sub-playbook's rendered `input`).
    pub fn with_workload(mut self, overrides: serde_json::Map<String, serde_json::Value>) -> Self {
        self.workload_overrides = overrides;
        self
    }

    /// The parent's context, for a sub-playbook run in-process: its
    /// variables and the type records that go with them.
    fn with_inherited_context(mut self, parent: &ExecutionContext) -> Self {
        self.inherited = parent.variables.clone();
        self.inherited_types = InheritedTypes {
            typed: parent.typed.clone(),
            collections: parent.collections.clone(),
        };
        self
    }

    pub fn with_merge(mut self, merge: bool) -> Self {
        self.merge = merge;
        self
    }

    /// Verbose diagnostics.  Quiet dominates: once the runner is quiet
    /// (`--json`), verbose stays off whatever order the builders run in, so
    /// `--json --verbose` keeps stdout to the JSON envelope and stderr free of
    /// progress chatter.
    pub fn with_verbose(mut self, verbose: bool) -> Self {
        self.verbose = verbose && !self.quiet;
        self
    }

    /// Print a verbose progress line?  `--verbose` asks for them, but quiet
    /// (`--json`, `noetl.run()`) wins: the CLI accepts `--json --verbose`,
    /// and quiet means no human-readable output on stderr at all.
    fn chatty(&self) -> bool {
        self.verbose && !self.quiet
    }

    /// Whether verbose diagnostics are on (always false when quiet).
    pub fn is_verbose(&self) -> bool {
        self.chatty()
    }

    pub fn with_target(mut self, target: Option<String>) -> Self {
        self.target = target;
        self
    }

    pub fn with_quiet(mut self, quiet: bool) -> Self {
        self.quiet = quiet;
        if quiet {
            // Quiet dominates verbose (see `with_verbose`).
            self.verbose = false;
        }
        self
    }

    /// Strict dialect mode: refuse the playbook at load time instead of
    /// warning.  `NOETL_LOCAL_STRICT=1` turns it on regardless of this flag.
    pub fn with_strict(mut self, strict: bool) -> Self {
        self.strict = strict;
        self
    }

    pub fn with_emit_json(mut self, emit_json: bool) -> Self {
        self.emit_json = emit_json;
        self
    }

    /// Load the playbook and run the local preflight ([`preflight_local`]),
    /// before any step runs. Findings are printed as `warning[dialect]:`
    /// lines (unless `quiet`) or refused in strict mode
    /// ([`surface_findings`]), and `executor:` notes as `Warning:` lines, in
    /// that order, before an `executor:` requirement error.
    fn load(&self, content: &str) -> Result<Arc<LocalPreflight>> {
        let pre = match preflight_local_cached(&self.playbook_path, content) {
            Ok(pre) => pre,
            Err(f) => {
                if f.stage == PreflightStage::Executor {
                    surface_findings(&self.playbook_path, &f.warnings, self.strict, self.quiet)?;
                    self.print_executor_warnings(&f.executor_warnings);
                }
                anyhow::bail!("{}", f.message);
            }
        };
        surface_findings(&self.playbook_path, &pre.playbook.warnings, self.strict, self.quiet)?;
        self.print_executor_warnings(&pre.executor_warnings);
        Ok(pre)
    }

    fn print_executor_warnings(&self, warnings: &[String]) {
        if !self.quiet {
            for warning in warnings {
                scrubbed_eprintln!("Warning: {}", warning);
            }
        }
    }

    /// Run the playbook.
    ///
    /// Opens a secret-scrubbing scope ([`noetl_executor::secret_scrubber`])
    /// for the run: every secret resolved or minted while it runs is
    /// registered, and before anything leaves this call the outcome (step
    /// results, final result) and the error (its whole cause chain) have every
    /// registered value replaced by `[REDACTED]`.  The `--json` envelope is
    /// printed from the scrubbed outcome.  Data handed from step to step inside
    /// the run is not scrubbed.
    ///
    /// Also holds a [`noetl_executor::postgres_pools`] run guard: the
    /// connection pools of `kind: postgres` steps are reused across the run's
    /// steps and dropped when the last concurrent run in the process ends.
    pub fn run(&self) -> Result<RunOutcome> {
        // `--profile`: the phase table on stderr when this run ends, also on
        // an error (it is timing only: no values, nothing to scrub).
        struct ProfileReport(Option<std::time::Instant>);
        impl Drop for ProfileReport {
            fn drop(&mut self) {
                if let Some(start) = self.0 {
                    let report = noetl_executor::profile::Report::snapshot(start.elapsed());
                    eprint!("{}", report.render());
                }
            }
        }
        let _profile = ProfileReport(noetl_executor::profile::is_enabled().then(|| {
            noetl_executor::profile::reset();
            std::time::Instant::now()
        }));
        let _scrub = noetl_executor::secret_scrubber::begin_run();
        // Postgres pools are shared by the steps of this run and dropped when
        // the last run in the process ends (also on an error or a panic);
        // `noetl serve` holds its own guard, so there they outlive the run.
        let _pg_pools = noetl_executor::postgres_pools::begin_run();
        register_credential_env();
        let outcome = match self.run_unscrubbed() {
            Ok(outcome) => scrub_outcome(outcome),
            Err(e) => return Err(noetl_executor::secret_scrubber::scrub_error(e)),
        };
        if self.emit_json {
            // Pretty-printed for human readability when piped through `jq`;
            // structurally identical to compact form. stdout is reserved
            // for this single envelope so the caller's `>` redirect captures
            // exactly the JSON.
            match serde_json::to_string_pretty(&outcome) {
                Ok(json) => println!("{}", json),
                Err(e) => {
                    // Should never happen for our struct; fall back to
                    // a minimal error envelope so callers always see JSON.
                    scrubbed_eprintln!("Failed to serialise RunOutcome: {}", e);
                    println!(
                        r#"{{"status":"error","error":"failed to serialise RunOutcome: {}"}}"#,
                        e
                    );
                }
            }
        }
        Ok(outcome)
    }

    /// The run itself, without the scrubbing scope or the `--json` envelope.
    /// A sub-playbook (`kind: playbook`, an agent's playbook tool) runs
    /// through this inside its parent's scope: its outcome is in-memory data
    /// for the parent's next step, not output, so it is not scrubbed.
    pub(crate) fn run_unscrubbed(&self) -> Result<RunOutcome> {
        // RFC3339 UTC timestamp for the outcome envelope. Manual format
        // because chrono's `to_rfc3339_opts` is overkill for one line.
        let started_at = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let started_instant = std::time::Instant::now();

        // Load, parse and validate with the shared core.  Runs for
        // sub-playbooks too: they go through this same `run_unscrubbed()`.
        let content = {
            let _profile = noetl_executor::profile::span(noetl_executor::profile::Phase::Read);
            match &self.bundle {
                Some(b) => b.source_at(&self.playbook_path)?.to_string(),
                None => fs::read_to_string(&self.playbook_path).context("Failed to read playbook file")?,
            }
        };
        // Includes the `executor:` requirements against the local runtime's
        // capabilities (`preflight_local`).
        let preflight = {
            let _profile = noetl_executor::profile::span(noetl_executor::profile::Phase::Preflight);
            self.load(&content)?
        };
        let playbook: &LocalPlaybook = &preflight.playbook;
        *self.join_state() = JoinState {
            plan: JoinPlan::new(&playbook.core.workflow),
            ..Default::default()
        };

        let name = playbook.core.name().to_string();
        if !self.quiet {
            scrubbed_eprintln!("📋 Running playbook: {}", name);
            scrubbed_eprintln!("   API Version: {}", playbook.core.api_version);
        }

        if let Some(executor) = &playbook.executor {
            if self.chatty() {
                scrubbed_eprintln!("   Executor Profile: {}", executor.profile);
                scrubbed_eprintln!("   Executor Version: {}", executor.version);
            }
        }

        // Initialize the execution context.  A sub-playbook first sees its
        // parent's context (local-runtime behaviour); then ONE effective
        // workload (the playbook's `workload:` defaults, shallowly overridden
        // by `--set` / the sub-playbook input) is bound with the shape of the
        // server's `state::build_context`: every key visible bare (`{{ k }}`)
        // AND as `{{ workload.k }}`, and, through the server's render-time
        // `ctx` shim (the whole context), as `{{ ctx.k }}`.  All three come
        // from the same value, so they can never disagree (Codex r4 #4).
        let mut context = ExecutionContext::new();
        context.step_names = Arc::new(playbook.core.workflow.iter().map(|s| s.step.clone()).collect());
        context.keychain_specs = Arc::new(crate::dsl::keychain_specs(&playbook.core));
        for (k, v) in &self.inherited {
            // The parent's `steps` namespace is not the child's: a child
            // execution's `steps` holds its own steps only (noetl/cli#131).
            if under_root(k, "steps") {
                continue;
            }
            context.set_variable(k.clone(), v.clone());
            // The parent's type of the key comes along (a string `"true"`
            // stays a string); the child's own workload, bound next, and its
            // `set:` replace it like any rebinding (Codex r4 #1).
            if let Some(record) = self.inherited_types.typed.get(k).filter(|(text, _)| text == v) {
                context.typed.insert(k.clone(), record.clone());
            }
            if let Some(record) = self.inherited_types.collections.get(k).filter(|(text, _)| text == v) {
                context.collections.insert(k.clone(), record.clone());
            }
        }
        let workload = effective_workload(playbook.core.workload.as_ref(), &self.workload_overrides);
        // What a guard's `{{ path }}` / `{{ workload }}` resolve to when nothing
        // else binds them (noetl/cli#132, [`ExecutionContext::guard_variables`]).
        context.metadata_path = playbook.core.metadata.path.clone();
        if matches!(playbook.core.workload, Some(serde_json::Value::Object(_))) || !self.workload_overrides.is_empty() {
            context.workload_text = Some(serde_json::Value::Object(workload.clone()).to_string());
        }
        bind_workload_keys(&mut context, &workload)?;

        // Entry step: --target > a step named `start` >
        // executor.spec.entry_step > workflow[0].
        let starting_step = playbook
            .entry_step(self.target.as_deref())
            .unwrap_or_else(|| "start".to_string());

        if self.target.is_some() && !self.quiet {
            scrubbed_eprintln!("🎯 Target: {}", starting_step);
        }

        // Track final_step for post-quiescence execution
        let final_step = playbook.final_step();

        // Execute workflow starting from the entry step
        self.execute_step(playbook, &starting_step, &mut context)?;

        // Execute final_step if configured and not already executed (as the
        // entry, on a branch, or as a join while the fan-out drained: rulings
        // "final_step can execute a join twice").  `completed_at` records
        // every step whose body ran, with or without a result.
        if let Some(final_step_name) = &final_step {
            let already_ran = self.join_state().completed_at.contains_key(final_step_name)
                || context.executed_steps.contains(final_step_name);
            if already_ran {
                if self.chatty() {
                    scrubbed_eprintln!("\n📍 Final step '{final_step_name}' already ran; not running it again");
                }
            } else {
                if self.chatty() {
                    scrubbed_eprintln!("\n📍 Running final step: {}", final_step_name);
                }
                self.execute_step(playbook, final_step_name, &mut context)?;
            }
        }

        if self.chatty() {
            scrubbed_eprintln!("✅ Playbook execution completed successfully");
        }

        // Build the structured outcome from the execution context.
        let completed_at = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let duration = started_instant.elapsed().as_secs_f64();

        // Snapshot the step results in the order they executed. The
        // ExecutionContext's HashMap ordering isn't stable, so we
        // also keep a separate Vec<String> of executed step names.
        let executed_steps = context.executed_steps.clone();
        let mut step_results: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
        for (name, value) in context.step_results.iter() {
            step_results.insert(name.clone(), value.clone());
        }

        // The "final result" convention for the local runtime: take
        // the last executed step's result, if any. Distributed runtime
        // has a richer notion (the final_step's output, possibly
        // transformed); local runtime keeps it simple.
        let final_result = executed_steps.last().and_then(|name| step_results.get(name).cloned());
        *self.final_envelopes.lock().unwrap_or_else(|e| e.into_inner()) = context.envelopes.clone();

        let outcome = RunOutcome {
            status: "ok".to_string(),
            playbook_name: name,
            playbook_path: self.playbook_path.display().to_string(),
            started_at,
            completed_at,
            duration_seconds: duration,
            executed_steps,
            step_results,
            final_result,
            error: None,
        };

        Ok(outcome)
    }

    /// The envelopes the last successful `run()` recorded (see
    /// `final_envelopes`).
    fn final_envelopes(&self) -> HashMap<String, serde_json::Value> {
        self.final_envelopes.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn join_state(&self) -> std::sync::MutexGuard<'_, JoinState> {
        self.joins.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Follow the arc `producer -> step`.  A fan-in step (a join, see
    /// [`JoinPlan`]) runs once per run, like on the server, whose reduce
    /// barrier defers a join until every live upstream is terminal and then
    /// dispatches it once ("already done, skipping" for later arrivals):
    ///
    /// - while a fan-out is in progress, an arrival is recorded instead of
    ///   run; the outermost fan-out runs each recorded join after all its
    ///   branches ([`Self::drain_joins`]), with the context of the arrival
    ///   whose upstream completed last;
    /// - outside a fan-out the first arrival runs it at once;
    /// - a join already dispatched is not run again, except through a loop
    ///   back-edge, which re-arms the joins of the loop body.
    fn enter_step(
        &self,
        playbook: &LocalPlaybook,
        producer: &str,
        step: &str,
        context: &mut ExecutionContext,
    ) -> Result<()> {
        let run_now = {
            let mut guard = self.join_state();
            let st = &mut *guard;
            if st.plan.reach.get(step).is_some_and(|r| r.contains(producer)) {
                // Loop back-edge: the loop body runs again, joins included.
                let body = &st.plan.reach[step];
                st.done.retain(|j| j != step && !body.contains(j));
            }
            if !st.plan.is_join_arrival(producer, step) {
                true
            } else if st.done.contains(step) {
                if self.verbose && !self.quiet {
                    scrubbed_eprintln!("  join '{step}' already ran, skipping the arrival from '{producer}'");
                }
                false
            } else if let Some(queue) = st.queue.as_mut() {
                let tick = st.completed_at.get(producer).copied().unwrap_or(st.tick);
                match queue.iter_mut().find(|p| p.step == step) {
                    Some(p) if tick >= p.tick => {
                        p.tick = tick;
                        p.context = context.fork();
                    }
                    Some(_) => {}
                    None => queue.push(PendingJoin {
                        step: step.to_string(),
                        tick,
                        context: context.fork(),
                    }),
                }
                false
            } else {
                st.done.insert(step.to_string());
                true
            }
        };
        if run_now {
            self.execute_step(playbook, step, context)
        } else {
            Ok(())
        }
    }

    /// Run the joins recorded during the outermost fan-out, each once, in
    /// dependency order (a join is not run while another pending join can
    /// still reach it).  Each runs on its arriving branch's variables plus
    /// every result recorded so far; what it records merges back into
    /// `context`.  Arrivals at further joins made meanwhile are queued and
    /// drained here too.
    fn drain_joins(&self, playbook: &LocalPlaybook, context: &mut ExecutionContext) -> Result<()> {
        loop {
            let pending = {
                let mut guard = self.join_state();
                let st = &mut *guard;
                let Some(queue) = st.queue.as_mut() else {
                    return Ok(());
                };
                if queue.is_empty() {
                    return Ok(());
                }
                let reach = &st.plan.reach;
                let idx = (0..queue.len())
                    .find(|&i| {
                        !queue
                            .iter()
                            .enumerate()
                            .any(|(j, p)| j != i && reach.get(&p.step).is_some_and(|r| r.contains(&queue[i].step)))
                    })
                    .unwrap_or(0);
                let pending = queue.remove(idx);
                st.done.insert(pending.step.clone());
                pending
            };
            let mut join_ctx = pending.context;
            join_ctx.adopt_results(context);
            let base = join_ctx.fork();
            self.execute_step(playbook, &pending.step, &mut join_ctx)?;
            context.absorb_outcome(&base, join_ctx);
        }
    }

    /// Resolve every root `keychain:` alias of `aliases` (those a step
    /// references as `keychain.<alias>`) not yet resolved by this run, and
    /// bind it as
    /// `keychain.<alias>` (plus `keychain.<alias>.<field>` for an object), as
    /// the worker injects the `keychain` namespace before a command renders.
    /// The values are registered with the scrubber
    /// ([`noetl_executor::keychain`]); an alias that does not resolve fails
    /// the step with an error naming it (never its value).
    fn resolve_keychain_refs(
        &self,
        playbook: &LocalPlaybook,
        aliases: BTreeSet<String>,
        context: &mut ExecutionContext,
    ) -> Result<()> {
        let pending: Vec<String> = aliases
            .into_iter()
            .filter(|a| !context.keychain_resolved.contains(a))
            .collect();
        if pending.is_empty() {
            return Ok(());
        }
        let specs = crate::dsl::keychain_specs(&playbook.core);
        self.resolve_keychain_aliases(&specs, pending, context)
    }

    /// The root `keychain:` fallback of a tool's credential alias
    /// (noetl/cli#186): each alias the rendered `tool` names through `auth:` /
    /// `credential:` ([`noetl_executor::tools_bridge::keychain_fallback_aliases`])
    /// that is not in the local credential store but names one of this
    /// playbook's own root `keychain:` entries is resolved through that entry
    /// (once per run, also bound as `keychain.<alias>`).  The values are
    /// returned (alias -> value) for the bridge's `keychain_auth`, the only
    /// place its `resolve_credential_alias` looks: a `keychain.<alias>`
    /// variable inherited from a parent playbook or set by the workload is
    /// never sent as a credential.  The local store still wins; an alias in
    /// neither is left for the bridge's error.
    fn resolve_auth_keychain(&self, tool: &Tool, context: &mut ExecutionContext) -> Result<HashMap<String, String>> {
        let aliases: Vec<String> = noetl_executor::tools_bridge::keychain_fallback_aliases(tool)
            .into_iter()
            .filter(|a| !noetl_executor::local_credentials::is_set(a))
            .filter(|a| context.keychain_specs.iter().any(|s| s.name == **a))
            .collect();
        if aliases.is_empty() {
            return Ok(HashMap::new());
        }
        let specs = Arc::clone(&context.keychain_specs);
        self.resolve_keychain_aliases(&specs, aliases.clone(), context)?;
        let cache = context.keychain_cache();
        let resolved: HashMap<String, String> = aliases
            .into_iter()
            .filter_map(|a| {
                let text = match cache.get(&a)? {
                    serde_json::Value::String(s) => s.clone(),
                    v => v.to_string(),
                };
                Some((a, text))
            })
            .collect();
        Ok(resolved)
    }

    /// Resolve `aliases` through the root `keychain:` entries `specs`
    /// ([`noetl_executor::keychain::resolve`]) and bind each as
    /// `keychain.<alias>` (plus `keychain.<alias>.<field>` for an object).
    ///
    /// An alias is resolved once per run: the value is kept in the run's
    /// keychain cache ([`ExecutionContext::keychain_cache`]), which every
    /// fan-out branch of the run shares, and a branch (or the run after a
    /// branch) that has not bound it yet binds the cached value.  The value
    /// was registered with the scrubber when it resolved.
    fn resolve_keychain_aliases(
        &self,
        specs: &[noetl_executor::keychain::KeychainSpec],
        aliases: Vec<String>,
        context: &mut ExecutionContext,
    ) -> Result<()> {
        for alias in aliases {
            if context.keychain_resolved.contains(&alias) {
                continue;
            }
            let cached = context.keychain_cache().get(&alias).cloned();
            let value = match cached {
                Some(v) => v,
                None => {
                    let ctx: &ExecutionContext = context;
                    let render = |t: &str| self.render_template(t, ctx);
                    let v = noetl_executor::keychain::resolve(specs, &alias, &render)
                        .map_err(noetl_executor::secret_scrubber::scrub_error)?;
                    context.keychain_cache().insert(alias.clone(), v.clone());
                    v
                }
            };
            let key = format!("keychain.{alias}");
            let text = match &value {
                serde_json::Value::String(s) => s.clone(),
                v => v.to_string(),
            };
            // Typed bindings (root and fields): a string credential whose
            // text reads as another type (`true`, `42`) stays that string and
            // renders its exact bytes.
            context.bind_children(&key, &value, 0);
            context.put(key.clone(), text.clone());
            context.remember_type(&key, text, &value);
            context.keychain_resolved.insert(alias);
        }
        Ok(())
    }

    fn execute_step(&self, playbook: &LocalPlaybook, step_name: &str, context: &mut ExecutionContext) -> Result<()> {
        // A defined `end` step (aggregator / cleanup) runs like any other
        // step, as on the server (orchestrate-core `orchestrator.rs`: "If
        // `end` is defined as a real step ... fall through to the normal
        // dispatch path").  The shared parser rejects a `next: end` whose
        // workflow does not define `end`, so there is no implicit `end` here.
        let step = playbook
            .core
            .get_step(step_name)
            .context(format!("Step '{}' not found", step_name))?;

        // Evaluate step.when enablement guard (canonical v2)
        if let Some(when_guard) = &step.when {
            // A guard naming `keychain.<alias>` resolves that alias first.
            let refs = noetl_executor::keychain::referenced_aliases(when_guard);
            self.resolve_keychain_refs(playbook, refs, context)?;
            let is_enabled = self.evaluate_guard(when_guard, context)?;

            if !is_enabled {
                if self.chatty() {
                    scrubbed_eprintln!(
                        "\n⏭️  Step '{}' skipped (when guard: {}); following its next",
                        step_name,
                        when_guard
                    );
                }
                // Server semantics (orchestrate-core `orchestrator.rs`, the
                // `step.when` enable-guard chain): the skipped step does not
                // run and applies no `set`, but its own `next` is followed,
                // taking the FIRST matching transition only ("once we've
                // decided to skip, we've already committed to the single-path
                // chain"), with that transition's args / arc `set` applied.
                // No matching transition ends the branch, and so does a
                // chained `end` target: the server completes the workflow
                // there without dispatching a defined `end` step (the
                // skip-chain's `target_name == "end"` arm).
                if let Some(t) = self
                    .evaluate_next(step, context, false)?
                    .into_iter()
                    .next()
                    .filter(|t| t.step != "end")
                {
                    self.apply_transition(&t, context);
                    self.enter_step(playbook, step_name, &t.step, context)?;
                }
                return Ok(());
            }
        }

        // Progress lines go to stderr so stdout stays clean for `--json`, but
        // `--quiet` (which `noetl.run()` from the Python wheel sets) means the
        // caller took the outcome as a value and wants stderr silent too.  The
        // per-step banner has to honour that like every other progress print.
        if !self.quiet {
            scrubbed_eprintln!("\n🔹 Step: {}", step_name);
            if let Some(desc) = &step.desc {
                scrubbed_eprintln!("   Description: {}", desc);
            }
        }

        // Root `keychain:` aliases this step references (tool, loop, `set`,
        // `next`, deprecated `case:`), resolved before anything renders.
        let mut step_src = serde_json::to_value(step).unwrap_or_default();
        if let (Some(LocalStepTool::Pipeline(tasks)), Some(items)) = (
            playbook.tools.get(step_name),
            step_src.get_mut("tool").and_then(serde_json::Value::as_array_mut),
        ) {
            // The placeholder of a local-only task holds only its label,
            // which is never rendered.
            for (_, item) in tasks.iter().zip(items).filter(|(task, _)| task.local_only) {
                *item = serde_json::Value::Null;
            }
        }
        let mut keychain_src = step_src.to_string();
        if let Some(cases) = playbook.cases.get(step_name) {
            keychain_src.push_str(&format!("{cases:?}"));
        }
        let mut keychain_refs = noetl_executor::keychain::referenced_aliases(&keychain_src);
        // A local-only tool is a `noop` placeholder in the core step, so the
        // loader kept the aliases its YAML names.
        keychain_refs.extend(playbook.keychain_refs.get(step_name).into_iter().flatten().cloned());
        self.resolve_keychain_refs(playbook, keychain_refs, context)?;

        // Run the step body: once, or once per loop item.
        let step_result: Option<String> = match &step.r#loop {
            None => self.run_step_body(playbook, step, context, None)?,
            Some(lp) => self.run_loop(playbook, step, lp, context)?,
        };
        // The server's `steps.<name>` for this completion (noetl/cli#131): a
        // loop step's is one entry per iteration, whatever its body's tool.
        // A call without a user result still completed on the server (the
        // worker's successful `call.done`): it gets an envelope from its
        // worker `ToolResult` all the same, with no result binding.  (An
        // async `kind: playbook` call has its start payload as its result,
        // codex r3 #1.)
        let tool_result = context.tool_result.take();
        let envelope = match (&step.r#loop, step_result.as_deref()) {
            (Some(_), Some(result)) => Some(loop_envelope(result)),
            (Some(_), None) => None,
            (None, Some(result)) => Some(step_envelope(tool_result, result)),
            (None, None) => tool_result.map(tool_result_envelope),
        };
        // The server builds a fresh guard context for this completion: what
        // the previous transition wrote no longer outranks it, and is gone
        // (review r6 #2): a value it overlaid is the one later guards see
        // again, a name it added is unbound.  Before the result is bound, so
        // an overlay named like this step does not wipe its result.
        context.restore_overlaid();
        context.immediate.clear();
        match (&step_result, envelope) {
            (Some(result_json), Some(envelope)) => {
                context.record_step_result(step_name.to_string(), result_json.clone(), envelope);
            }
            (None, Some(envelope)) => context.record_step_envelope(step_name, envelope),
            _ => {}
        }
        {
            let mut st = self.join_state();
            st.tick += 1;
            let tick = st.tick;
            st.completed_at.insert(step_name.to_string(), tick);
        }

        // Step `vars` (deprecated; the server ignores it, the local runtime
        // still applies it during the transition window): the result is
        // available as `result` for JSON path access.
        if let Some(vars) = &step.vars {
            let result_json: Option<serde_json::Value> =
                step_result.as_ref().and_then(|s| serde_json::from_str(s).ok());
            let mut keys: Vec<&String> = vars.keys().collect();
            keys.sort();
            for key in keys {
                let template = json_template(&vars[key]);
                // Handle result.* JSON path expressions
                let value = if template.contains("result.") || template.contains("result[") {
                    self.render_template_with_result(&template, context, result_json.as_ref())?
                } else {
                    self.render_template(&template, context)?
                };
                context.set_variable(format!("vars.{}", key), value);
            }
        }

        // Step `set` (server semantics): values rendered against the
        // completing step's context, with the step's result as `output`
        // (and `result`), then written with the scope prefix stripped.
        if let Some(set_vars) = &step.set_vars {
            let rendered = self.render_set_values(set_vars, step_result.as_deref(), context)?;
            apply_set(context, &rendered, true);
        }

        // Deprecated `case:` blocks (evaluated before `next`).
        let mut case_matched = false;
        if let Some(cases) = playbook.cases.get(step_name) {
            case_matched = self.route_cases(playbook, step_name, cases, context)?;
        }

        // Execute next steps only if no case routed (matched or took its
        // `else`) or no case defined
        if !case_matched {
            let transitions = self.evaluate_next(step, context, true)?;
            if transitions.len() > 1 && self.chatty() {
                let names: Vec<&str> = transitions.iter().map(|t| t.step.as_str()).collect();
                scrubbed_eprintln!("   ⚡ Fan-out to {} steps: {:?}", names.len(), names);
            }
            // Every arc's `set` was rendered against this step's context
            // before the first branch runs.
            match transitions.len() {
                // No transition = branch termination (leaf step).
                0 => {}
                // One transition continues the chain in this context.
                1 => {
                    let t = &transitions[0];
                    self.apply_transition(t, context);
                    self.enter_step(playbook, step_name, &t.step, context)?;
                }
                // Fan-out: the server clones the producing step's context per
                // transition (orchestrate-core `orchestrator.rs`,
                // `step_context = context.clone()`), so one branch's target
                // `args`, arc `set` and step `set` never reach a sibling.  The
                // local runtime runs the branches one after another, each on
                // its own copy of the variables; only the run bookkeeping
                // (step results, executed order, last result) is merged back.
                // Every branch forks from ONE snapshot of the producer taken
                // before the first branch runs, so a later branch never sees
                // an earlier sibling's results (review r2).  A join reached by
                // the branches waits and runs once, afterwards
                // ([`Self::enter_step`], [`Self::drain_joins`]).
                _ => {
                    let owner = {
                        let mut st = self.join_state();
                        let owner = st.queue.is_none();
                        if owner {
                            st.queue = Some(Vec::new());
                        }
                        owner
                    };
                    let res = (|| -> Result<()> {
                        let snapshot = context.fork();
                        for t in &transitions {
                            let mut branch = snapshot.fork();
                            self.apply_transition(t, &mut branch);
                            self.enter_step(playbook, step_name, &t.step, &mut branch)?;
                            context.absorb_outcome(&snapshot, branch);
                        }
                        if owner {
                            self.drain_joins(playbook, context)?;
                        }
                        Ok(())
                    })();
                    if owner {
                        self.join_state().queue = None;
                    }
                    res?;
                }
            }
        }

        Ok(())
    }

    /// Apply a fired transition to the context its target runs in: target
    /// `args` as plain keys, then the arc's rendered `set`.  The server merges
    /// `with_params` into the step context as top-level keys only
    /// (`orchestrator.rs`, "Legacy `with_params`"); there is no `args.<key>`
    /// namespace.  `ctx.<key>` is bound too, because the server's templates
    /// see the whole context as `ctx`.
    fn apply_transition(&self, t: &Transition, context: &mut ExecutionContext) {
        if let Some(args) = &t.args {
            let mut keys: Vec<&String> = args.keys().collect();
            keys.sort();
            for key in keys {
                context.save_overlaid(key);
                // The server lays each arg over its context as a whole
                // top-level value, so nothing the key held before (a
                // workload or `set:` value's fields, every `steps.<step>`
                // envelope for an arg `steps`) stays reachable in the
                // target's templates (codex r15 #1).  `save_overlaid`
                // snapshotted it; `restore_overlaid` brings it back.
                clear_root_owned(context, key);
                clear_root_owned(context, &format!("ctx.{key}"));
                context.bind(key, &args[key]);
                context.bind(&format!("ctx.{key}"), &args[key]);
                context.immediate.insert(key.clone());
            }
        }
        apply_set(context, &t.set, false);
    }

    /// One execution of a step's body: CLI-only step `input`, then the tool
    /// (one tool, or a pipeline).  `loop_args` are a loop iteration's
    /// bindings (`<iterator>`, `_index`, `_total`), which the server's
    /// `build_iteration_command` also writes into the step tool's `args`
    /// (after rendering, over authored keys); a single `kind: python` tool
    /// gets them as globals ([`ExecutionContext::loop_args`]).
    fn run_step_body(
        &self,
        playbook: &LocalPlaybook,
        step: &Step,
        context: &mut ExecutionContext,
        loop_args: Option<serde_json::Map<String, serde_json::Value>>,
    ) -> Result<Option<String>> {
        // CLI-only step-level `input:` -> `input.*` variables.
        if let Some(input_map) = playbook.step_input.get(&step.step) {
            for (key, value_yaml) in input_map {
                let template = match value_yaml {
                    serde_yaml::Value::String(s) => s.clone(),
                    serde_yaml::Value::Number(n) => n.to_string(),
                    serde_yaml::Value::Bool(b) => b.to_string(),
                    other => serde_yaml::to_string(other)?.trim().to_string(),
                };
                let value = self.render_template(&template, context)?;
                let key = key.as_str().map(str::to_string).unwrap_or_else(|| format!("{key:?}"));
                context.set_variable(format!("input.{}", key), value);
            }
        }

        match playbook.tools.get(&step.step) {
            // `load_local` refuses this; never run a parsed step as a no-op.
            None => anyhow::bail!(
                "internal: step '{}' has no local tool; refusing to run it as a no-op",
                step.step
            ),
            Some(LocalStepTool::Single { tool, retry }) => {
                let outer = std::mem::replace(&mut context.loop_args, loop_args);
                let outcome = self.execute_tool(tool, retry.as_ref(), context);
                context.loop_args = outer;
                outcome
            }
            // The server writes the bindings into the task_sequence's own
            // `args`, not into each task's: tasks see them via templates.
            Some(LocalStepTool::Pipeline(tasks)) => self.run_pipeline(&step.step, tasks, context),
        }
    }

    /// A `loop:` step (server semantics, sequential): the body runs once per
    /// item with the iterator bound as `<iterator>` and `iter.<iterator>`,
    /// and the position as `iter._index` / `_index` and `iter._total` /
    /// `_total`.  The step's result is the list of per-iteration results, in
    /// order (`null` for an iteration without a result).  `mode: parallel`
    /// runs the same way, in order (a load-time finding says so); `cursor` is
    /// refused at load time.
    fn run_loop(
        &self,
        playbook: &LocalPlaybook,
        step: &Step,
        lp: &noetl_orchestrate_core::playbook::Loop,
        context: &mut ExecutionContext,
    ) -> Result<Option<String>> {
        let in_expr = lp
            .in_expr
            .as_deref()
            .with_context(|| format!("loop step '{}': `in:` is required", step.step))?;
        let items = self.loop_items(&step.step, in_expr, context)?;
        let total = items.len();
        if self.chatty() {
            scrubbed_eprintln!("   🔁 Loop over {} item(s) as `{}`", total, lp.iterator);
        }
        let mut results = Vec::with_capacity(total);
        for (index, item) in items.iter().enumerate() {
            let mut saved = Saved::default();
            let bind = |ctx: &mut ExecutionContext, saved: &mut Saved, key: &str, v: &serde_json::Value| {
                ctx.bind_tracked(key, v, saved);
            };
            bind(context, &mut saved, &lp.iterator, item);
            bind(context, &mut saved, &format!("iter.{}", lp.iterator), item);
            for (k, v) in [("_index", index), ("_total", total)] {
                let v = serde_json::json!(v);
                bind(context, &mut saved, k, &v);
                bind(context, &mut saved, &format!("iter.{k}"), &v);
            }
            let loop_args: serde_json::Map<String, serde_json::Value> = [
                (lp.iterator.clone(), item.clone()),
                ("_index".to_string(), serde_json::json!(index)),
                ("_total".to_string(), serde_json::json!(total)),
            ]
            .into_iter()
            .collect();
            let outcome = self.run_step_body(playbook, step, context, Some(loop_args));
            context.restore(saved);
            let r = outcome.with_context(|| format!("loop step '{}': iteration {}", step.step, index))?;
            results.push(match r {
                Some(s) => serde_json::from_str(&s).unwrap_or(serde_json::Value::String(s)),
                None => serde_json::Value::Null,
            });
        }
        Ok(Some(serde_json::Value::Array(results).to_string()))
    }

    /// The items of a loop's `in:` expression, mirroring the server's
    /// `ConditionEvaluator::evaluate_loop`: a list as-is, a map as
    /// `[{key, value}, ...]`, a number `n` as `0..n`, a string that is not a
    /// JSON array split on commas and newlines (never read as YAML, see
    /// [`Self::loop_text_value`]); `null` / a boolean / an unresolved
    /// reference is an error.  `in: "{{ key }}"` naming a workload list or map iterates that
    /// value, as on the server (the string context holds it as YAML text).
    fn loop_items(&self, step_name: &str, in_expr: &str, context: &ExecutionContext) -> Result<Vec<serde_json::Value>> {
        let reference = in_expr
            .trim()
            .strip_prefix("{{")
            .and_then(|t| t.strip_suffix("}}"))
            .map(str::trim);
        let value = match reference.and_then(|r| context.collection(r)) {
            Some(collection) => collection.clone(),
            None => self.loop_text_value(step_name, in_expr, context)?,
        };
        match value {
            serde_json::Value::Array(a) => Ok(a),
            serde_json::Value::Object(m) => Ok(m
                .into_iter()
                .map(|(k, v)| serde_json::json!({"key": k, "value": v}))
                .collect()),
            // The core's `evaluate_loop`: a JSON array string, else split.
            serde_json::Value::String(s) => Ok(match serde_json::from_str::<Vec<serde_json::Value>>(&s) {
                Ok(a) => a,
                Err(_) => s
                    .split([',', '\n'])
                    .map(|i| i.trim())
                    .filter(|i| !i.is_empty())
                    .map(|i| serde_json::Value::String(i.to_string()))
                    .collect(),
            }),
            serde_json::Value::Number(n) => Ok((0..n.as_u64().unwrap_or(0)).map(|i| serde_json::json!(i)).collect()),
            other => anyhow::bail!(
                "loop step '{step_name}': Loop expression '{in_expr}' did not evaluate to an iterable (got {})",
                if other.is_null() { "null" } else { "boolean" }
            ),
        }
    }

    /// The value of a loop `in:` as the server's core renderer types it
    /// (`render_to_value`, noetl/cli#130): a JSON container text or a lone
    /// `{{ list }}` is the container, a number a number, blank or an
    /// undefined name null (refused by [`Self::loop_items`]), any other text a
    /// string (split there).  `{{ [1, 2] }}` and `{{ range(3) | list }}` work.
    fn loop_text_value(&self, step_name: &str, in_expr: &str, context: &ExecutionContext) -> Result<serde_json::Value> {
        noetl_executor::template::render_to_value_typed(
            in_expr,
            &context.variables,
            &context.step_results,
            None,
            &|key, text| context.typed_binding(key, text),
        )
        .with_context(|| format!("loop step '{step_name}': cannot render Loop expression '{in_expr}'"))
    }

    /// A tool pipeline (`tool: [...]`), like the worker's `task_sequence`:
    /// tasks run in order; a task's `input:` is rendered against the running
    /// context and its keys bound for that task only, before its tool is
    /// rendered; each task's result is visible to the later ones as
    /// `{{ <label> }}` / `{{ <label>.<field> }}`; a task's `set:` (rendered
    /// with its result as `output`) is visible to the later tasks.  Neither
    /// outlives the step.  The step's result is `{<label>: <result>, ...}`.
    fn run_pipeline(
        &self,
        step_name: &str,
        tasks: &[dsl::PipelineTask],
        context: &mut ExecutionContext,
    ) -> Result<Option<String>> {
        let mut labeled = serde_json::Map::new();
        // The worker's `task_sequence` data: `{<label>: <the task's raw
        // ToolResult.data, or null>}` (`build_pipeline_result`), not the
        // local step-result value (no http `status` alias, no reparsed
        // string).
        let mut worker_data = serde_json::Map::new();
        let mut saved = Saved::default();
        let mut outcome: Result<()> = Ok(());
        // The worker's `task_sequence` result carries the last task's
        // streams and exit code at top level (`build_pipeline_result`): a
        // task that sets no stream keeps the previous one, a task without an
        // exit code counts as 0.
        let (mut last_stdout, mut last_stderr, mut last_exit_code) = (String::new(), String::new(), 0i64);
        for (j, task) in tasks.iter().enumerate() {
            // An unnamed task (absent or empty label, as the core parser
            // allows) is shown by position.
            let shown = if task.label.is_empty() {
                format!("tool[{j}]")
            } else {
                format!("'{}'", task.label)
            };
            if self.chatty() {
                scrubbed_eprintln!("   ▸ task {shown}");
            }
            let in_task = |e: anyhow::Error| e.context(format!("step '{step_name}': pipeline task {shown}"));
            // The task's own scope: its `input:` keys, gone after the task.
            let mut task_saved = Saved::default();
            let step = self
                .bind_task_input(task, context, &mut task_saved)
                .and_then(|()| self.run_task(task, context));
            context.restore(task_saved);
            let (value, set) = match step {
                Ok(done) => done,
                Err(e) => {
                    outcome = Err(in_task(e));
                    break;
                }
            };
            let task_result = context.tool_result.take();
            let field = |k: &str| task_result.as_ref().and_then(|t| t.get(k));
            if let Some(out) = field("stdout").and_then(serde_json::Value::as_str) {
                last_stdout = out.to_string();
            }
            if let Some(err) = field("stderr").and_then(serde_json::Value::as_str) {
                last_stderr = err.to_string();
            }
            last_exit_code = field("exit_code").and_then(serde_json::Value::as_i64).unwrap_or(0);
            let raw = match &task_result {
                Some(t) => t.get("data").cloned().unwrap_or(serde_json::Value::Null),
                // Every kind sets one (`execute_tool`); defensive only.
                None => value.clone(),
            };
            worker_data.insert(task.label.clone(), raw);
            // Later tasks see an object result without its own `data` with a
            // synthetic `data` self-reference too (`{{ <label>.data.x }}`),
            // like the worker's sibling binding; the step result keeps the
            // raw value.
            let sibling = match &value {
                serde_json::Value::Object(m) if !m.contains_key("data") => {
                    let mut m = m.clone();
                    m.insert("data".to_string(), value.clone());
                    serde_json::Value::Object(m)
                }
                _ => value.clone(),
            };
            // Like the worker, an unnamed task's result lands under `""` in
            // the step result (a later unnamed task replaces it).  No
            // template can name `""`, so it is not bound, which also keeps
            // junk `.<field>` names out of the context.
            labeled.insert(task.label.clone(), value);
            if !task.label.is_empty() {
                context.bind_tracked(&task.label, &sibling, &mut saved);
            }
            for (k, v) in set {
                context.set_nested_tracked(&k, v, &mut saved);
            }
        }
        context.restore(saved);
        outcome?;
        let labeled = serde_json::Value::Object(labeled);
        context.tool_result = Some(serde_json::json!({
            "status": "success",
            "data": serde_json::Value::Object(worker_data),
            "stdout": last_stdout,
            "stderr": last_stderr,
            "exit_code": last_exit_code,
        }));
        Ok(Some(labeled.to_string()))
    }

    /// Bind a pipeline task's `input:` (worker `task_sequence`): every value
    /// is rendered against the context as it was before any of them is bound,
    /// then each key is bound.
    fn bind_task_input(
        &self,
        task: &dsl::PipelineTask,
        context: &mut ExecutionContext,
        saved: &mut Saved,
    ) -> Result<()> {
        let Some(input) = &task.input else {
            return Ok(());
        };
        let mut rendered = Vec::with_capacity(input.len());
        for (k, v) in input {
            let Some(key) = k.as_str() else { continue };
            let value = serde_json::to_value(v)?;
            let value = self
                .render_json_value(&value, context, None)
                .with_context(|| format!("input: cannot render `{key}`"))?;
            rendered.push((key.to_string(), value));
        }
        for (k, v) in rendered {
            context.bind_tracked(&k, &v, saved);
        }
        Ok(())
    }

    /// Run one pipeline task in the context its `input:` is bound in: its
    /// result, and its rendered `set:` pairs (rendered here, so `set:` sees
    /// the task's `input:` like the worker's).
    fn run_task(
        &self,
        task: &dsl::PipelineTask,
        context: &mut ExecutionContext,
    ) -> Result<(serde_json::Value, Vec<(String, serde_json::Value)>)> {
        let value = match self.execute_tool(&task.tool, task.retry.as_ref(), context)? {
            Some(s) => serde_json::from_str(&s).unwrap_or(serde_json::Value::String(s)),
            None => serde_json::Value::Null,
        };
        let Some(set) = &task.set else {
            return Ok((value, Vec::new()));
        };
        let set: HashMap<String, serde_json::Value> = set
            .iter()
            .filter_map(|(k, v)| Some((k.as_str()?.to_string(), serde_json::to_value(v).ok()?)))
            .collect();
        let rendered = self.render_set_values(&set, Some(&value.to_string()), context)?;
        Ok((value, rendered))
    }

    /// Render a `set:` block: each value is a template (or a structure of
    /// templates) rendered against the context, with `result` / `output`
    /// bound to the producing result.  Returns `(key, rendered)` pairs in key
    /// order, the scope prefix still on the key and the value typed JSON
    /// (a `null`, or a template rendering blank, is null: bound with its
    /// type, it reads as undefined the way the server's does, codex r6 #2).
    fn render_set_values(
        &self,
        set_vars: &HashMap<String, serde_json::Value>,
        result: Option<&str>,
        context: &mut ExecutionContext,
    ) -> Result<Vec<(String, serde_json::Value)>> {
        let result_json: Option<serde_json::Value> =
            result.map(|s| serde_json::from_str(s).unwrap_or_else(|_| serde_json::Value::String(s.to_string())));
        let mut saved = Saved::default();
        if let Some(out) = &result_json {
            context.bind_tracked("output", out, &mut saved);
            if out.is_object() && out.get("data").is_none() {
                context.bind_tracked("output.data", out, &mut saved);
            }
        }
        let mut keys: Vec<&String> = set_vars.keys().collect();
        keys.sort();
        let mut out = Vec::with_capacity(keys.len());
        let mut failure = None;
        for key in keys {
            match self.render_json_value(&set_vars[key], context, result_json.as_ref()) {
                Ok(v) => out.push((key.clone(), v)),
                Err(e) => {
                    failure = Some(e.context(format!("set: cannot render `{key}`")));
                    break;
                }
            }
        }
        context.restore(saved);
        match failure {
            Some(e) => Err(e),
            None => Ok(out),
        }
    }

    /// Render a `set:` value the way the server renders step and arc `set:`
    /// (core `TemplateRenderer::render_value`, review r11 #2): every string
    /// leaf is rendered once and typed (`"3"` is the number 3, `"true"` a
    /// boolean, blank null), object keys are rendered too, containers recurse.
    fn render_json_value(
        &self,
        value: &serde_json::Value,
        context: &ExecutionContext,
        result: Option<&serde_json::Value>,
    ) -> Result<serde_json::Value> {
        self.render_value(value, context, result)
    }

    /// Evaluate a step's `next:` with the server's rules
    /// (`evaluator::evaluate_next_transitions`):
    /// - `next: name` / `next: [a, b]`: every name fires;
    /// - `next: [{step, when, args}]`: mode from `step.spec.next_mode`;
    ///   `args` are merged into the target's context as plain keys;
    /// - `next: {spec: {mode}, arcs: [{step, when, set}]}`: mode from the
    ///   router's `spec.mode`, else `step.spec.next_mode`; `set` is rendered
    ///   against this step's context and applied before the target runs.
    ///
    /// Exclusive: the first match wins.  Inclusive: every match fires.
    ///
    /// A target is entered once per evaluation, as on the server, whose
    /// orchestrator skips a step "already dispatched in this pass": of several
    /// matching transitions to the same step (`next: [end, end]`, duplicate
    /// inclusive arcs), the first one runs it with its `args` / `set`; the
    /// later ones are dropped, their `set` never rendered (review r7 #3).
    ///
    /// `completed`: the step ran (not skipped by its `when:`).  The guards of
    /// a completed loop step's transitions see `event.name == "loop.done"`,
    /// as on the server (orchestrate-core `orchestrator.rs`, noetl/ai-meta#84);
    /// the skip chain's do not.
    fn evaluate_next(&self, step: &Step, context: &mut ExecutionContext, completed: bool) -> Result<Vec<Transition>> {
        let loop_done = completed && step.r#loop.is_some();
        let step_mode = step
            .spec
            .as_ref()
            .and_then(|s| s.next_mode.as_deref())
            .map(NextMode::parse)
            .unwrap_or_default();
        let mut out: Vec<Transition> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let chatty = self.chatty();
        let mut first = |target: &str| {
            let new = seen.insert(target.to_string());
            if !new && chatty {
                scrubbed_eprintln!("   ⏭️  Route to {target} already taken in this step's transitions; dropped");
            }
            new
        };
        match &step.next {
            None => {}
            Some(NextSpec::Single(name)) => out.push(Transition {
                step: name.clone(),
                args: None,
                set: Vec::new(),
            }),
            Some(NextSpec::List(names)) => {
                for name in names {
                    if !first(name) {
                        continue;
                    }
                    out.push(Transition {
                        step: name.clone(),
                        args: None,
                        set: Vec::new(),
                    });
                }
            }
            Some(NextSpec::Targets(targets)) => {
                for t in targets {
                    if self.transition_fires(&t.step, t.when.as_deref(), context, loop_done)? {
                        if !first(&t.step) {
                            continue;
                        }
                        out.push(Transition {
                            step: t.step.clone(),
                            args: t.args.clone(),
                            set: Vec::new(),
                        });
                        if step_mode == NextMode::Exclusive {
                            break;
                        }
                    }
                }
            }
            Some(NextSpec::Router(router)) => {
                let mode = router
                    .spec
                    .as_ref()
                    .and_then(|s| s.mode.as_deref())
                    .map(NextMode::parse)
                    .unwrap_or(step_mode);
                for arc in &router.arcs {
                    if self.transition_fires(&arc.step, arc.when.as_deref(), context, loop_done)? {
                        if !first(&arc.step) {
                            continue;
                        }
                        let set = match &arc.set_vars {
                            Some(s) => self.render_set_values(s, None, context)?,
                            None => Vec::new(),
                        };
                        out.push(Transition {
                            step: arc.step.clone(),
                            args: None,
                            set,
                        });
                        if mode == NextMode::Exclusive {
                            break;
                        }
                    }
                }
            }
        }
        if out.is_empty() && step.next.is_some() && self.chatty() {
            scrubbed_eprintln!("   ⏹️  Branch terminated (no matching transition)");
        }
        Ok(out)
    }

    fn transition_fires(
        &self,
        target: &str,
        when: Option<&str>,
        context: &ExecutionContext,
        loop_done: bool,
    ) -> Result<bool> {
        let fires = match when {
            Some(condition) => self.evaluate_guard_at(condition, context, loop_done)?,
            None => true,
        };
        if self.chatty() {
            match (fires, when) {
                (true, Some(c)) => scrubbed_eprintln!("   ✓ Route matched: {} ({})", target, c),
                (true, None) => scrubbed_eprintln!("   ✓ Route: {} (default)", target),
                (false, Some(c)) => scrubbed_eprintln!("   ✗ Route skipped: {} ({})", target, c),
                (false, None) => {}
            }
        }
        Ok(fires)
    }

    /// Deprecated `case:` blocks.  Returns whether a case routed the step (a
    /// matched `then:` or a taken `else:`), which suppresses the step's own
    /// `next:`.
    fn route_cases(
        &self,
        playbook: &LocalPlaybook,
        step_name: &str,
        cases: &[CaseCondition],
        context: &mut ExecutionContext,
    ) -> Result<bool> {
        let mut case_matched = false;
        if self.chatty() {
            scrubbed_eprintln!("   Evaluating {} case conditions...", cases.len());
        }
        for case in cases {
            let (condition_result, condition_display) = match &case.when {
                WhenCondition::Rhai { rhai } => {
                    let result = self.evaluate_rhai_condition(rhai, context)?;
                    (result, format!("rhai: {}...", scrubbed_prefix(rhai, 40).0))
                }
                WhenCondition::Simple { when } => {
                    let result = self.evaluate_guard(when, context)?;
                    (result, when.clone())
                }
            };

            if self.chatty() && !condition_result {
                scrubbed_eprintln!("   ✗ {}", condition_display);
            }

            if condition_result {
                case_matched = true;
                if self.chatty() {
                    scrubbed_eprintln!("   ✓ Condition matched: {}", condition_display);
                }

                // Route the matched case.  The shape was checked when the
                // playbook loaded (typed `ThenBlock`, then
                // `case_then_errors`): non-empty, no `pipe`.
                let routes = match &case.then {
                    ThenBlock::List(steps) => steps.as_slice(),
                    ThenBlock::Single(single) => {
                        if single.pipe.is_some() {
                            anyhow::bail!(
                                "step '{}': case `then: {{pipe: ...}}` cannot run locally and the server rejects `case:`; \
                                 rewrite the `case:` block in the canonical server syntax",
                                step_name
                            );
                        }
                        single.next.as_slice()
                    }
                };
                self.execute_case_routes(playbook, routes, context, NextMode::Exclusive)?;
                break;
            } else if let Some(else_steps) = &case.else_steps {
                // Taking `else` routes the step, like a match: the step's own
                // `next:` must not run as well (noetl/cli#126, issues/01).  As
                // before, later cases are not evaluated.
                case_matched = true;
                if self.chatty() {
                    scrubbed_eprintln!("   ✗ Condition not matched, executing else branch");
                }
                self.execute_case_routes(playbook, else_steps, context, NextMode::Exclusive)?;
                break;
            }
        }
        Ok(case_matched)
    }

    /// Routes inside a deprecated `case:` block (`then:` / `else:`), with the
    /// legacy route forms they allow.
    fn execute_case_routes(
        &self,
        playbook: &LocalPlaybook,
        next_steps: &[NextStep],
        context: &mut ExecutionContext,
        next_mode: NextMode,
    ) -> Result<()> {
        let mut matched: Vec<(String, Option<HashMap<String, serde_yaml::Value>>)> = Vec::new();

        for next in next_steps {
            match next {
                NextStep::Canonical {
                    step,
                    when_condition,
                    args,
                } => {
                    if self.transition_fires(step, when_condition.as_deref(), context, false)? {
                        matched.push((step.clone(), args.clone()));
                        if next_mode == NextMode::Exclusive {
                            break;
                        }
                    }
                }
                NextStep::Conditional { when, then } => {
                    if let Some(condition) = when {
                        if self.evaluate_guard(condition, context)? {
                            self.execute_case_routes(playbook, then, context, next_mode)?;
                            if next_mode == NextMode::Exclusive {
                                return Ok(());
                            }
                        }
                    }
                }
                NextStep::NextAction { next } => {
                    self.execute_case_routes(playbook, next, context, next_mode)?;
                    return Ok(());
                }
            }
        }

        for (step_name, args) in matched {
            if let Some(args) = args {
                for (key, value) in args {
                    let value_str = match value {
                        serde_yaml::Value::String(s) => s.clone(),
                        serde_yaml::Value::Number(n) => n.to_string(),
                        serde_yaml::Value::Bool(b) => b.to_string(),
                        other => serde_yaml::to_string(&other)?.trim().to_string(),
                    };
                    context.set_variable(format!("args.{}", key), value_str);
                }
            }
            self.execute_step(playbook, &step_name, context)?;
        }
        Ok(())
    }

    /// A step `when:` or transition guard as written: rendered exactly once
    /// (review r9 #1).
    fn evaluate_guard(&self, guard: &str, context: &ExecutionContext) -> Result<bool> {
        self.evaluate_guard_at(guard, context, false)
    }

    /// [`Self::evaluate_guard`] with the names the server's guard context
    /// adds (noetl/cli#132, [`ExecutionContext::guard_variables`]);
    /// `loop_done` for the `next:` arcs of a loop step that completed.
    fn evaluate_guard_at(&self, guard: &str, context: &ExecutionContext, loop_done: bool) -> Result<bool> {
        let variables = context.guard_variables(guard, loop_done);
        noetl_executor::condition::evaluate_guard(guard, &variables, &context.step_results)
    }

    #[cfg(test)]
    fn evaluate_condition(&self, condition: &str, context: &ExecutionContext) -> Result<bool> {
        // R-1.1 PR-2b: body extracted to noetl_executor::condition.
        noetl_executor::condition::evaluate_condition(condition, &context.variables)
    }

    /// Evaluate a Rhai expression as a boolean condition
    /// The Rhai code should return a boolean (true/false)
    fn evaluate_rhai_condition(&self, code: &str, context: &ExecutionContext) -> Result<bool> {
        // R-1.1 PR-2b: body extracted to noetl_executor::condition.
        noetl_executor::condition::evaluate_rhai_condition(code, &context.variables)
    }

    /// Run one tool. `retry` is the tool's own `retry:` block (noetl/tools#127):
    /// it is handed to noetl-tools as `ToolConfig.retry` for the kinds that
    /// dispatch through the bridge, and the registry's retry engine applies it.
    /// The CLI has no retry loop of its own, so a retry never runs twice.
    fn execute_tool(
        &self,
        tool: &Tool,
        retry: Option<&noetl_executor::tools_bridge::RetryConfig>,
        context: &mut ExecutionContext,
    ) -> Result<Option<String>> {
        // A bundled playbook: check the tool kind (and the rendered http host
        // below) against the manifest's capabilities. Loose YAML is unchecked.
        if let Some(b) = &self.bundle {
            crate::bundle::caps::check(b, crate::bundle::caps::kind_of(tool), None)?;
        }
        // Set again by a kind whose call has a worker `ToolResult` (the
        // bridged kinds, `noop`); any other kind leaves the server envelope
        // to [`step_envelope`]'s fallback (noetl/cli#131).
        context.tool_result = None;
        match tool {
            Tool::Shell {
                command,
                cmds,
                cwd,
                env,
                timeout_seconds,
                shell,
                capture,
            } => {
                // R-1.1 PR-2c-4: dispatch through the noetl-tools
                // bridge instead of CLI's inline execute_shell_command.
                // `command:` (or a `cmds:` string) is one process, a
                // `cmds:` list one process per entry (noetl/tools#126);
                // the step result is the LAST process's
                // `{exit_code, stdout, stderr}`, the worker's shape
                // (noetl/cli#133).
                //
                // Semantic note: noetl-tools' ShellTool collects
                // stdout + stderr and returns them at completion.
                // The CLI's pre-PR-2c-4 implementation streamed
                // output to the terminal line-by-line.  Long-running
                // shell steps no longer show real-time output;
                // documented in the PR body and on the
                // executor-crate-architecture wiki page.

                // Render each command's template first so the bridge
                // dispatch runs the rendered commands (not the raw
                // templates).
                let rendered_cmds = match cmds {
                    CmdsList::Single(cmd) => CmdsList::Single(self.render_template(cmd, context)?),
                    CmdsList::Multiple(c) => {
                        let mut out = Vec::with_capacity(c.len());
                        for raw in c {
                            out.push(self.render_template(raw, context)?);
                        }
                        CmdsList::Multiple(out)
                    }
                };

                let rendered_command = match command {
                    Some(c) => Some(self.render_template(c, context)?),
                    None => None,
                };
                // `cwd` renders, then resolves against the playbook's
                // directory when relative (as DuckDB / sink paths do).
                let rendered_cwd = match cwd {
                    Some(dir) => {
                        let dir = self.render_template(dir, context)?;
                        match dir.trim() {
                            "" => None,
                            dir => Some(self.resolve_shell_cwd(dir)?.to_string_lossy().into_owned()),
                        }
                    }
                    None => None,
                };
                // Env keys and string values render without the trim and are
                // typed like the server's (see `render_string_map`); the
                // bridge coerces numbers / bools / null to text and refuses
                // objects / arrays.  A value from a credential or the
                // keychain was registered with the scrubber when it resolved;
                // the env map itself is never printed.
                let rendered_env = self.render_string_map(env, context)?;
                let rendered_shell = match shell {
                    Some(sh) => {
                        let sh = self.render_template(sh, context)?;
                        Some(sh.trim().to_string()).filter(|s| !s.is_empty())
                    }
                    None => None,
                };
                let rendered_tool = Tool::Shell {
                    command: rendered_command,
                    cmds: rendered_cmds,
                    cwd: rendered_cwd,
                    env: rendered_env,
                    timeout_seconds: self.render_scalar_option(timeout_seconds, context)?,
                    shell: rendered_shell,
                    capture: self.render_scalar_option(capture, context)?,
                };
                let bridge_ctx = noetl_executor::tools_bridge::BridgeContext {
                    execution_id: 0,
                    step: "<cli-local>",
                    variables: &context.variables,
                    server_url: String::new(),
                    worker_id: None,
                    command_id: None,
                    keychain_auth: None,
                };
                let outcome = tool_io_block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(noetl_executor::tools_bridge::dispatch_with_retry(
                        &rendered_tool,
                        &bridge_ctx,
                        retry,
                    ))
                })?;
                context.tool_result = outcome.worker_result;
                Ok(outcome.result)
            }
            Tool::Python {
                code,
                script,
                args,
                python,
                env,
                timeout_seconds,
                cwd,
            } => {
                // The worker's noetl-tools `PythonTool` semantics; the bridge
                // runs its wrapper in a process group of its own
                // (`tools_bridge::run_python_process`).
                //
                // `code` (and an inline `script.source.code`) renders
                // without a trim and is typed like the server's command
                // builder types every config string (`python_script_string`):
                // blank / `null` is unset (so a `script` source is used), a
                // number / boolean / JSON structure is refused, and code that
                // stays a string runs exactly as rendered.  `args` render
                // typed like the server's command builder (structures kept);
                // `env` like the shell `env:`; `cwd` / `timeout_seconds` like
                // the shell options; `python` and the optional `script`
                // strings typed like the server (blank / `null` is null).
                use noetl_executor::tools_bridge::PythonSourceKind;
                let rendered_code = match code {
                    Some(c) => python_script_string("code", &self.render_verbatim(c, context)?)?,
                    None => None,
                };
                let mut rendered_script = match script {
                    Some(s) => Some(self.render_python_script(s, context)?),
                    None => None,
                };
                if rendered_code.is_none() {
                    match noetl_executor::tools_bridge::python_source_kind(None, rendered_script.as_ref())? {
                        // A relative script path resolves against the
                        // playbook's directory, like a shell `cwd:`.
                        PythonSourceKind::File(path) => {
                            if self.bundle.is_some() {
                                anyhow::bail!(
                                    "kind: python `script.source.type: file` in a bundle is not supported yet: a \
                                     bundle does not carry script files; use `code:`"
                                );
                            }
                            let resolved = self.resolve_shell_cwd(&path)?;
                            if let Some(s) = rendered_script.as_mut() {
                                s.uri = Some(resolved.to_string_lossy().into_owned());
                            }
                        }
                        // A bundle declares the hosts it fetches from.
                        PythonSourceKind::Http(endpoint) => {
                            if let Some(b) = &self.bundle {
                                let host = url::Url::parse(endpoint.trim())
                                    .ok()
                                    .and_then(|u| u.host_str().map(str::to_string));
                                crate::bundle::caps::check(b, "python", Some(host.as_deref()))?;
                            }
                        }
                        PythonSourceKind::Inline(_) | PythonSourceKind::Gcs(_) => {}
                    }
                }
                // `args:` / `input:` like the server's command builder: keys
                // render as text, values typed, and a key or value that stays
                // a string keeps its surrounding whitespace (no trim).
                let mut rendered_args = self.render_string_map(args, context)?;
                // A loop body: the iteration's bindings as globals, over the
                // authored keys and never rendered (a string item holding
                // `{{` stays as is), like the server's command builder.
                if let Some(bindings) = &context.loop_args {
                    rendered_args.extend(bindings.iter().map(|(k, v)| (k.clone(), v.clone())));
                }
                // Typed like the server renders it before `PythonConfig`
                // deserialization: blank / `null` / `None` is no working
                // directory, and a number, boolean or structure is refused
                // instead of resolving to `<playbook>/null` or `<playbook>/7`.
                let rendered_cwd = match cwd {
                    Some(dir) => match noetl_executor::template::typed_value(&self.render_template(dir, context)?) {
                        serde_json::Value::Null => None,
                        serde_json::Value::String(dir) => {
                            Some(self.resolve_shell_cwd(dir.trim())?.to_string_lossy().into_owned())
                        }
                        other => anyhow::bail!("python tool: `cwd:` must be a directory path; got {other}"),
                    },
                    None => None,
                };
                // Typed like the server renders it: blank or `null` is null,
                // which the worker's required `PythonConfig.python` refuses;
                // kept as blank here so the bridge refuses it too
                // (`python_interpreter`) instead of falling back to the
                // default interpreter.  Only an absent `python:` defaults.
                let rendered_python = match python {
                    Some(py) => match noetl_executor::template::typed_value(&self.render_template(py, context)?) {
                        serde_json::Value::Null => Some(String::new()),
                        serde_json::Value::String(p) => Some(p),
                        other => anyhow::bail!("python tool: `python:` must be an interpreter path; got {other}"),
                    },
                    None => None,
                };
                let rendered_tool = Tool::Python {
                    code: rendered_code,
                    script: rendered_script,
                    args: rendered_args,
                    python: rendered_python,
                    env: self.render_string_map(env, context)?,
                    timeout_seconds: self.render_scalar_option(timeout_seconds, context)?,
                    cwd: rendered_cwd,
                };
                let bridge_ctx = noetl_executor::tools_bridge::BridgeContext {
                    execution_id: 0,
                    step: "<cli-local>",
                    variables: &context.variables,
                    server_url: String::new(),
                    worker_id: None,
                    command_id: None,
                    keychain_auth: None,
                };
                let outcome = tool_io_block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(noetl_executor::tools_bridge::dispatch_with_retry(
                        &rendered_tool,
                        &bridge_ctx,
                        retry,
                    ))
                })?;
                context.tool_result = outcome.worker_result;
                Ok(outcome.result)
            }
            Tool::Http {
                method,
                url,
                headers,
                params,
                body,
                json,
                form,
                timeout_seconds,
                follow_redirects,
                response_type,
                expose_response_headers,
                auth,
            } => {
                // R-1.1 PR-2c-5: dispatch through the noetl-tools
                // bridge instead of CLI's inline execute_http_request.
                // The bridge:
                //   - resolves CLI's `AuthConfig` to a Bearer token
                //     via noetl-tools' `GcpAuth` (replaces the
                //     `gcloud auth print-access-token` shellout);
                //   - issues the HTTP request via `reqwest` (replaces
                //     the `curl` subprocess);
                //   - returns the worker's `{status_code, headers, data,
                //     body}` (+ the local `status` alias) as the step
                //     result, and fails the step on a non-2xx response
                //     like the worker (noetl/cli#133).
                //
                // Templates (url, headers, params, body) are rendered
                // here against the CLI's HashMap<String, String>
                // context BEFORE handing the rendered tool to the
                // bridge, so the bridge dispatches against fully
                // expanded values.
                let rendered_url = self.render_template(url, context)?;
                if let Some(b) = &self.bundle {
                    let host = url::Url::parse(&rendered_url)
                        .ok()
                        .and_then(|u| u.host_str().map(str::to_string));
                    crate::bundle::caps::check(b, "http", Some(host.as_deref()))?;
                }

                if self.chatty() {
                    scrubbed_eprintln!("   HTTP {} {}", method, rendered_url);
                }

                // Keys are rendered too, as by the server's command builder
                // (core `TemplateRenderer::render_value`).
                let mut rendered_headers = HashMap::with_capacity(headers.len());
                for (k, v) in headers {
                    rendered_headers.insert(self.render_template(k, context)?, self.render_template(v, context)?);
                }
                let mut rendered_params = HashMap::with_capacity(params.len());
                for (k, v) in params {
                    rendered_params.insert(self.render_template(k, context)?, self.render_template(v, context)?);
                }
                // The body renders like the server's (review r10 #3): keys
                // rendered, each string leaf rendered once and typed
                // (`"{{ count }}"` bound to 3 is the number 3, `"true"` a
                // boolean, a JSON container text the container).
                let rendered_body = match body {
                    Some(b) => Some(self.render_value(b, context, None)?),
                    None => None,
                };

                // `json:` is typed like `body:` but its strings keep their
                // surrounding whitespace, as the worker's command builder
                // leaves them; `form:` keys and string values render the same
                // way (a value typed to null drops the field, noetl-tools
                // coerces numbers / bools to text).
                let rendered_json = json
                    .as_ref()
                    .map(|j| self.render_value_verbatim(j, context))
                    .transpose()?;
                let rendered_form = form.as_ref().map(|f| self.render_string_map(f, context)).transpose()?;

                let rendered_tool = Tool::Http {
                    method: method.clone(),
                    url: rendered_url,
                    headers: rendered_headers,
                    params: rendered_params,
                    body: rendered_body,
                    json: rendered_json,
                    form: rendered_form,
                    timeout_seconds: self.render_scalar_option(timeout_seconds, context)?,
                    follow_redirects: self.render_scalar_option(follow_redirects, context)?,
                    response_type: self.render_scalar_option(response_type, context)?,
                    expose_response_headers: *expose_response_headers,
                    auth: match auth {
                        Some(a) => Some(self.render_http_auth(a, context)?),
                        None => None,
                    },
                };
                // A `bearer` / `api_key` alias not in the local store falls
                // back to the root `keychain:` entry of its name (#186).
                let keychain_auth = self.resolve_auth_keychain(&rendered_tool, context)?;
                let bridge_ctx = noetl_executor::tools_bridge::BridgeContext {
                    execution_id: 0,
                    step: "<cli-local>",
                    variables: &context.variables,
                    server_url: String::new(),
                    worker_id: None,
                    command_id: None,
                    keychain_auth: Some(&keychain_auth),
                };
                let outcome = tool_io_block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(noetl_executor::tools_bridge::dispatch_with_retry(
                        &rendered_tool,
                        &bridge_ctx,
                        retry,
                    ))
                })?;
                if self.chatty() {
                    if let Some(ref r) = outcome.result {
                        let preview = match scrubbed_prefix(r, 200) {
                            (head, true) => format!("{}... ({} bytes)", head, r.len()),
                            (head, false) => head,
                        };
                        scrubbed_eprintln!("   Response: {}", preview);
                    }
                }
                context.tool_result = outcome.worker_result;
                Ok(outcome.result)
            }
            Tool::Playbook {
                path,
                args,
                input,
                return_result,
                result_step,
            } => {
                // R-1.1 PR-2c-7: per § H.10, `Tool::Playbook` is
                // the recursion case of the CLI's tree walker —
                // the sub-playbook is dispatched through another
                // `PlaybookRunner` in-process, not through the
                // noetl-tools registry.  The bridge dispatch arm
                // bails loudly if anyone tries to route this kind
                // through it.
                //
                // Building the child's workload overrides (DSL v2
                // `input:` or DSL v1 `args:`, rendered against the
                // parent) lives in the executor as
                // `noetl_executor::tools_bridge::sub_playbook_workload`;
                // the child merges them over its defaults.
                let rendered_path = self.render_template(path, context)?;
                let (playbook_path, child_bundle) = self.resolve_child(&rendered_path)?;

                if self.chatty() {
                    scrubbed_eprintln!("   Executing sub-playbook: {}", playbook_path.display());
                }

                // The input is the child's workload overrides; the child
                // merges them over its own defaults and binds every alias.
                let overrides = noetl_executor::tools_bridge::sub_playbook_workload(args, input, |t| {
                    self.render_template(t, context)
                })?;

                // Propagate quiet to sub-playbooks so they're consistently
                // silent; deliberately do NOT propagate emit_json — we
                // only want one structured envelope (the top-level run's)
                // on stdout. Sub-playbook outcomes are folded into the
                // parent's step_results via the caller's code below.
                let sub_runner = PlaybookRunner::new(playbook_path)
                    .with_inherited_context(context)
                    .with_workload(overrides)
                    .with_verbose(self.verbose)
                    .with_quiet(self.quiet)
                    .with_strict(self.strict)
                    .with_bundle(child_bundle);
                let sub_outcome = sub_runner.run_unscrubbed()?;

                if !*return_result {
                    if result_step.is_some() && !self.quiet {
                        scrubbed_eprintln!("   ⚠️  `result_step` is ignored without `return_result: true`");
                    }
                    // The worker's async start: noetl-tools `PlaybookTool`
                    // returns `ToolResult::success({status, execution_id,
                    // path, async: true})` (status the server's start
                    // response, `started` for a fresh execution), which is
                    // the step's result (`call.*`, `call.data.*`, a pipeline
                    // task's value) as well as its envelope data (codex r3
                    // #1).  The deterministic fields are mirrored, the
                    // server-only child `execution_id` (data) and
                    // `child_execution_id` (ToolResult) left out: the child
                    // ran in-process (`dsl::aliases` reports reading them).
                    let data = async_call_data(&rendered_path);
                    let text = data.to_string();
                    context.tool_result = Some(success_tool_result(data));
                    return Ok(Some(text));
                }
                let rendered_step = match result_step {
                    Some(s) => Some(self.render_template(s, context)?),
                    None => None,
                };
                let result = child_result(&sub_outcome, rendered_step.as_deref())?;
                // The child's result typed (a string stays a string).
                if let Some(text) = &result {
                    let step = rendered_step
                        .as_deref()
                        .or(sub_outcome.executed_steps.last().map(String::as_str));
                    let value = typed_step_value(&sub_runner.final_envelopes(), step, text);
                    context.tool_result = Some(success_tool_result(value));
                }
                Ok(result)
            }
            Tool::DuckDb {
                db,
                command,
                query,
                params,
            } => {
                // R-1.1 PR-2c-6: dispatch through the noetl-tools
                // bridge instead of CLI's inline execute_duckdb_query.
                //
                // The CLI keeps owning:
                //  - playbook-relative path resolution
                //    (`resolve_duckdb_path`), and
                //  - the parent-directory `mkdir -p` step that the
                //    bridge does NOT replicate (noetl-tools' DuckdbTool
                //    just opens the path as-given).
                //
                // The bridge owns the query execution; the step result
                // is the tool's `{columns, rows, row_count}` /
                // `{affected_rows}`, the worker's shape (noetl/cli#133).
                let rendered_db = self.render_template(db, context)?;
                let db_path = self.resolve_duckdb_path(&rendered_db)?;

                if self.chatty() {
                    scrubbed_eprintln!("   DuckDB: {}", db_path.display());
                }

                // `command:` (canonical) or `query:` (alias), exactly one:
                // a step without SQL is an error, not a successful no-op.
                let sql = noetl_executor::tools_bridge::duckdb_sql(command.as_deref(), query.as_deref())?;
                let rendered_query = self.render_template(sql, context)?;
                // Params render once, typed like the server's command
                // builder: `{{ n }}` bound to 3 is the number 3.
                let rendered_params: Vec<serde_json::Value> = params
                    .iter()
                    .map(|p| self.render_value(p, context, None))
                    .collect::<Result<Vec<_>>>()?;

                // Ensure parent directory exists — matches the CLI's
                // pre-PR-2c-6 behaviour where `execute_duckdb_query`
                // ran `fs::create_dir_all(parent)` before opening
                // the connection.
                if let Some(parent) = db_path.parent() {
                    fs::create_dir_all(parent)?;
                }

                let db_path_str = db_path.to_str().context("DuckDB path is not valid UTF-8")?.to_string();
                let rendered_tool = Tool::DuckDb {
                    db: db_path_str,
                    command: Some(rendered_query),
                    query: None,
                    params: rendered_params,
                };
                let bridge_ctx = noetl_executor::tools_bridge::BridgeContext {
                    execution_id: 0,
                    step: "<cli-local>",
                    variables: &context.variables,
                    server_url: String::new(),
                    worker_id: None,
                    command_id: None,
                    keychain_auth: None,
                };
                let outcome = tool_io_block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(noetl_executor::tools_bridge::dispatch_with_retry(
                        &rendered_tool,
                        &bridge_ctx,
                        retry,
                    ))
                })?;
                context.tool_result = outcome.worker_result;
                Ok(outcome.result)
            }
            Tool::Postgres {
                command,
                query,
                params,
                auth,
                credential,
                connection_string,
                host,
                port,
                database,
                user,
                password,
                schema,
                as_objects,
            } => {
                // noetl/cli#145: noetl-tools' PostgresTool through the bridge,
                // the code the worker runs.  The CLI renders the step once (as
                // the server's command builder does); the bridge resolves the
                // connection (credential alias / explicit fields / PG* env)
                // and hands the tool the rendered values verbatim.
                let sql = noetl_executor::tools_bridge::postgres_sql(command.as_deref(), query.as_deref())?;
                let rendered_query = self.render_template(sql, context)?;
                // Params render once as text, never retyped (noetl/cli#145
                // review): a YAML string binds byte for byte ("007" stays
                // "007", a JSON text keeps its exact bytes); only a native
                // YAML number / boolean / null keeps its type.  See
                // `tools_bridge::postgres_render_params`.
                let rendered_params = noetl_executor::tools_bridge::postgres_render_params(
                    params,
                    &context.variables,
                    &context.step_results,
                )?;
                let opt = |v: &Option<String>| -> Result<Option<String>> {
                    v.as_ref().map(|s| self.render_template(s, context)).transpose()
                };
                // A password or connection string is data to its last byte:
                // rendered without the trim the other fields get, and left
                // untouched when it holds no `{{` (noetl/cli#145).
                let opt_secret =
                    |v: &Option<noetl_executor::playbook::SecretString>| self.render_secret(v.as_ref(), context);
                // `as_objects:` may be a template; the bridge checks the
                // rendered value is a boolean.
                let rendered_as_objects = match as_objects {
                    Some(serde_json::Value::String(s)) => {
                        Some(serde_json::Value::String(self.render_template(s, context)?))
                    }
                    other => other.clone(),
                };
                let rendered_port = match port {
                    Some(serde_yaml::Value::String(s)) => {
                        Some(serde_yaml::Value::String(self.render_template(s, context)?))
                    }
                    other => other.clone(),
                };
                let rendered_auth = opt(auth)?;
                let rendered_credential = opt(credential)?;
                let rendered_connection_string = opt_secret(connection_string)?;
                let rendered_password = opt_secret(password)?;
                // Registered as soon as they are rendered, BEFORE anything
                // below can print or fail with them (the connection-source
                // check, the chatty line, a connect error).
                if let Some(cs) = &rendered_connection_string {
                    noetl_executor::local_credentials::register_credential_value(cs.expose());
                }
                if let Some(pw) = &rendered_password {
                    noetl_executor::secret_scrubber::register(pw.expose());
                }
                // Validated before anything is printed: an alias is shown
                // only once it is known to be an alias (never a DSN pasted
                // into `auth:`).  With `connection_string:` the aliases and
                // explicit fields are ignored, as on the worker (`noetl dsl
                // validate` names them as a local_runtime finding).
                let source = noetl_executor::tools_bridge::postgres_connection_source(
                    rendered_auth.as_deref(),
                    rendered_credential.as_deref(),
                    rendered_connection_string.as_ref().map(|s| s.expose()),
                )?;
                if self.chatty() {
                    scrubbed_eprintln!("   Postgres: {}", source);
                }
                let rendered_tool = Tool::Postgres {
                    command: Some(rendered_query),
                    query: None,
                    params: rendered_params,
                    auth: rendered_auth,
                    credential: rendered_credential,
                    connection_string: rendered_connection_string,
                    host: opt(host)?,
                    port: rendered_port,
                    database: opt(database)?,
                    user: opt(user)?,
                    password: rendered_password,
                    schema: opt(schema)?,
                    as_objects: rendered_as_objects,
                };
                // `auth:` / `credential:` not in the local store falls back to
                // the root `keychain:` entry of its name (#186).
                let keychain_auth = self.resolve_auth_keychain(&rendered_tool, context)?;
                let bridge_ctx = noetl_executor::tools_bridge::BridgeContext {
                    execution_id: 0,
                    step: "<cli-local>",
                    variables: &context.variables,
                    server_url: String::new(),
                    worker_id: None,
                    command_id: None,
                    keychain_auth: Some(&keychain_auth),
                };
                let outcome = tool_io_block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(noetl_executor::tools_bridge::dispatch_with_retry(
                        &rendered_tool,
                        &bridge_ctx,
                        retry,
                    ))
                })?;
                context.tool_result = outcome.worker_result;
                Ok(outcome.result)
            }
            Tool::Auth {
                provider,
                scopes,
                project,
            } => {
                // R-1.1 PR-2c-5: token resolution moved onto
                // `resolve_auth_to_bearer` (shared with Tool::Http).
                // R-1.1 PR-2c-8: the context-update side-effects
                // (setting `auth.project`, `auth.token`,
                // `auth.provider`) moved onto `auth_context_updates`
                // so the CLI and any future caller agree on which
                // keys to set and in what order.
                //
                // `Tool::Auth` intentionally does NOT dispatch
                // through `dispatch_via_registry` — the bridge's
                // dispatch arm bails to make misuse loud.  See the
                // executor-crate-architecture wiki page for the
                // architectural rationale.
                if self.chatty() {
                    scrubbed_eprintln!("   Auth: provider={}", provider);
                }

                let rendered_project = match project {
                    Some(proj) => Some(self.render_template(proj, context)?),
                    None => None,
                };
                let auth_cfg = noetl_executor::playbook::AuthConfig {
                    provider: provider.clone(),
                    scopes: scopes.clone(),
                    ..Default::default()
                };
                let token = tool_io_block_in_place(|| {
                    tokio::runtime::Handle::current()
                        .block_on(noetl_executor::tools_bridge::resolve_auth_to_bearer(&auth_cfg))
                })?;

                for (key, value) in
                    noetl_executor::tools_bridge::auth_context_updates(provider, &token, rendered_project.as_deref())
                {
                    context.set_variable(key, value);
                }

                context.tool_result = Some(success_tool_result(serde_json::Value::String(token.clone())));
                Ok(Some(token))
            }
            Tool::Sink { target, format } => {
                // R-1.1 PR-2c-8: format conversion + CSV emission
                // moved onto `format_sink_payload` (which delegates
                // to `json_to_csv` for the CSV path) so the CLI's
                // pre-PR-2c-8 behaviour is preserved verbatim and
                // the logic is independently testable.
                //
                // Each sink target (File, DuckDb, Gcs) stays inline:
                // - File: one-line `fs::write`.
                // - DuckDb: complex `INSERT FROM read_json_auto`
                //   with a single-object fallback (no noetl-tools
                //   equivalent; § H.10-style finding).
                // - Gcs: gsutil shellout (no noetl-tools equivalent
                //   for cloud-storage targets; follow-up to migrate
                //   to `object_store` per § H.4 is tracked
                //   separately).
                // The sink writes the result of the most recently
                // completed step. `step_results` is a HashMap, so
                // `.values().last()` picked an arbitrary step's result
                // once two or more steps had produced one.
                //
                // A sink persists outside the run: it gets a SCRUBBED copy of
                // the payload (structurally when it is a JSON document, so the
                // written JSON / YAML / CSV stays valid).  The step data in
                // `context` stays intact.  A rendered DESTINATION (path, db,
                // table, bucket) holding a secret is refused instead of being
                // written to a `[REDACTED]`-named location; only printed text
                // is scrubbed.
                use noetl_executor::secret_scrubber::scrub_json_text;
                let data = scrub_json_text(&context.last_result().unwrap_or_default()).into_owned();
                let formatted_data = noetl_executor::tools_bridge::format_sink_payload(format, &data)?;

                let written = match target {
                    SinkTarget::File { path } => {
                        let rendered_path = sink_target(self.render_template(path, context)?)?;
                        let file_path = self.resolve_sink_path(&rendered_path)?;

                        if self.chatty() {
                            scrubbed_eprintln!("   Sink to file: {}", file_path.display());
                        }

                        // Create parent directories if needed
                        if let Some(parent) = file_path.parent() {
                            fs::create_dir_all(parent)?;
                        }
                        fs::write(&file_path, &formatted_data)?;
                        format!("Written to {}", file_path.display())
                    }
                    SinkTarget::DuckDb { db, table } => {
                        let rendered_db = sink_target(self.render_template(db, context)?)?;
                        let rendered_table = sink_target(self.render_template(table, context)?)?;
                        let db_path = self.resolve_duckdb_path(&rendered_db)?;

                        if self.chatty() {
                            scrubbed_eprintln!("   Sink to DuckDB: {} -> {}", db_path.display(), rendered_table);
                        }

                        self.sink_to_duckdb(&db_path, &rendered_table, &data)?;
                        format!("Inserted into {}", rendered_table)
                    }
                    SinkTarget::Gcs { bucket, path } => {
                        let rendered_bucket = sink_target(self.render_template(bucket, context)?)?;
                        let rendered_path = sink_target(self.render_template(path, context)?)?;
                        let gcs_uri = format!("gs://{}/{}", rendered_bucket, rendered_path);

                        if self.chatty() {
                            scrubbed_eprintln!("   Sink to GCS: {}", gcs_uri);
                        }

                        // R-3, noetl/ai-meta#31: replaced `gsutil cp` subprocess
                        // with `object_store` crate via the executor bridge helper.
                        // Auth flows through ADC / workload-identity — same chain as
                        // `resolve_auth_to_bearer` and the former gsutil call.
                        tool_io_block_in_place(|| {
                            tokio::runtime::Handle::current().block_on(noetl_executor::tools_bridge::gcs_upload(
                                &rendered_bucket,
                                &rendered_path,
                                &formatted_data,
                            ))
                        })?;
                        format!("Uploaded to {}", gcs_uri)
                    }
                };
                // The sink's message, a string in the worker `ToolResult`.
                context.tool_result = Some(success_tool_result(serde_json::Value::String(written.clone())));
                Ok(Some(written))
            }
            Tool::Rhai { code, args } => {
                // Render templates in args + code (same as pre-R-1.1
                // behaviour — the bridge runs against rendered input).
                let mut rendered_args: HashMap<String, String> = HashMap::new();
                for (key, template) in args {
                    let value = self.render_template(template, context)?;
                    rendered_args.insert(key.clone(), value);
                }
                let rendered_code = self.render_template(code, context)?;

                if self.chatty() {
                    scrubbed_eprintln!("   🦀 Executing Rhai script");
                }

                // R-1.1 PR-2c-3: dispatch through the noetl-tools
                // bridge instead of the CLI's inline execute_rhai_script.
                // The async bridge dispatch is invoked from this sync
                // function via block_in_place + Handle::current().
                let rendered_tool = Tool::Rhai {
                    code: rendered_code,
                    args: rendered_args,
                };
                let bridge_ctx = noetl_executor::tools_bridge::BridgeContext {
                    execution_id: 0, // CLI local mode doesn't carry a snowflake id
                    step: "<cli-local>",
                    variables: &context.variables,
                    server_url: String::new(),
                    worker_id: None,
                    command_id: None,
                    keychain_auth: None,
                };
                let outcome = tool_io_block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(noetl_executor::tools_bridge::dispatch_with_retry(
                        &rendered_tool,
                        &bridge_ctx,
                        retry,
                    ))
                })?;
                context.tool_result = outcome.worker_result;
                Ok(outcome.result)
            }
            Tool::Provider {
                provider,
                runtime,
                action,
                service,
                dry_run,
                input,
                poll,
                endpoint,
                stack,
                confirm,
                reconcile,
                known_desired,
                guard,
                auth,
            } => {
                // Render every template in the provider block with the CLI's
                // renderer first (same contract as the http / rhai arms — the
                // bridge dispatches against already-rendered input), then hand
                // the rendered Tool::Provider to the noetl-tools ProviderTool
                // via the bridge.  The tool owns plan/apply + LRO polling; the
                // CLI local runtime runs the identical tool the worker does.
                let rendered_dry_run = match dry_run {
                    Some(v) => Some(self.render_yaml_value(v, context)?),
                    None => None,
                };
                let rendered_input = match input {
                    Some(v) => Some(self.render_yaml_value(v, context)?),
                    None => None,
                };
                let rendered_poll = match poll {
                    Some(v) => Some(self.render_yaml_value(v, context)?),
                    None => None,
                };
                let rendered_auth = match auth {
                    Some(v) => Some(self.render_yaml_value(v, context)?),
                    None => None,
                };
                let rendered_service = match service {
                    Some(s) => Some(self.render_template(s, context)?),
                    None => None,
                };
                let rendered_endpoint = match endpoint {
                    Some(v) => Some(self.render_yaml_value(v, context)?),
                    None => None,
                };
                let rendered_stack = match stack {
                    Some(s) => Some(self.render_template(s, context)?),
                    None => None,
                };
                let rendered_confirm = match confirm {
                    Some(s) => Some(self.render_template(s, context)?),
                    None => None,
                };
                let rendered_reconcile = match reconcile {
                    Some(s) => Some(self.render_template(s, context)?),
                    None => None,
                };
                let rendered_known_desired = match known_desired {
                    Some(v) => Some(self.render_yaml_value(v, context)?),
                    None => None,
                };
                let rendered_guard = match guard {
                    Some(v) => Some(self.render_yaml_value(v, context)?),
                    None => None,
                };

                if self.chatty() {
                    scrubbed_eprintln!("   ☁️  Executing provider action: {}", action);
                }

                let rendered_tool = Tool::Provider {
                    provider: self.render_template(provider, context)?,
                    runtime: match runtime {
                        Some(r) => Some(self.render_template(r, context)?),
                        None => None,
                    },
                    action: self.render_template(action, context)?,
                    service: rendered_service,
                    dry_run: rendered_dry_run,
                    input: rendered_input,
                    poll: rendered_poll,
                    endpoint: rendered_endpoint,
                    stack: rendered_stack,
                    confirm: rendered_confirm,
                    reconcile: rendered_reconcile,
                    known_desired: rendered_known_desired,
                    guard: rendered_guard,
                    auth: rendered_auth,
                };
                let bridge_ctx = noetl_executor::tools_bridge::BridgeContext {
                    execution_id: 0, // CLI local mode doesn't carry a snowflake id
                    step: "<cli-local>",
                    variables: &context.variables,
                    server_url: String::new(),
                    worker_id: None,
                    command_id: None,
                    keychain_auth: None,
                };
                let outcome = tool_io_block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(noetl_executor::tools_bridge::dispatch_with_retry(
                        &rendered_tool,
                        &bridge_ctx,
                        retry,
                    ))
                })?;
                // Git-backed state sink: persist the applied ownership fact.
                // `outcome.result` is a JSON-serialized string; parse it, then
                // `append_applied_fact` skips planned/dry-run outcomes (so a plan
                // run writes nothing).
                if let (Some(out), Some(data_str)) = (&self.facts_out, outcome.result.as_ref()) {
                    write_facts_out(out, data_str)?;
                }
                context.tool_result = outcome.worker_result;
                Ok(outcome.result)
            }
            Tool::Agent {
                framework,
                model,
                prompt,
                system,
                max_turns,
                max_tokens,
                temperature,
                endpoint,
                tools,
                auth,
                claude_bin,
                allowed_tools,
                mcp_config,
                workdir,
                thinking,
                effort,
                prompt_cache,
                mcp_servers,
                agents,
                remote,
                input,
            } => {
                // The runner drives the noetl-tools AgentSession turn by turn:
                // each model turn is one async call, and every tool the model
                // asks for runs here as a sub-playbook BETWEEN turns — outside
                // any block_on, the same way `Tool::Playbook` recurses.
                let rendered_tool = Tool::Agent {
                    framework: self.render_template(framework, context)?,
                    model: self.render_template(model, context)?,
                    prompt: self.render_template(prompt, context)?,
                    system: match system {
                        Some(s) => Some(self.render_template(s, context)?),
                        None => None,
                    },
                    max_turns: *max_turns,
                    max_tokens: *max_tokens,
                    temperature: *temperature,
                    endpoint: match endpoint {
                        Some(e) => Some(self.render_template(e, context)?),
                        None => None,
                    },
                    tools: match tools {
                        Some(t) => Some(self.render_yaml_typed(t, context)?),
                        None => None,
                    },
                    auth: match auth {
                        Some(a) => Some(self.render_yaml_typed(a, context)?),
                        None => None,
                    },
                    claude_bin: match claude_bin {
                        Some(b) => Some(self.render_template(b, context)?),
                        None => None,
                    },
                    allowed_tools: allowed_tools.clone(),
                    mcp_config: match mcp_config {
                        Some(m) => Some(
                            m.iter()
                                .map(|p| self.render_template(p, context))
                                .collect::<Result<Vec<_>>>()?,
                        ),
                        None => None,
                    },
                    workdir: match workdir {
                        Some(w) => Some(self.render_template(w, context)?),
                        None => None,
                    },
                    thinking: match thinking {
                        Some(t) => Some(self.render_template(t, context)?),
                        None => None,
                    },
                    effort: match effort {
                        Some(e) => Some(self.render_template(e, context)?),
                        None => None,
                    },
                    prompt_cache: *prompt_cache,
                    mcp_servers: match mcp_servers {
                        Some(v) => Some(self.render_yaml_typed(v, context)?),
                        None => None,
                    },
                    agents: match agents {
                        Some(v) => Some(self.render_yaml_typed(v, context)?),
                        None => None,
                    },
                    remote: match remote {
                        Some(v) => Some(self.render_yaml_typed(v, context)?),
                        None => None,
                    },
                    input: match input {
                        Some(v) => Some(self.render_yaml_typed(v, context)?),
                        None => None,
                    },
                };
                let bridge_ctx = noetl_executor::tools_bridge::BridgeContext {
                    execution_id: 0,
                    step: "<cli-local>",
                    variables: &context.variables,
                    server_url: String::new(),
                    worker_id: None,
                    command_id: None,
                    keychain_auth: None,
                };
                let mut session = tool_io_block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(noetl_executor::tools_bridge::start_agent_session(
                        &rendered_tool,
                        &bridge_ctx,
                    ))
                })?;

                if self.chatty() {
                    scrubbed_eprintln!(
                        "   🤖 Agent: {} ({} tools)",
                        session.config().model,
                        session.config().tools.len()
                    );
                }

                loop {
                    let turn =
                        tool_io_block_in_place(|| tokio::runtime::Handle::current().block_on(session.next_turn()))
                            .map_err(|e| anyhow::anyhow!("agent turn failed: {}", e))?;

                    match turn {
                        noetl_tools::tools::AgentTurn::Final(value) => {
                            if self.chatty() {
                                scrubbed_eprintln!("   Agent finished after {} turn(s)", session.turns());
                            }
                            let text = serde_json::to_string(&value)?;
                            context.tool_result = Some(success_tool_result(value));
                            return Ok(Some(text));
                        }
                        noetl_tools::tools::AgentTurn::ToolCalls(calls) => {
                            let mut outputs = Vec::with_capacity(calls.len());
                            for call in &calls {
                                // `mcp_servers:` / `agents:` calls are answered by
                                // the session itself (the same code the worker
                                // runs); `tools:` calls run here as sub-playbooks.
                                let sourced = tool_io_block_in_place(|| {
                                    tokio::runtime::Handle::current().block_on(session.run_source_tool(call))
                                });
                                outputs.push(match sourced {
                                    Some(out) => out,
                                    None => self.run_agent_tool_call(&session, call, context),
                                });
                            }
                            session.submit_tool_results(outputs);
                        }
                    }
                }
            }
            Tool::Mcp {
                endpoint,
                server,
                method,
                tool,
                arguments,
                params,
                timeout,
                headers,
                auth,
                on_provider_error,
                protocol_version,
            } => {
                let opt = |v: &Option<String>| -> Result<Option<String>> {
                    v.as_ref().map(|s| self.render_template(s, context)).transpose()
                };
                let yaml = |v: &Option<serde_yaml::Value>| -> Result<Option<serde_yaml::Value>> {
                    v.as_ref().map(|y| self.render_yaml_typed(y, context)).transpose()
                };
                let endpoint = opt(endpoint)?;
                // Any non-empty endpoint is used as-is (only an unset or empty
                // one falls back to NOETL_MCP_*), so check every one. One the
                // URL parser can't read has no host and needs `*`.
                if let (Some(b), Some(ep)) = (&self.bundle, endpoint.as_deref()) {
                    if !ep.trim().is_empty() {
                        let host = url::Url::parse(ep.trim())
                            .ok()
                            .and_then(|u| u.host_str().map(str::to_string));
                        crate::bundle::caps::check(b, "mcp", Some(host.as_deref()))?;
                    }
                }
                let rendered_tool = Tool::Mcp {
                    endpoint,
                    server: opt(server)?,
                    method: opt(method)?,
                    tool: opt(tool)?,
                    arguments: yaml(arguments)?,
                    params: yaml(params)?,
                    timeout: yaml(timeout)?,
                    headers: yaml(headers)?,
                    auth: yaml(auth)?,
                    on_provider_error: opt(on_provider_error)?,
                    protocol_version: opt(protocol_version)?,
                };
                if self.chatty() {
                    scrubbed_eprintln!(
                        "   🔌 MCP {} {}",
                        match &rendered_tool {
                            Tool::Mcp { method, .. } => method.as_deref().unwrap_or("tools/call"),
                            _ => "",
                        },
                        match &rendered_tool {
                            Tool::Mcp { tool, .. } => tool.as_deref().unwrap_or(""),
                            _ => "",
                        }
                    );
                }
                let keychain_auth = self.resolve_auth_keychain(&rendered_tool, context)?;
                let bridge_ctx = noetl_executor::tools_bridge::BridgeContext {
                    execution_id: 0,
                    step: "<cli-local>",
                    variables: &context.variables,
                    server_url: String::new(),
                    worker_id: None,
                    command_id: None,
                    keychain_auth: Some(&keychain_auth),
                };
                let outcome = tool_io_block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(noetl_executor::tools_bridge::dispatch_with_retry(
                        &rendered_tool,
                        &bridge_ctx,
                        retry,
                    ))
                })?;
                context.tool_result = outcome.worker_result;
                Ok(outcome.result)
            }
            Tool::Subscription {
                source,
                operation,
                auth,
                batch,
                timeout_ms,
                ack,
                ack_ids,
                nack_delay_ms,
                url,
                user,
                password,
                token,
                stream,
                consumer,
                subscription,
                endpoint,
                brokers,
                topic,
                group,
                every,
                immediate,
                payload,
                project,
                data,
                data_encoding,
                attributes,
                ordering_key,
                messages,
                ack_id,
                ack_deadline_seconds,
            } => {
                let opt = |v: &Option<String>| -> Result<Option<String>> {
                    v.as_ref().map(|s| self.render_template(s, context)).transpose()
                };
                let yaml = |v: &Option<serde_yaml::Value>| -> Result<Option<serde_yaml::Value>> {
                    v.as_ref().map(|y| self.render_yaml_typed(y, context)).transpose()
                };
                // Secrets are data to their last byte (as for postgres).
                let secret =
                    |v: &Option<noetl_executor::playbook::SecretString>| self.render_secret(v.as_ref(), context);
                let rendered_tool = Tool::Subscription {
                    source: self.render_template(source, context)?,
                    operation: opt(operation)?,
                    auth: opt(auth)?,
                    batch: yaml(batch)?,
                    timeout_ms: yaml(timeout_ms)?,
                    ack: yaml(ack)?,
                    ack_ids: yaml(ack_ids)?,
                    nack_delay_ms: yaml(nack_delay_ms)?,
                    url: opt(url)?,
                    user: opt(user)?,
                    password: secret(password)?,
                    token: secret(token)?,
                    stream: opt(stream)?,
                    consumer: opt(consumer)?,
                    subscription: opt(subscription)?,
                    endpoint: opt(endpoint)?,
                    brokers: yaml(brokers)?,
                    topic: opt(topic)?,
                    group: opt(group)?,
                    every: yaml(every)?,
                    immediate: yaml(immediate)?,
                    payload: yaml(payload)?,
                    project: opt(project)?,
                    data: yaml(data)?,
                    data_encoding: opt(data_encoding)?,
                    attributes: yaml(attributes)?,
                    ordering_key: opt(ordering_key)?,
                    messages: yaml(messages)?,
                    ack_id: opt(ack_id)?,
                    ack_deadline_seconds: yaml(ack_deadline_seconds)?,
                };
                if self.chatty() {
                    if let Tool::Subscription { source, operation, .. } = &rendered_tool {
                        scrubbed_eprintln!(
                            "   📬 Subscription {} {}",
                            source,
                            operation.as_deref().unwrap_or("poll")
                        );
                    }
                }
                let keychain_auth = self.resolve_auth_keychain(&rendered_tool, context)?;
                let bridge_ctx = noetl_executor::tools_bridge::BridgeContext {
                    execution_id: 0,
                    step: "<cli-local>",
                    variables: &context.variables,
                    server_url: String::new(),
                    worker_id: None,
                    command_id: None,
                    keychain_auth: Some(&keychain_auth),
                };
                let outcome = tool_io_block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(noetl_executor::tools_bridge::dispatch_with_retry(
                        &rendered_tool,
                        &bridge_ctx,
                        retry,
                    ))
                })?;
                // noetl-tools 6.4.0: a Pub/Sub poll whose own acknowledge
                // failed still succeeds, with `acked: false`, the `ack_ids`
                // and an `ack_error`; a step `retry:` does not cover it.
                if let Some(reason) = outcome
                    .result
                    .as_deref()
                    .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
                    .and_then(|v| v.get("ack_error").and_then(|e| e.as_str().map(str::to_string)))
                {
                    let reason = noetl_executor::secret_scrubber::scrub_string(reason);
                    tracing::warn!(error = %reason, "subscription poll: in-drain ack failed; the messages are un-acked and will be redelivered");
                    if self.chatty() {
                        scrubbed_eprintln!(
                            "   ⚠ Subscription poll: the in-drain ack failed ({reason}); the messages are un-acked and will be redelivered"
                        );
                    }
                }
                context.tool_result = outcome.worker_result;
                Ok(outcome.result)
            }
            Tool::Noop { message, result } => {
                // The worker's NoopTool: render `message` / `result`, return
                // the explicit result or `{status: "ok", message}`.
                let message = message.as_ref().map(|m| self.render_template(m, context)).transpose()?;
                let result = match result {
                    Some(r) => Some(serde_json::to_value(self.render_yaml_typed(r, context)?)?),
                    None => None,
                };
                // The worker's `ToolResult::success(<noop result>)`: no
                // streams, and a string result stays a string in `data`.
                let value = noetl_executor::tools_bridge::noop_result(message.as_deref(), result);
                context.tool_result = Some(success_tool_result(value.clone()));
                Ok(match value {
                    serde_json::Value::String(s) => Some(s),
                    other => Some(other.to_string()),
                })
            }
            Tool::Wasm {
                module,
                plugin,
                entry,
                input,
            } => {
                if module.is_some() && plugin.is_some() {
                    anyhow::bail!("kind: wasm takes `module:` (local) or `plugin:` (distributed), not both");
                }
                let Some(module) = module else {
                    if plugin.is_some() {
                        anyhow::bail!(
                            "kind: wasm with `plugin:` names a module in the server's plug-in registry; \
                             on the local runtime give `module: <file.wasm>` (or run with --runtime distributed)"
                        );
                    }
                    anyhow::bail!("kind: wasm needs `module: <file.wasm>` on the local runtime");
                };
                if self.bundle.is_some() {
                    anyhow::bail!("kind: wasm in a bundle is not supported yet: a bundle does not carry module files");
                }
                let module = self.render_template(module, context)?;
                let entry = match entry {
                    Some(e) => self.render_template(e, context)?,
                    None => "run".to_string(),
                };
                let input = match input {
                    Some(v) => serde_json::to_vec(&serde_json::to_value(self.render_yaml_typed(v, context)?)?)?,
                    None => Vec::new(),
                };
                let path = self.resolve_playbook_path(&module)?;
                if self.chatty() {
                    scrubbed_eprintln!("   WASM {} ({entry})", path.display());
                }
                let value = tool_io_block_in_place(|| crate::wasm_step::run_file(&path, &entry, &input))?;
                // Typed: a text output stays a string in `data`.
                context.tool_result = Some(success_tool_result(value.clone()));
                Ok(Some(match value {
                    serde_json::Value::String(s) => s,
                    other => other.to_string(),
                }))
            }
            Tool::ObjectStore { auth, content, fields } => {
                let rendered_tool = self.render_object_store(auth.as_ref(), content.as_ref(), fields, context)?;
                if self.chatty() {
                    if let Tool::ObjectStore { fields, .. } = &rendered_tool {
                        let text = |k: &str| fields.0.get(k).and_then(|v| v.as_str()).unwrap_or_default();
                        scrubbed_eprintln!("   Object store: {} {}", text("provider"), text("operation"));
                    }
                }
                let keychain_auth = self.resolve_auth_keychain(&rendered_tool, context)?;
                let bridge_ctx = noetl_executor::tools_bridge::BridgeContext {
                    execution_id: 0,
                    step: "<cli-local>",
                    variables: &context.variables,
                    server_url: String::new(),
                    worker_id: None,
                    command_id: None,
                    keychain_auth: Some(&keychain_auth),
                };
                let call =
                    noetl_executor::tools_bridge::ObjectStoreCall::resolve(&rendered_tool, &bridge_ctx, &|path| {
                        self.absolute_local_file(path)
                    })?;
                if let Some(b) = &self.bundle {
                    // After the credential is resolved (it can name the
                    // endpoint) and before anything is sent or opened.
                    let plan = call.plan()?;
                    crate::bundle::caps::check(b, "object_store", Some(Some(plan.host.as_str())))?;
                    let data_dir = self.data_dir()?;
                    let file = plan.file.as_ref().map(|(path, _)| path);
                    for path in file.into_iter().chain(&plan.service_account_file) {
                        crate::bundle::caps::check_file(b, "object_store", &data_dir, path)?;
                    }
                }
                let outcome = tool_io_block_in_place(|| {
                    tokio::runtime::Handle::current()
                        .block_on(noetl_executor::tools_bridge::dispatch_object_store(call, retry))
                })?;
                context.tool_result = outcome.worker_result;
                Ok(outcome.result)
            }
            Tool::Unsupported => {
                // `reject_unsupported_kinds` refuses every unknown kind before
                // the run starts, so nothing reaches here.
                Ok(None)
            }
        }
    }

    /// Answer one agent tool call by running the tool's `playbook:` binding as
    /// a sub-playbook.
    ///
    /// The model's input object becomes the sub-playbook's `workload.*`
    /// variables.  Those values are passed through verbatim and are NEVER
    /// template-rendered: they are model output, which can carry text from
    /// untrusted sources (an email body, a web page), and rendering it would
    /// let that text evaluate expressions against this runner's variables.
    /// They are also passed through [`defang_template_markers`], a second
    /// layer in case any renderer reads the text again (the executor's own is
    /// single-pass).
    ///
    /// Failures become `is_error` tool results for the model to react to,
    /// rather than failing the step — the step fails only through the model
    /// giving up or `max_turns`.
    fn run_agent_tool_call(
        &self,
        session: &noetl_tools::tools::AgentSession,
        call: &noetl_tools::tools::AgentToolCall,
        context: &ExecutionContext,
    ) -> noetl_tools::tools::AgentToolOutput {
        let error = |message: String| noetl_tools::tools::AgentToolOutput {
            tool_use_id: call.id.clone(),
            content: message,
            is_error: true,
        };

        let Some(spec) = session.tool_spec(&call.name) else {
            return error(format!("unknown tool `{}`", call.name));
        };
        let Some(relative) = spec.binding.get("playbook").and_then(|p| p.as_str()) else {
            return error(format!("tool `{}` has no `playbook:` binding", call.name));
        };
        let (playbook_path, child_bundle) = match self.resolve_child(relative) {
            Ok(p) => p,
            Err(e) => return error(format!("tool `{}`: {:#}", call.name, e)),
        };

        // The model's input is the tool playbook's workload overrides (as
        // defanged strings), bound under every workload alias by the child.
        let mut overrides = serde_json::Map::new();
        if let Some(input) = call.input.as_object() {
            for (key, value) in input {
                let value = match value {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                overrides.insert(key.clone(), serde_json::Value::String(defang_template_markers(&value)));
            }
        }

        if self.chatty() {
            scrubbed_eprintln!("   🔧 Agent tool `{}` → {}", call.name, playbook_path.display());
        }

        let sub_runner = PlaybookRunner::new(playbook_path)
            .with_inherited_context(context)
            .with_workload(overrides)
            .with_verbose(self.verbose)
            .with_quiet(self.quiet)
            .with_strict(self.strict)
            .with_bundle(child_bundle);
        match sub_runner.run_unscrubbed() {
            Ok(outcome) if outcome.status == "ok" => noetl_tools::tools::AgentToolOutput {
                tool_use_id: call.id.clone(),
                content: outcome
                    .final_result
                    .unwrap_or_else(|| serde_json::to_string(&outcome.step_results).unwrap_or_default()),
                is_error: false,
            },
            Ok(outcome) => error(outcome.error.unwrap_or_else(|| format!("tool `{}` failed", call.name))),
            Err(e) => error(format!("tool `{}` failed: {}", call.name, e)),
        }
    }

    /// Recursively render every string leaf in a `serde_yaml::Value` with the
    /// CLI template renderer.  Used to render provider tool config sub-blocks
    /// (`input`, `poll`, `dry_run`, `auth`) before bridge dispatch.  Mapping
    /// keys are left verbatim; only values are rendered.
    fn render_yaml_value(&self, value: &serde_yaml::Value, context: &ExecutionContext) -> Result<serde_yaml::Value> {
        match value {
            serde_yaml::Value::String(s) => Ok(serde_yaml::Value::String(self.render_template(s, context)?)),
            serde_yaml::Value::Sequence(seq) => {
                let mut out = Vec::with_capacity(seq.len());
                for item in seq {
                    out.push(self.render_yaml_value(item, context)?);
                }
                Ok(serde_yaml::Value::Sequence(out))
            }
            serde_yaml::Value::Mapping(map) => {
                let mut out = serde_yaml::Mapping::new();
                for (k, v) in map {
                    out.insert(k.clone(), self.render_yaml_value(v, context)?);
                }
                Ok(serde_yaml::Value::Mapping(out))
            }
            // Scalars (bool / number / null / tagged) carry no template.
            other => Ok(other.clone()),
        }
    }

    /// Render a structured block of a server tool kind (`agent`, `mcp`) the
    /// way the server's command builder does (core
    /// `TemplateRenderer::render_value`, review r10 #3): keys rendered, string
    /// leaves rendered once and typed.  A block that is not JSON-shaped (a
    /// tagged value, a complex key) keeps [`Self::render_yaml_value`].
    fn render_yaml_typed(&self, value: &serde_yaml::Value, context: &ExecutionContext) -> Result<serde_yaml::Value> {
        let Ok(json) = serde_json::to_value(value) else {
            return self.render_yaml_value(value, context);
        };
        let rendered = self.render_value(&json, context, None)?;
        Ok(serde_yaml::to_value(rendered)?)
    }

    // R-1.1 PR-2c-3: the rhai_to_json_string / json_to_rhai forwarders
    // that lived here were used only by execute_rhai_script (now
    // deleted) and rhai_http_request (now deleted), so they came out
    // with that change.  noetl-executor::template::{json_to_rhai,
    // rhai_to_json_string} remain available for any future caller
    // that needs them.

    // R-1.1 PR-2c-5: `execute_http_request` (curl subprocess) and
    // `get_auth_token` (`gcloud auth print-access-token` shellout)
    // were replaced with a call into
    // `noetl_executor::tools_bridge::dispatch_via_registry` which
    // routes through `noetl_tools::HttpTool` (reqwest) and
    // `noetl_tools::auth::GcpAuth` (gcp_auth crate) respectively.
    // See the Tool::Http arm of `execute_tool` above for the wiring.

    // R-1.1 PR-2c-6: `execute_duckdb_query` was replaced with a
    // call into `noetl_executor::tools_bridge::dispatch_via_registry`
    // which routes through `noetl_tools::tools::DuckdbTool`.  The
    // step result is the tool's data as the worker binds it
    // (`{columns, rows, row_count}` / `{affected_rows}`,
    // noetl/cli#133).  Path
    // resolution + `mkdir -p` stay at the CLI call site because the
    // bridge has no knowledge of the playbook directory.  See the
    // Tool::DuckDb arm of `execute_tool` above for the wiring.

    /// Resolve DuckDB path relative to playbook or as absolute
    fn resolve_duckdb_path(&self, db_path: &str) -> Result<PathBuf> {
        if db_path.starts_with('/') || db_path.starts_with('~') {
            // Absolute path
            let expanded = shellexpand::tilde(db_path);
            Ok(PathBuf::from(expanded.as_ref()))
        } else {
            // Relative to playbook directory
            Ok(self.data_dir()?.join(db_path))
        }
    }

    /// A shell step's `cwd:`: absolute or `~` as written (tilde expanded),
    /// anything else relative to the playbook's directory, like DuckDB and
    /// sink paths ([`Self::data_dir`]).
    fn resolve_shell_cwd(&self, dir: &str) -> Result<PathBuf> {
        if dir.starts_with('/') || dir.starts_with('~') {
            Ok(PathBuf::from(shellexpand::tilde(dir).as_ref()))
        } else {
            Ok(self.data_dir()?.join(dir))
        }
    }

    /// Resolve sink file path relative to playbook or as absolute
    fn resolve_sink_path(&self, file_path: &str) -> Result<PathBuf> {
        if file_path.starts_with('/') || file_path.starts_with('~') {
            let expanded = shellexpand::tilde(file_path);
            Ok(PathBuf::from(expanded.as_ref()))
        } else {
            Ok(self.data_dir()?.join(file_path))
        }
    }

    /// Convert JSON array to CSV format
    // R-1.1 PR-2c-8: `json_to_csv` moved to
    // `noetl_executor::tools_bridge::json_to_csv` (callable via
    // `format_sink_payload` or directly).  The CLI's call site
    // in the Tool::Sink arm now goes through `format_sink_payload`.

    /// Sink data to DuckDB table
    #[cfg(feature = "duckdb-integration")]
    fn sink_to_duckdb(&self, db_path: &PathBuf, table: &str, json_data: &str) -> Result<()> {
        // Ensure parent directory exists
        if let Some(parent) = db_path.parent() {
            fs::create_dir_all(parent)?;
        }

        let conn = Connection::open(db_path).context("Failed to open DuckDB database")?;

        // Parse JSON data.  A table-shaped result (a duckdb / postgres step's
        // `{columns, rows, row_count}`, noetl/cli#133) sinks its rows.
        let mut value: serde_json::Value = serde_json::from_str(json_data)?;
        let rows_json;
        let json_data = match noetl_executor::tools_bridge::table_rows(&value).cloned() {
            Some(rows) => {
                value = serde_json::Value::Array(rows);
                rows_json = value.to_string();
                rows_json.as_str()
            }
            None => json_data,
        };

        // Use DuckDB's JSON extension to insert data
        let json_escaped = json_data.replace('\'', "''");
        let insert_query = format!(
            "INSERT INTO {} SELECT * FROM read_json_auto('{}', format='array')",
            table, json_escaped
        );

        // If that fails, try a simpler approach for single objects
        match conn.execute(&insert_query, params![]) {
            Ok(_) => Ok(()),
            Err(_) => {
                // Try inserting as a single JSON object
                if let serde_json::Value::Object(obj) = &value {
                    let columns: Vec<&String> = obj.keys().collect();
                    let values: Vec<String> = obj
                        .values()
                        .map(|v| match v {
                            serde_json::Value::String(s) => format!("'{}'", s.replace('\'', "''")),
                            serde_json::Value::Null => "NULL".to_string(),
                            _ => v.to_string(),
                        })
                        .collect();

                    let query = format!(
                        "INSERT INTO {} ({}) VALUES ({})",
                        table,
                        columns.iter().map(|c| c.as_str()).collect::<Vec<_>>().join(", "),
                        values.join(", ")
                    );
                    conn.execute(&query, params![])?;
                }
                Ok(())
            }
        }
    }

    /// `sink: duckdb:` in a playbook, in a build compiled without the embedded
    /// engine.  The step fails with a rebuild hint rather than the target being
    /// silently absent from the playbook surface.
    #[cfg(not(feature = "duckdb-integration"))]
    fn sink_to_duckdb(&self, db_path: &Path, table: &str, _json_data: &str) -> Result<()> {
        anyhow::bail!(
            "sink to DuckDB ({} -> {}) needs the embedded DuckDB engine, which this build \
             was compiled without.\n  Rebuild with: cargo install noetl --features duckdb-integration",
            db_path.display(),
            table
        )
    }

    /// Render a `kind: http` `auth:` block.  The credential alias is templated
    /// (e.g. `gmail-{{ workload.account }}`); it is validated as an alias
    /// before any lookup, so it cannot name a path.  A `basic` block's
    /// `username` renders like other fields; its `password` is data to its
    /// last byte, rendered without the trim (noetl/cli#145).
    fn render_http_auth(
        &self,
        a: &noetl_executor::playbook::AuthConfig,
        context: &ExecutionContext,
    ) -> Result<noetl_executor::playbook::AuthConfig> {
        Ok(noetl_executor::playbook::AuthConfig {
            credential: match &a.credential {
                Some(c) => Some(self.render_template(c, context)?),
                None => None,
            },
            username: match &a.username {
                Some(u) => Some(self.render_template(u, context)?),
                None => None,
            },
            password: self.render_secret(a.password.as_ref(), context)?,
            ..a.clone()
        })
    }

    /// A secret (password, token, connection string) is data to its last
    /// byte: rendered with [`Self::render_verbatim`] (no trim, a trailing line
    /// break kept), untouched without template syntax.
    fn render_secret(
        &self,
        secret: Option<&noetl_executor::playbook::SecretString>,
        context: &ExecutionContext,
    ) -> Result<Option<noetl_executor::playbook::SecretString>> {
        secret
            .map(|s| self.render_verbatim(s.expose(), context).map(Into::into))
            .transpose()
    }

    /// Render without the trim [`Self::render_template`] applies: a string
    /// holding no `{{` is returned as written, otherwise its tokens are
    /// substituted and the surrounding whitespace (literal or substituted)
    /// is kept, as the distributed config renderer keeps it.
    fn render_verbatim(&self, template: &str, context: &ExecutionContext) -> Result<String> {
        noetl_executor::template::render_template_verbatim_typed(
            template,
            &context.variables,
            &context.step_results,
            &|key, text| context.typed_binding(key, text),
        )
    }

    /// A tool-config structure typed like [`noetl_executor::template::render_value`]
    /// (strings become numbers / booleans / null / JSON containers where
    /// they read as such, keys are rendered, containers recurse, a lone
    /// `{{ obj }}` holding a `null` field stays that object), but a leaf that
    /// stays a string is not trimmed, so `"  padded  "` stays `"  padded  "`
    /// ([`noetl_executor::template::render_value_verbatim_typed`]).  Used for
    /// http `json:` and the string maps.
    fn render_value_verbatim(
        &self,
        value: &serde_json::Value,
        context: &ExecutionContext,
    ) -> Result<serde_json::Value> {
        noetl_executor::template::render_value_verbatim_typed(
            value,
            &context.variables,
            &context.step_results,
            &|key, text| context.typed_binding(key, text),
        )
    }

    /// A string-keyed map (shell `env:`, http `form:`, python `args:`), rendered like the
    /// server's command builder: keys render as text, each string value is
    /// rendered with [`Self::render_verbatim`] and typed by
    /// [`noetl_executor::template::typed_value`] (`"null"` or blank is null,
    /// `" 3 "` the number 3, a JSON object text the object; a value that stays
    /// a string keeps its surrounding whitespace).  Numbers, bools and null
    /// pass through; the bridge / noetl-tools coerce or refuse the values.
    fn render_string_map(
        &self,
        map: &HashMap<String, serde_json::Value>,
        context: &ExecutionContext,
    ) -> Result<HashMap<String, serde_json::Value>> {
        map.iter()
            .map(|(k, v)| {
                Ok((
                    self.render_verbatim(k, context)?,
                    self.render_value_verbatim(v, context)?,
                ))
            })
            .collect()
    }

    /// A template-capable scalar option (shell / http `timeout_seconds:`,
    /// `capture:`, `follow_redirects:`, `response_type:`): a string is
    /// rendered, anything else kept.  The bridge types and checks the result
    /// (`noetl_executor::playbook::option_timeout_seconds` and friends).
    fn render_scalar_option(
        &self,
        value: &Option<serde_json::Value>,
        context: &ExecutionContext,
    ) -> Result<Option<serde_json::Value>> {
        Ok(match value {
            Some(serde_json::Value::String(s)) => Some(serde_json::Value::String(self.render_verbatim(s, context)?)),
            other => other.clone(),
        })
    }

    /// A `kind: object_store` tool rendered as text
    /// ([`noetl_executor::template::render_text_tree_typed`]): a key `"007"`
    /// or `"true"` and a trailing newline stay as they are, and only a lone
    /// `{{ expr }}` holding a map or list becomes one.  A local file
    /// (`file_path`, `auth.service_account_file`) is then resolved like a
    /// sink path, to an absolute one; a blank stays blank, which the tool
    /// refuses.  The tool takes a number as text for `file_path` only: it
    /// refuses a boolean there, and any non-string `service_account_file`.
    fn render_object_store(
        &self,
        auth: Option<&noetl_executor::playbook::Redacted>,
        content: Option<&noetl_executor::playbook::Redacted>,
        fields: &noetl_executor::playbook::ObjectStoreFields,
        context: &ExecutionContext,
    ) -> Result<Tool> {
        use noetl_executor::playbook::{ObjectStoreFields, Redacted};
        // A renderer message can quote the template, and any key may hold a
        // literal secret the scrubber does not know yet: only the key is named.
        let render = |key: &str, value: &serde_json::Value| -> Result<serde_json::Value> {
            noetl_executor::template::render_text_tree_typed(
                value,
                &context.variables,
                &context.step_results,
                &|key, text| context.typed_binding(key, text),
            )
            .map_err(|_| anyhow::anyhow!("object_store: '{key}' failed to render (the template is not echoed)"))
        };
        let mut auth = auth.map(|v| render("auth", v.expose())).transpose()?;
        if let Some(file) = auth.as_mut().and_then(|a| a.get_mut("service_account_file")) {
            self.resolve_file_value(file)?;
        }
        let content = content.map(|v| render("content", v.expose())).transpose()?;
        let mut rendered = serde_json::Map::new();
        for (key, value) in &fields.0 {
            // The step's own keys, never read by the tool: `input` was bound
            // before this render, `retry` is typed at load.
            if dsl::OBJECT_STORE_UNRENDERED_KEYS.contains(&key.as_str()) {
                continue;
            }
            rendered.insert(key.clone(), render(key, value)?);
        }
        if let Some(file) = rendered.get_mut("file_path") {
            // `file_path: 2026`: the tool reads a number as its text, so it
            // must be resolved (and confined) as that text here.
            if let serde_json::Value::Number(n) = file {
                *file = serde_json::Value::String(n.to_string());
            }
            self.resolve_file_value(file)?;
        }
        Ok(Tool::ObjectStore {
            auth: auth.map(Redacted::new),
            content: content.map(Redacted::new),
            fields: ObjectStoreFields(rendered),
        })
    }

    /// Resolve a rendered path in place ([`Self::absolute_local_file`]).  A
    /// blank or non-string value is left for the tool to refuse.
    fn resolve_file_value(&self, value: &mut serde_json::Value) -> Result<()> {
        let Some(path) = value.as_str().filter(|p| !p.trim().is_empty()) else {
            return Ok(());
        };
        *value = serde_json::Value::String(self.absolute_local_file(path)?);
        Ok(())
    }

    /// A local file of an object_store step, inline or named by its
    /// credential document: a sink path ([`Self::resolve_sink_path`]), made
    /// absolute.
    fn absolute_local_file(&self, path: &str) -> Result<String> {
        std::path::absolute(self.resolve_sink_path(path)?)
            .context("resolving a local file path")?
            .into_os_string()
            .into_string()
            .map_err(|_| anyhow::anyhow!("object_store: a local file path is not valid UTF-8"))
    }

    /// A `kind: python` `script:` block, rendered like the server renders the
    /// python config before noetl-tools deserializes it: each optional
    /// string (`uri`, `source.type` / `code` / `auth` / `endpoint` /
    /// `method`) is rendered without a trim ([`Self::render_verbatim`]) and
    /// typed ([`python_script_string`]), so one that renders blank or `null`
    /// is unset (an `http` source with a blank `endpoint` falls back to
    /// `script.uri`) and one that stays a string keeps its surrounding
    /// whitespace; `source.timeout` is rendered and left to the bridge to
    /// type (`tools_bridge::python_script_typed`).
    fn render_python_script(
        &self,
        script: &noetl_executor::playbook::PythonScript,
        context: &ExecutionContext,
    ) -> Result<noetl_executor::playbook::PythonScript> {
        let render = |key: &str, v: &Option<String>| -> Result<Option<String>> {
            match v {
                Some(s) => python_script_string(key, &self.render_verbatim(s, context)?),
                None => Ok(None),
            }
        };
        let source = match &script.source {
            Some(src) => Some(noetl_executor::playbook::PythonScriptSource {
                source_type: render("script.source.type", &src.source_type)?,
                code: render("script.source.code", &src.code)?,
                auth: render("script.source.auth", &src.auth)?,
                endpoint: render("script.source.endpoint", &src.endpoint)?,
                method: render("script.source.method", &src.method)?,
                timeout: self.render_scalar_option(&src.timeout, context)?,
            }),
            None => None,
        };
        Ok(noetl_executor::playbook::PythonScript {
            uri: render("script.uri", &script.uri)?,
            source,
        })
    }

    /// Render a template with the server's minijinja renderer
    /// (`noetl_executor::template`, noetl/cli#130) over this context, the
    /// workload's own types included ([`ExecutionContext::typed_binding`]).
    fn render_template(&self, template: &str, context: &ExecutionContext) -> Result<String> {
        self.render_template_with_result(template, context, None)
    }

    /// [`Self::render_template`] with `{{ result }}` bound to `result_json`
    /// (`{{ result.body.name }}`, `{{ result.items[0].id }}`).
    fn render_template_with_result(
        &self,
        template: &str,
        context: &ExecutionContext,
        result_json: Option<&serde_json::Value>,
    ) -> Result<String> {
        noetl_executor::template::render_template_typed(
            template,
            &context.variables,
            &context.step_results,
            result_json,
            &|key, text| context.typed_binding(key, text),
        )
    }

    /// Render a structure like the server's command builder (core
    /// `TemplateRenderer::render_value`): keys rendered as text, each string
    /// leaf rendered once and typed (a lone `{{ obj }}` holding a `null`
    /// field round-trips through `| tojson`), containers recurse.
    fn render_value(
        &self,
        value: &serde_json::Value,
        context: &ExecutionContext,
        result_json: Option<&serde_json::Value>,
    ) -> Result<serde_json::Value> {
        noetl_executor::template::render_value_typed(
            value,
            &context.variables,
            &context.step_results,
            result_json,
            &|key, text| context.typed_binding(key, text),
        )
    }

    /// Where relative data paths (DuckDB files, file sinks) resolve: the
    /// playbook's directory, or for a bundle the matching real directory
    /// next to the `.noetl` file ([`crate::bundle::Mounted::real_dir`]).
    fn data_dir(&self) -> Result<PathBuf> {
        let dir = self
            .playbook_path
            .parent()
            .context("Failed to get playbook directory")?;
        Ok(match &self.bundle {
            Some(b) => b.real_dir(dir),
            None => dir.to_path_buf(),
        })
    }

    /// A child playbook reference (`kind: playbook path:`, an agent tool's
    /// `playbook:`): `plugin://name@range#sel` runs from that plugin's bundle
    /// (see [`crate::bundle::plugin`]); anything else is a path next to this
    /// playbook, in this runner's bundle when it has one.
    fn resolve_child(&self, reference: &str) -> Result<(PathBuf, Option<Arc<crate::bundle::Mounted>>)> {
        if let Some(resolved) = crate::bundle::plugin::resolve_reference(reference) {
            let (mounted, path) = resolved?;
            if self.chatty() {
                scrubbed_eprintln!(
                    "   Plugin: {} -> {}@{} ({})",
                    reference,
                    mounted.bundle.manifest.name,
                    mounted.bundle.manifest.version,
                    mounted.root.display()
                );
            }
            return Ok((path, Some(mounted)));
        }
        refuse_remote_reference(reference)?;
        Ok((self.resolve_playbook_path(reference)?, self.bundle.clone()))
    }

    /// Get a value from JSON using a path like "status", "body.name", "items[0].id"
    fn resolve_playbook_path(&self, relative_path: &str) -> Result<PathBuf> {
        let base_dir = self
            .playbook_path
            .parent()
            .context("Failed to get playbook directory")?;
        Ok(base_dir.join(relative_path))
    }
}

/// Cross-instance references (`noetl://<instance>/…`, `peer/<instance>/…`)
/// name a playbook another NoETL instance holds (noetl/ai-meta#548
/// follow-up). Resolving them needs an instance key, a peer registry and a
/// catalog, which only a distributed server has (`NOETL_CATALOG_REMOTE_CALLS`).
/// The local runtime, and `noetl serve` which runs on it, resolve a
/// sub-playbook as a file next to its parent; without this check such a path
/// failed as a missing file, which hid what was actually wrong.
pub(crate) fn refuse_remote_reference(path: &str) -> Result<()> {
    let remote = path.starts_with("noetl://")
        || path
            .strip_prefix("peer/")
            .and_then(|r| r.split_once('/'))
            .is_some_and(|(instance, rest)| !instance.is_empty() && !rest.is_empty());
    if remote {
        anyhow::bail!(
            "`kind: playbook` path '{path}' names a playbook on another NoETL instance. \
             The local runtime and `noetl serve` cannot call another instance (they have no \
             instance key or peer registry); run this playbook on a distributed server with \
             NOETL_CATALOG_REMOTE_CALLS=true (`noetl exec` against that server), or copy the \
             sub-playbook next to this one and call it by its relative path"
        );
    }
    Ok(())
}

/// Problems in case `then:` / `else:` blocks the local runtime cannot run, one
/// message per problem (not per block), each naming the step, the case index
/// and the path of the route inside it.
///
/// The typed reading of case routes already refuses scalars, wrong types and
/// missing required keys (unknown keys are dialect warnings, see
/// [`crate::local_dialect`]); what types cannot express is checked here,
/// before any step runs, at every depth:
/// - a route to a step this playbook does not have (`then: [{step: typo}]`)
///   would fail only when the case matched, after earlier steps had run
///   (the server validates every reference at parse time; same wording);
/// - an empty list (`then: []`, `then: {next: []}`, `then: [{next: []}]`,
///   `then: [{when: c, then: []}]`, `else: []`) is inert: a matched case
///   routed nowhere and, because a matched case suppresses the step's own
///   `next:`, the branch ended silently;
/// - a legacy `{then: [...]}` route without `when` never runs (the strict
///   reading requires `when`; this is the backstop);
/// - `pipe` cannot run locally, and skipping it while reporting the run as
///   `ok` would hide work that never happened.  The server rejects every
///   `case:`, so the remedy is a rewrite of the whole block in the canonical
///   server syntax, not another runtime (review r8).
pub(crate) fn case_then_errors(playbook: &LocalPlaybook) -> Vec<String> {
    const EMPTY: &str = "an empty list routes nowhere; list at least one route";

    struct Walk<'a> {
        names: std::collections::HashSet<&'a str>,
        errors: Vec<String>,
    }

    impl Walk<'_> {
        fn route(&mut self, route: &NextStep, at: &str) {
            match route {
                NextStep::Canonical { step, .. } => {
                    if !self.names.contains(step.as_str()) {
                        self.errors.push(format!("{at}: references unknown step '{step}'"));
                    }
                }
                NextStep::Conditional { when, then } => {
                    if when.is_none() {
                        self.errors
                            .push(format!("{at}: a `then:` route without `when` never runs"));
                    }
                    self.routes(then, &format!("{at}.then"));
                }
                NextStep::NextAction { next } => self.routes(next, &format!("{at}.next")),
            }
        }

        fn routes(&mut self, list: &[NextStep], at: &str) {
            if list.is_empty() {
                self.errors.push(format!("{at}: {EMPTY}"));
            }
            for (i, r) in list.iter().enumerate() {
                self.route(r, &format!("{at}[{i}]"));
            }
        }
    }

    let mut walk = Walk {
        names: playbook.core.workflow.iter().map(|s| s.step.as_str()).collect(),
        errors: Vec::new(),
    };
    for step in &playbook.core.workflow {
        let Some(cases) = playbook.cases.get(&step.step) else {
            continue;
        };
        for (i, case) in cases.iter().enumerate() {
            let at = format!("step '{}': case[{i}]", step.step);
            match &case.then {
                ThenBlock::List(list) => walk.routes(list, &format!("{at}.then")),
                ThenBlock::Single(single) => {
                    let at_next = format!("{at}.then.next");
                    match &single.next {
                        noetl_executor::playbook::OneOrMany::Many(list) => walk.routes(list, &at_next),
                        noetl_executor::playbook::OneOrMany::One(one) => walk.route(one, &at_next),
                    }
                    if single.pipe.is_some() {
                        walk.errors.push(format!(
                            "{at}.then.pipe: `pipe` inside `case:` cannot run in the local runtime, and the server \
                             rejects every `case:` block, so switching runtimes does not help; rewrite the whole \
                             `case:` block in the canonical server syntax: step `when:` and \
                             `next: {{arcs: [{{step, when}}]}}` for the routing, and the pipeline as a step `tool:` \
                             task list (or its own steps)"
                        ));
                    }
                }
            }
            if let Some(else_steps) = &case.else_steps {
                walk.routes(else_steps, &format!("{at}.else"));
            }
        }
    }
    walk.errors
}

/// Apply rendered `set:` mutations with the server's scope rule
/// (`state::apply_set_mutations`): `ctx.x`, `iter.x` and `step.x` write the
/// bare key `x`; any other key (bare, or dotted with another prefix) is
/// written as-is.  The value is also bound as `ctx.<bare>`, because the
/// server's templates see the whole context as `ctx` (`{{ ctx.x }}`).
///
/// A step's own `set:` is `durable`: the server persists it in the workflow
/// context.  An arc's `set:` is not (noetl/cli#132 review r4 #2, r6 #2): it
/// only overlays the target's context.  Every such overlay is snapshotted,
/// including a name the arc added, and restored when the target completes.
///
/// Each value is bound typed ([`ExecutionContext::bind`]): its text, the
/// fields of an object, and a type record when the text alone would read as
/// something else.  So a null (text `""`) is null to templates, which the
/// server's renderer reads as undefined (`cursor is defined` is false,
/// `cursor | default('d')` falls back), not the defined string `""` (codex
/// r6 #2); an arc overlay saves and restores the records with the keys.
fn apply_set(context: &mut ExecutionContext, rendered: &[(String, serde_json::Value)], durable: bool) {
    for (key, value) in rendered {
        let bare = match key.split_once('.') {
            Some(("ctx" | "iter" | "step", bare)) => bare.to_string(),
            _ => key.clone(),
        };
        if !durable {
            context.save_overlaid(&bare);
        }
        // The value replaces the old one, descendants included, and those
        // keys are no longer a step result's (`result_owner`). A non-durable
        // overlay saved the previous owners in `save_overlaid` and puts them
        // back when the target completes.
        clear_root_owned(context, &format!("ctx.{bare}"));
        clear_root_owned(context, &bare);
        context.bind(&format!("ctx.{bare}"), value);
        context.bind(&bare, value);
        if durable {
            context.persisted.insert(bare.clone());
        }
        context.immediate.insert(bare);
    }
}

/// A template string from a YAML/JSON value: strings as-is, anything else as
/// JSON text.
fn json_template(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// The text the local runtime's string context holds for a JSON value.
fn json_to_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Null => String::new(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

/// Break the template openers `{{`, `{%` and `{#` in a value that came from
/// outside the playbook (model output, an HTTP caller, a queue message), so
/// that a renderer reading the value as text does not see a reference,
/// statement or comment.
///
/// `noetl_executor::template::render_template` now substitutes in a single
/// pass, so a substituted value is not re-scanned (executor 0.13.1), and tool
/// configs are escaped before noetl-tools' own pass (0.13.2, the same three
/// openers).  The defang stays as a second layer for any renderer that may
/// read the value again (a tool's own template engine, a future code path),
/// and every ingress (`noetl serve`, agent tool calls, `noetl subscribe`)
/// treats untrusted text the same way.  A space goes after each `{` that is
/// followed by `{`, `%` or `#` (`{{` becomes `{ {`), so `{{{{` leaves no `{{`
/// behind.  It holds within one value: two defanged values concatenated by a
/// template (`...{` then `{...`) can meet again, which is why substitution
/// must stay single-pass.
pub(crate) fn defang_template_markers(value: &str) -> String {
    // A plain `replace("{{", "{ {")` is not enough: `{{{{` becomes `{ {{ {`,
    // which still holds a `{{`.
    let mut out = String::with_capacity(value.len() + 8);
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        out.push(c);
        if c == '{' && matches!(chars.peek(), Some('{' | '%' | '#')) {
            out.push(' ');
        }
    }
    out
}

/// [`defang_template_markers`] applied to every string in a JSON value,
/// recursively: string values at any depth and object keys.  Numbers, booleans
/// and nulls are returned unchanged, and so is the shape of the value.
///
/// Two keys that differ only in `{{` / `{ {` collapse to one (the later one
/// wins); such a key is not a template reference either way.
pub(crate) fn defang_value(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::String(s) => serde_json::Value::String(defang_template_markers(s)),
        serde_json::Value::Array(items) => serde_json::Value::Array(items.iter().map(defang_value).collect()),
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.iter()
                .map(|(k, v)| (defang_template_markers(k), defang_value(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// The result a `kind: playbook` step with `return_result: true` hands its
/// parent.
///
/// - `result_step` named: that child step's result.  A step the child never
///   ran, or ran without producing a result, is an error so a typo can't pass
///   as an empty result.
/// - Unset: the child's `final_result` (the last child step that produced a
///   result), which mirrors the cluster's fallback to the latest non-terminal
///   `call.done`.  A child with no result at all yields no result.
fn child_result(outcome: &RunOutcome, result_step: Option<&str>) -> Result<Option<String>> {
    if outcome.status != "ok" {
        anyhow::bail!(
            "sub-playbook {} ended with status `{}`: {}",
            outcome.playbook_path,
            outcome.status,
            outcome.error.as_deref().unwrap_or("no error message")
        );
    }
    match result_step {
        Some(step) => match outcome.step_results.get(step) {
            Some(r) => Ok(Some(r.clone())),
            None => anyhow::bail!(
                "result_step `{}` produced no result in sub-playbook {} (steps with results: {})",
                step,
                outcome.playbook_path,
                if outcome.executed_steps.is_empty() {
                    "none".to_string()
                } else {
                    outcome.executed_steps.join(", ")
                }
            ),
        },
        None => Ok(outcome.final_result.clone()),
    }
}

/// A child step's result as a typed value, for the parent's `kind:
/// playbook` envelope data: the step's recorded worker `data`, whatever its
/// JSON type (an object, an array, a number, a bool, a string: `"42"` and
/// `"true"` stay strings, `1.0` stays `1.0`), exactly what the worker
/// reported.  Only a step without recorded data falls back to the result
/// text parsed as JSON (a non-JSON text is a string).
fn typed_step_value(
    envelopes: &HashMap<String, serde_json::Value>,
    step: Option<&str>,
    text: &str,
) -> serde_json::Value {
    let recorded = step
        .and_then(|name| envelopes.get(name))
        .and_then(|e| e.pointer("/context/result/context/data"));
    match recorded {
        Some(data) => data.clone(),
        None => serde_json::from_str(text).unwrap_or_else(|_| serde_json::Value::String(text.to_string())),
    }
}

/// A parent's `typed` and `collections` records, handed to a sub-playbook
/// ([`PlaybookRunner::with_inherited_context`]).
#[derive(Default)]
struct InheritedTypes {
    typed: HashMap<String, (String, serde_json::Value)>,
    collections: HashMap<String, (String, serde_json::Value)>,
}

/// A `typed` or `collections` record a key held (`(bound text, value)`).
type TypedRecord = Option<(String, serde_json::Value)>;

/// The type records a key held (its `typed` and `collections` records),
/// saved and put back with the key so a scoped overwrite does not lose its
/// type: a workload list shadowed by a loop iterator or a transition arg is
/// a list again once the scope ends (codex r5 #2).
#[derive(Clone, Default)]
struct TypeRecords {
    typed: TypedRecord,
    collection: TypedRecord,
}

/// One variable a scoped binding replaced: the key, its text (`None`: the
/// key did not exist), the step whose result had bound it, if any, and its
/// type records.
type SavedBinding = (String, Option<String>, Option<String>, TypeRecords);

/// Variables a scoped binding replaced, to put back afterwards.
#[derive(Default)]
struct Saved(Vec<SavedBinding>);

/// One durable binding a transition overlaid: the key, its text, the step
/// whose result owned it, if any, and its type records.
#[derive(Clone)]
struct DurableBinding {
    key: String,
    value: String,
    owner: Option<String>,
    types: TypeRecords,
}

/// One transition overlay of durable `set:` bindings, restored when the
/// target completes.
#[derive(Clone)]
struct Overlay {
    name: String,
    saved: Vec<DurableBinding>,
}

/// How deep [`ExecutionContext::bind_children`] descends into a JSON object.
/// A guard reaches deeper through [`ExecutionContext::guard_variables`].
const BIND_DEPTH: usize = 4;

/// [`ExecutionContext::bind_children`] on a variable map.
fn bind_children_into(vars: &mut HashMap<String, String>, key: &str, value: &serde_json::Value, depth: usize) {
    if depth >= BIND_DEPTH {
        return;
    }
    if let serde_json::Value::Object(map) = value {
        for (k, v) in map {
            let child = format!("{key}.{k}");
            vars.insert(child.clone(), json_to_text(v));
            bind_children_into(vars, &child, v, depth + 1);
        }
    }
}

/// The server's `steps.<name>` for a plain (non-loop) step (noetl/cli#131):
/// the worker's `call.done` result as orchestrate-core stores it,
///
/// ```text
/// {"status": "COMPLETED", "context": {"result": {"status": "success",
///   "context": <the worker's serialized ToolResult>}}}
/// ```
///
/// where the `ToolResult` is `tool_result`: `status`, the raw tool `data`
/// (typed: a string result stays a string), and the top-level `stdout` /
/// `stderr` / `exit_code` of the tools that set them.  Every tool kind sets
/// it ([`PlaybookRunner::execute_tool`]: `BridgeOutcome::worker_result` for
/// the bridged kinds, a `{"status": "success", "data": <value>}` built from
/// the typed value for `noop`, `playbook`, `wasm`, `agent`, `auth`, `sink`,
/// the per-task data for a pipeline).  Only a caller without one (unit tests
/// through `set_step_result`, a merge that never saw an envelope) falls
/// back to `{"status": "success", "data": <the parsed step result>}`.  The
/// nondeterministic and server-only fields (`context.command_id`,
/// `context.call_index`, the tool's `duration_ms`, `error`,
/// `child_execution_id`) are left out.
fn step_envelope(tool_result: Option<serde_json::Value>, result: &str) -> serde_json::Value {
    let tool_result = tool_result.unwrap_or_else(|| {
        let data = serde_json::from_str(result).unwrap_or_else(|_| serde_json::Value::String(result.to_string()));
        serde_json::json!({"status": "success", "data": data})
    });
    tool_result_envelope(tool_result)
}

/// [`step_envelope`] around a worker `ToolResult`, also for a call that
/// left no user result (the worker still emits a successful `call.done`).
fn tool_result_envelope(tool_result: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "status": "COMPLETED",
        "context": {"result": {"status": "success", "context": tool_result}},
    })
}

/// The data of an async `kind: playbook` call (no `return_result: true`) as
/// the worker reports it, minus the server-only child `execution_id`:
/// `{"status": "started", "path": <the rendered path>, "async": true}`.
/// It is the step's result and its envelope's `data` both.
fn async_call_data(path: &str) -> serde_json::Value {
    serde_json::json!({"status": "started", "path": path, "async": true})
}

/// The worker's `ToolResult::success(<value>)` as serialized: `status` and
/// the typed `data` (no streams).
fn success_tool_result(data: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"status": "success", "data": data})
}

/// The server's `steps.<name>` for a loop step (noetl/cli#131): one
/// `command.completed` result per iteration, `{"status": "success",
/// "context": {"status": "success"}}` (the per-iteration `command_id` left
/// out), without the iterations' data.  `result` is the loop's result list.
fn loop_envelope(result: &str) -> serde_json::Value {
    let iterations = serde_json::from_str::<Vec<serde_json::Value>>(result).map_or(0, |items| items.len());
    let entry = serde_json::json!({"status": "success", "context": {"status": "success"}});
    serde_json::Value::Array(vec![entry; iterations])
}

/// Bind a `steps.<name>` envelope under `key`: the key itself (the whole
/// envelope's text); for an object envelope, every wrapper level
/// (`status`, `context`, `context.result`, `context.result.status`,
/// `context.result.context`) and the tool result's fields, each as deep as
/// `<step>.data` (`<key>.context.result.context.data.a.b.c.d`); for a loop
/// step's list, each entry by index (`<key>.0.status`).
fn bind_envelope_into(vars: &mut HashMap<String, String>, key: &str, envelope: &serde_json::Value) {
    vars.insert(key.to_string(), json_to_text(envelope));
    if let serde_json::Value::Array(items) = envelope {
        for (i, item) in items.iter().enumerate() {
            let child = format!("{key}.{i}");
            vars.insert(child.clone(), json_to_text(item));
            bind_children_into(vars, &child, item, 0);
        }
        return;
    }
    let mut level_key = key.to_string();
    let mut level = envelope;
    for wrapper in ["context", "result", "context"] {
        let Some(map) = level.as_object() else { return };
        for (k, v) in map.iter().filter(|(k, _)| k.as_str() != wrapper) {
            let child = format!("{level_key}.{k}");
            vars.insert(child.clone(), json_to_text(v));
            bind_children_into(vars, &child, v, 0);
        }
        let Some(next) = map.get(wrapper) else { return };
        level_key = format!("{level_key}.{wrapper}");
        vars.insert(level_key.clone(), json_to_text(next));
        level = next;
    }
    if let serde_json::Value::Object(map) = level {
        for (k, v) in map {
            let child = format!("{level_key}.{k}");
            vars.insert(child.clone(), json_to_text(v));
            bind_children_into(vars, &child, v, 0);
        }
    }
}

/// Whether `key` (below `<step>.data`) belongs to another step named
/// `<step>.data` or `<step>.data.<x>`: the explicit step's binding wins over
/// `<step>`'s `data` alias (review r7 #2).
/// A rendered optional string of a `kind: python` `script:` block, typed
/// like the server's renderer types it before noetl-tools deserializes the
/// `Option<String>` field ([`noetl_executor::template::typed_value`]): blank
/// or `null` is unset; a string stays as rendered (surrounding whitespace
/// kept); a number, boolean or JSON container is refused, as the worker's
/// `PythonConfig` deserialization refuses it.  `key` names the field.
pub(crate) fn python_script_string(key: &str, rendered: &str) -> Result<Option<String>> {
    match noetl_executor::template::typed_value(rendered) {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::String(s) => Ok(Some(s)),
        other => anyhow::bail!("python tool: `{key}:` must be a string (blank or null is unset); got {other}"),
    }
}

fn shadowed_key(step_names: &HashSet<String>, step: &str, key: &str) -> bool {
    let data = format!("{step}.data");
    step_names.iter().any(|other| {
        (*other == data || other.starts_with(&format!("{data}."))) && key.starts_with(&format!("{other}."))
    })
}

/// [`ExecutionContext::bind_data`] on a variable map.
fn bind_data_into(
    vars: &mut HashMap<String, String>,
    step_names: &HashSet<String>,
    step: &str,
    key: &str,
    value: &serde_json::Value,
    depth: usize,
) {
    if shadowed_key(step_names, step, key) {
        return;
    }
    vars.insert(key.to_string(), json_to_text(value));
    if depth >= BIND_DEPTH {
        return;
    }
    if let serde_json::Value::Object(map) = value {
        for (k, v) in map {
            bind_data_into(vars, step_names, step, &format!("{key}.{k}"), v, depth + 1);
        }
    }
}

/// [`ExecutionContext::bind_result`] on a variable map: the same `<step>.*`
/// keys (flattened pipeline results, the `<step>.data` alias), without the
/// result-ownership bookkeeping. A guard's step-result layer rebinds from
/// this so `<step>.data` survives the overlay (noetl/cli#131 and #132).
fn bind_result_into(vars: &mut HashMap<String, String>, step_name: &str, result: &str, step_names: &HashSet<String>) {
    let object = result_object(result).map(|o| flatten_task_sequence_data(&o));
    if let Some(serde_json::Value::Object(map)) = &object {
        for (k, v) in map {
            if k == "result" {
                continue;
            }
            let key = format!("{step_name}.{k}");
            if k == "data" {
                bind_data_into(vars, step_names, step_name, &key, v, 0);
                continue;
            }
            vars.insert(key.clone(), json_to_text(v));
            bind_children_into(vars, &key, v, 1);
        }
        if !map.contains_key("data") {
            bind_data_into(
                vars,
                step_names,
                step_name,
                &format!("{step_name}.data"),
                object.as_ref().expect("an object"),
                0,
            );
        }
    }
    vars.insert(format!("{step_name}.result"), result.to_string());
}

/// Drop `root` and every `root.<...>` binding.
fn clear_root(vars: &mut HashMap<String, String>, root: &str) {
    let child = format!("{root}.");
    vars.retain(|k, _| k != root && !k.starts_with(&child));
}

/// [`clear_root`] on the context, also dropping those keys' step-result
/// ownership so a later re-run does not treat the replacement as the old
/// result's field, and their type records (a scoped overlay saved them
/// first and puts them back with the keys).
fn clear_root_owned(context: &mut ExecutionContext, root: &str) {
    clear_root(&mut context.variables, root);
    let child = format!("{root}.");
    let keep = |k: &String| k != root && !k.starts_with(&child);
    context.result_owner.retain(|k, _| keep(k));
    context.typed.retain(|k, _| keep(k));
    context.collections.retain(|k, _| keep(k));
}

/// Put a saved `typed` / `collections` record back for `key` (none saved:
/// the key has none).
fn restore_typed(typed: &mut HashMap<String, (String, serde_json::Value)>, key: &str, record: TypedRecord) {
    match record {
        Some(record) => typed.insert(key.to_string(), record),
        None => typed.remove(key),
    };
}

/// Whether `key` is `root` or one of its descendants.
fn under_root(key: &str, root: &str) -> bool {
    key.strip_prefix(root)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

/// Replace `root` and all its descendants with exactly `fresh` (noetl/cli#132
/// review r2 #2: a replacing layer leaves no stale descendant), copying
/// `base` into `owned` only when they differ.
fn replace_root(
    base: &HashMap<String, String>,
    owned: &mut Option<HashMap<String, String>>,
    root: &str,
    fresh: HashMap<String, String>,
) {
    let vars = owned.as_ref().unwrap_or(base);
    let same = vars.keys().filter(|k| under_root(k, root)).count() == fresh.len()
        && fresh.iter().all(|(k, v)| vars.get(k) == Some(v));
    if !same {
        let vars = owned.get_or_insert_with(|| base.clone());
        clear_root(vars, root);
        vars.extend(fresh);
    }
}

/// Bind the effective workload the way the server's `state::build_context`
/// exposes it: every key bare (`{{ k }}`), as `{{ workload.k }}` and, through
/// the server's render-time `ctx` shim (the whole context), as `{{ ctx.k }}`.
/// Scalars as plain strings; nested values keep their historical YAML text
/// form, and their fields are also reachable as `<name>.<field>`.
///
/// A key `steps` is bound only as `workload.steps`: the server's `steps`
/// result namespace (always present, empty before any step completes)
/// replaces it in its context, and so in its whole-context `ctx`
/// (noetl/cli#131).  So is a key literally named `steps.<x>`: on the server
/// it is a separate top-level key that never merges into the namespace, so
/// `{{ steps.<x> }}` reads the envelope, never the workload value (the DSL
/// does not validate such keys; README Known differences).
///
/// A key literally named `workload` is only `workload.workload`: the server
/// inserts the whole workload object as `workload` after the bare keys, so
/// the bare `workload` (and `ctx.workload`, the shim's copy of that context
/// entry) is the whole workload and `{{ workload.name }}` still reads the
/// key `name` (codex r9 #1).  A key literally named `ctx` is the whole `ctx`:
/// the server's `ctx` shim only fills an unbound `ctx`, so no `ctx.<key>`
/// is bound beside it.
fn bind_workload_keys(
    context: &mut ExecutionContext,
    workload: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let ctx_key = workload.contains_key("ctx");
    for (key, value) in workload {
        let value_str = workload_value_text(value)?;
        for k in [key.clone(), format!("workload.{key}"), format!("ctx.{key}")] {
            let replaced = under_root(&k, "steps")
                || under_root(&k, "ctx.steps")
                || (ctx_key && k.starts_with("ctx."))
                || k == "workload"
                || k == "ctx.workload";
            if replaced {
                continue;
            }
            context.bind_children(&k, value, 0);
            context.set_variable(k.clone(), value_str.clone());
            // Recorded after the write: a write drops the key's record
            // (`ExecutionContext::put`).
            if value.is_array() || value.is_object() {
                context
                    .collections
                    .insert(k.clone(), (value_str.clone(), value.clone()));
            }
            // A string `"42"`, a boolean, null: the template context sees
            // the workload's own type, as on the server (noetl/cli#130).
            context.remember_type(&k, value_str.clone(), value);
        }
    }
    // The whole workload as the bare `workload` (and `ctx.workload`), as the
    // server's `build_context` inserts it whenever the playbook has one:
    // over a key so named (above), and for an explicit empty `workload: {}`,
    // which no `workload.<key>` binding makes a namespace (codex r10 #2).
    // Otherwise the `workload.<key>` bindings already are its fields.
    let explicit_empty = workload.is_empty() && context.workload_text.is_some();
    if workload.contains_key("workload") || explicit_empty {
        let whole = serde_json::Value::Object(workload.clone());
        let text = workload_value_text(&whole)?;
        let ctx_copy = (!ctx_key).then_some("ctx.workload");
        for k in std::iter::once("workload").chain(ctx_copy) {
            if k != "workload" {
                context.bind_children(k, &whole, 0);
            }
            context.set_variable(k.to_string(), text.clone());
            context.collections.insert(k.to_string(), (text.clone(), whole.clone()));
        }
    }
    Ok(())
}

/// A workload value as the context holds it: scalars as plain strings,
/// nested values as their YAML text.
fn workload_value_text(value: &serde_json::Value) -> Result<String, serde_yaml::Error> {
    Ok(match value {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::Bool(b) => b.to_string(),
        other => serde_yaml::to_string(other)?.trim().to_string(),
    })
}

/// A step result as the server's guard context holds it under the step's
/// name: a pipeline object is flattened like [`flatten_task_sequence_data`],
/// then an object gains a `data` key (a copy of itself) unless it has one.
fn step_guard_text(result: &str) -> String {
    let value = serde_json::from_str(result).unwrap_or_else(|_| serde_json::Value::String(result.to_string()));
    let value = match value {
        serde_json::Value::Object(_) => {
            let flat = flatten_task_sequence_data(&value);
            match flat {
                serde_json::Value::Object(mut map) if !map.contains_key("data") => {
                    map.insert("data".to_string(), serde_json::Value::Object(map.clone()));
                    serde_json::Value::Object(map)
                }
                other => other,
            }
        }
        other => other,
    };
    json_to_text(&value)
}

/// The dotted names a guard references: identifiers (`a`, `a.b.c`) outside
/// quoted literals in each `{{ ... }}` body (the whole text when it has no
/// `{{`, which the server wraps in one).  A name right after `.` or `|` (an
/// attribute of a literal, a filter) and the expression keywords are skipped.
fn guard_references(guard: &str) -> Vec<String> {
    let mut bodies: Vec<&str> = Vec::new();
    if guard.contains("{{") {
        let mut rest = guard;
        while let Some(start) = rest.find("{{") {
            let Some(len) = rest[start + 2..].find("}}") else {
                break;
            };
            bodies.push(&rest[start + 2..start + 2 + len]);
            rest = &rest[start + 2 + len + 2..];
        }
    } else {
        bodies.push(guard);
    }
    let mut out: Vec<String> = Vec::new();
    for body in bodies {
        let mut quote: Option<char> = None;
        let mut prev: Option<char> = None;
        let mut chars = body.char_indices().peekable();
        while let Some((i, c)) = chars.next() {
            if let Some(q) = quote {
                if c == q {
                    quote = None;
                }
                prev = Some(c);
                continue;
            }
            if c == '\'' || c == '"' {
                quote = Some(c);
            } else if (c.is_ascii_alphabetic() || c == '_')
                && !prev.is_some_and(|p| p.is_ascii_alphanumeric() || matches!(p, '_' | '.' | '|'))
            {
                let mut end = i + 1;
                while let Some(&(j, d)) = chars.peek() {
                    if !(d.is_ascii_alphanumeric() || d == '_' || d == '.') {
                        break;
                    }
                    end = j + 1;
                    chars.next();
                }
                let name = body[i..end].trim_end_matches('.');
                let keyword = matches!(
                    name,
                    "and" | "or" | "not" | "in" | "is" | "true" | "True" | "false" | "False" | "none" | "None"
                );
                if !keyword && !out.iter().any(|n| n == name) {
                    out.push(name.to_string());
                }
                prev = body[..end].chars().next_back();
                continue;
            }
            // Whitespace ends a word but not a pending `.` / `|`.
            if !c.is_whitespace() || !matches!(prev, Some('.' | '|')) {
                prev = Some(c);
            }
        }
    }
    out
}

/// The keys [`ExecutionContext::bind_children`] writes for `value`.
fn child_keys(key: &str, value: &serde_json::Value, depth: usize, out: &mut Vec<String>) {
    if depth >= BIND_DEPTH {
        return;
    }
    if let serde_json::Value::Object(map) = value {
        for (k, v) in map {
            let child = format!("{key}.{k}");
            out.push(child.clone());
            child_keys(&child, v, depth + 1, out);
        }
    }
}

/// A step result that is a JSON object, parsed.
fn result_object(result: &str) -> Option<serde_json::Value> {
    if !result.trim_start().starts_with('{') {
        return None;
    }
    serde_json::from_str::<serde_json::Value>(result)
        .ok()
        .filter(serde_json::Value::is_object)
}

/// orchestrate-core 0.2.1 `state::flatten_task_sequence_data`, verbatim: a
/// non-empty object whose values are ALL objects (a pipeline's `{label:
/// result}` map) gets each value's fields merged in at the top level, the
/// labels kept; the last label in map order wins a collision (both sides use
/// serde_json's sorted map).  Anything else is returned unchanged.
fn flatten_task_sequence_data(data: &serde_json::Value) -> serde_json::Value {
    let map = match data.as_object() {
        Some(m) if !m.is_empty() => m,
        _ => return data.clone(),
    };
    if !map.values().all(serde_json::Value::is_object) {
        return data.clone();
    }
    let mut merged = map.clone();
    for value in map.values() {
        if let serde_json::Value::Object(task_map) = value {
            for (k, v) in task_map {
                merged.insert(k.clone(), v.clone());
            }
        }
    }
    serde_json::Value::Object(merged)
}

struct ExecutionContext {
    variables: HashMap<String, String>,
    /// Root `keychain:` aliases this run has resolved and bound as
    /// `keychain.<alias>` (resolved once, when a step first references them).
    keychain_resolved: HashSet<String>,
    /// The playbook's root `keychain:` entries, for the credential-alias
    /// fallback of `auth:` / `credential:` (noetl/cli#186).
    keychain_specs: Arc<Vec<noetl_executor::keychain::KeychainSpec>>,
    /// Root `keychain:` values this run resolved, by alias: shared by every
    /// [`fork`](Self::fork) of the run's context (fan-out branches), so an
    /// entry resolves once per run, not once per branch.  A sub-playbook runs
    /// on a new context, with its own cache and its own `keychain:`.
    keychain_cache: Arc<Mutex<HashMap<String, serde_json::Value>>>,
    step_results: HashMap<String, String>,
    /// Insertion-ordered list of step names that have been executed.
    /// `step_results` is a HashMap (no stable order); this Vec gives
    /// the runner outcome a deterministic "what ran, in what order"
    /// for the JSON envelope's `executed_steps` field.
    executed_steps: Vec<String>,
    /// Name of the step whose result was recorded most recently
    /// (updated on every completion, including back-edge re-runs).
    /// This is the sink's input.
    last_result_step: Option<String>,
    /// Number of step completions recorded so far (fan-out merge uses it to
    /// tell whether a branch completed anything).
    completions: u64,
    /// Workload keys bound to a list or map: `key -> (bound text, value)`.
    /// The string context holds those as YAML text (their historical form);
    /// a loop `in: "{{ key }}"` reads the value itself, like the server,
    /// where the variable is the container (review r8 #2).
    collections: HashMap<String, (String, serde_json::Value)>,
    /// Keys bound from a JSON scalar whose text the template context would
    /// read as another type: `key -> (bound text, value)` (the string
    /// `"42"`, a boolean `true` from the workload, null).  Consulted, with
    /// `collections`, while the key still holds that text, so templates see
    /// the server's types (noetl/cli#130, [`Self::typed_binding`]).
    typed: HashMap<String, (String, serde_json::Value)>,
    /// The playbook's `metadata.path`: the server's `path` in a guard.
    metadata_path: Option<String>,
    /// The effective workload as JSON text: the server's `workload` in a
    /// guard.  `None` when the playbook has no workload at all, where the
    /// server's `workload` shim is the whole context.
    workload_text: Option<String>,
    /// The bare names a `set:` wrote: the server's persisted workflow
    /// context, which its guard context lays over the workload and the step
    /// results (orchestrate-core `build_context`).
    persisted: HashSet<String>,
    /// The bare names written after the server's `build_context` for the
    /// guards evaluated right now (noetl/cli#132 review r3 #1): the
    /// just-completed step's `set:`, then a fired transition's target `args`
    /// and arc `set:` (orchestrate-core `orchestrator.rs` applies them to
    /// the built context, so they win over run metadata and step results).
    /// Cleared when the next step completes, where the server builds its
    /// context afresh.
    immediate: HashSet<String>,
    /// The bindings a transition's target `args` or arc `set:` overlaid, in
    /// overlay order: each name and what it and `ctx.<name>` held before
    /// (empty when the transition added the name), with the step whose result
    /// owned each key, if any (noetl/cli#132 review r4 #2, r6 #2). Restored
    /// when the target completes, before its result is bound.
    overlaid: Vec<Overlay>,
    /// `<step>.<field>` keys a step result bound, and that step, while no
    /// other binding has written the key since: what a re-run of the step
    /// drops, whatever value a later binding gave the key (review r6).
    result_owner: HashMap<String, String>,
    /// The playbook's step names: a step named `<other>.data` (or below it)
    /// owns the keys under its name, which `<other>`'s `data` binding then
    /// leaves alone (review r7 #2).
    step_names: Arc<HashSet<String>>,
    /// The bindings of the loop iteration whose step tool is running
    /// (`<iterator>`, `_index`, `_total`): a `kind: python` tool adds them to
    /// its `args`, like the server's `build_iteration_command`.  Set only
    /// around a loop body's single tool ([`PlaybookRunner::run_step_body`]).
    loop_args: Option<serde_json::Map<String, serde_json::Value>>,
    /// Each completed step's server `steps.<name>` envelope
    /// ([`step_envelope`], [`loop_envelope`]), recorded with its result and
    /// carried with it through fan-out merges (noetl/cli#131).
    envelopes: HashMap<String, serde_json::Value>,
    /// The worker's serialized `ToolResult` of the tool call that just
    /// finished (`BridgeOutcome::worker_result`; set by `execute_tool`, a
    /// pipeline's by `run_pipeline`), taken when the step completes.
    tool_result: Option<serde_json::Value>,
}

impl ExecutionContext {
    fn new() -> Self {
        Self {
            variables: HashMap::new(),
            keychain_resolved: HashSet::new(),
            keychain_specs: Arc::default(),
            keychain_cache: Arc::default(),
            step_results: HashMap::new(),
            executed_steps: Vec::new(),
            last_result_step: None,
            completions: 0,
            collections: HashMap::new(),
            typed: HashMap::new(),
            metadata_path: None,
            workload_text: None,
            persisted: HashSet::new(),
            immediate: HashSet::new(),
            overlaid: Vec::new(),
            result_owner: HashMap::new(),
            step_names: Arc::default(),
            loop_args: None,
            envelopes: HashMap::new(),
            tool_result: None,
        }
    }

    /// Whether `key` (below `<step>.data`) belongs to another step named
    /// `<step>.data` or `<step>.data.<x>`: the explicit step's binding wins
    /// over `<step>`'s `data` alias, whatever order the two complete or merge
    /// in (review r7 #2; the DSL reports the collision).
    fn shadowed(&self, step: &str, key: &str) -> bool {
        shadowed_key(&self.step_names, step, key)
    }

    /// Bind `<step>.data` (the synthetic alias or a real `data` field) like
    /// [`Self::bind`], skipping the keys another step owns
    /// ([`Self::shadowed`]).
    fn bind_data(&mut self, step: &str, key: &str, value: &serde_json::Value, depth: usize) {
        if self.shadowed(step, key) {
            return;
        }
        self.put_json(key, value);
        if depth >= BIND_DEPTH {
            return;
        }
        if let serde_json::Value::Object(map) = value {
            for (k, v) in map {
                self.bind_data(step, &format!("{key}.{k}"), v, depth + 1);
            }
        }
    }

    /// A copy for one fan-out branch: its own variables, and the run
    /// bookkeeping so far (so `executed_steps` keeps first-run order).
    fn fork(&self) -> Self {
        Self {
            variables: self.variables.clone(),
            keychain_resolved: self.keychain_resolved.clone(),
            keychain_specs: Arc::clone(&self.keychain_specs),
            keychain_cache: Arc::clone(&self.keychain_cache),
            step_results: self.step_results.clone(),
            executed_steps: self.executed_steps.clone(),
            last_result_step: self.last_result_step.clone(),
            completions: self.completions,
            collections: self.collections.clone(),
            typed: self.typed.clone(),
            metadata_path: self.metadata_path.clone(),
            workload_text: self.workload_text.clone(),
            persisted: self.persisted.clone(),
            immediate: self.immediate.clone(),
            overlaid: self.overlaid.clone(),
            result_owner: self.result_owner.clone(),
            step_names: Arc::clone(&self.step_names),
            loop_args: self.loop_args.clone(),
            envelopes: self.envelopes.clone(),
            tool_result: None,
        }
    }

    /// Take back a finished branch's run bookkeeping (results, executed
    /// order, last result), but not its variables: what a branch bound stays
    /// in that branch.  `base` is the snapshot the branch was forked from;
    /// only what the branch recorded on top of it is merged, so a branch that
    /// still carries the snapshot's copy of a result never overwrites a newer
    /// value an earlier sibling recorded.  The merged results' own bindings
    /// (`<step>.<field>`, `<step>.data`) come along, in step-name order, so a
    /// `final_step` run on this context sees them; later siblings fork from
    /// the snapshot taken before the first branch, so they still do not.
    fn absorb_outcome(&mut self, base: &Self, branch: Self) {
        self.merge_result_less_envelopes(Some(base), &branch);
        for name in branch.executed_steps {
            if !self.executed_steps.contains(&name) {
                self.executed_steps.push(name);
            }
        }
        let mut results: Vec<(String, String)> = branch.step_results.into_iter().collect();
        results.sort();
        for (name, value) in results {
            let envelope = branch.envelopes.get(&name);
            if base.step_results.get(&name) != Some(&value) || base.envelopes.get(&name) != envelope {
                if let Some(envelope) = envelope {
                    self.envelopes.insert(name.clone(), envelope.clone());
                }
                self.bind_result(&name, &value);
                self.step_results.insert(name, value);
            }
        }
        if branch.completions > base.completions {
            self.last_result_step = branch.last_result_step;
        }
        self.completions += branch.completions - base.completions;
    }

    /// The run's resolved root `keychain:` values (see `keychain_cache`).
    fn keychain_cache(&self) -> std::sync::MutexGuard<'_, HashMap<String, serde_json::Value>> {
        self.keychain_cache.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Result of the most recently completed step, if any.
    fn last_result(&self) -> Option<String> {
        self.last_result_step
            .as_ref()
            .and_then(|name| self.step_results.get(name).cloned())
    }

    /// The list or map a workload key was bound to, while the key still
    /// holds that binding (any later write of the key drops the record, even
    /// one of the same text; the text check is a second guard).
    fn collection(&self, key: &str) -> Option<&serde_json::Value> {
        let (text, value) = self.collections.get(key)?;
        (self.variables.get(key) == Some(text)).then_some(value)
    }

    fn set_variable(&mut self, key: String, value: String) {
        self.put(key, value);
    }

    /// Write a variable; the key is no longer a step result's binding, and
    /// no type record it had applies any more (`typed`, `collections`): a
    /// rebinding to the same text is still a new binding (codex r5 #2), so
    /// a caller that binds a typed value records it after the write.
    fn put(&mut self, key: String, text: String) {
        self.result_owner.remove(&key);
        self.typed.remove(&key);
        self.collections.remove(&key);
        self.variables.insert(key, text);
    }

    /// Drop a binding with its step-result ownership and type records
    /// (`typed`, `collections`): a discarded result binding leaves no orphan
    /// record behind (codex r9 #3).  A scoped overlay saves them first and
    /// puts them back with the key ([`Self::restore`]).
    fn unbind(&mut self, key: &str) {
        self.variables.remove(key);
        self.result_owner.remove(key);
        self.typed.remove(key);
        self.collections.remove(key);
    }

    /// The type records `key` holds now, to save with its text.
    fn type_records(&self, key: &str) -> TypeRecords {
        TypeRecords {
            typed: self.typed.get(key).cloned(),
            collection: self.collections.get(key).cloned(),
        }
    }

    /// Put saved type records back for `key`.
    fn restore_type_records(&mut self, key: &str, records: TypeRecords) {
        restore_typed(&mut self.typed, key, records.typed);
        restore_typed(&mut self.collections, key, records.collection);
    }

    /// [`Self::put`] a JSON value's text, remembering the value in `typed`
    /// when the text alone would be read as another type (a scalar only: a
    /// container's JSON text reads back as itself).
    fn put_json(&mut self, key: &str, value: &serde_json::Value) {
        let text = json_to_text(value);
        self.put(key.to_string(), text.clone());
        self.remember_type(key, text, value);
    }

    /// Record `value` as what `key` (holding `text`) means to templates, if
    /// [`noetl_executor::template::context_value`] would read `text` as
    /// something else.
    fn remember_type(&mut self, key: &str, text: String, value: &serde_json::Value) {
        if !value.is_array() && !value.is_object() && noetl_executor::template::context_value(&text) != *value {
            self.typed.insert(key.to_string(), (text, value.clone()));
        }
    }

    /// The JSON value a key holding `text` stands for, when the context
    /// knows it: a workload list or map, or a recorded scalar
    /// (`collections`, `typed`).  The template renderer's
    /// [`noetl_executor::template::TypedLookup`].
    fn typed_binding(&self, key: &str, text: &str) -> Option<serde_json::Value> {
        [&self.collections, &self.typed]
            .into_iter()
            .find_map(|map| map.get(key).filter(|(bound, _)| bound == text).map(|(_, v)| v.clone()))
    }

    /// Before a transition overlays `name`: remember the bindings it would
    /// replace (`name`, `ctx.<name>`, descendants; none when it adds a new
    /// name), once per overlay window.  Every transition overlay is
    /// snapshotted, not only one over a durable `set:` value (review r6 #2).
    fn save_overlaid(&mut self, name: &str) {
        if self.overlaid.iter().any(|o| o.name == name) {
            return;
        }
        let ctx_name = format!("ctx.{name}");
        let keys: Vec<(String, String)> = self
            .variables
            .iter()
            .filter(|(k, _)| under_root(k, name) || under_root(k, &ctx_name))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let saved = keys
            .into_iter()
            .map(|(key, value)| DurableBinding {
                owner: self.result_owner.get(&key).cloned(),
                types: self.type_records(&key),
                key,
                value,
            })
            .collect();
        self.overlaid.push(Overlay {
            name: name.to_string(),
            saved,
        });
    }

    /// The target completed: put back what its transition overlaid (and drop
    /// the names it added), latest overlay first so an earlier, wider one
    /// wins.  Result ownership comes back with the keys.
    fn restore_overlaid(&mut self) {
        let mut namespace = false;
        while let Some(overlay) = self.overlaid.pop() {
            namespace |= overlay.name == "steps";
            clear_root_owned(self, &overlay.name);
            clear_root_owned(self, &format!("ctx.{}", overlay.name));
            for binding in overlay.saved {
                self.variables.insert(binding.key.clone(), binding.value);
                self.restore_type_records(&binding.key, binding.types);
                match binding.owner {
                    Some(step) => {
                        self.result_owner.insert(binding.key, step);
                    }
                    None => {
                        self.result_owner.remove(&binding.key);
                    }
                }
            }
        }
        // A transition's `steps` overlay is over: the namespace comes back
        // with every result recorded meanwhile (a fan-out merge), unless a
        // durable `set:` key `steps` still wins.
        if namespace {
            self.immediate.remove("steps");
            self.rebind_namespace();
        }
    }

    /// Bind `key` to a JSON value: the key holds its text, and an object's
    /// fields are also bound as `key.<field>` (recursively, a few levels), so
    /// the string templates can reach `{{ item.id }}` the way the server's
    /// Jinja context does.
    fn bind(&mut self, key: &str, value: &serde_json::Value) {
        self.put_json(key, value);
        self.bind_children(key, value, 0);
    }

    /// Bind only an object's fields as `key.<field>`.
    fn bind_children(&mut self, key: &str, value: &serde_json::Value, depth: usize) {
        if depth >= BIND_DEPTH {
            return;
        }
        if let serde_json::Value::Object(map) = value {
            for (k, v) in map {
                let child = format!("{key}.{k}");
                self.put_json(&child, v);
                self.bind_children(&child, v, depth + 1);
            }
        }
    }

    /// [`Self::bind`], remembering what it replaced in `saved`.
    fn bind_tracked(&mut self, key: &str, value: &serde_json::Value, saved: &mut Saved) {
        let mut keys = vec![key.to_string()];
        child_keys(key, value, 0, &mut keys);
        self.remember(keys, saved);
        self.bind(key, value);
    }

    /// A pipeline task's `set:` key, the worker's way (`task_sequence`'s
    /// `set_nested_var`): `a.b.c` writes into the object `a` (created when
    /// absent; a non-object on the way is replaced by an object), so `{{ a }}`
    /// shows the merged object and `{{ a.b.c }}` the value.  A two-part key
    /// whose root holds a non-object is dropped, as the worker drops it.
    fn set_nested_tracked(&mut self, key: &str, value: serde_json::Value, saved: &mut Saved) {
        let parts: Vec<&str> = key.split('.').collect();
        let (Some((last, middle)), Some(root_key)) = (parts[1..].split_last(), parts.first()) else {
            self.bind_tracked(key, &value, saved);
            return;
        };
        let mut root = match self.variables.get(*root_key) {
            None => serde_json::json!({}),
            Some(text) => serde_json::from_str::<serde_json::Value>(text)
                .ok()
                .filter(serde_json::Value::is_object)
                .unwrap_or_else(|| serde_json::Value::String(text.clone())),
        };
        let mut current = &mut root;
        for part in middle {
            if !current.is_object() {
                *current = serde_json::json!({});
            }
            current = current
                .as_object_mut()
                .expect("an object")
                .entry(part.to_string())
                .or_insert_with(|| serde_json::json!({}));
        }
        let Some(obj) = current.as_object_mut() else {
            return;
        };
        obj.insert(last.to_string(), value.clone());
        self.bind_tracked(root_key, &root, saved);
        // Deeper than `bind_children` reaches: the key itself.
        self.bind_tracked(key, &value, saved);
    }

    /// Save the current value of each key not saved yet.
    fn remember(&self, keys: Vec<String>, saved: &mut Saved) {
        for k in keys {
            if !saved.0.iter().any(|(s, _, _, _)| s == &k) {
                let old = self.variables.get(&k).cloned();
                let owner = self.result_owner.get(&k).cloned();
                let types = self.type_records(&k);
                saved.0.push((k, old, owner, types));
            }
        }
    }

    /// Put back what a scoped binding replaced.
    fn restore(&mut self, saved: Saved) {
        for (k, old, owner, types) in saved.0.into_iter().rev() {
            match owner {
                Some(step) => self.result_owner.insert(k.clone(), step),
                None => self.result_owner.remove(&k),
            };
            self.restore_type_records(&k, types);
            match old {
                Some(v) => self.variables.insert(k, v),
                None => self.variables.remove(&k),
            };
        }
    }

    /// [`Self::record_step_result`] with the envelope of a step whose tool
    /// call left no worker `ToolResult` ([`step_envelope`]'s fallback).
    #[cfg(test)]
    fn set_step_result(&mut self, step_name: String, result: String) {
        let envelope = step_envelope(None, &result);
        self.record_step_result(step_name, result, envelope);
    }

    /// Record a step's completion: its result and its server `steps.<name>`
    /// envelope, bound by [`Self::bind_result`].
    fn record_step_result(&mut self, step_name: String, result: String, envelope: serde_json::Value) {
        // Track the first-time execution of this step. set_step_result
        // is called per-step at most once in normal flow; if it gets
        // re-called (loop re-entry) we keep the first occurrence for the
        // outcome's executed_steps order.
        if !self.executed_steps.iter().any(|s| s == &step_name) {
            self.executed_steps.push(step_name.clone());
        }
        self.envelopes.insert(step_name.clone(), envelope);
        self.bind_result(&step_name, &result);
        self.step_results.insert(step_name.clone(), result);
        self.last_result_step = Some(step_name);
        self.completions += 1;
    }

    /// Record the server `steps.<name>` envelope of a completion that left
    /// no user result: the worker still emits a successful `call.done`, so
    /// the namespace binds it; `<step>.*` and the step results are
    /// untouched.
    fn record_step_envelope(&mut self, step_name: &str, envelope: serde_json::Value) {
        self.envelopes.insert(step_name.to_string(), envelope);
        self.bind_envelope(step_name);
    }

    /// Merge the envelopes `from` recorded for completions without a user
    /// result ([`Self::record_step_envelope`]), which the result merges of
    /// [`Self::absorb_outcome`] / [`Self::adopt_results`] do not see.
    /// `base` is what `from` started from (`None`: compare with `self`).
    fn merge_result_less_envelopes(&mut self, base: Option<&Self>, from: &Self) {
        let mut names: Vec<&String> = from
            .envelopes
            .keys()
            .filter(|name| !from.step_results.contains_key(*name))
            .collect();
        names.sort();
        for name in names {
            let envelope = &from.envelopes[name];
            let known = base.unwrap_or(&*self).envelopes.get(name);
            if known != Some(envelope) {
                self.record_step_envelope(name, envelope.clone());
            }
        }
    }

    /// Bind a step result's variables, the shapes the server's template
    /// context gives a step's user data (orchestrate-core 0.2.1
    /// `WorkflowState::build_context` / `extract_user_data`):
    ///
    /// - `<step>.result` is the whole result as recorded (local spelling);
    /// - a JSON object result is first flattened like the server's
    ///   `flatten_task_sequence_data`: when every value is an object (a
    ///   pipeline's `{label: result}` map), each value's fields are merged in
    ///   at the top level too (later label in map order wins), the labels
    ///   staying; the flattened object's fields are `<step>.<field>`;
    /// - a flattened object WITHOUT a `data` field also gets the server's
    ///   synthetic `<step>.data`, the whole flattened object
    ///   (`<step>.data.<field>`, as deep as `<step>.<field>`).  An object with
    ///   its own `data` field keeps that field, bound as deep as the synthetic
    ///   alias (the guard check's depth for `<step>.data`); a non-object
    ///   result (text, array, scalar) has no alias.
    ///
    /// - `steps.<step>` is the step's server envelope (`envelopes`, see
    ///   [`step_envelope`] / [`loop_envelope`]): `steps.<step>.status`
    ///   (`COMPLETED`), `steps.<step>.context.result.status` (`success`),
    ///   `steps.<step>.context.result.context.data` (the raw tool data, as
    ///   deep as `<step>.data`) and so on ([`bind_envelope_into`]).  As on
    ///   the server, `steps` is a namespace that wins over a step named
    ///   `steps` (or `steps.<x>`), which binds no `steps.*` key of its own,
    ///   and loses only to a `set:` / transition key `steps`
    ///   ([`Self::steps_overridden`]).  A step name that is no dotted
    ///   identifier has no `steps.<name>` binding: the server's `steps.a.b`
    ///   reads step `a`'s envelope, never `steps["a.b"]`, and its
    ///   `steps.my-step` is a subtraction (codex r3 #3).
    ///
    /// Only `<step>.*` and `steps.<step>.*` keys are written, so steps never
    /// overwrite each other's keys, whatever order they complete or merge in.
    ///
    /// Every binding, the first one included, starts by dropping whatever was
    /// below `<step>.data` (an earlier result of another shape, a workload key
    /// equal to the step name: the server replaces workload `<step>` with the
    /// completed result), so no stale alias key survives.  The
    /// `<step>.<field>` keys the step's previous result bound (its flattened
    /// fields and their children) are dropped too, each only while no other
    /// binding has written it since (`result_owner`, not value equality), so
    /// a changing-shape re-run leaves no stale field and a key something else
    /// rebound since is kept, even rebound to the same value.
    ///
    /// A step named `<step>.data` (or `<step>.data.<x>`) owns the keys below
    /// its name: `<step>`'s `data` binding neither writes nor drops them, so
    /// that step's own fields win in any completion or merge order (review r7
    /// #2; the DSL reports the collision as a `local_runtime` finding).
    fn bind_result(&mut self, step_name: &str, result: &str) {
        if !self.envelopes.contains_key(step_name) {
            self.envelopes
                .insert(step_name.to_string(), step_envelope(None, result));
        }
        self.bind_envelope(step_name);
        if under_root(step_name, "steps") {
            // The `steps` namespace wins over a step so named (above).
            return;
        }
        let object = result_object(result).map(|o| flatten_task_sequence_data(&o));
        self.drop_replaced_root(step_name);
        self.unbind_previous_result(step_name);
        let data = format!("{step_name}.data");
        let below = format!("{data}.");
        let stale: Vec<String> = self
            .variables
            .keys()
            .filter(|k| (**k == data || k.starts_with(&below)) && !self.shadowed(step_name, k))
            .cloned()
            .collect();
        for k in stale {
            self.unbind(&k);
        }
        if let Some(serde_json::Value::Object(map)) = &object {
            for (k, v) in map {
                if k == "result" {
                    continue;
                }
                let key = format!("{step_name}.{k}");
                if k == "data" {
                    self.bind_data(step_name, &key, v, 0);
                    continue;
                }
                self.put_json(&key, v);
                self.bind_children(&key, v, 1);
            }
            if !map.contains_key("data") {
                self.bind_data(step_name, &data, object.as_ref().expect("an object"), 0);
            }
            for (k, v) in map {
                if k == "result" || k == "data" {
                    continue;
                }
                let key = format!("{step_name}.{k}");
                let mut keys = vec![key.clone()];
                child_keys(&key, v, 1, &mut keys);
                for key in keys {
                    self.result_owner.insert(key, step_name.to_string());
                }
            }
        }
        self.put(format!("{step_name}.result"), result.to_string());
    }

    /// Before [`Self::bind_result`] binds a step: drop a workload (or
    /// inherited) binding of the step's own name, the bare key and every
    /// descendant (codex r3 #1).  The server lays each completed step's result
    /// over the workload keys, so with workload `fetch: old` and step `fetch`
    /// returning `{x: 1}`, `{{ fetch.x }}`, `{{ fetch.data.x }}` and
    /// `{{ fetch.result }}` read the step, in templates as in the guards
    /// ([`Self::guard_variables`] already layers them that way), instead of
    /// the scalar parent hiding its dotted children.
    ///
    /// [`Self::bind_result`] never writes a bare `<step>` key, so one present
    /// came from another layer.  Kept: a name a `set:` or a transition's
    /// `args` wrote (laid over the step results on the server, so it wins),
    /// a dotted `set:` key under the name (`ctx.fetch.ok`) and its children,
    /// and the keys a step named `<step>.data` owns ([`Self::shadowed`]).  A
    /// dotted step name (`fetch.data`) replaces nothing: it never is a root.
    fn drop_replaced_root(&mut self, step_name: &str) {
        if step_name.contains('.')
            || !self.variables.contains_key(step_name)
            || self.persisted.contains(step_name)
            || self.immediate.contains(step_name)
        {
            return;
        }
        let set_below: Vec<&String> = self
            .persisted
            .iter()
            .chain(&self.immediate)
            .filter(|key| key.len() > step_name.len() && under_root(key, step_name))
            .collect();
        let gone: Vec<String> = self
            .variables
            .keys()
            .filter(|k| {
                under_root(k, step_name)
                    && !self.shadowed(step_name, k)
                    && !set_below.iter().any(|key| under_root(k, key))
            })
            .cloned()
            .collect();
        for key in gone {
            self.unbind(&key);
        }
    }

    /// Whether a `set:` (durable, or a transition's) or a transition's
    /// target `args` wrote `steps`: the server lays those over its context
    /// after the `steps` namespace, so they win over it.
    fn steps_overridden(&self) -> bool {
        self.persisted.contains("steps") || self.immediate.contains("steps")
    }

    /// Bind `steps.<step>` to the step's recorded envelope, replacing what
    /// was there (see [`Self::bind_result`]); nothing while a `set:` key
    /// `steps` wins, or for a step name that is no dotted identifier (`a.b`,
    /// `my-step`, `1st`: no dotted reference reads it on the server, codex
    /// r3 #3; `dsl::aliases` reports the references and recommends a
    /// rename).
    fn bind_envelope(&mut self, step_name: &str) {
        if self.steps_overridden() || !dsl::is_step_identifier(step_name) {
            return;
        }
        let Some(envelope) = self.envelopes.get(step_name) else {
            return;
        };
        let key = format!("steps.{step_name}");
        let mut fresh = HashMap::new();
        bind_envelope_into(&mut fresh, &key, envelope);
        clear_root_owned(self, &key);
        self.variables.extend(fresh);
    }

    /// Rebind the whole `steps` namespace from the recorded envelopes (after
    /// a transition's `steps` overlay is restored), unless a `set:` key
    /// `steps` wins.
    fn rebind_namespace(&mut self) {
        if self.steps_overridden() {
            return;
        }
        clear_root_owned(self, "steps");
        let mut names: Vec<String> = self.envelopes.keys().cloned().collect();
        names.sort();
        for name in names {
            self.bind_envelope(&name);
        }
    }

    /// The server's whole `steps` namespace: every completed step's
    /// envelope by name.
    fn namespace_value(&self) -> serde_json::Value {
        serde_json::Value::Object(self.envelopes.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
    }

    /// Remove the `<step>.<field>` keys (and their children) the step's
    /// previous result bound in [`Self::bind_result`] that no other binding
    /// has written since.  `<step>.data` and `<step>.result` are left to the
    /// caller.
    fn unbind_previous_result(&mut self, step_name: &str) {
        let mut owned: Vec<String> = Vec::new();
        self.result_owner.retain(|key, step| {
            if step == step_name {
                owned.push(key.clone());
                false
            } else {
                true
            }
        });
        for key in owned {
            self.unbind(&key);
        }
    }

    /// The variables a `when:` guard is evaluated against (noetl/cli#132):
    /// this context, with the names the guard references bound the way the
    /// server's guard context binds them (orchestrate-core
    /// `WorkflowState::build_context`, `with_ctx_shims`, and the `event`
    /// injection on a loop step's arcs).
    ///
    /// The server assembles that context in layers, a later one replacing an
    /// earlier binding of the same name: the workload keys, the `workload`
    /// object, each step's result under its name, the persisted `set:`
    /// context, then the run metadata (`path`, ...); the `ctx` / `workload`
    /// shims only fill a name still unbound, and a completed loop step's arcs
    /// get `event` last.  What the orchestrator applies to that built
    /// context before evaluating a guard (the just-completed step's `set:`,
    /// a fired transition's target `args` and arc `set:`) wins over all of
    /// it, for the guards evaluated before the next step completes (review
    /// r3 #1).  Locally, for each referenced root:
    ///
    /// - a name in [`Self::immediate`] keeps its binding, over everything;
    /// - `path`: the playbook's `metadata.path`, over any other binding;
    /// - a name a `set:` wrote keeps that binding;
    /// - otherwise `<step>`: the step's result, an object with a `data` key
    ///   added (a copy of itself) unless it has one, over a workload (or
    ///   inherited) binding of the name and over the `ctx` / `workload`
    ///   namespace for a step so named; a top-level array result is bound
    ///   as the bare root, so an index path (`loop_step.0.ok`) reaches it;
    /// - `steps`: the server's result namespace (noetl/cli#131), the map of
    ///   every completed step's envelope and each `steps.<step>.*` path as
    ///   [`Self::bind_result`] binds it, over a step or workload key so named
    ///   (only a `set:` / transition key `steps`, above, wins over it);
    /// - `workload`: the effective workload object, over a workload key of
    ///   that name;
    /// - `event` / `event.name` (`loop.done`), only when `loop_done`,
    ///   replacing any other `event` binding.
    ///
    /// Each of these replaces the root and all its descendants (review r2
    /// #2): no field of an earlier binding survives under the new value,
    /// except a dotted `set:` key under the root (`ctx.fetch.ok`), which the
    /// local runtime binds as that path.
    ///
    /// Then a referenced name still unbound gets the server's value when it
    /// has one: a bare `<step>` as above, the whole `workload` (the whole
    /// context when the playbook has none), the whole `ctx` (the server's
    /// shim is the whole context, which always holds `execution_id` and
    /// `steps`, so it is never empty; locally it is the bare names and
    /// `steps`, which is equally truthy but not the same text), or a path
    /// deeper than [`BIND_DEPTH`] reaches ([`Self::deep_value`]).
    ///
    /// Anything else stays unbound (undefined, false), as before.  Borrowed
    /// when the guard needs nothing changed.
    fn guard_variables(&self, guard: &str, loop_done: bool) -> Cow<'_, HashMap<String, String>> {
        let names = guard_references(guard);
        let mut owned: Option<HashMap<String, String>> = None;
        let mut roots: Vec<&str> = Vec::new();
        for name in &names {
            let root = name.split('.').next().unwrap_or(name);
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
        for root in roots {
            // The winning layer's bindings of `root` and its descendants; a
            // bare `<step>` / `workload` is left to the fill below.
            let mut fresh: HashMap<String, String> = HashMap::new();
            if self.immediate.contains(root) || (root != "path" && self.persisted.contains(root)) {
                let Some(text) = self.variables.get(root) else {
                    continue;
                };
                fresh.insert(root.to_string(), text.clone());
                if let Ok(v @ serde_json::Value::Object(_)) = serde_json::from_str::<serde_json::Value>(text) {
                    bind_children_into(&mut fresh, root, &v, 0);
                }
            } else if root == "path" {
                let Some(path) = &self.metadata_path else {
                    continue;
                };
                fresh.insert("path".to_string(), path.clone());
                replace_root(&self.variables, &mut owned, root, fresh);
                continue;
            } else if root == "steps" {
                // The server's `steps` namespace (noetl/cli#131), over a step
                // or workload key so named: the whole map, and each step's
                // envelope as the templates bind it.
                fresh.insert("steps".to_string(), self.namespace_value().to_string());
                for (name, envelope) in &self.envelopes {
                    if dsl::is_step_identifier(name) {
                        bind_envelope_into(&mut fresh, &format!("steps.{name}"), envelope);
                    }
                }
            } else if let Some(result) = self.step_results.get(root).cloned() {
                // Any step name, `ctx` and `workload` included (review r2 #1).
                // The same `<step>.data` alias the template context binds
                // (noetl/cli#131); a step named under this root keeps its keys.
                bind_result_into(&mut fresh, root, &result, &self.step_names);
                // A top-level array result (a loop step's) is the bare step
                // root, so `{{ loop_step.0.ok }}` indexes it (review r3 #2).
                if let Ok(v @ serde_json::Value::Array(_)) = serde_json::from_str::<serde_json::Value>(&result) {
                    fresh.insert(root.to_string(), json_to_text(&v));
                }
                let step_names = Arc::clone(&self.step_names);
                let kept: Vec<(String, String)> = self
                    .variables
                    .iter()
                    .filter(|(k, _)| shadowed_key(&step_names, root, k))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                fresh.extend(kept);
            } else if let Some(serde_json::Value::Object(map)) = self
                .workload_text
                .as_ref()
                .filter(|_| root == "workload")
                .and_then(|t| serde_json::from_str(t).ok())
            {
                for (k, v) in &map {
                    let key = format!("workload.{k}");
                    bind_children_into(&mut fresh, &key, v, 0);
                    fresh.insert(key, workload_value_text(v).unwrap_or_else(|_| json_to_text(v)));
                }
            } else {
                continue;
            }
            // A dotted `set:` key under `root` (`ctx.fetch.ok`) stays bound,
            // a durable one or one the current transition wrote.  Not under
            // `steps`: on the server a key `steps.a` is a separate top-level
            // key that never merges into the namespace, so `steps.a` reads
            // the envelope (only an exact key `steps` overrides it).
            for key in self.persisted.iter().chain(&self.immediate) {
                if root != "steps" && key.len() > root.len() && under_root(key, root) {
                    fresh.extend(
                        self.variables
                            .iter()
                            .filter(|(k, _)| under_root(k, key))
                            .map(|(k, v)| (k.clone(), v.clone())),
                    );
                }
            }
            replace_root(&self.variables, &mut owned, root, fresh);
        }
        if loop_done {
            let vars = owned.get_or_insert_with(|| self.variables.clone());
            clear_root(vars, "event");
            vars.insert("event".to_string(), r#"{"name":"loop.done"}"#.to_string());
            vars.insert("event.name".to_string(), "loop.done".to_string());
        }
        for name in names {
            let value = {
                let vars = owned.as_ref().unwrap_or(&self.variables);
                if vars.contains_key(&name) {
                    continue;
                }
                self.server_guard_value(vars, &name)
            };
            if let Some(value) = value {
                owned.get_or_insert_with(|| self.variables.clone()).insert(name, value);
            }
        }
        match owned {
            Some(vars) => Cow::Owned(vars),
            None => Cow::Borrowed(&self.variables),
        }
    }

    /// The server's value for a guard name `vars` leaves unbound (see
    /// [`Self::guard_variables`]), as context text.
    fn server_guard_value(&self, vars: &HashMap<String, String>, name: &str) -> Option<String> {
        // `steps` was settled by the overlay; a path below the bind depth
        // reads the envelopes ([`Self::deep_value`]), never a step so named.
        if under_root(name, "steps") {
            return self.deep_value(vars, name);
        }
        // A step result first: it replaces the `ctx` / `workload` namespace of
        // the same name (review r2 #1); `path` was settled by the overlay.
        if let Some(result) = self.step_results.get(name) {
            return Some(step_guard_text(result));
        }
        match name {
            "ctx" => return Some(self.whole_context_text()),
            "workload" => return Some(self.workload_text.clone().unwrap_or_else(|| self.whole_context_text())),
            "path" => return self.metadata_path.clone(),
            _ => {}
        }
        self.deep_value(vars, name)
    }

    /// A dotted path below the bind depth: navigate, by object key or array
    /// index (`rows.0.a`, as the server's template engine does), the JSON of
    /// the deepest bound ancestor that holds a container: a workload list or
    /// map (its JSON value; the context holds its YAML text), an object whose
    /// fields are bound, or a JSON array.  `None` when a key or index on the
    /// way is missing.
    fn deep_value(&self, vars: &HashMap<String, String>, path: &str) -> Option<String> {
        let segs: Vec<&str> = path.split('.').collect();
        for i in (1..segs.len()).rev() {
            let prefix = segs[..i].join(".");
            let Some(text) = vars.get(&prefix) else {
                continue;
            };
            let root = match self.collections.get(&prefix) {
                Some((bound, value)) if bound == text => value.clone(),
                _ => {
                    let child = format!("{prefix}.");
                    match serde_json::from_str::<serde_json::Value>(text) {
                        Ok(v @ serde_json::Value::Array(_)) => v,
                        Ok(v @ serde_json::Value::Object(_)) if vars.keys().any(|k| k.starts_with(&child)) => v,
                        _ => continue,
                    }
                }
            };
            let mut value = &root;
            for seg in &segs[i..] {
                value = match value {
                    serde_json::Value::Object(map) => map.get(*seg)?,
                    serde_json::Value::Array(items) => items.get(seg.parse::<usize>().ok()?)?,
                    _ => return None,
                };
            }
            return Some(json_to_text(value));
        }
        None
    }

    /// The whole context for `{{ ctx }}`: the bare names and `steps` (the
    /// envelopes, unless a `set:` key `steps` wins).
    fn whole_context_text(&self) -> String {
        let mut map: serde_json::Map<String, serde_json::Value> = self
            .variables
            .iter()
            .filter(|(k, _)| !k.contains('.'))
            .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
            .collect();
        if !self.steps_overridden() {
            map.insert("steps".to_string(), self.namespace_value());
        }
        serde_json::Value::Object(map).to_string()
    }

    /// Prepare a join's context: keep this (the arriving branch's) variables,
    /// add every result the run recorded since (sibling branches included,
    /// as the server's join sees all its upstreams' results) and take the
    /// run bookkeeping from `run`, so [`Self::absorb_outcome`] afterwards
    /// merges back only what the join and its successors did.
    fn adopt_results(&mut self, run: &Self) {
        self.merge_result_less_envelopes(None, run);
        let mut results: Vec<(&String, &String)> = run.step_results.iter().collect();
        results.sort();
        for (name, value) in results {
            let envelope = run.envelopes.get(name);
            if self.step_results.get(name) != Some(value) || self.envelopes.get(name) != envelope {
                if let Some(envelope) = envelope {
                    self.envelopes.insert(name.clone(), envelope.clone());
                }
                self.bind_result(name, value);
                self.step_results.insert(name.clone(), value.clone());
            }
        }
        self.executed_steps = run.executed_steps.clone();
        self.last_result_step = run.last_result_step.clone();
        self.completions = run.completions;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rendered `set:` pairs: each text as the renderer types it
    /// ([`noetl_executor::template::typed_value`], what
    /// [`PlaybookRunner::render_set_values`] returns for it).
    fn set_pairs(pairs: &[(&str, &str)]) -> Vec<(String, serde_json::Value)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), noetl_executor::template::typed_value(v)))
            .collect()
    }

    #[test]
    fn http_basic_auth_password_keeps_surrounding_whitespace() {
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let mut ctx = ExecutionContext::new();
        ctx.set_variable("pw".into(), "  s3cret \t".into());
        let auth: noetl_executor::playbook::AuthConfig =
            serde_yaml::from_str("{type: basic, username: \" bob \", password: \"  lit pw  \"}").unwrap();
        let r = runner.render_http_auth(&auth, &ctx).unwrap();
        assert_eq!(r.password.as_ref().unwrap().expose(), "  lit pw  ");
        assert_eq!(r.username.as_deref(), Some("bob"), "username renders like other fields");
        let auth: noetl_executor::playbook::AuthConfig =
            serde_yaml::from_str("{type: basic, username: bob, password: \" {{ pw }} \"}").unwrap();
        let r = runner.render_http_auth(&auth, &ctx).unwrap();
        assert_eq!(r.password.as_ref().unwrap().expose(), "   s3cret \t ");
    }

    /// The tool from a one-step playbook's `tool:` block.
    fn parity_tool(yaml: &str) -> Tool {
        let step: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
        serde_yaml::from_value(step["tool"].clone()).unwrap()
    }

    /// Codex r2 P2: no key of an object_store tool echoes its template when
    /// it does not render, in any form the error is printed.
    #[test]
    fn object_store_render_errors_name_the_key_only() {
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let ctx = ExecutionContext::new();
        for (key, prefix, suffix) in [
            ("endpoint", "", ""),
            ("metadata", "{ note: ", " }"),
            ("auth", "{ token: ", " }"),
            ("content", "[ ", " ]"),
        ] {
            for template in [
                // An unclosed tag, a syntax error, and a filter the error names.
                "https://u:S3NTINEL@h/{{ tmpl_mark",
                "S3NTINEL {{ tmpl_mark S3NTINEL }}",
                "{{ 'tmpl_mark' | S3NTINEL }}",
            ] {
                let tool = parity_tool(&format!(
                    "tool: {{kind: object_store, provider: s3, operation: bucket_list, {key}: \
                     {prefix}\"{template}\"{suffix}}}"
                ));
                let Tool::ObjectStore { auth, content, fields } = tool else {
                    panic!("not an object_store tool")
                };
                let Err(e) = runner.render_object_store(auth.as_ref(), content.as_ref(), &fields, &ctx) else {
                    panic!("{key}: {template} must not render")
                };
                for shown in [format!("{e}"), format!("{e:#}"), format!("{e:?}")] {
                    assert!(shown.contains(&format!("'{key}'")), "{shown}");
                    assert!(!shown.contains("S3NTINEL") && !shown.contains("tmpl_mark"), "{shown}");
                }
            }
        }
    }

    fn padded_ctx() -> ExecutionContext {
        let mut ctx = ExecutionContext::new();
        ctx.set_variable("pad".into(), "  sub  ".into());
        ctx.set_variable("key".into(), " K ".into());
        ctx
    }

    #[test]
    fn shell_env_keys_and_values_keep_surrounding_whitespace() {
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let ctx = padded_ctx();
        let Tool::Shell { env, .. } = parity_tool(
            "tool: {kind: shell, command: 'true', env: {LIT: \"  padded  \", TPL: \" {{ pad }} \", \
             \"{{ key }}\": x, N: 7}}",
        ) else {
            panic!("not a shell tool")
        };
        let r = runner.render_string_map(&env, &ctx).unwrap();
        assert_eq!(r["LIT"], serde_json::json!("  padded  "));
        assert_eq!(r["TPL"], serde_json::json!("   sub   "));
        assert_eq!(r[" K "], serde_json::json!("x"), "keys render verbatim too");
        assert_eq!(r["N"], serde_json::json!(7), "scalars pass through");
    }

    /// `kind: python`: `code:` and every `script:` string render without a
    /// trim (surrounding whitespace kept, as the distributed renderer keeps a
    /// string that stays a string).
    #[test]
    fn python_code_renders_verbatim_and_script_strings_render() {
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let ctx = padded_ctx();
        let tool = parity_tool(
            "tool: {kind: python, code: \"x = '{{ pad }}' \", script: {uri: \" {{ pad }} \", source: {type: inline, \
             code: \" {{ pad }} \"}}}",
        );
        let Tool::Python { code, script, .. } = tool else {
            panic!("not a python tool")
        };
        let code = code.expect("code");
        assert_eq!(runner.render_verbatim(&code, &ctx).unwrap(), "x = '  sub  ' ");
        let script = runner.render_python_script(&script.expect("script"), &ctx).unwrap();
        assert_eq!(script.uri.as_deref(), Some("   sub   "), "not trimmed");
        let source = script.source.expect("source");
        assert_eq!(source.code.as_deref(), Some("   sub   "));
        assert_eq!(source.source_type.as_deref(), Some("inline"));
    }

    /// `kind: python` `args:` / `input:` keys and string values keep their
    /// surrounding whitespace, as the distributed command renderer keeps
    /// it; numeric text is still typed and structures recurse.
    #[test]
    fn python_args_keep_surrounding_whitespace() {
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let ctx = padded_ctx();
        let Tool::Python { args, .. } = parity_tool(
            "tool: {kind: python, code: 'pass', input: {lit: \"  padded  \", tpl: \" {{ pad }} \", \
             \"{{ key }}\": x, n: \" 3 \", nested: {list: [\"  a  \", \"{{ pad }}\"]}}}",
        ) else {
            panic!("not a python tool")
        };
        let r = runner.render_string_map(&args, &ctx).unwrap();
        assert_eq!(r["lit"], serde_json::json!("  padded  "));
        assert_eq!(r["tpl"], serde_json::json!("   sub   "));
        assert_eq!(r[" K "], serde_json::json!("x"), "keys render verbatim too");
        assert_eq!(r["n"], serde_json::json!(3), "numeric text is typed");
        assert_eq!(r["nested"], serde_json::json!({"list": ["  a  ", "  sub  "]}));
    }

    /// The optional `script:` strings are typed like the server's rendered
    /// config: one that renders blank or `null` is unset (so an `http`
    /// source falls back to `script.uri`), a number is refused, and so is an
    /// inline `source.code` that types as one.  `source.timeout` renders for
    /// the bridge to type.
    #[test]
    fn python_script_optional_strings_are_null_typed() {
        use noetl_executor::tools_bridge::{python_source_kind, PythonSourceKind};
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let mut ctx = padded_ctx();
        ctx.set_variable("blank".into(), "".into());
        ctx.set_variable("secs".into(), "45".into());
        let tool = parity_tool(
            "tool: {kind: python, script: {uri: 'http://h/s.py', source: {type: http, endpoint: '{{ blank }}', \
             method: 'null', auth: ' ', timeout: '{{ secs }}'}}}",
        );
        let Tool::Python { script, .. } = tool else {
            panic!("not a python tool")
        };
        let script = runner.render_python_script(&script.expect("script"), &ctx).unwrap();
        let source = script.source.clone().expect("source");
        assert_eq!(source.endpoint, None, "a blank endpoint is unset");
        assert_eq!(source.method, None);
        assert_eq!(source.auth, None);
        assert_eq!(source.timeout, Some(serde_json::json!("45")));
        let kind = python_source_kind(None, Some(&script)).unwrap();
        let fallback = PythonSourceKind::Http("http://h/s.py".to_string());
        assert_eq!(kind, fallback, "falls back to script.uri like noetl-tools");

        let tool = parity_tool("tool: {kind: python, script: {uri: '{{ blank }}', source: {type: '', code: 'pass'}}}");
        let Tool::Python { script, .. } = tool else {
            panic!("not a python tool")
        };
        let script = runner.render_python_script(&script.expect("script"), &ctx).unwrap();
        assert_eq!(script.uri, None);
        let source = script.source.expect("source");
        assert_eq!(source.source_type, None, "a blank type is the default inline");
        assert_eq!(source.code.as_deref(), Some("pass"));

        for code in ["'{{ blank }}'", "'null'", "' '"] {
            let tool = parity_tool(&format!("tool: {{kind: python, script: {{source: {{code: {code}}}}}}}"));
            let Tool::Python { script, .. } = tool else {
                panic!("not a python tool")
            };
            let script = runner.render_python_script(&script.expect("script"), &ctx).unwrap();
            assert_eq!(
                script.source.expect("source").code,
                None,
                "{code}: blank / null code is unset"
            );
        }
        let tool = parity_tool("tool: {kind: python, script: {source: {code: '{{ secs }}'}}}");
        let Tool::Python { script, .. } = tool else {
            panic!("not a python tool")
        };
        let err = runner
            .render_python_script(&script.expect("script"), &ctx)
            .unwrap_err()
            .to_string();
        assert!(err.contains("`script.source.code:` must be a string"), "{err}");

        let tool = parity_tool("tool: {kind: python, script: {uri: x, source: {type: http, endpoint: '{{ secs }}'}}}");
        let Tool::Python { script, .. } = tool else {
            panic!("not a python tool")
        };
        let rendered = runner.render_python_script(&script.expect("script"), &ctx);
        let err = rendered.unwrap_err().to_string();
        assert!(err.contains("`script.source.endpoint:` must be a string"), "{err}");
    }

    #[test]
    fn python_script_string_types_like_the_server() {
        assert_eq!(python_script_string("k", "").unwrap(), None);
        assert_eq!(python_script_string("k", "  ").unwrap(), None);
        assert_eq!(python_script_string("k", "null").unwrap(), None);
        assert_eq!(python_script_string("k", "None").unwrap(), None);
        assert_eq!(python_script_string("k", "GET").unwrap().as_deref(), Some("GET"));
        assert_eq!(python_script_string("k", " a b ").unwrap().as_deref(), Some(" a b "));
        for bad in ["7", "true", "[1]"] {
            let err = python_script_string("script.uri", bad).unwrap_err().to_string();
            assert!(err.contains("`script.uri:` must be a string"), "{bad}: {err}");
        }
    }

    #[test]
    fn http_json_strings_keep_surrounding_whitespace() {
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let ctx = padded_ctx();
        let Tool::Http { json: Some(json), .. } = parity_tool(
            "tool: {kind: http, url: 'http://x', json: {lit: \"  padded  \", tpl: \" {{ pad }} \", \
             nested: {list: [\"  a  \", \" {{ pad }}\", 3]}, n: \" 3 \"}}",
        ) else {
            panic!("not an http tool with json")
        };
        let r = runner.render_value_verbatim(&json, &ctx).unwrap();
        assert_eq!(
            r,
            serde_json::json!({
                "lit": "  padded  ",
                "tpl": "   sub   ",
                "nested": {"list": ["  a  ", "   sub  ", 3]},
                "n": 3,
            }),
            "strings keep their whitespace; numeric text is still typed"
        );
        // A top-level string body, literal and templated.
        assert_eq!(
            runner
                .render_value_verbatim(&serde_json::json!("  top  "), &ctx)
                .unwrap(),
            serde_json::json!("  top  ")
        );
        assert_eq!(
            runner
                .render_value_verbatim(&serde_json::json!("{{ pad }}"), &ctx)
                .unwrap(),
            serde_json::json!("  sub  ")
        );
    }

    #[test]
    fn http_form_keys_and_values_keep_surrounding_whitespace() {
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let ctx = padded_ctx();
        let Tool::Http { form: Some(form), .. } = parity_tool(
            "tool: {kind: http, url: 'http://x', form: {lit: \"  padded  \", tpl: \"{{ pad }}\", \
             \"{{ key }}\": v, n: 2}}",
        ) else {
            panic!("not an http tool with form")
        };
        let r = runner.render_string_map(&form, &ctx).unwrap();
        assert_eq!(r["lit"], serde_json::json!("  padded  "));
        assert_eq!(r["tpl"], serde_json::json!("  sub  "));
        assert_eq!(r[" K "], serde_json::json!("v"));
        assert_eq!(r["n"], serde_json::json!(2));
    }

    #[test]
    fn shell_env_and_form_values_are_typed_like_the_server() {
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let mut ctx = padded_ctx();
        ctx.set_variable("none".into(), "null".into());
        ctx.set_variable("count".into(), " 3 ".into());
        ctx.set_variable("flag".into(), "True".into());
        ctx.set_variable("obj".into(), "{\"a\": 1}".into());
        let Tool::Shell { env, .. } = parity_tool(
            "tool: {kind: shell, command: 'true', env: {NONE: \"{{ none }}\", LIT_NULL: \"null\", \
             COUNT: \"{{ count }}\", FLAG: \"{{ flag }}\", PAD: \" {{ pad }} \", BLANK: \"\", \
             N: 7, B: false, Z: null}}",
        ) else {
            panic!("not a shell tool")
        };
        let r = runner.render_string_map(&env, &ctx).unwrap();
        assert_eq!(r["NONE"], serde_json::Value::Null);
        assert_eq!(r["LIT_NULL"], serde_json::Value::Null, "literal strings are typed too");
        assert_eq!(r["COUNT"], serde_json::json!(3));
        assert_eq!(r["FLAG"], serde_json::json!(true));
        assert_eq!(
            r["PAD"],
            serde_json::json!("   sub   "),
            "strings keep their whitespace"
        );
        assert_eq!(r["BLANK"], serde_json::Value::Null);
        assert_eq!(r["N"], serde_json::json!(7));
        assert_eq!(r["B"], serde_json::json!(false));
        assert_eq!(r["Z"], serde_json::Value::Null);
        let env = noetl_executor::tools_bridge::shell_env(&r).unwrap();
        assert_eq!(env["NONE"], "");
        assert_eq!(env["COUNT"], "3");
        assert_eq!(env["FLAG"], "true");
        assert_eq!(env["PAD"], "   sub   ");

        // An env value rendering to a JSON object is refused by the bridge.
        let Tool::Shell { env, .. } = parity_tool("tool: {kind: shell, command: 'true', env: {OBJ: \"{{ obj }}\"}}")
        else {
            panic!("not a shell tool")
        };
        let r = runner.render_string_map(&env, &ctx).unwrap();
        assert_eq!(r["OBJ"], serde_json::json!({"a": 1}));
        let err = noetl_executor::tools_bridge::shell_env(&r).unwrap_err().to_string();
        assert!(err.contains("env.OBJ") && err.contains("object"), "{err}");

        let Tool::Http { form: Some(form), .. } = parity_tool(
            "tool: {kind: http, url: 'http://x', form: {gone: \"{{ none }}\", n: \"{{ count }}\", \
             tpl: \"{{ pad }}\"}}",
        ) else {
            panic!("not an http tool with form")
        };
        let r = runner.render_string_map(&form, &ctx).unwrap();
        assert_eq!(r["gone"], serde_json::Value::Null, "noetl-tools drops a null field");
        assert_eq!(r["n"], serde_json::json!(3));
        assert_eq!(r["tpl"], serde_json::json!("  sub  "));
    }

    #[test]
    fn scalar_options_render_templates_and_keep_literals() {
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let mut ctx = ExecutionContext::new();
        ctx.set_variable("t".into(), "30".into());
        let tpl = Some(serde_json::json!("{{ t }}"));
        assert_eq!(
            runner.render_scalar_option(&tpl, &ctx).unwrap(),
            Some(serde_json::json!("30"))
        );
        let lit = Some(serde_json::json!(false));
        assert_eq!(runner.render_scalar_option(&lit, &ctx).unwrap(), lit);
        assert_eq!(runner.render_scalar_option(&None, &ctx).unwrap(), None);
    }

    #[test]
    fn defang_template_markers_table() {
        for (input, want) in [
            ("", ""),
            ("{", "{"),
            ("{{", "{ {"),
            ("{{{", "{ { {"),
            ("{{{{", "{ { { {"),
            ("{ {", "{ {"),
            ("{%", "{ %"),
            ("{#", "{ #"),
            ("{{%", "{ { %"),
            ("}}", "}}"),
            ("%{ #", "%{ #"),
            ("é{{ü{%ß", "é{ {ü{ %ß"),
            ("x {{ workload.secret }} y", "x { { workload.secret }} y"),
        ] {
            assert_eq!(defang_template_markers(input), want, "input {input:?}");
            assert_eq!(defang_template_markers(want), want, "not idempotent on {want:?}");
        }
    }

    #[test]
    fn defang_value_breaks_template_openers_at_every_depth_and_in_keys() {
        let v = serde_json::json!({
            "a": "x {{ workload.secret }} y",
            "{{ k }}": [ "{{{{", { "n": "{{" }, 1, true, null, 1.5 ],
            "tags": "{% raw %} and {# note #}",
            "plain": "no markers { here } and } }",
        });
        let d = defang_value(&v);
        assert_eq!(d["a"], "x { { workload.secret }} y");
        assert_eq!(d["{ { k }}"][0], "{ { { {");
        assert_eq!(d["{ { k }}"][1]["n"], "{ {");
        assert_eq!(d["{ { k }}"][2], 1);
        assert_eq!(d["{ { k }}"][3], true);
        assert!(d["{ { k }}"][4].is_null());
        assert_eq!(d["{ { k }}"][5], 1.5);
        assert_eq!(d["tags"], "{ % raw %} and { # note #}");
        assert_eq!(d["plain"], v["plain"]);
        let text = d.to_string();
        assert!(
            !text.contains("{{") && !text.contains("{%") && !text.contains("{#"),
            "{d}"
        );
        assert_eq!(defang_value(&d), d);
    }

    fn loop_joins_of(steps: &str) -> Vec<String> {
        let yaml = format!(
            "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: {{name: lj, path: tests/lj}}\nworkflow:\n{steps}"
        );
        let pb = crate::dsl::load_local(&yaml).expect("loads");
        loop_join_errors(&pb.core.workflow)
    }

    const LOOP_BACK: &str = "    next:\n      spec: {mode: exclusive}\n      arcs:\n        - {step: a, when: \"{{ false }}\"}\n        - {step: done}\n  - step: done\n    tool: {kind: noop}\n";

    /// Rulings D2: only a join two branches of one fan-out reach in the same
    /// pass, with the fan-out and the join on one cycle, is refused.
    #[test]
    fn loop_join_errors_refuse_only_a_fan_in_on_a_cycle() {
        let n = "    tool: {kind: noop}\n";
        // Diamond on the cycle: refused once, at `c` (not again at `check`).
        let errs = loop_joins_of(&format!(
            "  - step: start\n{n}    next: a\n  - step: a\n{n}    next: [b, c]\n  - step: b\n{n}    next: c\n  - step: c\n{n}    next: check\n  - step: check\n{n}{LOOP_BACK}"
        ));
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(
            errs[0].starts_with("step 'c' is a fan-in join inside a loop"),
            "{errs:?}"
        );
        // Both branches converge on the loop's own check step: refused too.
        let errs = loop_joins_of(&format!(
            "  - step: start\n{n}    next: a\n  - step: a\n{n}    next: [b, c]\n  - step: b\n{n}    next: check\n  - step: c\n{n}    next: check\n  - step: check\n{n}{LOOP_BACK}"
        ));
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].starts_with("step 'check' is a fan-in join"), "{errs:?}");
        // A plain loop (no fan-out): fine.
        assert!(loop_joins_of(&format!(
            "  - step: start\n{n}    next: a\n  - step: a\n{n}    next: check\n  - step: check\n{n}{LOOP_BACK}"
        ))
        .is_empty());
        // A fan-out inside the loop whose branches do not meet again in the
        // pass (`c` leaves the loop): fine.
        assert!(loop_joins_of(&format!(
            "  - step: start\n{n}    next: a\n  - step: a\n{n}    next: [check, c]\n  - step: c\n{n}  - step: check\n{n}{LOOP_BACK}"
        ))
        .is_empty());
        // An exclusive router with two arcs into the same step: one fires.
        assert!(loop_joins_of(&format!(
            "  - step: start\n{n}    next: a\n  - step: a\n{n}    next:\n      arcs: [{{step: b, when: \"{{{{ x }}}}\"}}, {{step: c}}]\n  - step: b\n{n}    next: check\n  - step: c\n{n}    next: check\n  - step: check\n{n}{LOOP_BACK}"
        ))
        .is_empty());
        // A diamond outside the loop, feeding a loop: the join plan gates it.
        assert!(loop_joins_of(&format!(
            "  - step: start\n{n}    next: [b, c]\n  - step: b\n{n}    next: c\n  - step: c\n{n}    next: a\n  - step: a\n{n}    next: check\n  - step: check\n{n}{LOOP_BACK}"
        ))
        .is_empty());
        // An inclusive router is a fan-out.
        let errs = loop_joins_of(&format!(
            "  - step: start\n{n}    next: a\n  - step: a\n{n}    next:\n      spec: {{mode: inclusive}}\n      arcs: [{{step: b}}, {{step: c}}]\n  - step: b\n{n}    next: c\n  - step: c\n{n}    next: check\n  - step: check\n{n}{LOOP_BACK}"
        ));
        assert_eq!(errs.len(), 1, "{errs:?}");
    }

    #[test]
    fn join_plan_counts_forward_upstreams_only() {
        let yaml = r#"apiVersion: noetl.io/v2
kind: Playbook
metadata: {name: joins, path: tests/joins}
workflow:
  - step: start
    tool: {kind: shell, cmds: ["echo s"]}
    next: [left, right]
  - step: left
    tool: {kind: shell, cmds: ["echo l"]}
    next: right
  - step: right
    tool: {kind: shell, cmds: ["echo r"]}
    next: check
  - step: check
    tool: {kind: shell, cmds: ["echo c"]}
    next:
      spec: {mode: exclusive}
      arcs:
        - step: right
          when: "{{ false }}"
        - step: done
  - step: done
    tool: {kind: shell, cmds: ["echo d"]}
"#;
        let pb = crate::dsl::load_local(yaml).expect("loads");
        let plan = JoinPlan::new(&pb.core.workflow);
        // `right` has two forward upstreams (`start`, `left`); its third,
        // `check`, is a loop back-edge (right reaches check), as on the
        // server's `build_incoming_arcs`.
        assert_eq!(plan.joins, HashSet::from(["right".to_string()]));
        assert!(plan.is_join_arrival("left", "right"));
        assert!(plan.is_join_arrival("start", "right"));
        assert!(!plan.is_join_arrival("check", "right"));
        assert!(!plan.is_join_arrival("right", "check"));
    }

    #[test]
    fn facts_out_bytes_never_hold_a_registered_value() {
        const SECRET: &str = "facts-out-secret-6d2c";
        let _l = noetl_executor::secret_scrubber::test_lock();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("facts.jsonl");
        let result = serde_json::json!({
            "provider_fact": {
                "outcome": "changed",
                "urn": "urn:test:service",
                "desired": {"api_key": SECRET, "pin": 918273645},
            }
        })
        .to_string();
        {
            let _g = noetl_executor::secret_scrubber::begin_run();
            noetl_executor::secret_scrubber::register(SECRET);
            noetl_executor::secret_scrubber::register("918273645");
            write_facts_out(&out, &result).unwrap();
        }
        let bytes = std::fs::read(&out).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(!text.contains(SECRET) && !text.contains("918273645"), "{text}");
        let line: serde_json::Value = serde_json::from_str(text.trim()).expect("valid JSONL");
        assert_eq!(line["provider_fact"]["desired"]["api_key"], "[REDACTED]");
        assert_eq!(line["provider_fact"]["desired"]["pin"], "[REDACTED]");
        assert_eq!(line["provider_fact"]["urn"], "urn:test:service");
    }

    #[test]
    fn scrubbed_prefix_scrubs_before_cutting_at_a_char_boundary() {
        const TOKEN: &str = "prefix-token-ab12cd34ef";
        let _l = noetl_executor::secret_scrubber::test_lock();
        let _g = noetl_executor::secret_scrubber::begin_run();
        noetl_executor::secret_scrubber::register(TOKEN);
        // The token straddles the cut, after multi-byte characters.
        let text = format!("{}{TOKEN}{}", "é".repeat(190), "ü".repeat(50));
        let (head, cut) = scrubbed_prefix(&text, 200);
        assert!(cut);
        assert!(!head.contains("prefix-tok"), "{head}");
        assert_eq!(head.chars().count(), 200);
        assert!(head.ends_with("[REDACTED]"), "{head}");
        assert_eq!(scrubbed_prefix("short", 200), ("short".to_string(), false));
    }

    #[test]
    fn the_outcome_envelope_keeps_step_names_and_scrubs_values() {
        let _l = noetl_executor::secret_scrubber::test_lock();
        let _g = noetl_executor::secret_scrubber::begin_run();
        noetl_executor::secret_scrubber::register("postgres");
        noetl_executor::secret_scrubber::register("123456789");
        let outcome = RunOutcome {
            status: "ok".into(),
            playbook_name: "postgres_report".into(),
            playbook_path: "/pb/postgres.yaml".into(),
            executed_steps: vec!["postgres_version".into()],
            step_results: [
                ("postgres_version".to_string(), "postgres 16".to_string()),
                ("pin".to_string(), r#"{"pin": 123456789}"#.to_string()),
            ]
            .into_iter()
            .collect(),
            final_result: Some(r#"{"pin": 123456789}"#.into()),
            error: Some("connect as postgres failed".into()),
            ..Default::default()
        };
        let out = scrub_outcome(outcome);
        assert_eq!(out.executed_steps, vec!["postgres_version".to_string()]);
        assert_eq!(out.step_results["postgres_version"], "[REDACTED] 16");
        let pin: serde_json::Value = serde_json::from_str(&out.step_results["pin"]).unwrap();
        assert_eq!(pin["pin"], "[REDACTED]");
        let fin: serde_json::Value = serde_json::from_str(out.final_result.as_deref().unwrap()).unwrap();
        assert_eq!(fin["pin"], "[REDACTED]");
        assert_eq!(out.playbook_name, "[REDACTED]_report");
        assert_eq!(out.playbook_path, "/pb/[REDACTED].yaml");
        assert_eq!(out.error.as_deref(), Some("connect as [REDACTED] failed"));
    }

    #[test]
    fn a_poisoned_scrubber_replaces_every_outcome_string() {
        use noetl_executor::secret_scrubber::{self as scrubber, CAPACITY_EXCEEDED, MAX_VALUE_LEN};
        const TOKEN: &str = "outcome-token-8f7e6d";
        let _l = scrubber::test_lock();
        let _g = scrubber::begin_run();
        scrubber::register(TOKEN);
        scrubber::register(&"x".repeat(MAX_VALUE_LEN + 1));
        assert!(scrubber::is_poisoned());
        let outcome = RunOutcome {
            status: "ok".into(),
            playbook_name: format!("pb-{TOKEN}"),
            playbook_path: format!("/pb/{TOKEN}.yaml"),
            executed_steps: vec!["fetch".into()],
            step_results: [
                ("fetch".to_string(), format!(r#"{{"echo": "{TOKEN}"}}"#)),
                ("plain".to_string(), format!("got {TOKEN}")),
                ("clean".to_string(), "nothing here".to_string()),
            ]
            .into_iter()
            .collect(),
            final_result: Some(format!(r#"{{"echo": "{TOKEN}"}}"#)),
            error: Some(format!("failed with {TOKEN}")),
            ..Default::default()
        };
        let out = scrub_outcome(outcome);
        let json = serde_json::to_string(&out).unwrap();
        assert!(!json.contains(TOKEN), "{json}");
        assert!(out.step_results.values().all(|v| v == CAPACITY_EXCEEDED), "{json}");
        assert_eq!(out.final_result.as_deref(), Some(CAPACITY_EXCEEDED));
        assert_eq!(out.error.as_deref(), Some(CAPACITY_EXCEEDED));
        assert_eq!(out.playbook_name, CAPACITY_EXCEEDED);
        // Step names are kept: callers look results up by them.
        assert_eq!(out.executed_steps, vec!["fetch".to_string()]);
        assert!(out.step_results.contains_key("fetch"));
    }

    #[test]
    fn last_result_is_the_most_recent_completion() {
        let mut ctx = ExecutionContext::new();
        assert_eq!(ctx.last_result(), None);
        // Enough names that HashMap iteration order would differ from
        // insertion order for at least one prefix.
        let names: Vec<String> = (0..32).map(|i| format!("step_{i}")).collect();
        for (i, n) in names.iter().enumerate() {
            ctx.set_step_result(n.clone(), format!("r{i}"));
            assert_eq!(ctx.last_result(), Some(format!("r{i}")), "after {n}");
        }
        // A re-run (back-edge) of an earlier step becomes the latest.
        ctx.set_step_result("step_3".into(), "again".into());
        assert_eq!(ctx.last_result(), Some("again".into()));
    }

    #[test]
    fn guard_references_are_the_names_outside_literals_and_filters() {
        assert_eq!(
            guard_references("{{ fetch and not cfg.a.b }} {{ x | lower }} {{ 'ctx' == y.z. }}"),
            vec!["fetch", "cfg.a.b", "x", "y.z"]
        );
        assert_eq!(
            guard_references("fetch == 'a' or event.name"),
            vec!["fetch", "event.name"]
        );
    }

    /// noetl/cli#132: what a guard sees beyond the local context, with the
    /// server's values (orchestrate-core `build_context`, `with_ctx_shims`).
    #[test]
    fn guards_see_the_names_the_server_binds() {
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let guard = |ctx: &ExecutionContext, g: &str| runner.evaluate_guard(g, ctx).unwrap();
        let mut ctx = ExecutionContext::new();

        // Bare step: the result object with a `data` copy; unbound before it ran.
        assert!(!guard(&ctx, "{{ fetch }}"));
        ctx.set_step_result("fetch".into(), r#"{"x":{"a":{"b":{"c":{"d":{"e":"deep"}}}}}}"#.into());
        ctx.set_step_result("empty".into(), "{}".into());
        ctx.set_step_result("flag".into(), "false".into());
        assert!(guard(&ctx, "{{ fetch }}"));
        assert!(
            guard(&ctx, "{{ empty }}"),
            "the server's `{{}}` gains `data`, so it is truthy"
        );
        assert!(!guard(&ctx, "{{ flag }}"));
        let vars = ctx.guard_variables("{{ empty }}", false);
        assert_eq!(vars["empty"], r#"{"data":{}}"#);

        // Deep paths, below the bind depth, from the step result and the workload.
        assert!(!ctx.variables.contains_key("fetch.x.a.b.c.d.e"));
        assert!(guard(&ctx, "{{ fetch.x.a.b.c.d.e == 'deep' }}"));
        assert!(!guard(&ctx, "{{ fetch.x.a.b.c.d.missing }}"));
        let cfg = serde_json::json!({"a": {"b": {"c": {"d": {"e": {"f": 1}}}}}});
        ctx.bind("cfg", &cfg);
        assert!(guard(&ctx, "{{ cfg.a.b.c.d.e.f }}"));
        assert_eq!(
            ctx.guard_variables("{{ cfg.a.b.c.d.e }}", false)["cfg.a.b.c.d.e"],
            r#"{"f":1}"#
        );

        // `path`, `workload` and `ctx`.
        assert!(!guard(&ctx, "{{ path }}"));
        ctx.metadata_path = Some("tests/p".into());
        assert!(guard(&ctx, "{{ path == 'tests/p' }}"));
        assert!(guard(&ctx, "{{ workload }}"), "no workload: the whole context");
        ctx.workload_text = Some("{}".into());
        assert!(!guard(&ctx, "{{ workload }}"), "an empty workload renders `{{}}`");
        assert!(guard(&ctx, "{{ ctx }}"));

        // Nothing to change means no copy.
        assert!(matches!(ctx.guard_variables("{{ fetch.x }}", false), Cow::Borrowed(_)));

        // Deep array paths: by index, from a step result and a workload list.
        ctx.set_step_result(
            "list".into(),
            r#"{"rows":[{"a":{"b":{"c":{"d":{"e":"deep"}}}}}]}"#.into(),
        );
        assert!(guard(&ctx, "{{ list.rows.0.a.b.c.d.e == 'deep' }}"));
        assert!(!guard(&ctx, "{{ list.rows.1.a.b.c.d.e }}"));
        assert!(!guard(&ctx, "{{ list.rows.x.a }}"));
        let rows = serde_json::json!([{"a": {"b": {"c": {"d": {"e": "deep"}}}}}]);
        ctx.bind_children("rows", &rows, 0);
        // Recorded after the write, as `bind_workload_keys` does: a write
        // drops the key's collection record (codex r5 #2).
        ctx.set_variable("rows".into(), "- a: ...".into());
        ctx.collections.insert("rows".into(), ("- a: ...".into(), rows));
        assert!(guard(&ctx, "{{ rows.0.a.b.c.d.e == 'deep' }}"));
        assert!(!guard(&ctx, "{{ rows.1.a.b.c.d.e }}"));
    }

    /// noetl/cli#132 review r1 #1: the server's guard context is assembled
    /// workload, step results, persisted `set:` context, run metadata, a
    /// later layer replacing an earlier binding of the same name.
    #[test]
    fn guard_names_follow_the_server_precedence() {
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let guard = |ctx: &ExecutionContext, g: &str| runner.evaluate_guard(g, ctx).unwrap();
        let mut ctx = ExecutionContext::new();
        ctx.metadata_path = Some("catalog/path".into());
        ctx.workload_text = Some(r#"{"path":"other","fetch":{"w":1},"workload":"key"}"#.into());

        // Workload key `path`: `metadata.path` wins.
        ctx.set_variable("path".into(), "other".into());
        assert!(guard(&ctx, "{{ path == 'catalog/path' }}"));
        assert!(!guard(&ctx, "{{ path == 'other' }}"));

        // Workload key equal to a step name: the step's result wins, fields too.
        let fetch = serde_json::json!({"w": 1});
        ctx.bind("fetch", &fetch);
        assert!(guard(&ctx, "{{ fetch.w == 1 }}"), "before the step ran: the workload");
        ctx.set_step_result("fetch".into(), r#"{"s":2}"#.into());
        assert!(guard(&ctx, "{{ fetch.s == 2 }}"));
        assert!(!guard(&ctx, "{{ fetch.w }}"), "the workload's field is gone");
        let bare: serde_json::Value =
            serde_json::from_str(&ctx.guard_variables("{{ fetch }}", false)["fetch"]).unwrap();
        assert_eq!(bare, serde_json::json!({"s": 2, "data": {"s": 2}}));

        // Workload key `workload`: the workload object wins.
        ctx.set_variable("workload".into(), "key".into());
        assert_eq!(
            ctx.guard_variables("{{ workload }}", false)["workload"],
            r#"{"path":"other","fetch":{"w":1},"workload":"key"}"#
        );

        // A `set:` is applied after the server's `build_context`: it wins over
        // a step name and over `path` for the guards right after it (review
        // r3 #1).  Once the next step completes, the persisted value still
        // wins over a step name but `metadata.path` wins over it.
        apply_set(
            &mut ctx,
            &set_pairs(&[("ctx.fetch", "persisted"), ("path", "set")]),
            true,
        );
        assert!(guard(&ctx, "{{ fetch == 'persisted' }}"));
        assert!(guard(&ctx, "{{ path == 'set' }}"));
        ctx.immediate.clear();
        assert!(guard(&ctx, "{{ fetch == 'persisted' }}"));
        assert!(guard(&ctx, "{{ path == 'catalog/path' }}"));

        // Without `metadata.path`, a bound `path` keeps its binding.
        ctx.metadata_path = None;
        assert!(guard(&ctx, "{{ path == 'set' }}"));
        assert!(matches!(ctx.guard_variables("{{ path }}", false), Cow::Borrowed(_)));
    }

    /// noetl/cli#132 review r3 #1: a transition's target `args` are applied
    /// after the server's `build_context`, so they win over a completed
    /// step's result and over `path` for the target's guard.
    #[test]
    fn guard_target_args_win_over_step_results_and_path() {
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let guard = |ctx: &ExecutionContext, g: &str| runner.evaluate_guard(g, ctx).unwrap();
        let mut ctx = ExecutionContext::new();
        ctx.metadata_path = Some("catalog/path".into());
        ctx.set_step_result("fetch".into(), r#"{"ok":true,"n":1}"#.into());
        let mut args = HashMap::new();
        args.insert("fetch".to_string(), serde_json::json!({"ok": false}));
        args.insert("path".to_string(), serde_json::json!("arg"));
        let t = Transition {
            step: "next".into(),
            args: Some(args),
            set: Vec::new(),
        };
        runner.apply_transition(&t, &mut ctx);
        assert!(guard(&ctx, "{{ not fetch.ok }}"));
        assert!(!guard(&ctx, "{{ fetch.n }}"), "the result's fields are gone");
        assert!(guard(&ctx, "{{ path == 'arg' }}"));
        // The next completion ends the args' precedence (they are not persisted).
        ctx.immediate.clear();
        assert!(guard(&ctx, "{{ fetch.ok and path == 'catalog/path' }}"));
    }

    /// noetl/cli#132 review r4 #2: target `args` and an arc `set:` only
    /// overlay the target's context; once the target completes, later guards
    /// see the durable step `set:` value again, and an arc `set:` name is not
    /// made durable.
    #[test]
    fn transition_overlays_do_not_replace_durable_set_values() {
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let guard = |ctx: &ExecutionContext, g: &str| runner.evaluate_guard(g, ctx).unwrap();
        let mut ctx = ExecutionContext::new();
        apply_set(
            &mut ctx,
            &set_pairs(&[("ctx.mode", "persisted"), ("ctx.cfg", r#"{"a":1}"#)]),
            true,
        );
        let mut args = HashMap::new();
        args.insert("mode".to_string(), serde_json::json!("temporary"));
        args.insert("cfg".to_string(), serde_json::json!({"b": 2}));
        let t = Transition {
            step: "next".into(),
            args: Some(args),
            set: set_pairs(&[("ctx.cfg.c", "3"), ("ctx.fresh", "arc")]),
        };
        runner.apply_transition(&t, &mut ctx);
        assert!(guard(&ctx, "{{ mode == 'temporary' and ctx.mode == 'temporary' }}"));
        assert!(guard(&ctx, "{{ cfg.b == 2 and cfg.c == 3 }}"));
        assert!(!guard(&ctx, "{{ cfg.a }}"), "the durable value's fields are overlaid");
        assert!(guard(&ctx, "{{ fresh == 'arc' }}"));
        assert!(!ctx.persisted.contains("fresh"), "an arc `set:` is not durable");

        // The target completed.
        ctx.restore_overlaid();
        ctx.immediate.clear();
        ctx.set_step_result("fresh".into(), r#"{"ok":true}"#.into());
        assert!(guard(&ctx, "{{ mode == 'persisted' and ctx.mode == 'persisted' }}"));
        assert!(guard(&ctx, "{{ cfg.a == 1 }}"));
        assert!(!guard(&ctx, "{{ cfg.b }}") && !guard(&ctx, "{{ cfg.c }}"));
        assert!(
            guard(&ctx, "{{ fresh.ok }}"),
            "the step result wins over the arc `set:`"
        );
    }

    /// noetl/cli#132 review r6 #2: every transition overlay ends when the
    /// target completes, not only one over a durable `set:` value: a name
    /// the transition replaced (a workload key, a step result's field) holds
    /// its old value again and a name it added is unbound.
    #[test]
    fn transition_overlays_end_when_the_target_completes() {
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let guard = |ctx: &ExecutionContext, g: &str| runner.evaluate_guard(g, ctx).unwrap();
        let mut ctx = ExecutionContext::new();
        ctx.bind("flag", &serde_json::json!(true));
        ctx.bind("ctx.flag", &serde_json::json!(true));
        ctx.bind("cfg", &serde_json::json!({"a": 1}));
        let mut args = HashMap::new();
        args.insert("flag".to_string(), serde_json::json!(false));
        args.insert("added".to_string(), serde_json::json!("arg"));
        let t = Transition {
            step: "next".into(),
            args: Some(args),
            set: set_pairs(&[("ctx.cfg", r#"{"b":2}"#), ("ctx.fresh", "arc")]),
        };
        runner.apply_transition(&t, &mut ctx);
        assert!(guard(
            &ctx,
            "{{ not flag and not ctx.flag and added and cfg.b and fresh }}"
        ));
        assert!(!guard(&ctx, "{{ cfg.a }}"));

        // The target completed (its result is bound after the restore).
        ctx.restore_overlaid();
        ctx.immediate.clear();
        ctx.set_step_result("next".into(), r#"{"ok":true}"#.into());
        assert!(guard(&ctx, "{{ flag and ctx.flag and cfg.a == 1 and next.ok }}"));
        assert!(!guard(&ctx, "{{ cfg.b }}"));
        assert!(!guard(&ctx, "{{ added }}") && !guard(&ctx, "{{ fresh }}"));
        assert!(!ctx.variables.contains_key("ctx.added") && !ctx.variables.contains_key("ctx.fresh"));
    }

    /// noetl/cli#132 review r3 #2: a top-level array result (a loop step's)
    /// is indexed from the bare step root.
    #[test]
    fn guard_indexes_a_top_level_array_result() {
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let guard = |ctx: &ExecutionContext, g: &str| runner.evaluate_guard(g, ctx).unwrap();
        let mut ctx = ExecutionContext::new();
        ctx.set_step_result("loop_step".into(), r#"[{"ok":true,"n":{"m":"x"}},{"ok":false}]"#.into());
        assert!(guard(&ctx, "{{ loop_step.0.ok }}"));
        assert!(!guard(&ctx, "{{ loop_step.1.ok }}"));
        assert!(!guard(&ctx, "{{ loop_step.2.ok }}"));
        assert!(guard(&ctx, "{{ loop_step.0.n.m == 'x' }}"));
        assert!(guard(&ctx, "{{ loop_step }}"));
        ctx.set_step_result("empty".into(), "[]".into());
        assert!(!guard(&ctx, "{{ empty.0 }}"));
    }

    /// A workload bound as the run binds it: `<key>`, `workload.<key>` and
    /// `ctx.<key>`, fields included.
    fn bind_workload_like_run(ctx: &mut ExecutionContext, workload: serde_json::Value) {
        let map = workload.as_object().unwrap().clone();
        ctx.workload_text = Some(workload.to_string());
        for (key, value) in &map {
            let text = workload_value_text(value).unwrap();
            for k in [key.clone(), format!("workload.{key}"), format!("ctx.{key}")] {
                ctx.bind_children(&k, value, 0);
                ctx.set_variable(k, text.clone());
            }
        }
    }

    /// noetl/cli#132 review r2 #1: a step named like a namespace (`workload`,
    /// `ctx`) replaces that namespace in a guard, as on the server.
    #[test]
    fn guard_step_named_like_a_namespace_wins() {
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let guard = |ctx: &ExecutionContext, g: &str| runner.evaluate_guard(g, ctx).unwrap();
        let mut ctx = ExecutionContext::new();
        bind_workload_like_run(&mut ctx, serde_json::json!({"a": 1, "flag": true}));
        assert!(guard(&ctx, "{{ workload }}"));
        assert!(guard(&ctx, "{{ workload.a == 1 }}"));

        ctx.set_step_result("workload".into(), "false".into());
        assert!(!guard(&ctx, "{{ workload }}"));
        assert!(!guard(&ctx, "{{ workload.a }}"), "the workload's fields are gone");
        assert!(!guard(&ctx, "{{ workload.flag }}"));

        ctx.set_step_result("workload".into(), r#"{"ok":false}"#.into());
        assert!(guard(&ctx, "{{ workload and not workload.ok }}"));
        assert!(!guard(&ctx, "{{ workload.a }}"));

        apply_set(&mut ctx, &set_pairs(&[("ctx.x", "1")]), true);
        assert!(guard(&ctx, "{{ ctx.a == 1 and ctx.x == 1 }}"));
        ctx.set_step_result("ctx".into(), r#"{"y":2}"#.into());
        assert!(guard(&ctx, "{{ ctx.y == 2 }}"));
        // One name per guard: inside a compound expression an unbound name
        // is its literal text locally (the evaluator's, not this overlay's).
        assert!(!guard(&ctx, "{{ ctx.a }}"), "the namespace's fields are gone");
        assert!(!guard(&ctx, "{{ ctx.x }}"));
        ctx.set_step_result("ctx".into(), "false".into());
        assert!(!guard(&ctx, "{{ ctx }}"));
    }

    /// noetl/cli#132 review r2 #2: each replacing layer (a `set:`, a step
    /// result, the workload object) leaves none of the old value's
    /// descendants, scalar over object and object over object.
    #[test]
    fn guard_layers_replace_descendants() {
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let guard = |ctx: &ExecutionContext, g: &str| runner.evaluate_guard(g, ctx).unwrap();
        let mut ctx = ExecutionContext::new();

        // `set:` scalar over a result object.
        ctx.set_step_result("fetch".into(), r#"{"ok":true,"n":{"m":1}}"#.into());
        assert!(guard(&ctx, "{{ fetch.ok and fetch.n.m == 1 }}"));
        apply_set(&mut ctx, &set_pairs(&[("ctx.fetch", "false")]), true);
        assert!(!guard(&ctx, "{{ fetch }}"));
        assert!(!guard(&ctx, "{{ fetch.ok }}"));
        assert!(!guard(&ctx, "{{ fetch.n.m }}"));
        // ... and it stays the winner when the step runs again.
        ctx.set_step_result("fetch".into(), r#"{"ok":true}"#.into());
        assert!(!guard(&ctx, "{{ fetch.ok }}"));
        assert!(!guard(&ctx, "{{ fetch }}"));

        // `set:` object over object, `ctx.<name>` too.
        apply_set(&mut ctx, &set_pairs(&[("ctx.cfg", r#"{"a":{"b":1}}"#)]), true);
        assert!(guard(&ctx, "{{ cfg.a.b == 1 and ctx.cfg.a.b == 1 }}"));
        apply_set(&mut ctx, &set_pairs(&[("ctx.cfg", r#"{"c":2}"#)]), true);
        assert!(guard(&ctx, "{{ cfg.c == 2 and ctx.cfg.c == 2 }}"));
        for name in ["cfg.a", "cfg.a.b", "ctx.cfg.a", "ctx.cfg.a.b"] {
            assert!(!guard(&ctx, &format!("{{{{ {name} }}}}")), "{name}");
        }
        // `set:` scalar over object under `ctx.`.
        apply_set(&mut ctx, &set_pairs(&[("ctx.cfg", "0")]), true);
        assert!(!guard(&ctx, "{{ cfg.c }}"));
        assert!(!guard(&ctx, "{{ ctx.cfg.c }}"));

        // Result object over a workload object, and over an earlier result.
        let mut ctx = ExecutionContext::new();
        bind_workload_like_run(&mut ctx, serde_json::json!({"probe": {"a": {"b": 1}}}));
        assert!(guard(&ctx, "{{ probe.a.b == 1 }}"));
        ctx.set_step_result("probe".into(), r#"{"a":5}"#.into());
        assert!(guard(&ctx, "{{ probe.a == 5 }}"));
        assert!(!guard(&ctx, "{{ probe.a.b }}"));
        ctx.set_step_result("probe".into(), r#"{"c":{"d":1}}"#.into());
        assert!(guard(&ctx, "{{ probe.c.d == 1 }}"));
        assert!(!guard(&ctx, "{{ probe.a }}"));
        // Result scalar over a workload object.
        bind_workload_like_run(&mut ctx, serde_json::json!({"other": {"a": 1}}));
        ctx.set_step_result("other".into(), "0".into());
        assert!(!guard(&ctx, "{{ other }}"));
        assert!(!guard(&ctx, "{{ other.a }}"));

        // The workload object over a workload key named `workload`: no field
        // of the key's value is left under `workload.`.
        let mut ctx = ExecutionContext::new();
        bind_workload_like_run(&mut ctx, serde_json::json!({"workload": {"a": {"b": 1}}, "c": 2}));
        assert!(guard(&ctx, "{{ workload.c == 2 and workload.workload.a.b == 1 }}"));
        assert!(!guard(&ctx, "{{ workload.a }}"));
        assert!(!guard(&ctx, "{{ workload.a.b }}"));
        let vars = ctx.guard_variables("{{ workload.a.b }}", false);
        assert!(
            !vars.keys().any(|k| k == "workload.a" || k.starts_with("workload.a.")),
            "{vars:?}"
        );
    }

    #[test]
    fn guard_loop_done_event_replaces_any_binding() {
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let mut ctx = ExecutionContext::new();

        // `event` only on a completed loop step's arcs, replacing any binding.
        ctx.set_variable("event".into(), "other".into());
        ctx.set_variable("event.kind".into(), "x".into());
        assert!(!runner.evaluate_guard("{{ event.name == 'loop.done' }}", &ctx).unwrap());
        assert!(runner
            .evaluate_guard_at("{{ event.name == 'loop.done' }}", &ctx, true)
            .unwrap());
        assert!(!runner.evaluate_guard_at("{{ event.kind }}", &ctx, true).unwrap());
    }

    #[test]
    fn remote_references_are_refused_by_name_and_local_paths_pass() {
        for remote in [
            "noetl://ni-b/xc/target",
            "noetl://ni-b/xc/target@2",
            "peer/ni-b/xc/target",
        ] {
            let e = refuse_remote_reference(remote).unwrap_err().to_string();
            assert!(
                e.contains("another NoETL instance") && e.contains("NOETL_CATALOG_REMOTE_CALLS"),
                "{e}"
            );
        }
        for local in ["child.yaml", "./sub/child.yaml", "peer/", "peer/x", "peers/a/b.yaml"] {
            assert!(refuse_remote_reference(local).is_ok(), "{local}");
        }
    }

    #[test]
    fn sink_target_names_a_secret_and_a_poisoned_scrubber_apart() {
        use noetl_executor::secret_scrubber as scrubber;
        let _scrub = scrubber::test_lock();
        let run = scrubber::begin_run();
        scrubber::register("sink-target-secret-77");
        assert_eq!(sink_target("out/plain.json".into()).unwrap(), "out/plain.json");
        let err = sink_target("out/sink-target-secret-77.json".into()).unwrap_err();
        assert_eq!(
            err.to_string(),
            "sink target contains a secret value; refusing to write"
        );
        scrubber::register(&"x".repeat(scrubber::MAX_VALUE_LEN + 1));
        for target in ["out/plain.json", "out/sink-target-secret-77.json"] {
            let err = sink_target(target.into()).unwrap_err();
            assert_eq!(
                err.to_string(),
                "secret scrubber capacity exceeded; refusing to write",
                "{target}"
            );
        }
        drop(run);
        assert!(sink_target("out/plain.json".into()).is_ok());
    }

    #[test]
    fn a_local_run_that_calls_another_instance_fails_with_the_reason() {
        let _scrub = noetl_executor::secret_scrubber::test_lock();
        let dir = std::env::temp_dir().join(format!("noetl-remote-ref-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pb = dir.join("caller.yaml");
        std::fs::write(
            &pb,
            "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: { name: caller, path: t/caller }\nworkflow:\n  - step: start\n    tool: { kind: playbook, path: \"noetl://ni-b/xc/target\", remote: delegate, return_result: true }\n",
        )
        .unwrap();
        let err = PlaybookRunner::new(pb).with_quiet(true).run().unwrap_err();
        let chain = format!("{err:#}");
        std::fs::remove_dir_all(&dir).ok();
        assert!(chain.contains("names a playbook on another NoETL instance"), "{chain}");
    }

    #[test]
    fn test_template_rendering() {
        let mut context = ExecutionContext::new();
        context.set_variable("workload.cluster".to_string(), "noetl".to_string());

        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let result = runner
            .render_template(
                "kind load docker-image noetl:latest --name {{ workload.cluster }}",
                &context,
            )
            .unwrap();

        assert_eq!(result, "kind load docker-image noetl:latest --name noetl");
    }

    #[test]
    fn test_condition_evaluation_equality() {
        let context = ExecutionContext::new();
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));

        // Test equality
        assert!(runner.evaluate_condition("'test' == 'test'", &context).unwrap());
        assert!(!runner.evaluate_condition("'test' == 'other'", &context).unwrap());
    }

    #[test]
    fn test_condition_evaluation_inequality() {
        let context = ExecutionContext::new();
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));

        // Test inequality
        assert!(runner.evaluate_condition("'test' != 'other'", &context).unwrap());
        assert!(!runner.evaluate_condition("'test' != 'test'", &context).unwrap());
    }

    #[test]
    fn test_condition_evaluation_with_variables() {
        let mut context = ExecutionContext::new();
        context.set_variable("workload.action".to_string(), "build".to_string());

        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));

        // Test condition with variable substitution
        assert!(runner
            .evaluate_condition("{{ workload.action == 'build' }}", &context)
            .unwrap());
        assert!(!runner
            .evaluate_condition("{{ workload.action == 'deploy' }}", &context)
            .unwrap());
    }

    #[test]
    fn test_condition_evaluation_truthy() {
        let context = ExecutionContext::new();
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));

        // Test truthy values
        assert!(runner.evaluate_condition("true", &context).unwrap());
        assert!(runner.evaluate_condition("1", &context).unwrap());
        assert!(runner.evaluate_condition("non-empty", &context).unwrap());

        // Test falsy values
        assert!(!runner.evaluate_condition("false", &context).unwrap());
        assert!(!runner.evaluate_condition("0", &context).unwrap());
        assert!(!runner.evaluate_condition("", &context).unwrap());
    }

    #[test]
    fn next_mode_parses_like_the_server() {
        assert_eq!(NextMode::default(), NextMode::Exclusive);
        assert_eq!(NextMode::parse("inclusive"), NextMode::Inclusive);
        assert_eq!(NextMode::parse("INCLUSIVE"), NextMode::Inclusive);
        assert_eq!(NextMode::parse("exclusive"), NextMode::Exclusive);
        assert_eq!(NextMode::parse("anything"), NextMode::Exclusive);
    }

    #[test]
    fn set_scopes_strip_ctx_iter_step_only() {
        let mut ctx = ExecutionContext::new();
        apply_set(
            &mut ctx,
            &set_pairs(&[
                ("ctx.a", "1"),
                ("iter.b", "2"),
                ("step.c", "3"),
                ("d", "4"),
                ("other.e", "5"),
            ]),
            true,
        );
        for (k, v) in [
            ("a", "1"),
            ("b", "2"),
            ("c", "3"),
            ("d", "4"),
            ("other.e", "5"),
            ("ctx.a", "1"),
        ] {
            assert_eq!(ctx.variables.get(k).map(String::as_str), Some(v), "{k}");
        }
        assert!(!ctx.variables.contains_key("e"), "an unknown scope is not stripped");
    }

    #[test]
    fn scoped_bindings_are_restored() {
        let mut ctx = ExecutionContext::new();
        ctx.set_variable("item".into(), "outer".into());
        let mut saved = Saved::default();
        ctx.bind_tracked("item", &serde_json::json!({"id": 7}), &mut saved);
        assert_eq!(ctx.variables["item.id"], "7");
        ctx.restore(saved);
        assert_eq!(ctx.variables["item"], "outer");
        assert!(!ctx.variables.contains_key("item.id"));
    }

    #[test]
    fn object_results_expose_their_fields() {
        let mut ctx = ExecutionContext::new();
        ctx.set_step_result("check".into(), r#"{"ok": true, "result": "x", "n": {"m": 1}}"#.into());
        assert_eq!(ctx.variables["check.ok"], "true");
        assert_eq!(ctx.variables["check.n.m"], "1");
        assert!(
            ctx.variables["check.result"].starts_with('{'),
            "<step>.result stays the whole result"
        );
    }

    // The server's result aliases (orchestrate-core 0.2.1
    // `WorkflowState::build_context`), one test per case of its rule.

    fn bound(ctx: &ExecutionContext, key: &str) -> Option<String> {
        ctx.variables.get(key).cloned()
    }

    /// A flat object result: the synthetic `<step>.data` is the whole
    /// result, so `a.x` and `a.data.x` agree.  `steps.a` is the envelope,
    /// not the user's fields (noetl/cli#131).
    #[test]
    fn a_flat_object_result_gets_the_synthetic_data_alias() {
        let mut ctx = ExecutionContext::new();
        let result = r#"{"id":7,"status":"ok","n":{"m":1}}"#;
        ctx.set_step_result("a".into(), result.into());
        for key in ["a.id", "a.data.id"] {
            assert_eq!(bound(&ctx, key).as_deref(), Some("7"), "{key}");
        }
        for key in ["a.n.m", "a.data.n.m"] {
            assert_eq!(bound(&ctx, key).as_deref(), Some("1"), "{key}");
        }
        assert_eq!(bound(&ctx, "steps.a.status").as_deref(), Some("COMPLETED"));
        assert_eq!(
            bound(&ctx, "steps.a.context.result.context.data.id").as_deref(),
            Some("7")
        );
        assert_eq!(bound(&ctx, "steps.a.id"), None, "a user field is not an envelope field");
        let data: serde_json::Value = serde_json::from_str(&ctx.variables["a.data"]).unwrap();
        assert_eq!(data, serde_json::from_str::<serde_json::Value>(result).unwrap());
    }

    /// A result with its own `data` field keeps it: no synthetic alias.
    #[test]
    fn a_result_with_its_own_data_field_keeps_it() {
        let mut ctx = ExecutionContext::new();
        ctx.set_step_result("a".into(), r#"{"data":{"id":1},"id":2}"#.into());
        assert_eq!(bound(&ctx, "a.data.id").as_deref(), Some("1"));
        assert_eq!(bound(&ctx, "a.id").as_deref(), Some("2"));
        assert_eq!(bound(&ctx, "a.data").as_deref(), Some(r#"{"id":1}"#));
        assert_eq!(bound(&ctx, "a.data.data"), None);

        // A non-object `data` field wins too.
        let mut ctx = ExecutionContext::new();
        ctx.set_step_result("a".into(), r#"{"data":null,"id":2}"#.into());
        assert_eq!(bound(&ctx, "a.data").as_deref(), Some(""));
        assert_eq!(bound(&ctx, "a.data.id"), None);
    }

    /// An empty object is still an object: `<step>.data` is `{}`.
    #[test]
    fn an_empty_object_result_gets_an_empty_data_alias() {
        let mut ctx = ExecutionContext::new();
        ctx.set_step_result("a".into(), "{}".into());
        assert_eq!(bound(&ctx, "a.data").as_deref(), Some("{}"));
    }

    /// Text, an array or a scalar: `<step>.result` only, no `<step>.data`.
    #[test]
    fn a_non_object_result_has_no_data_alias() {
        for result in ["hello", "[1,2]", "42", "true", "{not json"] {
            let mut ctx = ExecutionContext::new();
            ctx.set_step_result("a".into(), result.into());
            assert_eq!(bound(&ctx, "a.result").as_deref(), Some(result), "{result}");
            assert_eq!(bound(&ctx, "a.data"), None, "{result}");
            let keys: Vec<&String> = ctx.variables.keys().filter(|k| !under_root(k, "steps")).collect();
            assert_eq!(keys, vec!["a.result"], "{result}: no fields");
        }
    }

    /// The synthetic `<step>.data` reaches as deep as `<step>.<field>`.
    #[test]
    fn aliases_bind_as_deep_as_step_fields() {
        let mut ctx = ExecutionContext::new();
        ctx.set_step_result("a".into(), r#"{"k":{"x":{"y":{"z":{"w":1}}}}}"#.into());
        assert!(ctx.variables.contains_key("a.k.x.y.z"));
        assert!(!ctx.variables.contains_key("a.k.x.y.z.w"));
        assert!(ctx.variables.contains_key("a.data.k.x.y.z"));
        assert!(!ctx.variables.contains_key("a.data.k.x.y.z.w"));
    }

    /// Review r4 #2: orchestrate-core's `flatten_task_sequence_data` runs
    /// before the result is bound.  A pipeline's `{label: result}` map (every
    /// value an object) exposes each task's fields at the top level too, the
    /// labels staying, so `{t: {x: 1}}` gives `a.x`, `a.data.x` and `a.t.x`.
    #[test]
    fn a_task_sequence_map_is_flattened_like_the_server() {
        let mut ctx = ExecutionContext::new();
        let result = r#"{"t":{"x":1}}"#;
        ctx.set_step_result("a".into(), result.into());
        for key in ["a.x", "a.data.x", "a.t.x", "a.data.t.x"] {
            assert_eq!(bound(&ctx, key).as_deref(), Some("1"), "{key}");
        }
        assert_eq!(
            bound(&ctx, "a.result").as_deref(),
            Some(result),
            "the result as recorded"
        );
        let data: serde_json::Value = serde_json::from_str(&ctx.variables["a.data"]).unwrap();
        assert_eq!(data, serde_json::json!({"t": {"x": 1}, "x": 1}));

        // A collision: the later label in (sorted) map order wins.
        let mut ctx = ExecutionContext::new();
        ctx.set_step_result("a".into(), r#"{"t2":{"x":2},"t1":{"x":1,"y":1}}"#.into());
        assert_eq!(bound(&ctx, "a.x").as_deref(), Some("2"));
        assert_eq!(bound(&ctx, "a.y").as_deref(), Some("1"));
        assert_eq!(bound(&ctx, "a.data.x").as_deref(), Some("2"));

        // A task's own `data` field becomes the step's: no synthetic alias.
        let mut ctx = ExecutionContext::new();
        ctx.set_step_result("a".into(), r#"{"t":{"data":{"k":1},"status":"ok"}}"#.into());
        assert_eq!(bound(&ctx, "a.data").as_deref(), Some(r#"{"k":1}"#));
        assert_eq!(bound(&ctx, "a.data.k").as_deref(), Some("1"));
        assert_eq!(bound(&ctx, "a.status").as_deref(), Some("ok"));

        // Not every value an object, or empty: unchanged.
        let mut ctx = ExecutionContext::new();
        ctx.set_step_result("a".into(), r#"{"t":{"x":1},"n":2}"#.into());
        assert_eq!(bound(&ctx, "a.x"), None);
        assert_eq!(bound(&ctx, "a.t.x").as_deref(), Some("1"));
        assert_eq!(
            flatten_task_sequence_data(&serde_json::json!({})),
            serde_json::json!({})
        );
    }

    /// Review r1 #2: a step bound again with a result of another shape
    /// (loop re-entry) leaves none of the previous alias keys behind.
    #[test]
    fn a_rebound_step_drops_its_previous_alias_keys() {
        let mut ctx = ExecutionContext::new();
        ctx.set_step_result("a".into(), r#"{"id":7,"n":{"m":1}}"#.into());
        assert_eq!(bound(&ctx, "a.data.n.m").as_deref(), Some("1"));
        ctx.set_step_result("a".into(), "42".into());
        assert_eq!(bound(&ctx, "a.result").as_deref(), Some("42"));
        let stale: Vec<&String> = ctx
            .variables
            .keys()
            .filter(|k| *k == "a.data" || k.starts_with("a.data."))
            .collect();
        assert!(stale.is_empty(), "{stale:?}");

        // Synthetic `data` -> a real `data` field: only the new field's keys.
        let mut ctx = ExecutionContext::new();
        ctx.set_step_result("a".into(), r#"{"id":7}"#.into());
        ctx.set_step_result("a".into(), r#"{"data":{"z":1}}"#.into());
        assert_eq!(bound(&ctx, "a.data").as_deref(), Some(r#"{"z":1}"#));
        assert_eq!(bound(&ctx, "a.data.z").as_deref(), Some("1"));
        assert_eq!(bound(&ctx, "a.data.id"), None);
    }

    /// Review r5: a pipeline step re-entered with a result of another shape
    /// drops the flattened fields its previous result bound, so `a.x` and
    /// `a.data.x` stay consistent; a key rebound since (a `set:` sharing the
    /// prefix) and unrelated `a.*` bindings are kept.
    #[test]
    fn a_rebound_pipeline_step_drops_its_previous_flattened_fields() {
        let mut ctx = ExecutionContext::new();
        ctx.variables.insert("a.keep".into(), "w".into());
        ctx.set_step_result("a".into(), r#"{"t":{"x":1,"n":{"m":1},"s":1}}"#.into());
        for key in ["a.x", "a.data.x", "a.t.x", "a.n.m"] {
            assert_eq!(bound(&ctx, key).as_deref(), Some("1"), "{key}");
        }
        ctx.set_variable("a.s".into(), "set".into());

        ctx.set_step_result("a".into(), r#"{"t":{"y":2}}"#.into());
        for key in ["a.y", "a.data.y", "a.t.y"] {
            assert_eq!(bound(&ctx, key).as_deref(), Some("2"), "{key}");
        }
        for key in ["a.x", "a.data.x", "a.t.x", "a.n", "a.n.m", "a.data.n"] {
            assert_eq!(bound(&ctx, key), None, "{key}: stale");
        }
        assert_eq!(bound(&ctx, "a.keep").as_deref(), Some("w"), "unrelated binding");
        assert_eq!(bound(&ctx, "a.s").as_deref(), Some("set"), "rebound since");

        // Back to the first shape: `a.x` and `a.data.x` return together.
        ctx.set_step_result("a".into(), r#"{"t":{"x":3}}"#.into());
        for key in ["a.x", "a.data.x"] {
            assert_eq!(bound(&ctx, key).as_deref(), Some("3"), "{key}");
        }
        assert_eq!(bound(&ctx, "a.y"), None);
        assert_eq!(bound(&ctx, "a.data.y"), None);
    }

    /// Review r6: a key a later binding rewrote to the SAME value the step's
    /// result gave it belongs to that binding, so a changing-shape re-run of
    /// the step keeps it (ownership, not value equality).
    #[test]
    fn a_same_valued_rebinding_survives_a_changing_shape_rerun() {
        let mut ctx = ExecutionContext::new();
        ctx.set_step_result("a".into(), r#"{"t":{"x":1,"s":1}}"#.into());
        assert_eq!(bound(&ctx, "a.s").as_deref(), Some("1"));
        ctx.set_variable("a.s".into(), "1".into());

        ctx.set_step_result("a".into(), r#"{"t":{"y":2}}"#.into());
        assert_eq!(bound(&ctx, "a.s").as_deref(), Some("1"), "same-valued set binding");
        assert_eq!(bound(&ctx, "a.x"), None, "stale result field");
        assert_eq!(bound(&ctx, "a.y").as_deref(), Some("2"));

        // A scoped binding put back restores the result's ownership too.
        let mut ctx = ExecutionContext::new();
        ctx.set_step_result("a".into(), r#"{"t":{"x":1}}"#.into());
        let mut saved = Saved::default();
        ctx.bind_tracked("a.x", &serde_json::json!(1), &mut saved);
        ctx.restore(saved);
        ctx.set_step_result("a".into(), r#"{"t":{"y":2}}"#.into());
        assert_eq!(bound(&ctx, "a.x"), None, "restored result field is stale");
    }

    /// Review r1 #3:a real `data` field is bound as deep as the synthetic
    /// alias, the depth the guard check allows for `<step>.data`.
    #[test]
    fn a_real_data_field_is_bound_as_deep_as_the_synthetic_alias() {
        let mut ctx = ExecutionContext::new();
        ctx.set_step_result("a".into(), r#"{"data":{"k":{"x":{"y":{"z":{"w":1}}}}}}"#.into());
        assert!(ctx.variables.contains_key("a.data.k.x.y.z"));
        assert!(!ctx.variables.contains_key("a.data.k.x.y.z.w"));
    }

    /// noetl/cli#131: as on the server, the `steps` namespace wins over a
    /// step literally named `steps` (which binds no `steps.*` key of its
    /// own), whatever order it and the steps named `a` / `data` / `result`
    /// complete in, and whatever order fan-out branches holding them are
    /// absorbed in.
    #[test]
    fn the_steps_namespace_wins_over_a_step_named_steps_in_any_order() {
        let named_steps = r#"{"a":{"q":2},"own":3}"#;
        let results = [
            ("steps", named_steps),
            ("a", r#"{"p":1}"#),
            ("data", r#"{"d":1}"#),
            ("result", r#"{"x":2}"#),
        ];
        let check = |ctx: &ExecutionContext, how: &str| {
            assert_eq!(bound(ctx, "steps.a.status").as_deref(), Some("COMPLETED"), "{how}");
            assert_eq!(
                bound(ctx, "steps.a.context.result.context.data.p").as_deref(),
                Some("1"),
                "{how}"
            );
            assert_eq!(bound(ctx, "steps.a.q"), None, "{how}");
            assert_eq!(bound(ctx, "steps.a.p"), None, "{how}");
            assert_eq!(bound(ctx, "steps.own"), None, "{how}");
            assert_eq!(
                bound(ctx, "steps.data.context.result.context.data.d").as_deref(),
                Some("1"),
                "{how}"
            );
            assert_eq!(bound(ctx, "steps.data.own"), None, "{how}");
            assert_eq!(
                bound(ctx, "steps.result.context.result.context.data.x").as_deref(),
                Some("2"),
                "{how}"
            );
            assert_eq!(
                bound(ctx, "steps.steps.context.result.context.data.own").as_deref(),
                Some("3"),
                "{how}: the step named `steps` is in the namespace like any other"
            );
            assert_eq!(bound(ctx, "a.p").as_deref(), Some("1"), "{how}");
            assert_eq!(bound(ctx, "data.d").as_deref(), Some("1"), "{how}");
            assert_eq!(bound(ctx, "result.x").as_deref(), Some("2"), "{how}");
        };

        // Completion order: `steps` first, then last.
        let complete = |order: &[(&str, &str)]| {
            let mut ctx = ExecutionContext::new();
            for (name, result) in order {
                ctx.set_step_result((*name).into(), (*result).into());
            }
            ctx
        };
        let mut reversed = results;
        reversed.reverse();
        let steps_first = complete(&results[..]);
        let steps_last = complete(&reversed[..]);
        check(&steps_first, "steps completes first");
        check(&steps_last, "steps completes last");
        assert_eq!(steps_first.variables, steps_last.variables);

        // Merge order: one fan-out branch per step, absorbed both ways, and
        // one branch holding all of them (absorbed in step-name order).
        let absorb = |order: &[(&str, &str)]| {
            let mut parent = ExecutionContext::new();
            let snapshot = parent.fork();
            for (name, result) in order {
                let mut branch = snapshot.fork();
                branch.set_step_result((*name).into(), (*result).into());
                parent.absorb_outcome(&snapshot, branch);
            }
            parent
        };
        let merged_first = absorb(&results[..]);
        let merged_last = absorb(&reversed[..]);
        check(&merged_first, "steps merged first");
        check(&merged_last, "steps merged last");
        assert_eq!(merged_first.variables, merged_last.variables);
        let mut parent = ExecutionContext::new();
        let snapshot = parent.fork();
        parent.absorb_outcome(&snapshot, complete(&reversed[..]));
        check(&parent, "one branch");
        assert_eq!(parent.variables, merged_first.variables);
    }

    /// noetl/cli#131: `steps.result` is the namespace's (step `result`'s
    /// envelope), never the whole result of a step named `steps`, in either
    /// completion order, as read by a plain token, a filter and a guard.
    #[test]
    fn steps_result_is_the_namespace_not_a_step_named_steps() {
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let named_steps = r#"{"result":"field","k":1}"#;
        let result_step = r#"{"x":2}"#;
        let run = |first: (&str, &str), second: (&str, &str)| {
            let mut ctx = ExecutionContext::new();
            ctx.set_step_result(first.0.into(), first.1.into());
            ctx.set_step_result(second.0.into(), second.1.into());
            ctx
        };
        let steps_first = run(("steps", named_steps), ("result", result_step));
        let result_first = run(("result", result_step), ("steps", named_steps));
        // The envelope renders as minijinja's map repr (key order is the
        // core context's, not fixed), so compare it as a value: it holds only
        // strings, numbers and maps, so the repr is valid JSON.
        let envelope = step_envelope(None, result_step);
        let rendered = |template: &str, ctx: &ExecutionContext| -> serde_json::Value {
            serde_json::from_str(&runner.render_template(template, ctx).unwrap()).unwrap()
        };
        for ctx in [&steps_first, &result_first] {
            assert_eq!(rendered("{{ steps.result }}", ctx), envelope);
            assert_eq!(rendered("{{ steps.result | trim }}", ctx), envelope);
            assert_eq!(rendered("{{ steps.result | tojson }}", ctx), envelope);
            assert!(runner
                .evaluate_guard("{{ steps.result.context.result.context.data.x == 2 }}", ctx)
                .unwrap());
            assert_eq!(bound(ctx, "result.x").as_deref(), Some("2"));
        }
        assert_eq!(steps_first.variables, result_first.variables);

        // A text result of the step named `steps` is not `steps.result`.
        for (first, second) in [
            (("steps", "kept"), ("result", "other")),
            (("result", "other"), ("steps", "kept")),
        ] {
            let ctx = run(first, second);
            assert!(!runner.evaluate_guard("{{ steps.result == 'kept' }}", &ctx).unwrap());
            assert!(runner
                .evaluate_guard("{{ steps.result.context.result.context.data == 'other' }}", &ctx)
                .unwrap());
        }
    }

    // noetl/cli#131: `steps.<name>`, the server's stored envelope, per tool
    // kind (the worker `ToolResult` each local call reports through
    // `BridgeOutcome::worker_result`).

    /// A step recorded as `execute_step` records it: the plain envelope from
    /// the tool's worker `ToolResult` (`None`: the fallback).
    fn record(ctx: &mut ExecutionContext, name: &str, result: &str, tool: Option<serde_json::Value>) {
        ctx.record_step_result(name.into(), result.into(), step_envelope(tool, result));
    }

    /// The tool-result level of `steps.<name>`.
    const TOOL: &str = "context.result.context";

    fn tool_field(ctx: &ExecutionContext, name: &str, path: &str) -> Option<String> {
        bound(ctx, &format!("steps.{name}.{TOOL}.{path}"))
    }

    #[test]
    fn the_envelope_wraps_the_worker_tool_result() {
        let envelope = step_envelope(
            Some(serde_json::json!({"status": "success", "data": {"id": 1}, "exit_code": 0})),
            r#"{"id":1}"#,
        );
        assert_eq!(
            envelope,
            serde_json::json!({
                "status": "COMPLETED",
                "context": {"result": {"status": "success", "context": {
                    "status": "success", "data": {"id": 1}, "exit_code": 0
                }}}
            })
        );
        assert!(
            envelope["context"].get("command_id").is_none() && envelope["context"].get("call_index").is_none(),
            "nondeterministic fields are left out"
        );
        // No worker `ToolResult`: the step result is the data, a string one
        // kept a string.
        assert_eq!(
            step_envelope(None, "plain text")["context"]["result"]["context"],
            serde_json::json!({"status": "success", "data": "plain text"})
        );
    }

    #[test]
    fn a_shell_step_envelope_has_data_and_top_level_streams() {
        let mut ctx = ExecutionContext::new();
        let data = serde_json::json!({"exit_code": 0, "stdout": "hi\n", "stderr": ""});
        let tool = serde_json::json!({
            "status": "success", "data": data, "stdout": "hi\n", "stderr": "", "exit_code": 0
        });
        record(&mut ctx, "sh", &data.to_string(), Some(tool));
        assert_eq!(bound(&ctx, "steps.sh.status").as_deref(), Some("COMPLETED"));
        assert_eq!(
            bound(&ctx, "steps.sh.context.result.status").as_deref(),
            Some("success")
        );
        assert_eq!(
            bound(&ctx, &format!("steps.sh.{TOOL}.status")).as_deref(),
            Some("success")
        );
        assert_eq!(tool_field(&ctx, "sh", "data.stdout").as_deref(), Some("hi\n"));
        assert_eq!(tool_field(&ctx, "sh", "stdout").as_deref(), Some("hi\n"));
        assert_eq!(tool_field(&ctx, "sh", "stderr").as_deref(), Some(""));
        assert_eq!(tool_field(&ctx, "sh", "exit_code").as_deref(), Some("0"));
        assert_eq!(tool_field(&ctx, "sh", "duration_ms"), None);
        // The user's view is unchanged.
        assert_eq!(bound(&ctx, "sh.stdout").as_deref(), Some("hi\n"));
        assert_eq!(bound(&ctx, "sh.data.exit_code").as_deref(), Some("0"));
    }

    /// The worker's http `data` (no local `status` alias) with the response's
    /// own `data` key: `steps.h...data.data` is the parsed body, while
    /// `h.data` is that same body (the result has its own `data`).
    #[test]
    fn an_http_step_envelope_has_the_worker_data_with_its_own_data_key() {
        let mut ctx = ExecutionContext::new();
        let local = r#"{"status_code":200,"headers":{},"data":{"id":5},"body":{"id":5},"status":200}"#;
        let tool = serde_json::json!({
            "status": "success",
            "data": {"status_code": 200, "headers": {}, "data": {"id": 5}, "body": {"id": 5}},
            "exit_code": 0,
        });
        record(&mut ctx, "h", local, Some(tool));
        assert_eq!(tool_field(&ctx, "h", "data.status_code").as_deref(), Some("200"));
        assert_eq!(tool_field(&ctx, "h", "data.data.id").as_deref(), Some("5"));
        assert_eq!(tool_field(&ctx, "h", "data.status"), None, "no local alias");
        assert_eq!(tool_field(&ctx, "h", "exit_code").as_deref(), Some("0"));
        assert_eq!(bound(&ctx, "h.data.id").as_deref(), Some("5"));
        assert_eq!(bound(&ctx, "h.status").as_deref(), Some("200"));
    }

    #[test]
    fn a_duckdb_step_envelope_has_the_rowset() {
        let mut ctx = ExecutionContext::new();
        let data = serde_json::json!({"columns": ["a"], "rows": [{"a": "x"}], "row_count": 1});
        record(
            &mut ctx,
            "q",
            &data.to_string(),
            Some(serde_json::json!({"status": "success", "data": data})),
        );
        assert_eq!(tool_field(&ctx, "q", "data.row_count").as_deref(), Some("1"));
        assert_eq!(tool_field(&ctx, "q", "data.rows").as_deref(), Some(r#"[{"a":"x"}]"#));
        assert_eq!(tool_field(&ctx, "q", "stdout"), None);
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        assert!(runner
            .evaluate_guard(&format!("{{{{ steps.q.{TOOL}.data.rows.0.a == 'x' }}}}"), &ctx)
            .unwrap());
    }

    /// A python step's `data` is the captured `result` as the worker keeps
    /// it (a string `"42"` stays a string, unlike the local step result
    /// text), with the streams of the run at top level.
    #[test]
    fn python_step_envelopes_keep_scalar_list_and_map_data() {
        let mut ctx = ExecutionContext::new();
        let streams = |data: serde_json::Value| {
            serde_json::json!({
                "status": "success", "data": data, "stdout": "log\n", "stderr": "", "exit_code": 0
            })
        };
        record(&mut ctx, "scalar", "42", Some(streams(serde_json::json!("42"))));
        record(&mut ctx, "list", "[1,2]", Some(streams(serde_json::json!([1, 2]))));
        record(
            &mut ctx,
            "map",
            r#"{"k":{"v":1}}"#,
            Some(streams(serde_json::json!({"k": {"v": 1}}))),
        );
        let data = |name: &str| -> serde_json::Value {
            let envelope: serde_json::Value = serde_json::from_str(&ctx.variables[&format!("steps.{name}")]).unwrap();
            envelope["context"]["result"]["context"]["data"].clone()
        };
        assert_eq!(data("scalar"), serde_json::json!("42"));
        assert_eq!(data("list"), serde_json::json!([1, 2]));
        assert_eq!(tool_field(&ctx, "list", "data").as_deref(), Some("[1,2]"));
        assert_eq!(tool_field(&ctx, "map", "data.k.v").as_deref(), Some("1"));
        assert_eq!(tool_field(&ctx, "map", "stdout").as_deref(), Some("log\n"));
        assert_eq!(bound(&ctx, "map.k.v").as_deref(), Some("1"));
        assert_eq!(bound(&ctx, "map.data.k.v").as_deref(), Some("1"));
    }

    #[test]
    fn a_noop_step_envelope_has_its_result_as_data() {
        let mut ctx = ExecutionContext::new();
        record(
            &mut ctx,
            "n",
            r#"{"x":1}"#,
            Some(serde_json::json!({"status": "success", "data": {"x": 1}})),
        );
        assert_eq!(tool_field(&ctx, "n", "data.x").as_deref(), Some("1"));
        assert_eq!(tool_field(&ctx, "n", "stdout"), None);
        // `set_step_result` (no worker `ToolResult`) gives the same.
        let mut other = ExecutionContext::new();
        other.set_step_result("n".into(), r#"{"x":1}"#.into());
        assert_eq!(other.variables, ctx.variables);
    }

    /// A loop step's `steps.<name>` is one `{status, context: {status}}` per
    /// iteration, without data; `<name>` stays the list of results.
    #[test]
    fn a_loop_step_envelope_is_one_entry_per_iteration() {
        let mut ctx = ExecutionContext::new();
        let result = r#"[{"ok":true},{"ok":false}]"#;
        ctx.record_step_result("each".into(), result.into(), loop_envelope(result));
        let entry = serde_json::json!({"status": "success", "context": {"status": "success"}});
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&ctx.variables["steps.each"]).unwrap(),
            serde_json::json!([entry.clone(), entry])
        );
        assert_eq!(bound(&ctx, "steps.each.1.status").as_deref(), Some("success"));
        assert_eq!(bound(&ctx, "steps.each.0.context.status").as_deref(), Some("success"));
        assert_eq!(bound(&ctx, "steps.each.2"), None);
        assert_eq!(loop_envelope("[]"), serde_json::json!([]));
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        assert!(runner
            .evaluate_guard("{{ steps.each.1.status == 'success' }}", &ctx)
            .unwrap());
        assert!(runner.evaluate_guard("{{ each.0.ok }}", &ctx).unwrap());
    }

    /// A re-run replaces the whole envelope: no key of the old one survives.
    #[test]
    fn a_rerun_replaces_the_envelope() {
        let mut ctx = ExecutionContext::new();
        ctx.set_step_result("a".into(), r#"{"x":{"y":1}}"#.into());
        assert_eq!(tool_field(&ctx, "a", "data.x.y").as_deref(), Some("1"));
        ctx.set_step_result("a".into(), r#"{"z":2}"#.into());
        assert_eq!(tool_field(&ctx, "a", "data.x.y"), None);
        assert_eq!(tool_field(&ctx, "a", "data.x"), None);
        assert_eq!(tool_field(&ctx, "a", "data.z").as_deref(), Some("2"));
    }

    /// codex r9 #1: a workload key literally named `workload` does not hide
    /// the namespace: as on the server (orchestrate-core `build_context`
    /// inserts the whole workload as `workload` after the bare keys), the
    /// bare `workload` and `ctx.workload` are the whole workload object, the
    /// key itself is `workload.workload`, and a step named `workload` still
    /// replaces the root once it completes.
    #[test]
    fn the_workload_namespace_wins_over_a_workload_key_workload() {
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let render = |ctx: &ExecutionContext, t: &str| runner.render_template(t, ctx).unwrap();
        let mut ctx = ExecutionContext::new();
        let workload = serde_json::json!({"workload": "marker", "name": "Alice", "count": "42"});
        ctx.workload_text = Some(workload.to_string());
        bind_workload_keys(&mut ctx, workload.as_object().unwrap()).unwrap();
        assert_eq!(render(&ctx, "{{ workload.name }}"), "Alice");
        assert_eq!(render(&ctx, "{{ workload.workload }}"), "marker");
        assert_eq!(render(&ctx, "{{ workload.count is string }}"), "True");
        assert_eq!(render(&ctx, "{{ workload is mapping }}"), "True");
        assert_eq!(render(&ctx, "{{ workload | length }}"), "3");
        assert_eq!(render(&ctx, "{{ ctx.workload.name }}|{{ ctx.name }}"), "Alice|Alice");
        assert!(runner.evaluate_guard("{{ workload.name == 'Alice' }}", &ctx).unwrap());

        ctx.set_step_result("workload".into(), r#"{"x":1}"#.into());
        assert_eq!(render(&ctx, "{{ workload.x }}"), "1");
        assert_eq!(render(&ctx, "{{ workload.name is defined }}"), "False");
        assert!(!ctx.collections.contains_key("workload"), "the dropped root's record");
    }

    /// codex r9 #3: a back-edge re-run whose result keys change leaves no
    /// orphan type record of the discarded bindings (`<step>.<field>`,
    /// `<step>.data.<field>`), so `typed` does not grow with each shape; the
    /// current result's records stay.
    #[test]
    fn a_changing_shape_rerun_leaves_no_orphan_type_records() {
        let mut ctx = ExecutionContext::new();
        ctx.set_step_result("s".into(), r#"{"k0":"42","n0":{"m":"true"}}"#.into());
        let (typed, collections) = (ctx.typed.len(), ctx.collections.len());
        assert!(ctx.typed.contains_key("s.k0") && ctx.typed.contains_key("s.data.n0.m"));
        for i in 1..50 {
            ctx.set_step_result("s".into(), format!(r#"{{"k{i}":"42","n{i}":{{"m":"true"}}}}"#));
        }
        assert_eq!((ctx.typed.len(), ctx.collections.len()), (typed, collections));
        assert!(!ctx.typed.contains_key("s.k0"));
        assert!(!ctx.typed.contains_key("s.data.n0.m"));
        for key in ["s.k49", "s.n49.m", "s.data.k49", "s.data.n49.m"] {
            let (text, _) = ctx.typed.get(key).expect(key);
            assert_eq!(bound(&ctx, key).as_ref(), Some(text), "{key}");
        }
        // Every record belongs to a binding still present.
        assert!(ctx.typed.keys().all(|k| ctx.variables.contains_key(k)));

        // A workload key replaced by the step so named loses its records too.
        let workload = serde_json::json!({"t": {"flag": "yes", "n": "7"}});
        bind_workload_keys(&mut ctx, workload.as_object().unwrap()).unwrap();
        assert!(ctx.typed.contains_key("t.n") && ctx.collections.contains_key("t"));
        ctx.set_step_result("t".into(), r#"{"other":1}"#.into());
        assert!(!ctx.typed.contains_key("t.n") && !ctx.collections.contains_key("t"));
        assert!(ctx.typed.contains_key("workload.t.n"), "another root's record stays");
    }

    /// codex r9 #1: a workload key literally named `ctx` is the whole `ctx`
    /// (the server's `ctx` shim only fills an unbound `ctx`), so no other
    /// workload key appears under it; `workload.ctx` is the key's value.
    #[test]
    fn a_workload_key_ctx_is_the_whole_ctx() {
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let render = |ctx: &ExecutionContext, t: &str| runner.render_template(t, ctx).unwrap();
        let mut ctx = ExecutionContext::new();
        let workload = serde_json::json!({"ctx": {"a": 1}, "name": "Alice"});
        ctx.workload_text = Some(workload.to_string());
        bind_workload_keys(&mut ctx, workload.as_object().unwrap()).unwrap();
        assert_eq!(bound(&ctx, "ctx.name"), None);
        assert_eq!(bound(&ctx, "ctx.ctx"), None);
        assert_eq!(render(&ctx, "{{ ctx.a }}|{{ ctx.name is defined }}"), "1|False");
        assert_eq!(render(&ctx, "{{ workload.ctx.a }}|{{ workload.name }}"), "1|Alice");
        assert_eq!(render(&ctx, "{{ name }}"), "Alice");
        assert!(!runner.evaluate_guard("{{ ctx.name == 'Alice' }}", &ctx).unwrap());
    }

    /// codex r10 #2: an explicit empty `workload: {}` is the whole (empty)
    /// workload object, as the server's `build_context` inserts it whenever
    /// the playbook has a workload, so `workload is defined` / `is mapping`
    /// hold locally too.  A playbook without a workload binds none, and a
    /// step named `workload` still replaces the root.
    #[test]
    fn an_explicit_empty_workload_is_the_workload_namespace() {
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let render = |ctx: &ExecutionContext, t: &str| runner.render_template(t, ctx).unwrap();
        let empty = serde_json::Map::new();
        let mut ctx = ExecutionContext::new();
        ctx.workload_text = Some("{}".into());
        bind_workload_keys(&mut ctx, &empty).unwrap();
        assert_eq!(bound(&ctx, "workload").as_deref(), Some("{}"));
        assert_eq!(
            render(
                &ctx,
                "{{ workload is defined }}|{{ workload is mapping }}|{{ workload | length }}"
            ),
            "True|True|0"
        );
        assert_eq!(render(&ctx, "{{ ctx.workload is mapping }}"), "True");
        assert!(runner.evaluate_guard("{{ workload is mapping }}", &ctx).unwrap());

        // No workload at all: nothing is bound.
        let mut none = ExecutionContext::new();
        bind_workload_keys(&mut none, &empty).unwrap();
        assert_eq!(bound(&none, "workload"), None);
        assert_eq!(bound(&none, "ctx.workload"), None);

        // A non-empty workload's namespace is its `workload.<key>` bindings.
        let mut named = ExecutionContext::new();
        let workload = serde_json::json!({"name": "Alice"});
        named.workload_text = Some(workload.to_string());
        bind_workload_keys(&mut named, workload.as_object().unwrap()).unwrap();
        assert_eq!(bound(&named, "workload"), None);
        assert_eq!(
            render(&named, "{{ workload is mapping }}|{{ workload.name }}"),
            "True|Alice"
        );

        ctx.set_step_result("workload".into(), r#"{"x":1}"#.into());
        assert_eq!(render(&ctx, "{{ workload.x }}"), "1");
        assert!(!ctx.collections.contains_key("workload"), "the dropped root's record");
    }

    /// A workload key `steps` is only `workload.steps`: the namespace
    /// replaces it, in templates and guards, before and after a step
    /// completes.
    #[test]
    fn the_steps_namespace_wins_over_a_workload_key_steps() {
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let mut ctx = ExecutionContext::new();
        let workload = serde_json::json!({"steps": {"a": "workload"}});
        ctx.workload_text = Some(workload.to_string());
        bind_workload_keys(&mut ctx, workload.as_object().unwrap()).unwrap();
        assert_eq!(bound(&ctx, "workload.steps.a").as_deref(), Some("workload"));
        for key in ["steps", "steps.a", "ctx.steps", "ctx.steps.a"] {
            assert_eq!(bound(&ctx, key), None, "{key}");
        }
        assert!(runner.evaluate_guard("{{ steps }}", &ctx).is_ok());
        assert!(!runner.evaluate_guard("{{ steps.a == 'workload' }}", &ctx).unwrap());
        ctx.set_step_result("a".into(), r#"{"id":1}"#.into());
        assert_eq!(bound(&ctx, "steps.a.status").as_deref(), Some("COMPLETED"));
        assert!(runner
            .evaluate_guard("{{ steps.a.status == 'COMPLETED' }}", &ctx)
            .unwrap());
        assert!(runner
            .evaluate_guard("{{ workload.steps.a == 'workload' }}", &ctx)
            .unwrap());
    }

    /// A durable `set:` key `steps` (the server's persisted `ctx`, laid over
    /// its context last) wins over the namespace, also for steps completing
    /// later; a transition's `steps` overlay wins until its target completes,
    /// then the namespace comes back with every result.
    #[test]
    fn a_set_key_steps_wins_over_the_namespace() {
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let mut ctx = ExecutionContext::new();
        ctx.set_step_result("a".into(), r#"{"id":1}"#.into());
        apply_set(&mut ctx, &set_pairs(&[("steps", r#"{"mine":1}"#)]), true);
        assert_eq!(bound(&ctx, "steps.mine").as_deref(), Some("1"));
        assert_eq!(bound(&ctx, "steps.a.status"), None);
        ctx.immediate.clear();
        ctx.set_step_result("b".into(), r#"{"id":2}"#.into());
        assert_eq!(bound(&ctx, "steps.b.status"), None);
        assert!(runner.evaluate_guard("{{ steps.mine == 1 }}", &ctx).unwrap());
        assert!(!runner
            .evaluate_guard("{{ steps.b.status == 'COMPLETED' }}", &ctx)
            .unwrap());

        let mut ctx = ExecutionContext::new();
        ctx.set_step_result("a".into(), r#"{"id":1}"#.into());
        apply_set(&mut ctx, &set_pairs(&[("steps", "over")]), false);
        assert_eq!(bound(&ctx, "steps").as_deref(), Some("over"));
        assert_eq!(bound(&ctx, "steps.a.status"), None);
        assert!(runner.evaluate_guard("{{ steps == 'over' }}", &ctx).unwrap());
        // A result recorded during the overlay window (a fan-out merge).
        let mut branch = ctx.fork();
        let snapshot = ctx.fork();
        branch.set_step_result("b".into(), r#"{"id":2}"#.into());
        ctx.absorb_outcome(&snapshot, branch);
        ctx.restore_overlaid();
        ctx.immediate.clear();
        assert_eq!(bound(&ctx, "steps"), None);
        assert_eq!(bound(&ctx, "steps.a.status").as_deref(), Some("COMPLETED"));
        assert_eq!(bound(&ctx, "steps.b.status").as_deref(), Some("COMPLETED"));
    }

    /// Codex r15 #1: a transition's target `args: {steps: ...}` replaces the
    /// whole namespace (and `ctx.steps`) for the target, as on the server:
    /// no earlier envelope field stays reachable in its templates, also
    /// with an empty map.  Any other arg key replaces its old value's
    /// fields too.  When the target completes, the namespace and the old
    /// value come back.
    #[test]
    fn target_args_steps_leave_no_stale_envelope_fields() {
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let mut ctx = ExecutionContext::new();
        ctx.set_step_result("a".into(), r#"{"id":1}"#.into());
        apply_set(&mut ctx, &set_pairs(&[("ctx.cfg", r#"{"old":1}"#)]), true);
        ctx.immediate.clear();
        assert_eq!(bound(&ctx, "steps.a.status").as_deref(), Some("COMPLETED"));
        let mut args = HashMap::new();
        args.insert("steps".to_string(), serde_json::json!({}));
        args.insert("cfg".to_string(), serde_json::json!({"new": 2}));
        let t = Transition {
            step: "next".into(),
            args: Some(args),
            set: Vec::new(),
        };
        runner.apply_transition(&t, &mut ctx);
        assert!(ctx.steps_overridden());
        for key in [
            "steps.a",
            "steps.a.status",
            "ctx.steps.a.status",
            "cfg.old",
            "ctx.cfg.old",
        ] {
            assert_eq!(bound(&ctx, key), None, "{key}");
        }
        assert_eq!(bound(&ctx, "cfg.new").as_deref(), Some("2"));
        assert!(!runner
            .evaluate_guard("{{ steps.a.status == 'COMPLETED' }}", &ctx)
            .unwrap());
        // The target completed: the namespace and the durable value are back.
        ctx.restore_overlaid();
        ctx.immediate.clear();
        assert_eq!(bound(&ctx, "steps.a.status").as_deref(), Some("COMPLETED"));
        assert_eq!(bound(&ctx, "cfg.old").as_deref(), Some("1"));
        assert_eq!(bound(&ctx, "cfg.new"), None);
    }

    /// Codex r10: only an exact key `steps` overrides the namespace.  A
    /// literal dotted key rooted at `steps.` (a durable `set:` of
    /// `ctx.steps.a`, a workload key `steps.a`) is a separate top-level key
    /// on the server that never merges into the namespace, so once step `a`
    /// completes `steps.a` reads its envelope, in templates and guards, and
    /// a namespace rebind brings no such key back.
    #[test]
    fn a_literal_steps_dotted_key_does_not_override_the_envelope() {
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let mut ctx = ExecutionContext::new();
        let workload = serde_json::json!({"steps.c": "workload", "steps.d": {"x": 1}});
        ctx.workload_text = Some(workload.to_string());
        bind_workload_keys(&mut ctx, workload.as_object().unwrap()).unwrap();
        for key in ["steps.c", "ctx.steps.c", "steps.d", "steps.d.x", "ctx.steps.d.x"] {
            assert_eq!(bound(&ctx, key), None, "{key}");
        }
        assert_eq!(bound(&ctx, "workload.steps.c").as_deref(), Some("workload"));
        assert!(!runner.evaluate_guard("{{ steps.c == 'workload' }}", &ctx).unwrap());

        apply_set(
            &mut ctx,
            &set_pairs(&[("ctx.steps.a", r#"{"mine":1}"#), ("ctx.steps.b.status", "mine")]),
            true,
        );
        assert!(ctx.persisted.contains("steps.a"));
        assert!(!ctx.steps_overridden());
        ctx.immediate.clear();
        ctx.set_step_result("a".into(), r#"{"id":1}"#.into());
        ctx.set_step_result("b".into(), r#"{"id":2}"#.into());
        ctx.set_step_result("c".into(), r#"{"id":3}"#.into());
        assert_eq!(bound(&ctx, "steps.a.mine"), None);
        assert_eq!(bound(&ctx, "steps.a.status").as_deref(), Some("COMPLETED"));
        assert_eq!(bound(&ctx, "steps.b.status").as_deref(), Some("COMPLETED"));
        assert_eq!(bound(&ctx, "steps.c.status").as_deref(), Some("COMPLETED"));
        assert!(!runner.evaluate_guard("{{ steps.a.mine == 1 }}", &ctx).unwrap());
        assert!(runner
            .evaluate_guard("{{ steps.b.status == 'COMPLETED' }}", &ctx)
            .unwrap());
        assert!(runner
            .evaluate_guard("{{ steps.c.status == 'COMPLETED' }}", &ctx)
            .unwrap());

        // A transition's `steps` overlay ends with a namespace rebind.
        apply_set(&mut ctx, &set_pairs(&[("steps", "over")]), false);
        assert_eq!(bound(&ctx, "steps").as_deref(), Some("over"));
        ctx.restore_overlaid();
        ctx.immediate.clear();
        assert_eq!(bound(&ctx, "steps.a.mine"), None);
        assert_eq!(bound(&ctx, "steps.a.status").as_deref(), Some("COMPLETED"));
        assert_eq!(bound(&ctx, "steps.b.status").as_deref(), Some("COMPLETED"));
        assert_eq!(bound(&ctx, "steps.b.context.result.status").as_deref(), Some("success"));
    }

    /// Fan-out isolation: a branch's envelope reaches the parent through
    /// `absorb_outcome` (a `final_step` sees it), a join through
    /// `adopt_results`, and a later sibling forked from the snapshot does
    /// not see an earlier one's.
    #[test]
    fn envelopes_follow_results_through_fan_out_merges() {
        let mut parent = ExecutionContext::new();
        let snapshot = parent.fork();
        let mut first = snapshot.fork();
        record(
            &mut first,
            "a",
            "{}",
            Some(serde_json::json!({"status": "success", "data": {}, "stdout": "a\n"})),
        );
        parent.absorb_outcome(&snapshot, first);
        let second = snapshot.fork();
        assert_eq!(bound(&second, "steps.a.status"), None);
        assert_eq!(tool_field(&parent, "a", "stdout").as_deref(), Some("a\n"));
        let mut join = snapshot.fork();
        join.adopt_results(&parent);
        assert_eq!(tool_field(&join, "a", "stdout").as_deref(), Some("a\n"));
        assert_eq!(join.envelopes, parent.envelopes);
    }

    /// A completion without a user result records and binds its envelope
    /// only, and the
    /// fan-out merges carry it like a result's.
    #[test]
    fn a_result_less_envelope_is_bound_and_merged() {
        let mut parent = ExecutionContext::new();
        let snapshot = parent.fork();
        let mut branch = snapshot.fork();
        branch.record_step_envelope("call", tool_result_envelope(serde_json::json!({"status": "success"})));
        assert_eq!(bound(&branch, "steps.call.status").as_deref(), Some("COMPLETED"));
        assert_eq!(
            bound(&branch, "steps.call.context.result.context.status").as_deref(),
            Some("success")
        );
        assert_eq!(bound(&branch, "steps.call.context.result.context.data"), None);
        assert!(!branch.step_results.contains_key("call"));
        assert!(!branch.executed_steps.contains(&"call".to_string()));
        parent.absorb_outcome(&snapshot, branch);
        assert_eq!(bound(&parent, "steps.call.status").as_deref(), Some("COMPLETED"));
        assert!(!parent.step_results.contains_key("call"));
        let mut join = snapshot.fork();
        join.adopt_results(&parent);
        assert_eq!(bound(&join, "steps.call.status").as_deref(), Some("COMPLETED"));
        assert_eq!(join.envelopes, parent.envelopes);
    }

    /// A child playbook's result as the parent's envelope data: the child
    /// step's recorded string stays a string (`"42"`, `"true"`); a step
    /// without recorded data falls back to the text parsed (or the text,
    /// when it is no JSON).
    #[test]
    fn a_child_result_keeps_its_recorded_string_type() {
        let mut envelopes = HashMap::new();
        envelopes.insert(
            "s".to_string(),
            tool_result_envelope(success_tool_result(serde_json::json!("42"))),
        );
        envelopes.insert(
            "t".to_string(),
            tool_result_envelope(success_tool_result(serde_json::json!("true"))),
        );
        envelopes.insert(
            "n".to_string(),
            tool_result_envelope(success_tool_result(serde_json::json!(42))),
        );
        assert_eq!(typed_step_value(&envelopes, Some("s"), "42"), serde_json::json!("42"));
        assert_eq!(
            typed_step_value(&envelopes, Some("t"), "true"),
            serde_json::json!("true")
        );
        assert_eq!(typed_step_value(&envelopes, Some("n"), "42"), serde_json::json!(42));
        assert_eq!(
            typed_step_value(&envelopes, Some("missing"), r#"{"a":1}"#),
            serde_json::json!({"a": 1})
        );
        assert_eq!(typed_step_value(&envelopes, None, "plain"), serde_json::json!("plain"));
    }

    /// Recorded worker data wins for every JSON type (codex r2 #2): the
    /// result text is never reparsed when the child step recorded data, even
    /// when the text would parse to something else.
    #[test]
    fn a_child_result_reuses_recorded_data_of_every_type() {
        let cases = [
            serde_json::json!({"rows": [1, 2], "ok": true}),
            serde_json::json!([{"id": 1}, "two", 3.5]),
            serde_json::json!(7),
            serde_json::json!(2.5),
            serde_json::json!(false),
            serde_json::json!("plain"),
            serde_json::json!(null),
        ];
        for data in cases {
            let mut envelopes = HashMap::new();
            envelopes.insert("s".to_string(), tool_result_envelope(success_tool_result(data.clone())));
            // A text that parses to a different value is ignored.
            assert_eq!(typed_step_value(&envelopes, Some("s"), r#"{"stale": 1}"#), data);
            assert_eq!(typed_step_value(&envelopes, Some("s"), "not json"), data);
        }
        // An envelope without data (a `kind: playbook` call without
        // `return_result`) falls back to the text.
        let mut envelopes = HashMap::new();
        envelopes.insert(
            "s".to_string(),
            tool_result_envelope(serde_json::json!({"status": "success"})),
        );
        assert_eq!(typed_step_value(&envelopes, Some("s"), "[1]"), serde_json::json!([1]));
    }

    /// A step named with a dot gets no `steps.<a.b>` keys (the server's
    /// `steps.a.b` reads step `a`'s envelope), and its result never writes
    /// under step `a`'s envelope.
    #[test]
    fn a_dotted_step_name_is_not_bound_in_the_namespace() {
        let mut ctx = ExecutionContext::new();
        ctx.set_step_result("a".into(), r#"{"x":1}"#.into());
        ctx.set_step_result("a.b".into(), r#"{"y":2}"#.into());
        assert_eq!(bound(&ctx, "steps.a.b"), None);
        assert_eq!(tool_field(&ctx, "a", "data.x").as_deref(), Some("1"));
        ctx.set_step_result("a".into(), r#"{"x":3}"#.into());
        assert_eq!(bound(&ctx, "a.b.y").as_deref(), Some("2"));
    }

    /// Codex r3 #3: a step name that is no dotted identifier (a hyphen, a
    /// leading digit, a space) gets no `steps.<name>` keys either, in the
    /// template context or a guard's; its own `<step>.*` result keys and an
    /// identifier-named step's envelope are bound as before.
    #[test]
    fn an_unsafe_step_name_is_not_bound_in_the_namespace() {
        let mut ctx = ExecutionContext::new();
        for name in ["my-step", "1st", "a b", "ok_1"] {
            ctx.set_step_result(name.into(), r#"{"x":1}"#.into());
        }
        for name in ["my-step", "1st", "a b"] {
            let prefix = format!("steps.{name}");
            let keys: Vec<&String> = ctx.variables.keys().filter(|k| k.starts_with(&prefix)).collect();
            assert!(keys.is_empty(), "{name}: {keys:?}");
            assert_eq!(bound(&ctx, &format!("{name}.x")).as_deref(), Some("1"), "{name}");
        }
        assert_eq!(bound(&ctx, "steps.ok_1.status").as_deref(), Some("COMPLETED"));
        let guard = ctx.guard_variables("{{ steps.ok_1.status == 'COMPLETED' }}", false);
        assert_eq!(guard.get("steps.ok_1.status").map(String::as_str), Some("COMPLETED"));
        let unsafe_keys: Vec<&String> = guard
            .keys()
            .filter(|k| {
                ["steps.my-step", "steps.1st", "steps.a b"]
                    .iter()
                    .any(|p| k.starts_with(p))
            })
            .collect();
        assert!(unsafe_keys.is_empty(), "{unsafe_keys:?}");
    }

    /// Review r2 #2: the FIRST binding drops alias keys already present (a
    /// workload key equal to the step name), as the server replaces workload
    /// `<step>` with the completed result.
    #[test]
    fn the_first_binding_drops_stale_alias_keys() {
        let mut ctx = ExecutionContext::new();
        let workload: serde_json::Value = serde_json::json!({"data": {"old": 1}});
        ctx.bind("a", &workload);
        assert_eq!(bound(&ctx, "a.data.old").as_deref(), Some("1"));
        ctx.set_step_result("a".into(), r#"{"id":1}"#.into());
        assert_eq!(bound(&ctx, "a.data.old"), None);
        assert_eq!(bound(&ctx, "a.data").as_deref(), Some(r#"{"id":1}"#));
        assert_eq!(bound(&ctx, "a.data.id").as_deref(), Some("1"));
    }

    /// Codex r3 #1: a workload scalar or object of a step's name is replaced
    /// by the step's result (bare key and fields), so templates read the
    /// step's fields; a `set:` of the name keeps its binding.
    #[test]
    fn a_step_result_replaces_a_same_named_workload_root() {
        let mut ctx = ExecutionContext::new();
        ctx.set_variable("fetch".into(), "old".into());
        ctx.bind("cfg", &serde_json::json!({"w": 1}));
        ctx.set_variable("workload.fetch".into(), "old".into());
        ctx.set_step_result("fetch".into(), r#"{"x":1}"#.into());
        ctx.set_step_result("cfg".into(), r#"{"s":2}"#.into());
        assert_eq!(bound(&ctx, "fetch"), None);
        assert_eq!(bound(&ctx, "fetch.x").as_deref(), Some("1"));
        assert_eq!(bound(&ctx, "fetch.data.x").as_deref(), Some("1"));
        assert_eq!(bound(&ctx, "fetch.result").as_deref(), Some(r#"{"x":1}"#));
        assert_eq!(bound(&ctx, "cfg"), None);
        assert_eq!(bound(&ctx, "cfg.w"), None, "the workload's field is gone");
        assert_eq!(bound(&ctx, "cfg.s").as_deref(), Some("2"));
        assert_eq!(bound(&ctx, "workload.fetch").as_deref(), Some("old"));
        let rendered = noetl_executor::template::render_template(
            "{{ fetch.x }}|{{ fetch.data.x }}|{{ cfg.s }}|[{{ cfg.w }}]|{{ workload.fetch }}",
            &ctx.variables,
            &ctx.step_results,
        )
        .unwrap();
        assert_eq!(rendered, "1|1|2|[]|old");

        let mut ctx = ExecutionContext::new();
        ctx.set_variable("fetch".into(), "old".into());
        apply_set(&mut ctx, &set_pairs(&[("ctx.fetch", "persisted")]), true);
        ctx.immediate.clear();
        ctx.set_step_result("fetch".into(), r#"{"x":1}"#.into());
        assert_eq!(bound(&ctx, "fetch").as_deref(), Some("persisted"));
    }

    /// Review r2 #1: results absorbed from fan-out branches are bound in the
    /// parent context (a `final_step` runs on it), while a later sibling,
    /// forked from the snapshot, still does not see an earlier one's.
    #[test]
    fn absorbed_branch_results_are_bound_in_the_parent() {
        let mut parent = ExecutionContext::new();
        let snapshot = parent.fork();
        let mut a = snapshot.fork();
        a.set_step_result("a".into(), r#"{"x":1}"#.into());
        parent.absorb_outcome(&snapshot, a);
        let b = snapshot.fork();
        assert_eq!(bound(&b, "a.x"), None, "sibling isolation");
        for key in ["a.x", "a.data.x"] {
            assert_eq!(bound(&parent, key).as_deref(), Some("1"), "{key}");
        }
    }

    /// Review r7 #2: with steps `a` and `a.data`, the keys below `a.data.`
    /// are step `a.data`'s, whichever of the two completes (or is merged)
    /// first; `a`'s alias keeps the bare `a.data`.
    #[test]
    fn a_step_named_data_alias_wins_in_any_order() {
        let names: Arc<HashSet<String>> = Arc::new(["a", "a.data"].map(String::from).into());
        let a = ("a", r#"{"x":"alias","y":"alias"}"#);
        let a_data = ("a.data", r#"{"x":"step"}"#);
        let expect = |ctx: &ExecutionContext, how: &str| {
            assert_eq!(bound(ctx, "a.data.x").as_deref(), Some("step"), "{how}");
            assert_eq!(bound(ctx, "a.data.y"), None, "{how}");
            assert_eq!(bound(ctx, "a.data.result").as_deref(), Some(a_data.1), "{how}");
            assert_eq!(bound(ctx, "a.data.data.x").as_deref(), Some("step"), "{how}");
            assert_eq!(bound(ctx, "a.data").as_deref(), Some(a.1), "{how}");
            assert_eq!(bound(ctx, "a.x").as_deref(), Some("alias"), "{how}");
        };
        for (first, second) in [(a, a_data), (a_data, a)] {
            let how = format!("{} then {}", first.0, second.0);
            let mut ctx = ExecutionContext::new();
            ctx.step_names = Arc::clone(&names);
            ctx.set_step_result(first.0.into(), first.1.into());
            ctx.set_step_result(second.0.into(), second.1.into());
            expect(&ctx, &how);
            // A re-run of either keeps the other's keys.
            ctx.set_step_result(first.0.into(), first.1.into());
            expect(&ctx, &format!("{how}, {} again", first.0));

            // Merged from fan-out branches, in either completion order.
            let mut parent = ExecutionContext::new();
            parent.step_names = Arc::clone(&names);
            let snapshot = parent.fork();
            for (name, result) in [first, second] {
                let mut branch = snapshot.fork();
                branch.set_step_result(name.into(), result.into());
                parent.absorb_outcome(&snapshot, branch);
            }
            expect(&parent, &format!("merged, {how}"));
        }
    }

    /// A join adopts the aliases of results recorded in sibling branches.
    #[test]
    fn a_join_adopts_the_aliases_of_sibling_results() {
        let mut run = ExecutionContext::new();
        let mut join = run.fork();
        run.set_step_result("b".into(), r#"{"id":3}"#.into());
        join.adopt_results(&run);
        for key in ["b.id", "b.data.id"] {
            assert_eq!(bound(&join, key).as_deref(), Some("3"), "{key}");
        }
    }

    /// Codex review P2: fan-out branches fork from one snapshot but share the
    /// run's keychain cache, so a root `keychain:` entry resolves once per
    /// run (for `{{ keychain.* }}` and the `auth:` fallback alike); a
    /// sub-playbook's new context has its own cache.  P1: only this
    /// playbook's entries reach the bridge's `keychain_auth`, never a
    /// `keychain.<alias>` variable.
    #[test]
    fn keychain_entries_resolve_once_per_run_across_branches() {
        let _l = noetl_executor::secret_scrubber::test_lock();
        let _g = noetl_executor::secret_scrubber::begin_run();
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let spec = noetl_executor::keychain::KeychainSpec {
            name: "kcrun_api".into(),
            provider: None,
            credential: Some("kcrun_stored".into()),
            map: None,
            region: None,
            residency: "none".into(),
            allowed_regions: Vec::new(),
        };
        const PG: &str = "kind: postgres\ncommand: select 1\n";
        let kc = || vec!["kcrun_api".to_string()];
        let mut parent = ExecutionContext::new();
        parent.keychain_specs = Arc::new(vec![spec]);
        let specs = Arc::clone(&parent.keychain_specs);
        let snapshot = parent.fork();

        // The first branch resolves the entry while the store has its value.
        let env = noetl_executor::local_credentials::env_var("kcrun_stored");
        std::env::set_var(&env, "run-once-value-8d21");
        let mut first = snapshot.fork();
        let got = runner.resolve_keychain_aliases(&specs, kc(), &mut first);
        std::env::remove_var(&env);
        got.unwrap();
        assert_eq!(first.variables["keychain.kcrun_api"], "run-once-value-8d21");

        // Sibling branches from the same snapshot: the store no longer has the
        // value, so it can only come from the run's cache.
        let mut second = snapshot.fork();
        runner.resolve_keychain_aliases(&specs, kc(), &mut second).unwrap();
        assert_eq!(second.variables["keychain.kcrun_api"], "run-once-value-8d21");
        let tool: Tool = serde_yaml::from_str(&format!("{PG}auth: kcrun_api")).unwrap();
        let mut third = snapshot.fork();
        let auth = runner.resolve_auth_keychain(&tool, &mut third).unwrap();
        assert_eq!(auth.get("kcrun_api").map(String::as_str), Some("run-once-value-8d21"));
        let scrubbed = noetl_executor::secret_scrubber::scrub_str("x run-once-value-8d21");
        assert_eq!(scrubbed, "x [REDACTED]");

        // A sub-playbook runs on a new context: nothing cached, so it resolves
        // (and here fails) on its own.
        let mut sub = ExecutionContext::new();
        sub.keychain_specs = Arc::clone(&specs);
        assert!(runner.resolve_keychain_aliases(&specs, kc(), &mut sub).is_err());

        // P1: a `keychain.<alias>` variable (inherited, or a workload key)
        // with no root entry of that name is not handed to the bridge.
        let mut child = ExecutionContext::new();
        child.set_variable("keychain.kcrun_other".into(), "parent-value-0c4f".into());
        let tool: Tool = serde_yaml::from_str(&format!("{PG}auth: kcrun_other")).unwrap();
        assert!(runner.resolve_auth_keychain(&tool, &mut child).unwrap().is_empty());
    }

    /// Codex r1 P2: a scoped overwrite (a loop iterator or pipeline binding
    /// through `Saved`, a transition arg or arc `set:` through the overlay)
    /// of a typed workload scalar puts its type record back with its text, so
    /// the string `"42"` is still a string after the scope ends.
    #[test]
    fn scoped_overwrites_restore_type_records() {
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let check = |ctx: &ExecutionContext| {
            runner
                .render_template("{{ code is string }}|{{ code is number }}|{{ code }}", ctx)
                .unwrap()
        };
        let mut ctx = ExecutionContext::new();
        ctx.put_json("code", &serde_json::json!("42"));
        assert_eq!(check(&ctx), "True|False|42");

        // Loop iterator / pipeline binding.
        let mut saved = Saved::default();
        ctx.bind_tracked("code", &serde_json::json!(7), &mut saved);
        assert_eq!(check(&ctx), "False|True|7");
        ctx.restore(saved);
        assert_eq!(check(&ctx), "True|False|42", "after a Saved scope");

        // A shadow holding the same text: the record must come back too.
        let mut saved = Saved::default();
        ctx.bind_tracked("code", &serde_json::json!(42), &mut saved);
        assert_eq!(check(&ctx), "False|True|42");
        ctx.restore(saved);
        assert_eq!(check(&ctx), "True|False|42", "after a same-text Saved scope");

        // Transition arc `set:` (a non-durable overlay).
        apply_set(&mut ctx, &set_pairs(&[("code", "42")]), false);
        assert_eq!(check(&ctx), "False|True|42");
        ctx.restore_overlaid();
        assert_eq!(check(&ctx), "True|False|42", "after an arc set overlay");

        // Transition `args:` (the overlay `apply_transition` lays).
        ctx.save_overlaid("code");
        clear_root_owned(&mut ctx, "code");
        ctx.bind("code", &serde_json::json!(42));
        assert_eq!(check(&ctx), "False|True|42");
        ctx.restore_overlaid();
        assert_eq!(check(&ctx), "True|False|42", "after a transition args overlay");
    }

    /// Codex r5 #2: a write of a workload list's key drops its collection
    /// record even when the new text is the list's own YAML text, so the key
    /// is the new string (templates, a loop `in:`); a scoped overwrite (a
    /// `Saved` binding, a transition args or arc `set:` overlay) saves the
    /// record and puts it back with the text.
    #[test]
    fn same_text_rebinding_drops_the_collection_record() {
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let check = |ctx: &ExecutionContext| {
            runner
                .render_template(
                    "{{ items is sequence }}|{{ items is string }}|{{ items | length }}",
                    ctx,
                )
                .unwrap()
        };
        let fresh = || {
            let mut ctx = ExecutionContext::new();
            let workload = serde_json::json!({"items": ["a"]});
            bind_workload_keys(&mut ctx, workload.as_object().unwrap()).unwrap();
            ctx
        };
        let text = "- a".to_string();

        let mut ctx = fresh();
        assert_eq!(ctx.variables.get("items"), Some(&text), "the YAML text form");
        assert_eq!(check(&ctx), "True|False|1");
        assert_eq!(ctx.collection("items"), Some(&serde_json::json!(["a"])));

        // Scoped overwrites with the same text: a string inside, the list after.
        let mut saved = Saved::default();
        ctx.bind_tracked("items", &serde_json::json!(text), &mut saved);
        assert_eq!(check(&ctx), "False|True|3", "inside a Saved scope");
        assert_eq!(ctx.collection("items"), None);
        ctx.restore(saved);
        assert_eq!(check(&ctx), "True|False|1", "after a Saved scope");

        apply_set(&mut ctx, &set_pairs(&[("items", text.as_str())]), false);
        assert_eq!(check(&ctx), "False|True|3", "inside an arc set overlay");
        ctx.restore_overlaid();
        assert_eq!(check(&ctx), "True|False|1", "after an arc set overlay");

        ctx.save_overlaid("items");
        clear_root_owned(&mut ctx, "items");
        ctx.bind("items", &serde_json::json!(text));
        assert_eq!(check(&ctx), "False|True|3", "inside a transition args overlay");
        ctx.restore_overlaid();
        assert_eq!(check(&ctx), "True|False|1", "after a transition args overlay");
        assert_eq!(ctx.collection("items"), Some(&serde_json::json!(["a"])));

        // A durable `set:` (`items` and `ctx.items`) of the same text is the
        // string from then on, also for a loop `in:`.
        apply_set(&mut ctx, &set_pairs(&[("ctx.items", text.as_str())]), true);
        assert_eq!(check(&ctx), "False|True|3");
        assert_eq!(ctx.collection("items"), None);
        assert_eq!(ctx.collection("ctx.items"), None);
        assert_eq!(
            runner.loop_items("each", "{{ items }}", &ctx).unwrap(),
            vec![serde_json::json!("- a")]
        );
        // `workload.items`, which the `set:` does not write, is still the list.
        assert_eq!(ctx.collection("workload.items"), Some(&serde_json::json!(["a"])));

        // A plain write (`put`) of the same text drops the record too.
        let mut ctx = fresh();
        ctx.set_variable("items".to_string(), text.clone());
        assert_eq!(ctx.collection("items"), None);
        assert_eq!(check(&ctx), "False|True|3");
    }

    /// Codex r1 P2: a resolved string credential whose text reads as another
    /// type (`true`, `false`, `42`) is bound typed, root and object fields,
    /// so it renders its exact bytes, not `True` / `False`.
    #[test]
    fn keychain_string_credentials_render_their_exact_bytes() {
        let _l = noetl_executor::secret_scrubber::test_lock();
        let _g = noetl_executor::secret_scrubber::begin_run();
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let spec = |name: &str, credential: &str| noetl_executor::keychain::KeychainSpec {
            name: name.into(),
            provider: None,
            credential: Some(credential.into()),
            map: None,
            region: None,
            residency: "none".into(),
            allowed_regions: Vec::new(),
        };
        let specs = vec![
            spec("kctyped_t", "kctyped_t_stored"),
            spec("kctyped_f", "kctyped_f_stored"),
            spec("kctyped_n", "kctyped_n_stored"),
            spec("kctyped_obj", "kctyped_obj_stored"),
        ];
        let stored = [
            ("kctyped_t_stored", "true"),
            ("kctyped_f_stored", "false"),
            ("kctyped_n_stored", "42"),
            ("kctyped_obj_stored", r#"{"flag":"false","n":"007","on":"true"}"#),
        ];
        let envs: Vec<String> = stored
            .iter()
            .map(|(name, value)| {
                let env = noetl_executor::local_credentials::env_var(name);
                std::env::set_var(&env, value);
                env
            })
            .collect();
        let mut ctx = ExecutionContext::new();
        let aliases = specs.iter().map(|s| s.name.clone()).collect();
        let got = runner.resolve_keychain_aliases(&specs, aliases, &mut ctx);
        for env in &envs {
            std::env::remove_var(env);
        }
        got.unwrap();

        let template = "Bearer {{ keychain.kctyped_t }}|{{ keychain.kctyped_f }}|{{ keychain.kctyped_n }}|\
                        {{ keychain.kctyped_obj.flag }}|{{ keychain.kctyped_obj.on }}|\
                        {{ keychain.kctyped_t is string }}";
        let want = "Bearer true|false|42|false|true|True";
        assert_eq!(runner.render_template(template, &ctx).unwrap(), want);
        assert_eq!(runner.render_verbatim(template, &ctx).unwrap(), want);
    }

    /// Codex r6 #2: a `set:` value that renders null (a literal `null`, a
    /// template rendering blank) is bound with its type, so later templates
    /// read it the server's way (a JSON null is undefined there): `is
    /// defined` and `is none` are false, `default` falls back.  A step `set:`
    /// keeps it, an arc `set:` overlay saves and restores the type records
    /// with the keys, and a pipeline task `set:` binds it typed too.
    #[test]
    fn set_null_values_read_as_undefined() {
        let runner = PlaybookRunner::new(PathBuf::from("test.yaml"));
        let check = |ctx: &ExecutionContext, key: &str| {
            let template = format!(
                "{{{{ {key} is defined }}}}|{{{{ {key} is none }}}}|{{{{ {key} | default('d') }}}}|[{{{{ {key} }}}}]"
            );
            runner.render_template(&template, ctx).unwrap()
        };
        let undefined = "False|False|d|[]";
        let mut ctx = ExecutionContext::new();

        // Step `set:` (durable).
        let set = serde_json::json!({
            "ctx.cursor": null,
            "blank": "{{ missing }}",
            "kept": "x",
            "obj": {"next": null, "n": 1}
        });
        let set: HashMap<String, serde_json::Value> = serde_json::from_value(set).unwrap();
        let rendered = runner.render_set_values(&set, None, &mut ctx).unwrap();
        let value = |key: &str| rendered.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
        assert_eq!(value("ctx.cursor"), Some(serde_json::Value::Null));
        assert_eq!(value("blank"), Some(serde_json::Value::Null));
        apply_set(&mut ctx, &rendered, true);
        ctx.immediate.clear();
        for key in ["cursor", "ctx.cursor", "blank", "ctx.blank", "obj.next"] {
            assert_eq!(check(&ctx, key), undefined, "{key}");
        }
        assert_eq!(check(&ctx, "kept"), "True|False|x|[x]");
        assert_eq!(
            runner
                .render_template("{{ obj.n }}|{{ obj.next | default('end') }}", &ctx)
                .unwrap(),
            "1|end"
        );

        // Arc `set:` (an overlay): a value over the durable null, and a null
        // over a durable value and over a new name.
        apply_set(&mut ctx, &set_pairs(&[("ctx.page", "7")]), true);
        ctx.immediate.clear();
        let arc = serde_json::json!({
            "cursor": "abc",
            "ctx.page": "{{ missing }}",
            "fresh": null
        });
        let arc: HashMap<String, serde_json::Value> = serde_json::from_value(arc).unwrap();
        let t = Transition {
            step: "next".into(),
            args: None,
            set: runner.render_set_values(&arc, None, &mut ctx).unwrap(),
        };
        runner.apply_transition(&t, &mut ctx);
        assert_eq!(check(&ctx, "cursor"), "True|False|abc|[abc]");
        assert_eq!(check(&ctx, "page"), undefined);
        assert_eq!(check(&ctx, "ctx.page"), undefined);
        assert_eq!(check(&ctx, "fresh"), undefined);
        assert!(ctx.typed.contains_key("fresh"), "the overlay's null is typed");
        ctx.restore_overlaid();
        ctx.immediate.clear();
        assert_eq!(check(&ctx, "cursor"), undefined, "the durable null is back, typed");
        assert_eq!(check(&ctx, "ctx.cursor"), undefined);
        assert_eq!(check(&ctx, "page"), "True|False|7|[7]");
        assert!(!ctx.variables.contains_key("fresh") && !ctx.typed.contains_key("fresh"));

        // Pipeline task `set:` (a `Saved` scope), bare and nested.
        let mut saved = Saved::default();
        ctx.set_nested_tracked("kept", serde_json::Value::Null, &mut saved);
        ctx.set_nested_tracked("deep.next", serde_json::Value::Null, &mut saved);
        assert_eq!(check(&ctx, "kept"), undefined);
        assert_eq!(check(&ctx, "deep.next"), undefined);
        ctx.restore(saved);
        assert_eq!(check(&ctx, "kept"), "True|False|x|[x]");
    }
}
