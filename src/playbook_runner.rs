use anyhow::{Context, Result};
#[cfg(feature = "duckdb-integration")]
use duckdb::{params, Connection};
// `Deserialize` / `Serialize` derive macros come in through the
// `pub use noetl_executor::playbook::*` block below; no direct use
// in this file after R-1.1 PR-2b's extraction.  The `rhai::*` /
// `BufRead*` / `Arc` / `Mutex` imports left after R-1.1 PR-2c-3
// (rhai deletion) and PR-2c-4 (shell deletion) are scrubbed below;
// remaining tools still need them (PR-2c-5 onwards continues
// trimming).
#[allow(unused_imports)]
use serde::{Deserialize, Serialize};
use serde_yaml;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
// ---------------------------------------------------------------------------
// YAML playbook types (R-1.1 PR-2a, see Appendix H of the global hybrid
// cloud blueprint).
// ---------------------------------------------------------------------------
//
// The Pydantic-like types that used to live here (Playbook, Executor,
// Step, NextFormat, Tool, AuthConfig, SinkTarget, CmdsList, NextStep,
// LoopConfig, RuntimeCapabilities, and their impls) moved to
// `noetl-executor::playbook` so the same data model serves both the
// CLI's local-mode runner and the worker's NATS-mode runner (R-1.3).
//
// Field accessors and trait derives are preserved verbatim; the only
// difference is that types/fields that were private to this file are
// now `pub` in the executor crate so the impl below can reach them
// across the crate boundary.  No behaviour change.
//
// `#[allow(unused_imports)]` because some types (helpers used via
// `#[serde(default = "..")]` attributes inside the executor crate, and
// types not referenced by name in this file's impl block) get pulled in
// for completeness.  R-1.1 PR-2b extracts the parser logic and most of
// these become actively used; for now the allow keeps the re-export
// glob clean and the impl below stable.
#[allow(unused_imports)]
pub use noetl_executor::playbook::{
    default_duckdb_path, default_method, default_profile, default_version, AuthConfig, CaseCondition, CmdsList,
    Executor, ExecutorRequires, ExecutorSpec, LoopConfig, Metadata, NextArc, NextFormat, NextMode, NextRouterSpec,
    NextStep, Playbook, RuntimeCapabilities, SinkFormat, SinkTarget, Step, StepSpec, ThenBlock, Tool, WhenCondition,
};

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

pub struct PlaybookRunner {
    playbook_path: PathBuf,
    variables: HashMap<String, String>,
    verbose: bool,
    target: Option<String>,
    merge: bool,
    /// When true, suppress all human-readable progress output (even
    /// stderr).  JSON output on stdout via `emit_json` is unaffected.
    quiet: bool,
    /// When true, every load-time dialect warning (see
    /// [`crate::local_dialect`]) is an error instead, raised before any step
    /// runs.  `NOETL_LOCAL_STRICT=1` has the same effect.  Propagated to
    /// sub-playbooks.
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
}

impl PlaybookRunner {
    pub fn new(playbook_path: PathBuf) -> Self {
        Self {
            playbook_path,
            variables: HashMap::new(),
            verbose: false,
            target: None,
            merge: false,
            quiet: false,
            strict: false,
            emit_json: false,
            facts_out: None,
        }
    }

    pub fn with_facts_out(mut self, facts_out: Option<PathBuf>) -> Self {
        self.facts_out = facts_out;
        self
    }

    pub fn with_variables(mut self, vars: HashMap<String, String>) -> Self {
        self.variables = vars;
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

    /// Whether verbose diagnostics are on (always false when quiet).
    pub fn is_verbose(&self) -> bool {
        self.verbose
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

    /// Load-time checks that run after the playbook deserializes and before
    /// any step runs:
    ///
    /// 1. every step's `next:` must be a form the runner can route (a value it
    ///    cannot interpret used to be dropped, ending the branch silently),
    ///    and every target it names must be a step of this playbook;
    /// 2. every case `then:` / `else:` route, at every depth, must route
    ///    somewhere, to a step of this playbook, and must not ask for `pipe`
    ///    ([`case_then_errors`]);
    /// 3. dialect findings ([`crate::local_dialect::check`]) are printed as
    ///    `warning[dialect]:` lines (unless `quiet`), or refused in strict mode.
    fn check_dialect(&self, playbook: &Playbook, content: &str) -> Result<()> {
        use crate::local_dialect;

        let then_errors = case_then_errors(playbook);
        if !then_errors.is_empty() {
            let lines: Vec<String> = then_errors.iter().map(|e| format!("  {e}")).collect();
            anyhow::bail!(
                "{}: {} problem(s) in case `then:`/`else:` blocks the local runtime cannot run:\n{}",
                self.playbook_path.display(),
                then_errors.len(),
                lines.join("\n")
            );
        }

        let step_names: std::collections::HashSet<&str> = playbook.workflow.iter().map(|s| s.step.as_str()).collect();
        for step in &playbook.workflow {
            if let Some(next) = &step.next {
                let next = NextFormat::parse(next).map_err(|why| {
                    anyhow::anyhow!(
                        "{}: step '{}' has a `next:` the local runtime cannot route: {}",
                        self.playbook_path.display(),
                        step.step,
                        why
                    )
                })?;
                // Every target must name a step, checked before any step runs
                // (the server's parse-time `validate_next_refs`, same wording).
                if let Some((target, where_)) = next.targets().into_iter().find(|(t, _)| !step_names.contains(t)) {
                    anyhow::bail!(
                        "{}: Step '{}' references unknown step '{}' in {}",
                        self.playbook_path.display(),
                        step.step,
                        target,
                        where_
                    );
                }
            }
        }

        let raw: serde_yaml::Value = serde_yaml::from_str(content).unwrap_or(serde_yaml::Value::Null);
        let findings = local_dialect::check(&raw);
        if findings.is_empty() {
            return Ok(());
        }
        if self.strict || local_dialect::strict_from_env() {
            let lines: Vec<String> = findings.iter().map(|f| format!("  {f}")).collect();
            anyhow::bail!(
                "{} {}: strict mode (--strict / {}=1) refuses {} construct(s) the local runtime ignores or the \
                 server does not accept:\n{}",
                local_dialect::ERROR_PREFIX,
                self.playbook_path.display(),
                local_dialect::STRICT_ENV,
                findings.len(),
                lines.join("\n")
            );
        }
        if !self.quiet {
            for f in &findings {
                eprintln!(
                    "{} {}: {}",
                    local_dialect::WARNING_PREFIX,
                    self.playbook_path.display(),
                    f
                );
            }
        }
        Ok(())
    }

    pub fn with_emit_json(mut self, emit_json: bool) -> Self {
        self.emit_json = emit_json;
        self
    }

    // NOTE: an earlier draft of this commit added a `say()` helper
    // that gated all stderr prints on `!self.quiet`. Inlining the
    // check at each call site turned out simpler (and avoided the
    // dead-code warning when callers used `eprintln!` directly).
    // Kept as a comment marker for future contributors who might
    // re-introduce the helper.

    /// Validate playbook requirements against local runtime capabilities
    fn validate_capabilities(&self, playbook: &Playbook) -> Result<()> {
        // R-1.1 PR-2b: validation logic extracted to
        // noetl_executor::capabilities::validate_capabilities.  The
        // pure function returns a ValidationReport; this CLI
        // adapter formats the report against the CLI's playbook_path
        // for human-readable error messages.
        use noetl_executor::capabilities::{validate_capabilities, ValidationError};

        let local_caps = RuntimeCapabilities::local();
        let report = validate_capabilities(playbook, &local_caps)?;

        // CLI-side: warnings go to stderr.
        for warning in &report.warnings {
            eprintln!("Warning: {}", warning);
        }

        // CLI-side: first error short-circuits with a formatted message
        // (matches pre-extraction behaviour).
        if let Some(err) = report.errors.first() {
            match err {
                ValidationError::IncompatibleProfile { required } => {
                    anyhow::bail!(
                        "Playbook '{}' requires {} runtime (executor.profile: {})\n\
                         Use: noetl run {} --runtime {}",
                        playbook.metadata.name,
                        required,
                        required,
                        self.playbook_path.display(),
                        required,
                    );
                }
                ValidationError::MissingTool { tool, supported } => {
                    anyhow::bail!(
                        "Playbook '{}' requires tool '{}' which is not supported by local runtime.\n\
                         Supported tools: {:?}\n\
                         Consider using: noetl run {} --runtime distributed",
                        playbook.metadata.name,
                        tool,
                        supported,
                        self.playbook_path.display(),
                    );
                }
                ValidationError::MissingFeature { feature, supported } => {
                    anyhow::bail!(
                        "Playbook '{}' requires feature '{}' which is not supported by local runtime.\n\
                         Supported features: {:?}\n\
                         Consider using: noetl run {} --runtime distributed",
                        playbook.metadata.name,
                        feature,
                        supported,
                        self.playbook_path.display(),
                    );
                }
            }
        }

        Ok(())
    }

    pub fn run(&self) -> Result<RunOutcome> {
        // RFC3339 UTC timestamp for the outcome envelope. Manual format
        // because chrono's `to_rfc3339_opts` is overkill for one line.
        let started_at = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let started_instant = std::time::Instant::now();

        // Load and parse playbook
        let content = fs::read_to_string(&self.playbook_path).context("Failed to read playbook file")?;

        let playbook = parse_playbook(&content, &self.playbook_path)?;

        // Unroutable `next:` is an error; constructs this runtime ignores (or
        // the server rejects) are warnings, or errors in strict mode.  Runs for
        // sub-playbooks too: they go through this same `run()`.
        self.check_dialect(&playbook, &content)?;

        // Validate playbook against local runtime capabilities
        self.validate_capabilities(&playbook)?;
        // Refuse, before any step runs, a step whose tool kind this runtime
        // cannot execute. Until this check such steps were skipped with a
        // stderr note and the run still ended `ok` (noetl/ai-meta#539 build
        // plan item 2).
        reject_unsupported_kinds(&playbook, &content, &self.playbook_path)?;

        if !self.quiet {
            eprintln!("📋 Running playbook: {}", playbook.metadata.name);
            eprintln!("   API Version: {}", playbook.api_version);
        }

        if let Some(executor) = &playbook.executor {
            if self.verbose {
                eprintln!("   Executor Profile: {}", executor.profile);
                eprintln!("   Executor Version: {}", executor.version);
            }
        }

        // Initialize execution context with workload variables
        let mut context = ExecutionContext::new();
        if let Some(workload) = &playbook.workload {
            for (key, value) in workload {
                // Convert YAML value to plain string (not YAML formatted)
                let value_str = match value {
                    serde_yaml::Value::String(s) => s.clone(),
                    serde_yaml::Value::Number(n) => n.to_string(),
                    serde_yaml::Value::Bool(b) => b.to_string(),
                    other => serde_yaml::to_string(other)?.trim().to_string(),
                };
                context.set_variable(format!("workload.{}", key), value_str);
            }
        }

        // Add user-provided variables
        // By default (merge=false), user variables override workload variables (shallow merge)
        // With merge=true, we would do deep merge (but for now, we only support shallow)
        for (key, value) in &self.variables {
            // If key doesn't have workload prefix, add it for consistency with API
            let var_key = if key.starts_with("workload.") {
                key.clone()
            } else {
                // Set both with and without workload prefix for compatibility
                context.set_variable(key.clone(), value.clone());
                format!("workload.{}", key)
            };
            context.set_variable(var_key, value.clone());
        }

        // Determine starting step using canonical rules:
        // 1. Command-line target overrides everything
        // 2. executor.spec.entry_step if configured
        // 3. Default: workflow[0].step (first step in workflow array)
        let starting_step = if let Some(target) = &self.target {
            target.clone()
        } else if let Some(executor) = &playbook.executor {
            if let Some(spec) = &executor.spec {
                if let Some(entry) = &spec.entry_step {
                    entry.clone()
                } else {
                    // Default to first workflow step
                    playbook
                        .workflow
                        .first()
                        .map(|s| s.step.clone())
                        .unwrap_or_else(|| "start".to_string())
                }
            } else {
                // Default to first workflow step
                playbook
                    .workflow
                    .first()
                    .map(|s| s.step.clone())
                    .unwrap_or_else(|| "start".to_string())
            }
        } else {
            // Default to first workflow step
            playbook
                .workflow
                .first()
                .map(|s| s.step.clone())
                .unwrap_or_else(|| "start".to_string())
        };

        if self.target.is_some() && !self.quiet {
            eprintln!("🎯 Target: {}", starting_step);
        }

        // Track final_step for post-quiescence execution
        let final_step = playbook
            .executor
            .as_ref()
            .and_then(|e| e.spec.as_ref())
            .and_then(|s| s.final_step.clone());

        // Execute workflow starting from the entry step
        self.execute_step(&playbook, &starting_step, &mut context)?;

        // Execute final_step if configured and not already executed
        if let Some(final_step_name) = &final_step {
            if final_step_name != &starting_step {
                if self.verbose {
                    eprintln!("\n📍 Running final step: {}", final_step_name);
                }
                self.execute_step(&playbook, final_step_name, &mut context)?;
            }
        }

        if self.verbose && !self.quiet {
            eprintln!("✅ Playbook execution completed successfully");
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

        let outcome = RunOutcome {
            status: "ok".to_string(),
            playbook_name: playbook.metadata.name.clone(),
            playbook_path: self.playbook_path.display().to_string(),
            started_at,
            completed_at,
            duration_seconds: duration,
            executed_steps,
            step_results,
            final_result,
            error: None,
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
                    eprintln!("Failed to serialise RunOutcome: {}", e);
                    println!(
                        r#"{{"status":"error","error":"failed to serialise RunOutcome: {}"}}"#,
                        e
                    );
                }
            }
        }

        Ok(outcome)
    }

    fn execute_step(&self, playbook: &Playbook, step_name: &str, context: &mut ExecutionContext) -> Result<()> {
        // Find the step
        let step = playbook
            .workflow
            .iter()
            .find(|s| s.step == step_name)
            .context(format!("Step '{}' not found", step_name))?;

        // Terminal "end" step - no-op for backwards compatibility
        if step_name == "end" {
            return Ok(());
        }

        // Evaluate step.when enablement guard (canonical v2)
        if let Some(when_guard) = &step.when_guard {
            // Render template first, then evaluate
            let rendered_guard = self.render_template(when_guard, context)?;
            let is_enabled = self.evaluate_condition(&rendered_guard, context)?;

            if !is_enabled {
                if self.verbose {
                    eprintln!("\n⏭️  Step '{}' skipped (when guard: {})", step_name, when_guard);
                }
                // Step is disabled - do not execute, branch terminates here
                return Ok(());
            }
        }

        // Progress lines go to stderr so stdout stays clean for `--json`, but
        // `--quiet` (which `noetl.run()` from the Python wheel sets) means the
        // caller took the outcome as a value and wants stderr silent too.  The
        // per-step banner has to honour that like every other progress print.
        if !self.quiet {
            eprintln!("\n🔹 Step: {}", step_name);
            if let Some(desc) = &step.desc {
                eprintln!("   Description: {}", desc);
            }
        }

        // DSL v2: Process step.input and merge into context as input.* variables
        if let Some(input_map) = &step.input {
            for (key, value_yaml) in input_map {
                let template = match value_yaml {
                    serde_yaml::Value::String(s) => s.clone(),
                    serde_yaml::Value::Number(n) => n.to_string(),
                    serde_yaml::Value::Bool(b) => b.to_string(),
                    other => serde_yaml::to_string(other)?.trim().to_string(),
                };
                let value = self.render_template(&template, context)?;
                context.set_variable(format!("input.{}", key), value);
            }
        }

        // Execute the tool and capture result
        let step_result: Option<String> = if let Some(tool) = &step.tool {
            let result = self.execute_tool(tool, context)?;

            // Store step result for reference in templates
            if let Some(result_json) = &result {
                context.set_step_result(step_name.to_string(), result_json.clone());
            }
            result
        } else {
            None
        };

        // Handle vars extraction - make result available as "result" for JSON path access
        if let Some(vars) = &step.vars {
            // Parse step result as JSON for path access
            let result_json: Option<serde_json::Value> =
                step_result.as_ref().and_then(|s| serde_json::from_str(s).ok());

            for (key, template) in vars {
                // Handle result.* JSON path expressions
                let value = if template.contains("result.") || template.contains("result[") {
                    self.render_template_with_result(template, context, result_json.as_ref())?
                } else {
                    self.render_template(template, context)?
                };
                context.set_variable(format!("vars.{}", key), value);
            }
        }

        // Handle case conditions (evaluate before next)
        let mut case_matched = false;
        if let Some(cases) = &step.case {
            if self.verbose {
                eprintln!("   Evaluating {} case conditions...", cases.len());
            }
            for case in cases {
                let (condition_result, condition_display) = match &case.when {
                    WhenCondition::Rhai { rhai } => {
                        // Evaluate Rhai expression
                        let result = self.evaluate_rhai_condition(rhai, context)?;
                        (
                            result,
                            format!("rhai: {}...", rhai.chars().take(40).collect::<String>()),
                        )
                    }
                    WhenCondition::Simple { when } => {
                        // Render template first, then evaluate condition
                        let rendered_condition = self.render_template(when, context)?;
                        let result = self.evaluate_condition(&rendered_condition, context)?;
                        (result, when.clone())
                    }
                };

                if self.verbose && !condition_result {
                    eprintln!("   ✗ {}", condition_display);
                }

                if condition_result {
                    case_matched = true;
                    if self.verbose {
                        eprintln!("   ✓ Condition matched: {}", condition_display);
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
                    self.execute_next_steps(playbook, routes, context)?;
                    break;
                } else if let Some(else_steps) = &case.else_steps {
                    // Taking `else` routes the step, like a match: the step's
                    // own `next:` must not run as well (issues/01). As
                    // before, later cases are not evaluated.
                    case_matched = true;
                    if self.verbose {
                        eprintln!("   ✗ Condition not matched, executing else branch");
                    }
                    self.execute_next_steps(playbook, else_steps, context)?;
                    break;
                }
            }
        }

        // Execute next steps only if no case routed (matched or took its
        // `else`) or no case defined
        if !case_matched {
            if let Some(next_value) = &step.next {
                // Parse next as the v10 router, the legacy array, or bare step
                // names.  `check_dialect` already refused an unroutable value
                // at load time; the error here only guards a direct caller.
                let next_format = NextFormat::parse(next_value)
                    .map_err(|why| anyhow::anyhow!("step '{}': cannot route `next:`: {}", step_name, why))?;
                match next_format {
                    NextFormat::Steps(names) => {
                        // Bare names are unconditional transitions to every
                        // name (server: NextSpec::Single/List, whatever the
                        // next_mode).  Locally they take exactly the path of
                        // an inclusive list of `{step: name}` targets: one
                        // after another, in the same context, and a step
                        // reached twice (a diamond) runs twice.  The server
                        // runs branches in parallel and de-duplicates; that
                        // parity is plan issue #6 PR 4 (shared core).
                        let targets: Vec<NextStep> = names
                            .into_iter()
                            .map(|step| NextStep::Canonical {
                                step,
                                when_condition: None,
                                args: None,
                            })
                            .collect();
                        self.execute_next_steps_with_mode(playbook, &targets, context, &NextMode::Inclusive)?;
                    }
                    NextFormat::Router { spec, arcs } => {
                        // V10 router format: get mode from router.spec
                        let next_mode = spec
                            .as_ref()
                            .and_then(|s| s.mode.as_ref())
                            .map(|m| {
                                if m == "inclusive" {
                                    NextMode::Inclusive
                                } else {
                                    NextMode::Exclusive
                                }
                            })
                            .unwrap_or(NextMode::Exclusive);

                        self.execute_router_arcs(playbook, &arcs, context, &next_mode)?;
                    }
                    NextFormat::Array(next_steps) => {
                        // Legacy array format: get next_mode from step spec
                        let next_mode = step
                            .spec
                            .as_ref()
                            .and_then(|s| s.next_mode.clone())
                            .unwrap_or(NextMode::Exclusive);

                        self.execute_next_steps_with_mode(playbook, &next_steps, context, &next_mode)?;
                    }
                }
            }
            // No next section = branch termination (leaf step)
        }

        Ok(())
    }

    /// Execute next steps with canonical routing semantics
    /// next_mode: exclusive (first match) or inclusive (all matches)
    fn execute_next_steps(
        &self,
        playbook: &Playbook,
        next_steps: &[NextStep],
        context: &mut ExecutionContext,
    ) -> Result<()> {
        self.execute_next_steps_with_mode(playbook, next_steps, context, &NextMode::Exclusive)
    }

    /// Execute next steps with specified routing mode
    fn execute_next_steps_with_mode(
        &self,
        playbook: &Playbook,
        next_steps: &[NextStep],
        context: &mut ExecutionContext,
        next_mode: &NextMode,
    ) -> Result<()> {
        let mut matched_steps: Vec<String> = Vec::new();
        let mut matched_args: Vec<Option<HashMap<String, serde_yaml::Value>>> = Vec::new();

        // Evaluate conditions and collect matching steps
        for next in next_steps {
            match next {
                NextStep::Canonical {
                    step,
                    when_condition,
                    args,
                } => {
                    // Canonical v2 format: evaluate when condition if present
                    let matches = if let Some(condition) = when_condition {
                        let rendered = self.render_template(condition, context)?;
                        self.evaluate_condition(&rendered, context)?
                    } else {
                        // No when condition = always matches (default arc)
                        true
                    };

                    if matches {
                        if self.verbose {
                            if let Some(cond) = when_condition {
                                eprintln!("   ✓ Route matched: {} ({})", step, cond);
                            } else {
                                eprintln!("   ✓ Route: {} (default)", step);
                            }
                        }

                        matched_steps.push(step.clone());
                        matched_args.push(args.clone());

                        // In exclusive mode, stop at first match
                        if matches!(next_mode, NextMode::Exclusive) {
                            break;
                        }
                    } else if self.verbose {
                        if let Some(cond) = when_condition {
                            eprintln!("   ✗ Route skipped: {} ({})", step, cond);
                        }
                    }
                }
                NextStep::Conditional { when, then } => {
                    // Legacy conditional format
                    if let Some(condition) = when {
                        let rendered = self.render_template(condition, context)?;
                        if self.evaluate_condition(&rendered, context)? {
                            self.execute_next_steps_with_mode(playbook, then, context, next_mode)?;
                            if matches!(next_mode, NextMode::Exclusive) {
                                return Ok(());
                            }
                        }
                    }
                }
                NextStep::NextAction { next } => {
                    // Legacy { next: [...] } format
                    self.execute_next_steps_with_mode(playbook, next, context, next_mode)?;
                    return Ok(());
                }
            }
        }

        // Branch termination: no matches = branch ends
        if matched_steps.is_empty() {
            if self.verbose && !next_steps.is_empty() {
                eprintln!("   ⏹️  Branch terminated (no matching routes)");
            }
            return Ok(());
        }

        // Log fan-out in inclusive mode
        if matches!(next_mode, NextMode::Inclusive) && matched_steps.len() > 1 && self.verbose {
            eprintln!("   ⚡ Fan-out to {} steps: {:?}", matched_steps.len(), matched_steps);
        }

        // Execute matched steps
        for (i, step_name) in matched_steps.iter().enumerate() {
            // Apply args to context if present
            if let Some(Some(args)) = matched_args.get(i) {
                for (key, value) in args {
                    let value_str = match value {
                        serde_yaml::Value::String(s) => s.clone(),
                        serde_yaml::Value::Number(n) => n.to_string(),
                        serde_yaml::Value::Bool(b) => b.to_string(),
                        other => serde_yaml::to_string(other)?.trim().to_string(),
                    };
                    context.set_variable(format!("args.{}", key), value_str);
                }
            }

            self.execute_step(playbook, step_name, context)?;
        }

        Ok(())
    }

    /// Execute v10 router arcs with specified routing mode
    fn execute_router_arcs(
        &self,
        playbook: &Playbook,
        arcs: &[NextArc],
        context: &mut ExecutionContext,
        next_mode: &NextMode,
    ) -> Result<()> {
        let mut matched_steps: Vec<String> = Vec::new();
        let mut matched_args: Vec<Option<HashMap<String, serde_yaml::Value>>> = Vec::new();

        // Evaluate conditions and collect matching arcs
        for arc in arcs {
            // Evaluate when condition if present
            let matches = if let Some(condition) = &arc.when_condition {
                let rendered = self.render_template(condition, context)?;
                self.evaluate_condition(&rendered, context)?
            } else {
                // No when condition = always matches (default arc)
                true
            };

            if matches {
                if self.verbose {
                    if let Some(cond) = &arc.when_condition {
                        eprintln!("   ✓ Arc matched: {} ({})", arc.step, cond);
                    } else {
                        eprintln!("   ✓ Arc: {} (default)", arc.step);
                    }
                }

                matched_steps.push(arc.step.clone());
                matched_args.push(arc.args.clone());

                // In exclusive mode, stop at first match
                if matches!(next_mode, NextMode::Exclusive) {
                    break;
                }
            } else if self.verbose {
                if let Some(cond) = &arc.when_condition {
                    eprintln!("   ✗ Arc skipped: {} ({})", arc.step, cond);
                }
            }
        }

        // Branch termination: no matches = branch ends
        if matched_steps.is_empty() {
            if self.verbose && !arcs.is_empty() {
                eprintln!("   ⏹️  Branch terminated (no matching arcs)");
            }
            return Ok(());
        }

        // Log fan-out in inclusive mode
        if matches!(next_mode, NextMode::Inclusive) && matched_steps.len() > 1 && self.verbose {
            eprintln!("   ⚡ Fan-out to {} steps: {:?}", matched_steps.len(), matched_steps);
        }

        // Execute matched steps
        for (i, step_name) in matched_steps.iter().enumerate() {
            // Apply args to context if present
            if let Some(Some(args)) = matched_args.get(i) {
                for (key, value) in args {
                    let value_str = match value {
                        serde_yaml::Value::String(s) => s.clone(),
                        serde_yaml::Value::Number(n) => n.to_string(),
                        serde_yaml::Value::Bool(b) => b.to_string(),
                        other => serde_yaml::to_string(other)?.trim().to_string(),
                    };
                    context.set_variable(format!("args.{}", key), value_str);
                }
            }

            self.execute_step(playbook, step_name, context)?;
        }

        Ok(())
    }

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

    fn execute_tool(&self, tool: &Tool, context: &mut ExecutionContext) -> Result<Option<String>> {
        match tool {
            Tool::Shell { cmds } => {
                // R-1.1 PR-2c-4: dispatch through the noetl-tools
                // bridge instead of CLI's inline execute_shell_command.
                // Per-command bash invocations preserved; bridge
                // returns the LAST command's stdout for the step
                // result (matches existing CLI contract).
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

                let rendered_tool = Tool::Shell { cmds: rendered_cmds };
                let bridge_ctx = noetl_executor::tools_bridge::BridgeContext {
                    execution_id: 0,
                    step: "<cli-local>",
                    variables: &context.variables,
                    server_url: String::new(),
                    worker_id: None,
                    command_id: None,
                };
                let outcome = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(noetl_executor::tools_bridge::dispatch_via_registry(
                        &rendered_tool,
                        &bridge_ctx,
                    ))
                })?;
                Ok(outcome.result)
            }
            Tool::Http {
                method,
                url,
                headers,
                params,
                body,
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
                //   - reshapes noetl-tools' `{status_code, headers,
                //     body}` envelope to the CLI's pre-PR-2c-5
                //     `{status, body}` shape so playbook steps can
                //     keep branching on `<step>.body.status`.
                //
                // Templates (url, headers, params, body) are rendered
                // here against the CLI's HashMap<String, String>
                // context BEFORE handing the rendered tool to the
                // bridge, so the bridge dispatches against fully
                // expanded values.
                let rendered_url = self.render_template(url, context)?;

                if self.verbose {
                    eprintln!("   HTTP {} {}", method, rendered_url);
                }

                let mut rendered_headers = HashMap::with_capacity(headers.len());
                for (k, v) in headers {
                    rendered_headers.insert(k.clone(), self.render_template(v, context)?);
                }
                let mut rendered_params = HashMap::with_capacity(params.len());
                for (k, v) in params {
                    rendered_params.insert(k.clone(), self.render_template(v, context)?);
                }
                let rendered_body = if let Some(b) = body {
                    Some(self.render_template(b, context)?)
                } else {
                    None
                };

                let rendered_tool = Tool::Http {
                    method: method.clone(),
                    url: rendered_url,
                    headers: rendered_headers,
                    params: rendered_params,
                    body: rendered_body,
                    // Only the credential alias is templated (e.g.
                    // `gmail-{{ workload.account }}`); it is validated as an
                    // alias before any lookup, so it cannot name a path.
                    auth: match auth {
                        Some(a) => Some(noetl_executor::playbook::AuthConfig {
                            credential: match &a.credential {
                                Some(c) => Some(self.render_template(c, context)?),
                                None => None,
                            },
                            ..a.clone()
                        }),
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
                };
                let outcome = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(noetl_executor::tools_bridge::dispatch_via_registry(
                        &rendered_tool,
                        &bridge_ctx,
                    ))
                })?;
                if self.verbose {
                    if let Some(ref r) = outcome.result {
                        let preview = if r.len() > 200 {
                            format!("{}... ({} bytes)", &r[..200], r.len())
                        } else {
                            r.clone()
                        };
                        eprintln!("   Response: {}", preview);
                    }
                }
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
                // The variable-preparation step (merging the
                // parent context with DSL v2 `input:` or DSL v1
                // `args:`, each rendered against the parent and
                // prefixed with `workload.`) DID move into the
                // executor as
                // `noetl_executor::tools_bridge::prepare_sub_playbook_vars`
                // so future callers (and unit tests) can reuse it.
                let rendered_path = self.render_template(path, context)?;
                refuse_remote_reference(&rendered_path)?;
                let playbook_path = self.resolve_playbook_path(&rendered_path)?;

                if self.verbose {
                    eprintln!("   Executing sub-playbook: {}", playbook_path.display());
                }

                let sub_vars =
                    noetl_executor::tools_bridge::prepare_sub_playbook_vars(&context.variables, args, input, |t| {
                        self.render_template(t, context)
                    })?;

                // Propagate quiet to sub-playbooks so they're consistently
                // silent; deliberately do NOT propagate emit_json — we
                // only want one structured envelope (the top-level run's)
                // on stdout. Sub-playbook outcomes are folded into the
                // parent's step_results via the caller's code below.
                let sub_runner = PlaybookRunner::new(playbook_path)
                    .with_variables(sub_vars)
                    .with_verbose(self.verbose)
                    .with_quiet(self.quiet)
                    .with_strict(self.strict);
                let sub_outcome = sub_runner.run()?;

                if !*return_result {
                    if result_step.is_some() && !self.quiet {
                        eprintln!("   ⚠️  `result_step` is ignored without `return_result: true`");
                    }
                    return Ok(None);
                }
                let rendered_step = match result_step {
                    Some(s) => Some(self.render_template(s, context)?),
                    None => None,
                };
                child_result(&sub_outcome, rendered_step.as_deref())
            }
            Tool::DuckDb { db, query, params } => {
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
                // The bridge owns the query execution + result
                // reshape so the CLI's SELECT/non-SELECT envelope
                // shape is preserved.
                let rendered_db = self.render_template(db, context)?;
                let db_path = self.resolve_duckdb_path(&rendered_db)?;

                if self.verbose {
                    eprintln!("   DuckDB: {}", db_path.display());
                }

                let query_str = match query {
                    Some(q) => q,
                    None => return Ok(None),
                };
                let rendered_query = self.render_template(query_str, context)?;
                let rendered_params: Vec<String> = params
                    .iter()
                    .map(|p| self.render_template(p, context))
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
                    query: Some(rendered_query),
                    params: rendered_params,
                };
                let bridge_ctx = noetl_executor::tools_bridge::BridgeContext {
                    execution_id: 0,
                    step: "<cli-local>",
                    variables: &context.variables,
                    server_url: String::new(),
                    worker_id: None,
                    command_id: None,
                };
                let outcome = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(noetl_executor::tools_bridge::dispatch_via_registry(
                        &rendered_tool,
                        &bridge_ctx,
                    ))
                })?;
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
                if self.verbose {
                    eprintln!("   Auth: provider={}", provider);
                }

                let rendered_project = match project {
                    Some(proj) => Some(self.render_template(proj, context)?),
                    None => None,
                };
                let auth_cfg = noetl_executor::playbook::AuthConfig {
                    provider: provider.clone(),
                    scopes: scopes.clone(),
                    credential: None,
                    header: None,
                };
                let token = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current()
                        .block_on(noetl_executor::tools_bridge::resolve_auth_to_bearer(&auth_cfg))
                })?;

                for (key, value) in
                    noetl_executor::tools_bridge::auth_context_updates(provider, &token, rendered_project.as_deref())
                {
                    context.set_variable(key, value);
                }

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
                let data = context.last_result().unwrap_or_default();
                let formatted_data = noetl_executor::tools_bridge::format_sink_payload(format, &data)?;

                match target {
                    SinkTarget::File { path } => {
                        let rendered_path = self.render_template(path, context)?;
                        let file_path = self.resolve_sink_path(&rendered_path)?;

                        if self.verbose {
                            eprintln!("   Sink to file: {}", file_path.display());
                        }

                        // Create parent directories if needed
                        if let Some(parent) = file_path.parent() {
                            fs::create_dir_all(parent)?;
                        }
                        fs::write(&file_path, &formatted_data)?;
                        Ok(Some(format!("Written to {}", file_path.display())))
                    }
                    SinkTarget::DuckDb { db, table } => {
                        let rendered_db = self.render_template(db, context)?;
                        let rendered_table = self.render_template(table, context)?;
                        let db_path = self.resolve_duckdb_path(&rendered_db)?;

                        if self.verbose {
                            eprintln!("   Sink to DuckDB: {} -> {}", db_path.display(), rendered_table);
                        }

                        self.sink_to_duckdb(&db_path, &rendered_table, &data)?;
                        Ok(Some(format!("Inserted into {}", rendered_table)))
                    }
                    SinkTarget::Gcs { bucket, path } => {
                        let rendered_bucket = self.render_template(bucket, context)?;
                        let rendered_path = self.render_template(path, context)?;
                        let gcs_uri = format!("gs://{}/{}", rendered_bucket, rendered_path);

                        if self.verbose {
                            eprintln!("   Sink to GCS: {}", gcs_uri);
                        }

                        // R-3, noetl/ai-meta#31: replaced `gsutil cp` subprocess
                        // with `object_store` crate via the executor bridge helper.
                        // Auth flows through ADC / workload-identity — same chain as
                        // `resolve_auth_to_bearer` and the former gsutil call.
                        tokio::task::block_in_place(|| {
                            tokio::runtime::Handle::current().block_on(noetl_executor::tools_bridge::gcs_upload(
                                &rendered_bucket,
                                &rendered_path,
                                &formatted_data,
                            ))
                        })?;
                        Ok(Some(format!("Uploaded to {}", gcs_uri)))
                    }
                }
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

                if self.verbose {
                    eprintln!("   🦀 Executing Rhai script");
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
                };
                let outcome = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(noetl_executor::tools_bridge::dispatch_via_registry(
                        &rendered_tool,
                        &bridge_ctx,
                    ))
                })?;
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

                if self.verbose {
                    eprintln!("   ☁️  Executing provider action: {}", action);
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
                };
                let outcome = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(noetl_executor::tools_bridge::dispatch_via_registry(
                        &rendered_tool,
                        &bridge_ctx,
                    ))
                })?;
                // Git-backed state sink: persist the applied ownership fact.
                // `outcome.result` is a JSON-serialized string; parse it, then
                // `append_applied_fact` skips planned/dry-run outcomes (so a plan
                // run writes nothing).
                if let (Some(out), Some(data_str)) = (&self.facts_out, outcome.result.as_ref()) {
                    if let Ok(data) = serde_json::from_str::<serde_json::Value>(data_str) {
                        crate::provider_cli::append_applied_fact(out, &data)?;
                    }
                }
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
                        Some(t) => Some(self.render_yaml_value(t, context)?),
                        None => None,
                    },
                    auth: match auth {
                        Some(a) => Some(self.render_yaml_value(a, context)?),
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
                        Some(v) => Some(self.render_yaml_value(v, context)?),
                        None => None,
                    },
                    agents: match agents {
                        Some(v) => Some(self.render_yaml_value(v, context)?),
                        None => None,
                    },
                    remote: match remote {
                        Some(v) => Some(self.render_yaml_value(v, context)?),
                        None => None,
                    },
                    input: match input {
                        Some(v) => Some(self.render_yaml_value(v, context)?),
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
                };
                let mut session = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(noetl_executor::tools_bridge::start_agent_session(
                        &rendered_tool,
                        &bridge_ctx,
                    ))
                })?;

                if self.verbose {
                    eprintln!(
                        "   🤖 Agent: {} ({} tools)",
                        session.config().model,
                        session.config().tools.len()
                    );
                }

                loop {
                    let turn =
                        tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(session.next_turn()))
                            .map_err(|e| anyhow::anyhow!("agent turn failed: {}", e))?;

                    match turn {
                        noetl_tools::tools::AgentTurn::Final(value) => {
                            if self.verbose {
                                eprintln!("   Agent finished after {} turn(s)", session.turns());
                            }
                            return Ok(Some(serde_json::to_string(&value)?));
                        }
                        noetl_tools::tools::AgentTurn::ToolCalls(calls) => {
                            let mut outputs = Vec::with_capacity(calls.len());
                            for call in &calls {
                                // `mcp_servers:` / `agents:` calls are answered by
                                // the session itself (the same code the worker
                                // runs); `tools:` calls run here as sub-playbooks.
                                let sourced = tokio::task::block_in_place(|| {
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
                    v.as_ref().map(|y| self.render_yaml_value(y, context)).transpose()
                };
                let rendered_tool = Tool::Mcp {
                    endpoint: opt(endpoint)?,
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
                if self.verbose {
                    eprintln!(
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
                let bridge_ctx = noetl_executor::tools_bridge::BridgeContext {
                    execution_id: 0,
                    step: "<cli-local>",
                    variables: &context.variables,
                    server_url: String::new(),
                    worker_id: None,
                    command_id: None,
                };
                let outcome = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(noetl_executor::tools_bridge::dispatch_via_registry(
                        &rendered_tool,
                        &bridge_ctx,
                    ))
                })?;
                Ok(outcome.result)
            }
            Tool::Unsupported => {
                // `reject_unsupported_kinds` refuses every unknown kind before
                // the run starts, except `noop`, which is a deliberate no-op.
                // So `noop` is the only kind that reaches here.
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
    /// They are also passed through [`defang_template_markers`], because the
    /// sub-playbook's own renderer would otherwise re-expand them.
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
        let playbook_path = match self.resolve_playbook_path(relative) {
            Ok(p) => p,
            Err(e) => return error(format!("tool `{}`: {}", call.name, e)),
        };

        let mut sub_vars = context.variables.clone();
        if let Some(input) = call.input.as_object() {
            for (key, value) in input {
                let value = match value {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                sub_vars.insert(format!("workload.{}", key), defang_template_markers(&value));
            }
        }

        if self.verbose {
            eprintln!("   🔧 Agent tool `{}` → {}", call.name, playbook_path.display());
        }

        let sub_runner = PlaybookRunner::new(playbook_path)
            .with_variables(sub_vars)
            .with_verbose(self.verbose)
            .with_quiet(self.quiet)
            .with_strict(self.strict);
        match sub_runner.run() {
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
    // bridge's `reshape_duckdb_result` preserves the CLI's
    // SELECT-rows-array / `{"status": "ok"}` envelope shape.  Path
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
            let base_dir = self
                .playbook_path
                .parent()
                .context("Failed to get playbook directory")?;
            Ok(base_dir.join(db_path))
        }
    }

    /// Resolve sink file path relative to playbook or as absolute
    fn resolve_sink_path(&self, file_path: &str) -> Result<PathBuf> {
        if file_path.starts_with('/') || file_path.starts_with('~') {
            let expanded = shellexpand::tilde(file_path);
            Ok(PathBuf::from(expanded.as_ref()))
        } else {
            let base_dir = self
                .playbook_path
                .parent()
                .context("Failed to get playbook directory")?;
            Ok(base_dir.join(file_path))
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

        // Parse JSON data
        let value: serde_json::Value = serde_json::from_str(json_data)?;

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

    fn render_template(&self, template: &str, context: &ExecutionContext) -> Result<String> {
        // R-1.1 PR-2b: body extracted to noetl_executor::template.
        noetl_executor::template::render_template(template, &context.variables, &context.step_results)
    }

    /// Render template with access to JSON result via result.path notation
    fn render_template_with_result(
        &self,
        template: &str,
        context: &ExecutionContext,
        result_json: Option<&serde_json::Value>,
    ) -> Result<String> {
        // R-1.1 PR-2b: body extracted to noetl_executor::template.
        noetl_executor::template::render_template_with_result(
            template,
            &context.variables,
            &context.step_results,
            result_json,
        )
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
fn refuse_remote_reference(path: &str) -> Result<()> {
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

/// Kinds that parse as [`Tool::Unsupported`] on purpose: they do nothing, so
/// skipping them IS running them.
const NOOP_KINDS: &[&str] = &["noop"];

/// For the error message only. The check itself asks the [`Tool`] enum, so this
/// list cannot make a kind pass or fail.
const LOCAL_KINDS_FOR_MESSAGE: &str = "shell, http, playbook, duckdb, auth, sink, rhai, provider, agent, mcp, noop";

/// Deserialize a playbook, naming WHERE a parse error is.
///
/// serde_yaml alone reports a line and column; wrapping it with
/// `serde_path_to_error` adds the document path (`workflow[3].case[0]`) and,
/// when the path is inside a step, that step's name read back from the raw
/// document (the typed step never got built).
///
/// The YAML-level compatibility shims run first (the shell `command` alias, see
/// [`crate::playbook_compat`]). Only when a shim rewrote something is the typed
/// model read from the rewritten value; otherwise it is read from the text, so
/// the error keeps serde_yaml's line and column.
///
/// A `serde_yaml::Value` has no source spans, so an error from the rewritten
/// value carries no position. In that case the original text is read again:
/// the shell tool ignores an unknown `command` key, so an error anywhere else
/// (a malformed `case`, say) shows up at the same document path there, and
/// that error, which has serde_yaml's line and column, is reported instead.
/// An error only the rewrite produces (inside the aliased `command` value)
/// keeps the value's error, without a position.
fn parse_playbook(content: &str, path: &Path) -> Result<Playbook> {
    let original: serde_yaml::Value =
        serde_yaml::from_str(content).with_context(|| format!("Failed to parse playbook YAML {}", path.display()))?;
    let mut raw = original.clone();
    crate::playbook_compat::normalize_shell_command_alias(&mut raw)?;
    let from_text = || serde_path_to_error::deserialize::<_, Playbook>(serde_yaml::Deserializer::from_str(content));
    let parsed = if raw == original {
        from_text()
    } else {
        serde_path_to_error::deserialize::<_, Playbook>(raw).map_err(|from_value| match from_text() {
            Err(located) if located.path().to_string() == from_value.path().to_string() => located,
            _ => from_value,
        })
    };
    parsed.map_err(|err| {
        let at = err.path().to_string();
        let step = step_name_at(content, err.path());
        let inner = err.into_inner();
        let location = match (at.as_str(), step) {
            (".", _) => String::new(),
            (at, Some(step)) => format!(" at {at} (step '{step}')"),
            (at, None) => format!(" at {at}"),
        };
        anyhow::anyhow!(inner).context(format!("Failed to parse playbook YAML {}{}", path.display(), location))
    })
}

/// The `step:` name of the workflow entry a parse-error path points into.
fn step_name_at(content: &str, at: &serde_path_to_error::Path) -> Option<String> {
    use serde_path_to_error::Segment;
    let mut segments = at.iter();
    match (segments.next(), segments.next()) {
        (Some(Segment::Map { key }), Some(Segment::Seq { index })) if key == "workflow" => {
            let raw: serde_yaml::Value = serde_yaml::from_str(content).ok()?;
            raw.get("workflow")?
                .get(*index)?
                .get("step")?
                .as_str()
                .map(str::to_string)
        }
        _ => None,
    }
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
pub(crate) fn case_then_errors(playbook: &Playbook) -> Vec<String> {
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
        names: playbook.workflow.iter().map(|s| s.step.as_str()).collect(),
        errors: Vec::new(),
    };
    for step in &playbook.workflow {
        for (i, case) in step.case.iter().flatten().enumerate() {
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

/// Fail when any workflow step uses a tool kind the local runtime cannot run.
///
/// The [`Tool`] enum decides: a step whose tool deserialized to
/// [`Tool::Unsupported`] (`#[serde(other)]`) has a kind no local arm handles.
/// Its kind name is read back from the raw document, by step index, because
/// `serde(other)` drops it. Every offending step is listed, not just the first,
/// so one run shows everything a playbook would need to move to a cluster.
fn reject_unsupported_kinds(playbook: &Playbook, content: &str, path: &Path) -> Result<()> {
    let raw: serde_yaml::Value = serde_yaml::from_str(content).unwrap_or(serde_yaml::Value::Null);
    let raw_steps = raw.get("workflow").and_then(|w| w.as_sequence());
    let offending: Vec<(String, String)> = playbook
        .workflow
        .iter()
        .enumerate()
        .filter(|(_, step)| matches!(step.tool, Some(Tool::Unsupported)))
        .map(|(i, step)| {
            let kind = raw_steps
                .and_then(|s| s.get(i))
                .and_then(|s| s.get("tool"))
                .and_then(|t| t.get("kind"))
                .and_then(|k| k.as_str())
                .unwrap_or("<missing>")
                .to_string();
            (step.step.clone(), kind)
        })
        .filter(|(_, kind)| !NOOP_KINDS.contains(&kind.as_str()))
        .chain(playbook.workflow.iter().filter_map(|step| match &step.tool {
            // `server: mcp/<path>` with no endpoint names a catalog `kind: Mcp`
            // resource, which only the cluster can resolve. Refuse it here
            // rather than fail mid-run, unless an endpoint env var covers it.
            Some(Tool::Mcp {
                endpoint: None,
                server: Some(server),
                ..
            }) if server.starts_with("mcp/") && !mcp_endpoint_env_set(server) => {
                Some((step.step.clone(), format!("mcp` with catalog server `{server}")))
            }
            _ => None,
        }))
        .collect();
    if offending.is_empty() {
        return Ok(());
    }
    let lines: Vec<String> = offending
        .iter()
        .map(|(step, kind)| format!("  step `{step}`: kind `{kind}`"))
        .collect();
    anyhow::bail!(
        "Playbook '{}' uses tool kinds the local runtime cannot run:\n{}\n\
         Local tool kinds: {}.\n\
         Run it on a cluster instead: noetl run {} --runtime distributed",
        playbook.metadata.name,
        lines.join("\n"),
        LOCAL_KINDS_FOR_MESSAGE,
        path.display(),
    )
}

/// Is an endpoint for this MCP server name set in the environment (the same
/// lookup noetl-tools' `McpTool` performs)?
fn mcp_endpoint_env_set(server: &str) -> bool {
    let slug: String = server
        .chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    [format!("NOETL_MCP_{slug}_ENDPOINT"), "NOETL_MCP_URL".to_string()]
        .iter()
        .any(|k| std::env::var(k).is_ok_and(|v| !v.trim().is_empty()))
}

/// Break `{{` in a value that came from model output so the sub-playbook's
/// renderer cannot treat it as a template reference.
///
/// Needed because `noetl_executor::template::render_template` substitutes
/// variables with successive `str::replace` passes: a value inserted by one
/// pass is re-scanned by the later ones, so `{{ workload.secret }}` inside an
/// email the model quotes back would be expanded.  `{{` becomes `{ {`, which
/// no pass matches.  Remove once the renderer substitutes in a single pass.
pub(crate) fn defang_template_markers(value: &str) -> String {
    value.replace("{{", "{ {")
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

struct ExecutionContext {
    variables: HashMap<String, String>,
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
}

impl ExecutionContext {
    fn new() -> Self {
        Self {
            variables: HashMap::new(),
            step_results: HashMap::new(),
            executed_steps: Vec::new(),
            last_result_step: None,
        }
    }

    /// Result of the most recently completed step, if any.
    fn last_result(&self) -> Option<String> {
        self.last_result_step
            .as_ref()
            .and_then(|name| self.step_results.get(name).cloned())
    }

    fn set_variable(&mut self, key: String, value: String) {
        self.variables.insert(key, value);
    }

    fn set_step_result(&mut self, step_name: String, result: String) {
        // Track the first-time execution of this step. set_step_result
        // is called per-step at most once in normal flow; if it gets
        // re-called (re-entry, fan-in fan-out edge case) we keep the
        // first occurrence for the outcome's executed_steps order.
        if !self.executed_steps.iter().any(|s| s == &step_name) {
            self.executed_steps.push(step_name.clone());
        }
        self.step_results.insert(step_name.clone(), result.clone());
        self.last_result_step = Some(step_name.clone());
        // Also set as variable for easy access
        self.variables.insert(format!("{}.result", step_name), result);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn a_local_run_that_calls_another_instance_fails_with_the_reason() {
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
    fn test_next_mode_default() {
        // NextMode should default to Exclusive
        let mode = NextMode::default();
        assert!(matches!(mode, NextMode::Exclusive));
    }

    #[test]
    fn test_executor_spec_parsing() {
        let yaml = r#"
            entry_step: "custom_start"
            final_step: "cleanup"
            no_next_is_error: true
        "#;

        let spec: ExecutorSpec = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(spec.entry_step, Some("custom_start".to_string()));
        assert_eq!(spec.final_step, Some("cleanup".to_string()));
        assert_eq!(spec.no_next_is_error, Some(true));
    }

    #[test]
    fn test_step_spec_parsing() {
        let yaml = r#"
            next_mode: inclusive
        "#;

        let spec: StepSpec = serde_yaml::from_str(yaml).unwrap();
        assert!(matches!(spec.next_mode, Some(NextMode::Inclusive)));
    }

    #[test]
    fn test_canonical_next_step_parsing() {
        let yaml = r#"
            step: process_data
            when: "{{ workload.enabled }}"
        "#;

        let next: NextStep = serde_yaml::from_str(yaml).unwrap();
        match next {
            NextStep::Canonical {
                step, when_condition, ..
            } => {
                assert_eq!(step, "process_data");
                assert_eq!(when_condition, Some("{{ workload.enabled }}".to_string()));
            }
            _ => panic!("Expected Canonical variant"),
        }
    }

    #[test]
    fn test_canonical_next_step_with_args() {
        let yaml = r#"
            step: transform
            when: "{{ vars.ready }}"
            args:
              source: input.json
              target: output.json
        "#;

        let next: NextStep = serde_yaml::from_str(yaml).unwrap();
        match next {
            NextStep::Canonical {
                step,
                when_condition,
                args,
            } => {
                assert_eq!(step, "transform");
                assert_eq!(when_condition, Some("{{ vars.ready }}".to_string()));
                assert!(args.is_some());
                let args = args.unwrap();
                assert!(args.contains_key("source"));
                assert!(args.contains_key("target"));
            }
            _ => panic!("Expected Canonical variant"),
        }
    }

    #[test]
    fn test_step_with_when_guard_parsing() {
        let yaml = r#"
            step: conditional_step
            when: "{{ workload.enabled == 'true' }}"
            desc: A step that only runs when enabled
            tool:
              kind: shell
              cmds:
                - echo "running"
        "#;

        let step: Step = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(step.step, "conditional_step");
        assert_eq!(step.when_guard, Some("{{ workload.enabled == 'true' }}".to_string()));
        assert!(step.desc.is_some());
    }

    #[test]
    fn test_playbook_entry_step_resolution() {
        let yaml = r#"
            apiVersion: noetl.io/v2
            kind: Playbook
            metadata:
              name: test_entry
            workflow:
              - step: first_step
                desc: First step in workflow
                tool:
                  kind: shell
                  cmds:
                    - echo "first"
              - step: second_step
                desc: Second step
                tool:
                  kind: shell
                  cmds:
                    - echo "second"
        "#;

        let playbook: Playbook = serde_yaml::from_str(yaml).unwrap();

        // Default entry should be workflow[0]
        let entry = playbook.workflow.first().map(|s| s.step.clone());
        assert_eq!(entry, Some("first_step".to_string()));
    }

    #[test]
    fn test_playbook_with_executor_entry_step() {
        let yaml = r#"
            apiVersion: noetl.io/v2
            kind: Playbook
            metadata:
              name: test_entry_override
            executor:
              profile: local
              spec:
                entry_step: custom_entry
            workflow:
              - step: first_step
                tool:
                  kind: shell
                  cmds:
                    - echo "first"
              - step: custom_entry
                tool:
                  kind: shell
                  cmds:
                    - echo "custom entry"
        "#;

        let playbook: Playbook = serde_yaml::from_str(yaml).unwrap();

        // Entry should be from executor.spec.entry_step
        let entry = playbook
            .executor
            .as_ref()
            .and_then(|e| e.spec.as_ref())
            .and_then(|s| s.entry_step.clone());
        assert_eq!(entry, Some("custom_entry".to_string()));
    }
}
