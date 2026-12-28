//! One playbook language (plan issue #6): the CLI parses and validates every
//! playbook with the server's own parser, `noetl_orchestrate_core::parse`.
//!
//! Every local load goes through [`load_local`]: `noetl run --runtime local`,
//! sub-playbooks (`kind: playbook`), agent tool playbooks, `noetl serve` and
//! `noetl subscribe` (they all run [`crate::playbook_runner::PlaybookRunner`]).
//! `noetl dsl validate` uses the same function for `--runtime local` and
//! [`validate_distributed`] for `--runtime distributed`.
//!
//! ## What happens to a document
//!
//! 1. **Transition shim** ([`load_local`] steps 1-4). A few constructs the
//!    server rejects still run locally during the deprecation window, or are
//!    CLI-only by design. The shim takes them out of the document before the
//!    core parse and keeps them in side tables, each with a
//!    `warning[dialect]` (see [`Finding`]):
//!    - `case:` blocks (deprecated; removed in CLI 10.0.0) go to
//!      [`LocalPlaybook::cases`] and run exactly as before;
//!    - the top-level `executor:` block (CLI-only: `profile`, `requires`,
//!      `spec.entry_step`, `spec.final_step`) goes to
//!      [`LocalPlaybook::executor`];
//!    - step-level `input:` (CLI-only, deprecated alias of step `args:`;
//!      removed in CLI 10.0.0) goes to [`LocalPlaybook::step_input`] and, when
//!      the step has no `args`, is handed to the tool like step `args`;
//!    - a step without `tool:` is treated as `kind: noop` (deprecated);
//!    - a workflow without a step named `start` gets a synthetic noop `start`
//!      that routes to the entry step, only so the core validator accepts the
//!      document. It is removed again after the parse and never runs; the
//!      entry step is still chosen by `--target` > `start` >
//!      `executor.spec.entry_step` > `workflow[0]` (deprecated);
//!    - local-only tool kinds (`provider`, `auth`, `sink`, `object_store`) are
//!      not deprecated:
//!      they stay CLI-only. The core sees a `noop` placeholder; the full
//!      config is kept in [`LocalPlaybook::tools`].
//!
//!    Step `args:` (canonical) stays in the document and, as on the worker,
//!    becomes the tool's own `args` / input when the tool sets none, for every
//!    kind but `container` ([`bind_step_args`]; a finding where the tool does
//!    not read it). During the window step `input:` also binds `input.<key>`
//!    template variables, which `args` never did.
//!
//!    Step `vars:` is left in the document: the core parses and ignores it
//!    (server semantics) and the local runtime still applies it during the
//!    window.
//! 2. **Local tool configs.** A `tool: {kind: workbook, name: <action>}`
//!    reference is first replaced by the action's tool, as the core does
//!    ([`resolve_workbook_ref`]). Each step's `tool:` (one tool or a pipeline) is
//!    decoded from the raw YAML into the strongly typed local
//!    [`noetl_executor::playbook::Tool`], so error messages stay as precise as
//!    before and kinds the local runtime cannot run are refused, all at once,
//!    before anything runs.
//! 3. **Core parse.** Everything else is parsed and validated by
//!    `noetl_orchestrate_core::parse::parse_playbook_with`, with the `mcp` and
//!    `agent` gates open (the local runtime runs both). Core warnings
//!    (unknown keys, ignored fields) become [`Finding`]s too.
//! 4. **Local runtime limits.** What the local runtime cannot run with server
//!    semantics is refused at load time (`loop.spec.mode: cursor`, tool
//!    `eval:`, tool `spec.policy`, step `spec.policy` such as
//!    `spec.policy.admit`, noetl/cli#113); what it runs differently is a finding
//!    (`parallel` loops run sequentially, step `spec.timeout` / `on_error`,
//!    references to the former local shell / duckdb / http result shapes,
//!    noetl/cli#133).
//!
//! `--strict` / `NOETL_LOCAL_STRICT=1` turns every finding into an error
//! (the runner and `noetl dsl validate` apply it).

mod aliases;
/// Whether a step name is a dotted identifier (`[A-Za-z_][A-Za-z0-9_]*`),
/// the only names the local runtime binds under `steps.<name>`.
pub(crate) use aliases::is_identifier as is_step_identifier;
mod guards;
mod result_shapes;
pub mod validate;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;

use noetl_executor::playbook::{CaseCondition, Executor, RuntimeCapabilities, Tool};
pub use noetl_executor::tools_bridge::RetryConfig;
use noetl_orchestrate_core::parse::{parse_playbook_with, ParseError, ParseOptions, ParseWarning};
use noetl_orchestrate_core::playbook::{LoopMode, NextSpec, Playbook as CorePlaybook, ToolKind, ToolKindGates};
use noetl_tools::tools::object_store;
use serde_yaml::{Mapping, Value};

pub use noetl_orchestrate_core as core;

/// Rule id of a shim finding about a deprecated construct.
pub const RULE_DEPRECATED: &str = "deprecated";
/// Rule id of a finding about something the local runtime runs differently.
pub const RULE_LOCAL_RUNTIME: &str = "local_runtime";
/// Rule id of a finding about a CLI-only construct the server ignores.
pub const RULE_CLI_ONLY: &str = "cli_only";
/// Rule id of a finding about a server-valid construct that does nothing,
/// here and on the server (e.g. a router map with no `arcs`).
pub const RULE_NO_EFFECT: &str = "no_effect";
/// Rule id of a non-fatal `executor:` note (an unknown profile, a version
/// mismatch) reported by `noetl dsl validate --runtime local`. `noetl run`
/// prints these as `Warning:` lines and strict mode does not refuse them.
pub const RULE_EXECUTOR: &str = "executor";

/// When the deprecated constructs go away, for messages: the one spelling,
/// shared with the `case:` warning (owner decision, Dec 4 2026: removed in
/// CLI 10.0.0, after at least two 9.x minor releases of warnings).
pub use crate::local_dialect::CASE_REMOVAL as REMOVAL;

/// Tool kinds the local runtime runs but the server does not accept: the
/// local runtime's kind list ([`RuntimeCapabilities::local`]) minus the core
/// vocabulary ([`ToolKind::ALL`]).
pub fn local_only_kinds() -> Vec<String> {
    let server: HashSet<String> = ToolKind::ALL.iter().map(|k| k.to_string()).collect();
    RuntimeCapabilities::local()
        .tools
        .into_iter()
        .filter(|k| !server.contains(k))
        .collect()
}

/// A non-fatal finding: printed as `warning[dialect]:`, refused in strict mode.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Finding {
    /// [`RULE_DEPRECATED`], [`RULE_LOCAL_RUNTIME`], [`RULE_CLI_ONLY`], or a core
    /// rule (`unknown_key`, `ignored_field`).
    pub rule: &'static str,
    /// The step the finding is on, when it is inside `workflow:`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    /// Dotted path, e.g. `workflow[2].case`.
    pub path: String,
    /// Human-readable explanation.
    pub message: String,
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Core messages already start with `Step '<name>':`; print them with
        // the CLI's lowercase `step '<name>':` so every line reads the same.
        if let Some(rest) = self.message.strip_prefix("Step '") {
            return write!(f, "step '{rest}");
        }
        match &self.step {
            Some(step) => write!(f, "step '{}': {}", step, self.message),
            None => write!(f, "{}", self.message),
        }
    }
}

impl From<ParseWarning> for Finding {
    fn from(w: ParseWarning) -> Self {
        Finding {
            rule: w.rule,
            step: w.step,
            path: w.path,
            message: w.message,
        }
    }
}

/// Why a playbook cannot be loaded: every error found, plus the findings
/// collected before the first fatal one.
#[derive(Debug, Clone, Default)]
pub struct Rejection {
    pub errors: Vec<String>,
    pub warnings: Vec<Finding>,
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.errors.as_slice() {
            [one] => write!(f, "{one}"),
            many => {
                write!(f, "{} problems:", many.len())?;
                for e in many {
                    write!(f, "\n  {e}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for Rejection {}

/// One task of a local tool pipeline (`tool: [...]`).
#[derive(Debug)]
pub struct PipelineTask {
    /// The task label: `name:` in the flat shape, the map key in the nested one.
    pub label: String,
    pub tool: Tool,
    /// The task's `input:` (or `args:`) map. Like the worker's
    /// `task_sequence`, it is rendered and its keys bound before the task's
    /// tool is rendered, for that task only.
    pub input: Option<Mapping>,
    /// The task's `set:` block (forward data flow to later tasks).
    pub set: Option<Mapping>,
    /// The task's tool-level `retry:` block (see [`LocalStepTool::Single`]).
    pub retry: Option<RetryConfig>,
    /// A CLI-only kind ([`local_only_kinds`]): the core step holds a `noop`
    /// placeholder with the task's label, and nothing else of it.
    pub local_only: bool,
}

/// A step's tool as the local runtime runs it.
#[derive(Debug)]
pub enum LocalStepTool {
    Single {
        tool: Tool,
        /// The tool's `retry:` block (noetl/tools#127), parsed with
        /// noetl-tools' own `RetryConfig` when the playbook loads. The runner
        /// hands it to noetl-tools as `ToolConfig.retry`, so the tools' retry
        /// engine, the same one the worker uses, applies it. The CLI has no
        /// retry loop of its own.
        retry: Option<RetryConfig>,
    },
    Pipeline(Vec<PipelineTask>),
}

/// A playbook parsed by the shared core, plus what only the local runtime uses.
#[derive(Debug)]
pub struct LocalPlaybook {
    /// The core model: structure, routing, loops, `set`, `vars`. The synthetic
    /// `start` step (see the module docs) is NOT in here.
    pub core: CorePlaybook,
    /// Typed local tool config per step name.
    pub tools: HashMap<String, LocalStepTool>,
    /// Deprecated `case:` blocks per step name.
    pub cases: HashMap<String, Vec<CaseCondition>>,
    /// CLI-only step-level `input:` per step name.
    pub step_input: HashMap<String, Mapping>,
    /// CLI-only top-level `executor:` block.
    pub executor: Option<Executor>,
    /// Per step name, the root `keychain:` aliases its local-only tools
    /// reference (`keychain.<alias>`): names only, never values.  The core
    /// step holds a `noop` placeholder for such a tool, so the runner cannot
    /// find them there.
    pub keychain_refs: HashMap<String, BTreeSet<String>>,
    /// Every finding, in document order (shim first, then core, then runtime).
    pub warnings: Vec<Finding>,
}

impl LocalPlaybook {
    /// The step to start at: `--target` > a step named `start` >
    /// `executor.spec.entry_step` > `workflow[0]`.
    pub fn entry_step(&self, target: Option<&str>) -> Option<String> {
        if let Some(t) = target {
            return Some(t.to_string());
        }
        if self.core.has_start_step() {
            return Some("start".to_string());
        }
        if let Some(entry) = self.entry_step_override() {
            return Some(entry);
        }
        self.core.workflow.first().map(|s| s.step.clone())
    }

    fn entry_step_override(&self) -> Option<String> {
        self.executor
            .as_ref()
            .and_then(|e| e.spec.as_ref())
            .and_then(|s| s.entry_step.clone())
    }

    /// `executor.spec.final_step`, if set.
    pub fn final_step(&self) -> Option<String> {
        self.executor
            .as_ref()
            .and_then(|e| e.spec.as_ref())
            .and_then(|s| s.final_step.clone())
    }
}

/// The playbook JSON Schema `noetl schema` prints: the core crate's schema
/// (`noetl_orchestrate_core::dsl::playbook_schema`), `$id`
/// <https://noetl.ai/schema/v2/playbook.schema.json>, with every gated tool
/// kind open, because the local runtime runs `mcp` and `agent`. The legacy URL
/// <https://noetl.io/schema/playbook.schema.json> serves the same file.
///
/// CLI-only kinds (`provider`, `auth`, `sink`, `object_store`) are not in it: the schema
/// describes the grammar the server and the CLI share.
pub fn playbook_schema() -> serde_json::Value {
    noetl_orchestrate_core::dsl::playbook_schema(ToolKindGates::ALL_ON)
}

/// Parse options for local runs: the core grammar with the `mcp` and `agent`
/// gates open, because the local runtime runs both kinds.
pub fn local_parse_options() -> ParseOptions {
    ParseOptions::default().with_gates(ToolKindGates::ALL_ON)
}

fn step_label(step: &Value, idx: usize) -> String {
    step.get("step")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("workflow[{idx}]"))
}

fn step_name(step: &Value) -> Option<String> {
    step.get("step").and_then(Value::as_str).map(str::to_string)
}

fn key(s: &str) -> Value {
    Value::String(s.to_string())
}

fn noop_tool() -> Value {
    let mut m = Mapping::new();
    m.insert(key("kind"), key("noop"));
    Value::Mapping(m)
}

/// A short description of a YAML value for error messages.
pub(crate) fn describe_yaml(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => format!("the boolean {b}"),
        Value::Number(n) => format!("the number {n}"),
        Value::String(s) => format!("the string {s:?}"),
        Value::Sequence(_) => "a list".to_string(),
        Value::Mapping(_) => "a map".to_string(),
        Value::Tagged(t) => format!("a value tagged {}", t.tag),
    }
}

/// The error a `case:` block raises when it is read straight from the playbook
/// text, which carries serde_yaml's line and column, if it is at the same
/// document path (`workflow[i].case[j]...`) as the error from the value.
/// Every other step key is ignored here, so an error elsewhere cannot mask it.
fn located_case_error(content: &str, expected_path: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct CaseOnlyStep {
        #[serde(default)]
        #[allow(dead_code)]
        case: Option<Vec<CaseCondition>>,
    }
    #[derive(serde::Deserialize)]
    struct CaseOnlyDoc {
        #[serde(default)]
        #[allow(dead_code)]
        workflow: Vec<CaseOnlyStep>,
    }
    let err = serde_path_to_error::deserialize::<_, CaseOnlyDoc>(serde_yaml::Deserializer::from_str(content)).err()?;
    (err.path().to_string() == expected_path).then(|| err.into_inner().to_string())
}

/// Rewrite the custom-tagged scalar keys of one map (`!custom step: x`) to
/// their plain string names, mirroring the core's `outer_key` rule
/// (`Value::as_str`, which strips tags): outside `next`, the core's derived
/// decoders read a custom-tagged key as the canonical field. The shim's own
/// lookups compare keys exactly, so without this `!custom step` was a step
/// the core parsed but the local tool table did not know (review r6 #1).
/// Key order is kept. A key whose plain name is already present is left as
/// is, so a duplicate field still reaches the core, which rejects it.
/// A tagged container map (`!custom {..}`) is looked into, as `as_mapping`
/// does in the core. Returns whether anything changed.
pub(crate) fn normalize_outer_keys(v: &mut Value) -> bool {
    let map = match v {
        Value::Mapping(m) => m,
        Value::Tagged(t) => match &mut t.value {
            Value::Mapping(m) => m,
            _ => return false,
        },
        _ => return false,
    };
    let plain: HashSet<String> = map
        .keys()
        .filter_map(|k| match k {
            Value::String(s) => Some(s.clone()),
            _ => None,
        })
        .collect();
    let rekey = |k: &Value| match k {
        Value::Tagged(t) => matches!(&t.value, Value::String(s) if !plain.contains(s)),
        _ => false,
    };
    if !map.keys().any(rekey) {
        return false;
    }
    let old = std::mem::take(map);
    for (k, val) in old {
        let k = match k {
            Value::Tagged(t) => {
                let serde_yaml::value::TaggedValue { tag, value } = *t;
                match value {
                    // A second tagged key with the same name stays tagged:
                    // the core reads both as the field and rejects the
                    // duplicate.
                    Value::String(s) if !plain.contains(&s) && !map.contains_key(s.as_str()) => Value::String(s),
                    value => Value::Tagged(Box::new(serde_yaml::value::TaggedValue { tag, value })),
                }
            }
            k => k,
        };
        map.insert(k, val);
    }
    true
}

/// Whether a custom tag appears anywhere in `v` (a key or a value, at any
/// depth).
///
/// A step's `tool:` goes through the core's untagged `ToolDefinition`, which
/// refuses every tagged node in it ("untagged and internally tagged enums do
/// not support enum input"), unlike the derived decoders of steps, specs and
/// workbook actions, which read a tagged scalar key as the field (review r7
/// #2). So the shim does not decode such a tool with its own (exact-key)
/// lookups, which could read `!custom kind: playbook` as something else: it
/// leaves the step to the core parse, which refuses it with its own error.
fn contains_tag(v: &Value) -> bool {
    match v {
        Value::Tagged(_) => true,
        Value::Sequence(s) => s.iter().any(contains_tag),
        Value::Mapping(m) => m.iter().any(|(k, v)| contains_tag(k) || contains_tag(v)),
        _ => false,
    }
}

/// `v` with every custom tag dropped (keys and values, at any depth). A key
/// that becomes equal to an earlier one is dropped (the first wins).
fn untag_deep(v: &Value) -> Value {
    match v {
        Value::Tagged(t) => untag_deep(&t.value),
        Value::Sequence(s) => Value::Sequence(s.iter().map(untag_deep).collect()),
        Value::Mapping(m) => {
            let mut out = Mapping::new();
            for (k, v) in m {
                let k = untag_deep(k);
                if !out.contains_key(&k) {
                    out.insert(k, untag_deep(v));
                }
            }
            Value::Mapping(out)
        }
        other => other.clone(),
    }
}

/// [`normalize_outer_keys`] on every map outside `next` the shim reads with
/// exact lookups: the root, `executor` (and its `spec`/`requires`), each
/// workflow step and its `spec`. Step tools are not normalized: the core
/// refuses any tag in them (see [`contains_tag`]).
fn normalize_doc_keys(doc: &mut Value) -> bool {
    let mut changed = normalize_outer_keys(doc);
    let Some(root) = doc.as_mapping_mut() else {
        return changed;
    };
    if let Some(ex) = root.get_mut("executor") {
        changed |= normalize_outer_keys(ex);
        if let Some(m) = ex.as_mapping_mut() {
            for k in ["spec", "requires"] {
                if let Some(v) = m.get_mut(k) {
                    changed |= normalize_outer_keys(v);
                }
            }
        }
    }
    if let Some(Value::Sequence(steps)) = root.get_mut("workflow") {
        for step in steps {
            changed |= normalize_outer_keys(step);
            if let Some(spec) = step.as_mapping_mut().and_then(|m| m.get_mut("spec")) {
                changed |= normalize_outer_keys(spec);
            }
        }
    }
    changed
}

/// The top-level `workbook:` actions by name, as the core indexes them for
/// `tool: {kind: workbook}` references (a later duplicate name wins, as in
/// the core's map). Entries without a string `name` and a `tool` map are left
/// out; the core parse reports them.
///
/// Custom tags are dropped (review r7 #2): the core's derived `WorkbookTask`
/// / `ToolSpec` decoders read a tagged key as the field (`!custom kind:
/// shell`), and the resolved tool lands in a step's `tool:`, where the core
/// refuses any tag. Where the core refuses a tag in an action, it still does:
/// the `workbook:` list itself stays in the document it parses.
fn workbook_index(doc: &Value) -> HashMap<String, Value> {
    let mut index = HashMap::new();
    if let Some(Value::Sequence(tasks)) = doc.get("workbook") {
        for task in tasks.iter().map(untag_deep) {
            if let (Some(name), Some(tool @ Value::Mapping(_))) =
                (task.get("name").and_then(Value::as_str), task.get("tool"))
            {
                index.insert(name.to_string(), tool.clone());
            }
        }
    }
    index
}

/// The core's `resolve_workbook_references` on the raw document: a step tool
/// `{kind: workbook, name: <action>, args|input: {...}}` becomes the action's
/// tool, with the reference's `args` merged over the action's own (the
/// reference wins key by key; when either side is not a map, the reference's
/// value replaces the action's). A missing `name` or an unknown action is the
/// core's own error. Pipeline items are not resolved (the core does not
/// either). Returns whether the tool was replaced.
fn resolve_workbook_ref(
    label: &str,
    path: &str,
    tool_val: &mut Value,
    index: &HashMap<String, Value>,
    warnings: &mut Vec<Finding>,
) -> Result<bool, String> {
    let Value::Mapping(reference) = tool_val else {
        return Ok(false);
    };
    if reference.get("kind").and_then(Value::as_str) != Some("workbook") {
        return Ok(false);
    }
    let Some(action) = reference.get("name").and_then(Value::as_str) else {
        return Err(ParseError::Validation(format!(
            "Step '{label}': tool.kind=workbook requires a 'name' field referencing a workbook action"
        ))
        .to_string());
    };
    let Some(resolved) = index.get(action) else {
        let mut available: Vec<&str> = index.keys().map(String::as_str).collect();
        available.sort_unstable();
        return Err(ParseError::Validation(format!(
            "Step '{label}': workbook action '{action}' not found in playbook.workbook[] (available: [{}])",
            available.join(", ")
        ))
        .to_string());
    };
    // `input` is the core's alias of the tool's `args` field.
    let args_key = |m: &Mapping| {
        ["args", "input"]
            .into_iter()
            .find(|k| m.get(*k).is_some_and(|v| !v.is_null()))
    };
    if ["args", "input"].iter().all(|k| reference.contains_key(*k)) {
        return Err(format!(
            "step '{label}': {path}.tool sets both `args` and `input`, which are one field (`input` is an alias \
             of `args`)"
        ));
    }
    for k in reference.keys() {
        let name = k.as_str().map_or_else(|| describe_yaml(k), str::to_string);
        if ["kind", "name", "args", "input"].contains(&name.as_str()) {
            continue;
        }
        warnings.push(Finding {
            rule: RULE_NO_EFFECT,
            step: Some(label.to_string()),
            path: format!("{path}.tool.{name}"),
            message: format!(
                "'{path}.tool.{name}' is dropped: a `kind: workbook` reference is replaced by the action's tool \
                 (only its `args` / `input` is merged in), here and on the server. Set it on the workbook action's \
                 tool"
            ),
        });
    }
    let mut out = resolved.as_mapping().cloned().unwrap_or_default();
    if let Some(over_key) = args_key(reference) {
        let over = reference[over_key].clone();
        let base_key = args_key(&out);
        let merged = match (base_key.map(|k| &out[k]), &over) {
            (Some(Value::Mapping(base)), Value::Mapping(o)) => {
                let mut m = base.clone();
                for (k, v) in o {
                    m.insert(k.clone(), v.clone());
                }
                Value::Mapping(m)
            }
            _ => over,
        };
        // Into the field the action already has (even a `null` one, so the
        // core never sees both spellings), else the reference's spelling.
        let target = base_key
            .or_else(|| ["args", "input"].into_iter().find(|k| out.contains_key(*k)))
            .unwrap_or(over_key);
        out.insert(key(target), merged);
    }
    *tool_val = Value::Mapping(out);
    Ok(true)
}

/// The key exists (any value, including `null`).
fn has_key(v: &Value, k: &str) -> bool {
    v.as_mapping().is_some_and(|m| m.contains_key(k))
}

/// Load a playbook for the local runtime. See the module docs for the steps.
pub fn load_local(content: &str) -> Result<LocalPlaybook, Rejection> {
    let mut rejection = Rejection::default();
    let raw: Value = serde_yaml::from_str(content).map_err(|e| Rejection {
        errors: vec![format!("Parse error: {e}")],
        warnings: Vec::new(),
    })?;

    let mut doc = raw.clone();
    let mut changed = normalize_doc_keys(&mut doc);
    let mut warnings: Vec<Finding> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut cases = HashMap::new();
    let mut step_input = HashMap::new();
    let mut keychain_refs: HashMap<String, BTreeSet<String>> = HashMap::new();
    let mut tools: HashMap<String, LocalStepTool> = HashMap::new();
    let mut unsupported: Vec<(String, String)> = Vec::new();
    let local_only = local_only_kinds();

    // ---- executor: (CLI-only) -------------------------------------------
    let mut executor: Option<Executor> = None;
    if let Some(root) = doc.as_mapping_mut() {
        if let Some(ex) = root.remove("executor") {
            changed = true;
            unknown_executor_keys(&ex, &mut warnings);
            if !ex.is_null() {
                match serde_yaml::from_value::<Executor>(ex) {
                    Ok(e) => executor = Some(e),
                    Err(e) => errors.push(format!("executor: {e}")),
                }
            }
        }
    }

    // ---- workbook actions (for `tool: {kind: workbook}`) -------------------
    let workbook_index = workbook_index(&doc);
    // Steps whose `tool:` holds a custom tag, left to the core (see
    // `contains_tag`): step name -> path.
    let mut tagged_tools: HashMap<String, String> = HashMap::new();

    // ---- workflow steps --------------------------------------------------
    let mut step_names: Vec<String> = Vec::new();
    if let Some(Value::Sequence(steps)) = doc.get_mut("workflow") {
        for (i, step) in steps.iter_mut().enumerate() {
            let label = step_label(step, i);
            let name = step_name(step);
            if let Some(n) = &name {
                step_names.push(n.clone());
            }
            let path = format!("workflow[{i}]");
            let Some(map) = step.as_mapping_mut() else { continue };

            // case: (deprecated; detected by key presence)
            if let Some(case_val) = map.remove("case") {
                changed = true;
                warnings.push(Finding {
                    rule: RULE_DEPRECATED,
                    step: Some(label.clone()),
                    path: format!("{path}.case"),
                    message: crate::local_dialect::DialectWarning {
                        step: label.clone(),
                        issue: crate::local_dialect::DialectIssue::Case,
                    }
                    .message(),
                });
                if !case_val.is_null() {
                    // Unknown keys inside `case:` (owner decision: warnings
                    // until 10.0.0, errors under `--strict`): the parser
                    // ignores them, so report each with its path.
                    let unknown_case_keys = match &case_val {
                        Value::Sequence(entries) => crate::local_dialect::unknown_case_key_paths(entries),
                        _ => Vec::new(),
                    };
                    match serde_path_to_error::deserialize::<_, Vec<CaseCondition>>(case_val) {
                        Ok(c) => {
                            cases.insert(label.clone(), c);
                            for at in unknown_case_keys {
                                warnings.push(Finding {
                                    rule: noetl_orchestrate_core::parse::RULE_UNKNOWN_KEY,
                                    step: Some(label.clone()),
                                    path: format!("{path}.{at}"),
                                    message: crate::local_dialect::DialectWarning {
                                        step: label.clone(),
                                        issue: crate::local_dialect::DialectIssue::UnknownCaseKey { path: at },
                                    }
                                    .message(),
                                });
                            }
                        }
                        Err(e) => {
                            let at = e.path().to_string();
                            let at = if at == "." { String::new() } else { at };
                            // A `serde_yaml::Value` has no source spans: read
                            // the same error back from the text for serde_yaml's
                            // line and column (noetl/cli#126 review r7).
                            let full = format!("{path}.case{at}");
                            let inner =
                                located_case_error(content, &full).unwrap_or_else(|| e.into_inner().to_string());
                            errors.push(format!("step '{label}': {full}: {inner}"));
                        }
                    }
                }
            }

            // input: (CLI-only, step level): a deprecated alias of step
            // `args` (the tool's input). During the window it still binds
            // `input.<key>` template variables too, so nothing breaks.
            let mut input_alias: Option<Value> = None;
            if let Some(input) = map.remove("input") {
                changed = true;
                match input {
                    Value::Null => {}
                    Value::Mapping(m) => {
                        warnings.push(Finding {
                            rule: RULE_DEPRECATED,
                            step: Some(label.clone()),
                            path: format!("{path}.input"),
                            message: format!(
                                "step-level `input:` is a deprecated alias of step `args:` and the server ignores \
                                 it; rename it to `args:`. Locally it is handed to the tool like step `args` (when \
                                 the step has no `args`), and it still binds `input.<key>` template variables; \
                                 templates should read the values another way (a tool input, or `set`). \
                                 Deprecated: it {REMOVAL}"
                            ),
                        });
                        if !map.contains_key("args") {
                            input_alias = Some(Value::Mapping(m.clone()));
                        }
                        step_input.insert(label.clone(), m);
                    }
                    other => errors.push(format!(
                        "step '{label}': {path}.input must be a map, got {}",
                        describe_yaml(&other)
                    )),
                }
            }

            // tool: missing -> noop (deprecated)
            let tool_missing = matches!(map.get("tool"), None | Some(Value::Null));
            if tool_missing {
                changed = true;
                map.insert(key("tool"), noop_tool());
                warnings.push(Finding {
                    rule: RULE_DEPRECATED,
                    step: Some(label.clone()),
                    path: format!("{path}.tool"),
                    message: format!(
                        "a step without `tool:` runs as `kind: noop` locally, but the server rejects it; add \
                         `tool: {{kind: noop}}`. Deprecated: it {REMOVAL}"
                    ),
                });
            }

            // next: legacy `{when, then}` entries -> router (deprecated).
            let inclusive = map
                .get("spec")
                .and_then(|s| s.get("next_mode"))
                .and_then(Value::as_str)
                .is_some_and(|m| m.eq_ignore_ascii_case("inclusive"));
            match map
                .get("next")
                .and_then(|n| legacy_next_to_router(n, inclusive, &label, &path, &mut warnings))
            {
                Some(Ok(router)) => {
                    changed = true;
                    map.insert(key("next"), router);
                    warnings.push(Finding {
                        rule: RULE_DEPRECATED,
                        step: Some(label.clone()),
                        path: format!("{path}.next"),
                        message: format!(
                            "legacy `next: [{{when, then}}]` entries are rejected by the server; the local runtime \
                             runs them as `next: {{spec: {{mode: {}}}, arcs: [{{step, when}}]}}`, write that \
                             instead. Deprecated: it {REMOVAL}",
                            if inclusive { "inclusive" } else { "exclusive" }
                        ),
                    });
                }
                Some(Err(why)) => errors.push(format!(
                    "step '{label}': `next:` is not a form the playbook grammar accepts: {why}"
                )),
                None => {}
            }

            // next: the core's own `NextSpec` decoder decides whether the
            // shape is valid (server dialect wins, review r6 #2); when it
            // refuses, `explain_next_shape` says what is wrong, because the
            // core only says "did not match any variant".
            if let Some(next) = map.get("next") {
                if let Err(core_err) = serde_yaml::from_value::<Option<NextSpec>>(next.clone()) {
                    let why = explain_next_shape(next).unwrap_or_else(|| core_err.to_string());
                    errors.push(format!(
                        "step '{label}': `next:` is not a form the playbook grammar accepts: {why}"
                    ));
                } else if next.as_mapping().is_some_and(|m| !m.contains_key("arcs")) {
                    warnings.push(Finding {
                        rule: RULE_NO_EFFECT,
                        step: Some(label.clone()),
                        path: format!("{path}.next"),
                        message: "`next` is a router map with no `arcs`, so the step routes nowhere (the server \
                                  reads it the same way). For one target write `next: <step>` or \
                                  `next: [{step: <step>}]`"
                            .to_string(),
                    });
                }
            }

            // tool `kind: workbook`: replaced by the referenced action's tool
            // first, as the core does before it validates (review r7 #1), so
            // everything below sees the tool that runs.
            let tool_val = map.get_mut("tool").expect("tool was inserted above");
            if contains_tag(tool_val) {
                // The core parse refuses it with its own error (review r7
                // #2); should it ever accept it, the step has no local tool
                // and is refused below, never run as something else.
                tagged_tools.insert(label.clone(), format!("{path}.tool"));
                continue;
            }
            match resolve_workbook_ref(&label, &path, tool_val, &workbook_index, &mut warnings) {
                Ok(true) => changed = true,
                Ok(false) => {}
                Err(e) => {
                    errors.push(e);
                    continue;
                }
            }

            // step args (or the deprecated step `input` alias): the tool's
            // `args`, with the worker's semantics
            let step_args = map.get("args").cloned();
            let tool_val = map.get_mut("tool").expect("tool was inserted above");
            let bound = match (&step_args, &input_alias) {
                (Some(args @ Value::Mapping(_)), _) => Some(("args", args)),
                (None, Some(input)) => Some(("input", input)),
                _ => None,
            };
            if let Some((field, args)) = bound {
                if let Some(finding) = bind_step_args(&label, &path, field, args, tool_val, &mut changed) {
                    warnings.push(finding);
                }
            }

            // `keychain.<alias>` references of local-only tools, read before
            // the decode replaces them.
            let refs = local_only_keychain_refs(tool_val, &local_only);
            if !refs.is_empty() {
                keychain_refs.insert(label.clone(), refs);
            }

            // tool decode (single or pipeline), local-only kinds -> noop placeholder
            match decode_step_tool(&label, &path, tool_val, &local_only, &mut changed, &mut warnings) {
                Ok((t, mut bad)) => {
                    unsupported.append(&mut bad);
                    tools.insert(label.clone(), t);
                }
                Err(mut es) => errors.append(&mut es),
            }
        }
    }

    // ---- executor step references ------------------------------------------
    // `entry_step` and `final_step` must name steps of this workflow, checked
    // before any step runs, so `run` refuses up front (not after the graph
    // ran) and `dsl validate --runtime local` reports the same error (review
    // r6 #3). `entry_step` is only effective without a `start` step (with
    // one, it is ignored with a finding below), so only then is it checked.
    let has_start = step_names.iter().any(|n| n == "start");
    if let Some(spec) = executor.as_ref().and_then(|e| e.spec.as_ref()) {
        let entry = spec.entry_step.as_ref().filter(|_| !has_start);
        for (field, value) in [("entry_step", entry), ("final_step", spec.final_step.as_ref())] {
            if let Some(name) = value {
                if !step_names.iter().any(|n| n == name) {
                    errors.push(format!(
                        "executor.spec.{field} '{name}' is not a step of this workflow (steps: {})",
                        step_names.join(", ")
                    ));
                }
            }
        }
    }

    // ---- start step --------------------------------------------------------
    let mut synthetic_start = false;
    if !has_start && !step_names.is_empty() {
        let entry = executor
            .as_ref()
            .and_then(|e| e.spec.as_ref())
            .and_then(|s| s.entry_step.clone())
            // Same resolution as `LocalPlaybook::entry_step`; an override
            // that names no step is refused above.
            .unwrap_or_else(|| step_names[0].clone());
        warnings.push(Finding {
            rule: RULE_DEPRECATED,
            step: None,
            path: "workflow".to_string(),
            message: format!(
                "the workflow has no step named `start`; the server rejects it. The local runtime starts at \
                 '{entry}' (--target > `start` > executor.spec.entry_step > workflow[0]). Rename the entry step \
                 to `start`. Deprecated: it {REMOVAL}"
            ),
        });
        if let Some(Value::Sequence(steps)) = doc.get_mut("workflow") {
            let mut s = Mapping::new();
            s.insert(key("step"), key("start"));
            s.insert(key("tool"), noop_tool());
            s.insert(key("next"), key(&entry));
            steps.push(Value::Mapping(s));
            synthetic_start = true;
            changed = true;
        }
    } else if has_start {
        if let Some(entry) = executor
            .as_ref()
            .and_then(|e| e.spec.as_ref())
            .and_then(|s| s.entry_step.as_deref())
        {
            if entry != "start" {
                warnings.push(Finding {
                    rule: RULE_LOCAL_RUNTIME,
                    step: None,
                    path: "executor.spec.entry_step".to_string(),
                    message: format!(
                        "executor.spec.entry_step '{entry}' is ignored: the workflow has a `start` step, and `start` \
                         is the entry (use --target to start elsewhere)"
                    ),
                });
            }
        }
    }

    if !unsupported.is_empty() {
        let lines: Vec<String> = unsupported
            .iter()
            .map(|(step, kind)| format!("  step `{step}`: kind `{kind}`"))
            .collect();
        errors.push(format!(
            "uses tool kinds the local runtime cannot run:\n{}\n  Local tool kinds: {}.\n  Run it on a cluster \
             instead (noetl run <file> --runtime distributed)",
            lines.join("\n"),
            RuntimeCapabilities::local().tools.join(", ")
        ));
    }

    if !errors.is_empty() {
        rejection.errors = errors;
        rejection.warnings = warnings;
        return Err(rejection);
    }

    // ---- core parse --------------------------------------------------------
    let text: std::borrow::Cow<str> = if changed {
        // serde_yaml cannot emit a custom-tagged map key (`auth: {!custom
        // type: bearer}` in a workbook action, which the core reads as
        // `type`). Then the document goes to the core without tags, and the
        // tags are checked against the core on the original text: a refusal
        // caused by a tag (serde's "enum" errors) is the core's verdict.
        let emitted: Result<Result<String, String>, serde_yaml::Error> = match serde_yaml::to_string(&doc) {
            Ok(t) => Ok(Ok(t)),
            Err(e) if !contains_tag(&doc) => Err(e),
            Err(_) => match parse_playbook_with(content, &local_parse_options()) {
                Err(core_err @ ParseError::Parse(_)) if core_err.to_string().contains("enum") => {
                    Ok(Err(core_err.to_string()))
                }
                _ => serde_yaml::to_string(&untag_deep(&doc)).map(Ok),
            },
        };
        let emitted = match emitted {
            Ok(Ok(t)) => Ok(t),
            Ok(Err(core_msg)) => {
                rejection.errors = vec![core_msg];
                rejection.warnings = warnings;
                return Err(rejection);
            }
            Err(e) => Err(e),
        };
        match emitted {
            Ok(t) => t.into(),
            Err(e) => {
                rejection.errors = vec![format!("internal: cannot re-serialize the playbook: {e}")];
                rejection.warnings = warnings;
                return Err(rejection);
            }
        }
    } else {
        content.into()
    };
    let parsed = match parse_playbook_with(&text, &local_parse_options()) {
        Ok(p) => p,
        Err(e) => {
            let mut msg = e.to_string();
            if changed && matches!(e, ParseError::Parse(_)) && msg.contains(" line ") {
                msg.push_str(" (line numbers refer to the document after the local transition shim)");
            }
            rejection.errors = vec![msg];
            rejection.warnings = warnings;
            return Err(rejection);
        }
    };
    let mut core = parsed.playbook;
    // Step `spec.policy` (noetl/cli#113): refused below; the core's own
    // `unknown_key` finding for the same path would only repeat it.
    let policy_refusals = step_policy_refusals(&doc);
    for w in parsed.warnings {
        if w.rule == noetl_orchestrate_core::parse::RULE_UNKNOWN_KEY
            && policy_refusals.iter().any(|(path, _)| *path == w.path)
        {
            continue;
        }
        // Step `vars`: same finding, but the local runtime still applies it.
        if w.rule == noetl_orchestrate_core::parse::RULE_IGNORED_FIELD && w.path.ends_with(".vars") {
            let label = w.step.clone().unwrap_or_default();
            warnings.push(Finding {
                rule: RULE_DEPRECATED,
                step: w.step.clone(),
                path: w.path.clone(),
                // The message carries the 10.0.0 timeline itself
                // (`local_dialect::VARS_TIMELINE`, review r8).
                message: crate::local_dialect::DialectWarning {
                    step: label,
                    issue: crate::local_dialect::DialectIssue::Vars,
                }
                .message(),
            });
            continue;
        }
        // Step `spec.timeout` / `spec.on_error`: the local-runtime finding
        // below covers them, once (review r5 #5).
        if w.rule == noetl_orchestrate_core::parse::RULE_IGNORED_FIELD && is_step_spec_unread_path(&w.path) {
            continue;
        }
        warnings.push(w.into());
    }
    if synthetic_start {
        core.workflow.retain(|s| s.step != "start");
    }

    // ---- local runtime limits ------------------------------------------------
    let mut errors = Vec::new();
    // Every step the core parsed has a tool (a missing one became `noop`
    // above), so a step without a local tool entry means the shim and the
    // core disagree on the step's name. Refuse it instead of running the step
    // as a silent no-op (review r6 #1).
    for step in &core.workflow {
        if let Some(at) = tagged_tools.get(&step.step) {
            errors.push(format!(
                "step '{}': {at}: a custom tag (`!tag`) inside a step tool is refused by the playbook grammar (the \
                 server's parser: `untagged and internally tagged enums do not support enum input`); remove the tag",
                step.step
            ));
        } else if !tools.contains_key(&step.step) {
            errors.push(format!(
                "internal: step '{}' was parsed by the playbook grammar but the local runtime has no tool for \
                 it; refusing to run it as a no-op",
                step.step
            ));
        }
    }
    for (i, step) in core.workflow.iter().enumerate() {
        let path = format!("workflow[{i}]");
        if let Some(lp) = &step.r#loop {
            match lp.mode() {
                LoopMode::Cursor => errors.push(format!(
                    "step '{}': {path}.loop: `mode: cursor` needs the distributed runtime (it claims work rows from \
                     a database); the local runtime cannot run it",
                    step.step
                )),
                LoopMode::Parallel => warnings.push(Finding {
                    rule: RULE_LOCAL_RUNTIME,
                    step: Some(step.step.clone()),
                    path: format!("{path}.loop.spec.mode"),
                    message: "`mode: parallel` runs sequentially locally, one item after another, in order".to_string(),
                }),
                LoopMode::Sequential => {}
            }
        }
        if let Some(spec) = &step.spec {
            for (field, set) in [
                ("timeout", spec.timeout.is_some()),
                ("on_error", spec.on_error.is_some()),
            ] {
                if set {
                    warnings.push(Finding {
                        rule: RULE_LOCAL_RUNTIME,
                        step: Some(step.step.clone()),
                        path: format!("{path}.spec.{field}"),
                        message: format!(
                            "step `spec.{field}` is not applied by the local runtime (nor by the server: no \
                             runtime reads it)"
                        ),
                    });
                }
            }
        }
    }
    errors.extend(policy_refusals.into_iter().map(|(_, e)| e));
    if let Some(Value::Sequence(steps)) = doc.get("workflow") {
        let names: HashSet<String> = core.workflow.iter().map(|s| s.step.clone()).collect();
        // `steps.<name>` and `<step>.data` are bound in dotted form only, and
        // the envelope's server-only fields not at all (noetl/cli#131).
        warnings.extend(aliases::alias_findings(steps, &names));
        // A step named `<other>.data` collides with a result alias.
        warnings.extend(aliases::colliding_name_findings(steps, &names));
        // References to the former local shell / duckdb / http result shapes
        // (noetl/cli#133).
        warnings.extend(result_shapes::result_shape_findings(doc.get("workload"), steps, &names));
        // Guards mixing `{{ }}` with text are truthy text on the server (r10 #2).
        warnings.extend(guards::mixed_guard_findings(steps));
        // Guards naming what the server binds and the local runtime does not
        // (owner decision P12c; what is left after noetl/cli#132).
        warnings.extend(guards::unbound_guard_findings(
            doc.get("workload"),
            steps,
            core.metadata.path.is_some(),
        ));
    }

    // Root `keychain:` is resolved locally (`noetl_executor::keychain`); an
    // entry the local runtime cannot resolve is a finding (`--strict` refuses
    // it before any step), so it never fails only once a step references it.
    for (i, spec) in keychain_specs(&core).iter().enumerate() {
        // A credential stored under the entry's name wins at run time (the
        // server's stored-credential lookup comes first), so it is no finding.
        if noetl_executor::local_credentials::is_set(&spec.name) {
            continue;
        }
        if let Some(reason) = noetl_executor::keychain::unsupported_reason(spec) {
            warnings.push(Finding {
                rule: RULE_LOCAL_RUNTIME,
                step: None,
                path: format!("keychain[{i}]"),
                message: format!("`keychain:` entry `{}`: {reason}", spec.name),
            });
        }
    }

    if !errors.is_empty() {
        rejection.errors = errors;
        rejection.warnings = warnings;
        return Err(rejection);
    }

    Ok(LocalPlaybook {
        core,
        tools,
        cases,
        step_input,
        executor,
        keychain_refs,
        warnings,
    })
}

/// The `keychain.<alias>` names the templates of a step's local-only tools
/// reference: the tool itself, or each such pipeline task.  Reads the YAML as
/// written, never a `Debug` print (redacted), so each string is one template and
/// only the aliases its render evaluates count: a `{% raw %}` block, a comment or
/// a string literal naming one is data.
///
/// The map keys of a local-only tool are data, never rendered, so they are no
/// references: `object_store` renders its fields with `render_text_tree_typed`
/// and `provider` with `render_yaml_value`, both values only; `auth` and `sink`
/// render single strings.  A single `object_store` tool drops its framework
/// keys unrendered ([`OBJECT_STORE_UNRENDERED_KEYS`]), so they reference nothing.
///
/// A pipeline task of any kind has keys of its own, which the runner reads:
/// the values of its input map ([`pipeline_task_input`]) and of `set` are
/// rendered, the keys inside them included.  An `args` that loses to `input`,
/// `name` (a label) and `retry` (typed at load) are never rendered.
fn local_only_keychain_refs(tool_val: &Value, local_only: &[String]) -> BTreeSet<String> {
    fn scan(value: &Value, keys: bool, out: &mut BTreeSet<String>) {
        match value {
            Value::String(s) => out.extend(noetl_executor::keychain::evaluated_aliases(s)),
            Value::Sequence(items) => items.iter().for_each(|v| scan(v, keys, out)),
            Value::Mapping(map) => map.iter().for_each(|(k, v)| {
                if keys {
                    scan(k, keys, out);
                }
                scan(v, keys, out);
            }),
            Value::Tagged(t) => scan(&t.value, keys, out),
            _ => {}
        }
    }
    let mut out = BTreeSet::new();
    let mut scan_tool = |spec: &Value, pipeline_task: bool| {
        let kind = kind_of(spec);
        let Some(map) = spec.as_mapping().filter(|_| local_only.contains(&kind)) else {
            return;
        };
        if pipeline_task {
            let set = spec.get("set").and_then(Value::as_mapping);
            for (key, value) in pipeline_task_input(spec).into_iter().chain(set).flatten() {
                // The runner binds string keys only.
                if key.as_str().is_some() {
                    scan(value, true, &mut out);
                }
            }
        }
        let object_store = kind == OBJECT_STORE_KIND;
        for (key, value) in map {
            match key.as_str() {
                Some("name" | "args" | "set" | "retry") if pipeline_task => {}
                // `input` is also a field of the `provider` tool, which
                // renders it whatever its shape.
                Some("input") if pipeline_task && kind != "provider" => {}
                Some(key) if object_store && OBJECT_STORE_UNRENDERED_KEYS.contains(&key) => {}
                _ => scan(value, false, &mut out),
            }
        }
    };
    match tool_val {
        Value::Sequence(items) => {
            for item in items {
                if pipeline_item_is_flat(item) {
                    scan_tool(item, true);
                } else if let Some(map) = item.as_mapping() {
                    map.values().for_each(|spec| scan_tool(spec, true));
                }
            }
        }
        single => scan_tool(single, false),
    }
    out
}

/// The input map of a pipeline task, whose values the runner renders: `input`,
/// else `args`, as the worker's `task_sequence` reads them.  A present `input`
/// hides `args` even when it is null or no map; the task then has no input.
fn pipeline_task_input(spec: &Value) -> Option<&Mapping> {
    match spec.get("input").or_else(|| spec.get("args")) {
        Some(Value::Mapping(m)) => Some(m),
        _ => None,
    }
}

/// `v` without its custom tags (`!tag {..}` -> `{..}`), at the top only.
fn untagged(v: &Value) -> &Value {
    match v {
        Value::Tagged(t) => untagged(&t.value),
        v => v,
    }
}

/// Step-level `spec.policy` (noetl/cli#113), one `(path, error)` per workflow
/// step that sets it to anything but `null`.
///
/// The playbook grammar's step spec has only `next_mode`, `timeout` and
/// `on_error`: the core drops `spec.policy` (an `unknown_key` finding) and
/// nothing evaluates it, here or on the server (noetl/docs `step_spec.md`:
/// "step.spec.policy.admit is not implemented; use step.when"). Running the
/// step would ignore the gate, so the local runtime refuses the playbook
/// (fail closed) before any step runs. Tool-level `spec.policy` is
/// [`refuse_flow_control`]'s; `executor.spec.policy` is a finding.
///
/// Read from the document the core parsed (step and spec keys normalized by
/// [`normalize_doc_keys`]); a tagged step, spec or policy map is looked into,
/// as the core does.
fn step_policy_refusals(doc: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Some(Value::Sequence(steps)) = doc.get("workflow").map(untagged) else {
        return out;
    };
    for (i, step) in steps.iter().enumerate() {
        let Some(policy) = untagged(step)
            .as_mapping()
            .and_then(|m| m.get("spec"))
            .and_then(|spec| untagged(spec).as_mapping())
            .and_then(|spec| spec.get("policy"))
        else {
            continue;
        };
        let policy = untagged(policy);
        if policy.is_null() {
            continue;
        }
        let label = step_label(untagged(step), i);
        let path = format!("workflow[{i}].spec.policy");
        let admit = policy
            .as_mapping()
            .is_some_and(|m| m.keys().any(|k| untagged(k).as_str() == Some("admit")));
        let message = if admit {
            format!(
                "step '{label}': {path}: step admission policy (`spec.policy.admit`) is not implemented by the local \
                 runtime (nor by the server), so the step would run ungated; refusing to run it. Use step-level \
                 `when:` for a guard, or remove `spec.policy`"
            )
        } else {
            format!(
                "step '{label}': {path}: a step-level `spec.policy` is not implemented by the local runtime (nor by \
                 the server: a step `spec` has only `next_mode`, `timeout` and `on_error`), so the local runtime \
                 cannot apply it and the step would run unchecked; refusing to run it. Use step-level `when:` for a \
                 guard, or remove `spec.policy`"
            )
        };
        out.push((path, message));
    }
    out
}

/// `workflow[<i>].spec.timeout` / `workflow[<i>].spec.on_error`.
fn is_step_spec_unread_path(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("workflow[") else {
        return false;
    };
    let Some((idx, field)) = rest.split_once("].spec.") else {
        return false;
    };
    idx.chars().all(|c| c.is_ascii_digit()) && matches!(field, "timeout" | "on_error")
}

/// Decode a step's `tool:` into the local typed config.
///
/// A `(step, kind)` pair.
type StepKind = (String, String);

/// Returns the tool and the `(step, kind)` pairs whose kind the local runtime
/// cannot run. Local-only kinds are replaced in `tool_val` with a `noop`
/// placeholder so the core parse accepts the document (it keeps the config in
/// the returned [`LocalStepTool`]).
fn decode_step_tool(
    label: &str,
    path: &str,
    tool_val: &mut Value,
    local_only: &[String],
    changed: &mut bool,
    warnings: &mut Vec<Finding>,
) -> Result<(LocalStepTool, Vec<StepKind>), Vec<String>> {
    let mut errors = Vec::new();
    let mut unsupported = Vec::new();
    match tool_val {
        Value::Mapping(_) => {
            refuse_flow_control(label, &format!("{path}.tool"), tool_val, &mut errors);
            let kind = kind_of(tool_val);
            if local_only.contains(&kind) {
                unknown_local_tool_keys(label, &format!("{path}.tool"), tool_val, &kind, &[], warnings);
            } else {
                discarded_shared_tool_keys(label, &format!("{path}.tool"), tool_val, &kind, &[], warnings);
            }
            unknown_nested_tool_keys(label, &format!("{path}.tool"), tool_val, &kind, warnings);
            duckdb_database_finding(label, &format!("{path}.tool"), tool_val, &kind, warnings);
            postgres_ignored_keys_finding(label, &format!("{path}.tool"), tool_val, &kind, warnings);
            let tool = if kind == OBJECT_STORE_KIND {
                decode_object_store(label, &format!("{path}.tool"), tool_val, &[], &mut errors)
            } else {
                decode_tool(label, &format!("{path}.tool"), tool_val, &mut errors)
            };
            let retry = decode_retry(
                label,
                &format!("{path}.tool"),
                tool_val,
                &kind,
                local_only,
                &mut errors,
                warnings,
            );
            if let Some(Tool::Unsupported) = &tool {
                unsupported.push((label.to_string(), kind.clone()));
            }
            if let Some(Tool::Mcp {
                endpoint: None,
                server: Some(server),
                ..
            }) = &tool
            {
                if server.starts_with("mcp/") && !mcp_endpoint_env_set(server) {
                    unsupported.push((label.to_string(), format!("mcp` with catalog server `{server}")));
                }
            }
            if local_only.contains(&kind) {
                *tool_val = noop_tool();
                *changed = true;
            }
            if !errors.is_empty() {
                return Err(errors);
            }
            Ok((
                LocalStepTool::Single {
                    tool: tool.unwrap_or(Tool::Unsupported),
                    retry,
                },
                unsupported,
            ))
        }
        Value::Sequence(items) => {
            let mut tasks = Vec::with_capacity(items.len());
            for (j, item) in items.iter_mut().enumerate() {
                let ipath = format!("{path}.tool[{j}]");
                // Flat shape: `{name: label, kind: ..., ...}`; nested shape:
                // `{label: {kind: ..., ...}}` (a single key).  Which one is
                // the core parser's call, see `pipeline_item_is_flat`.
                let (task_label, spec): (String, &mut Value) = if pipeline_item_is_flat(item) {
                    let l = item.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
                    (l, item)
                } else {
                    match item.as_mapping_mut() {
                        Some(m) if m.len() == 1 => {
                            let (k, v) = m.iter_mut().next().expect("one entry");
                            (k.as_str().unwrap_or_default().to_string(), v)
                        }
                        _ => {
                            errors.push(format!(
                                "step '{label}': {ipath}: a pipeline task is `{{name: <label>, kind: ...}}` or \
                                 `{{<label>: {{kind: ...}}}}`, got {}",
                                describe_yaml(item)
                            ));
                            continue;
                        }
                    }
                };
                // An absent or empty label is accepted, as the core parser
                // and schema accept it (the core serializer sends `""`).
                refuse_flow_control(label, &ipath, spec, &mut errors);
                let set = match spec.get("set") {
                    None | Some(Value::Null) => None,
                    Some(Value::Mapping(m)) => Some(m.clone()),
                    Some(other) => {
                        errors.push(format!(
                            "step '{label}': {ipath}.set must be a map, got {}",
                            describe_yaml(other)
                        ));
                        None
                    }
                };
                let input = pipeline_task_input(spec).cloned();
                let kind = kind_of(spec);
                const TASK_KEYS: &[&str] = &["name", "set", "input", "args"];
                if local_only.contains(&kind) {
                    unknown_local_tool_keys(label, &ipath, spec, &kind, TASK_KEYS, warnings);
                } else {
                    discarded_shared_tool_keys(label, &ipath, spec, &kind, TASK_KEYS, warnings);
                }
                unknown_nested_tool_keys(label, &ipath, spec, &kind, warnings);
                duckdb_database_finding(label, &ipath, spec, &kind, warnings);
                postgres_ignored_keys_finding(label, &ipath, spec, &kind, warnings);
                let tool = if kind == OBJECT_STORE_KIND {
                    decode_object_store(label, &ipath, spec, TASK_KEYS, &mut errors)
                } else {
                    decode_tool(label, &ipath, spec, &mut errors)
                };
                let retry = decode_retry(label, &ipath, spec, &kind, local_only, &mut errors, warnings);
                if let Some(Tool::Unsupported) = &tool {
                    let task = if task_label.is_empty() {
                        format!("tool[{j}]")
                    } else {
                        task_label.clone()
                    };
                    unsupported.push((format!("{label}.{task}"), kind.clone()));
                }
                let is_local_only = local_only.contains(&kind);
                if is_local_only {
                    let mut placeholder = Mapping::new();
                    placeholder.insert(key("kind"), key("noop"));
                    if has_key(spec, "name") {
                        placeholder.insert(key("name"), key(&task_label));
                    }
                    *spec = Value::Mapping(placeholder);
                    *changed = true;
                }
                if let Some(tool) = tool {
                    tasks.push(PipelineTask {
                        label: task_label,
                        tool,
                        input,
                        set,
                        retry,
                        local_only: is_local_only,
                    });
                }
            }
            if !errors.is_empty() {
                return Err(errors);
            }
            Ok((LocalStepTool::Pipeline(tasks), unsupported))
        }
        other => Err(vec![format!(
            "step '{label}': {path}.tool must be a tool map or a pipeline list, got {}",
            describe_yaml(other)
        )]),
    }
}

// Keys of the CLI-only constructs the shim takes out before the core parse.
// The core never sees them, so it cannot warn about a typo inside them; these
// lists do, with the core's rule id (`unknown_key`) and wording. Kept equal to
// the fields of the typed models in `noetl_executor::playbook`
// (`Executor`, `ExecutorSpec`, `ExecutorRequires`, `Tool::{Provider, Auth,
// Sink}`, `SinkTarget`), and for `object_store` to the keys noetl-tools
// exports.
const EXECUTOR_KEYS: &[&str] = &["profile", "version", "requires", "spec"];
const EXECUTOR_SPEC_KEYS: &[&str] = &["entry_step", "final_step", "no_next_is_error", "policy"];
const EXECUTOR_REQUIRES_KEYS: &[&str] = &["tools", "features"];
const PROVIDER_TOOL_KEYS: &[&str] = &[
    "kind",
    "provider",
    "runtime",
    "action",
    "service",
    "dry_run",
    "input",
    "poll",
    "endpoint",
    "stack",
    "confirm",
    "reconcile",
    "known_desired",
    "guard",
    "auth",
    // Tool-level, not a `Tool::Provider` field: see `decode_retry`.
    "retry",
];
const AUTH_TOOL_KEYS: &[&str] = &["kind", "provider", "scopes", "project"];
const SINK_TOOL_KEYS: &[&str] = &["kind", "target", "format"];
/// noetl-tools' `object_store::TOOL_KEYS` and `FRAMEWORK_KEYS` (`kind` and
/// `retry` among them); a test keeps them equal.
const OBJECT_STORE_TOOL_KEYS: &[&str] = &[
    "kind",
    "provider",
    "operation",
    "bucket",
    "key",
    "endpoint",
    "project",
    "region",
    "addressing",
    "location",
    "auth",
    "anonymous",
    "content",
    "content_format",
    "file_path",
    "content_type",
    "metadata",
    "include_metadata",
    "prefix",
    "delimiter",
    "max_results",
    "page_token",
    "missing_ok",
    "exist_ok",
    "max_inline_bytes",
    "timeout_seconds",
    "timeout",
    "name",
    "args",
    "input",
    "retry",
];
const OBJECT_STORE_KIND: &str = "object_store";
/// Keys of an `object_store` tool that are the step's, not the tool's: its
/// render drops them.  A pipeline task's `input` / `args` are bound by the
/// pipeline before that.
pub(crate) const OBJECT_STORE_UNRENDERED_KEYS: &[&str] = &["name", "args", "input", "retry"];

/// Top-level keys every local tool spec reads besides its kind's own fields:
/// `retry` (`decode_retry`), `eval` and `spec` (`refuse_flow_control`).
const TOOL_COMMON_KEYS: &[&str] = &["kind", "retry", "eval", "spec"];

/// Top-level keys the local runtime reads for a tool kind it shares with the
/// server: the fields of that `noetl_executor::playbook::Tool` variant,
/// serde aliases included.  The server keeps every key of a tool (its
/// `ToolSpec` flattens the rest into `extra` for the worker), but the local
/// decode drops what its variant has no field for, so any other key is
/// reported (`tests/local_tool_keys.rs` keeps these lists equal to the
/// executor's `Tool` schema).  `None` for kinds without a local model.
pub fn local_tool_keys(kind: &str) -> Option<&'static [&'static str]> {
    Some(match kind {
        "shell" => &["command", "cmds", "cwd", "env", "timeout_seconds", "shell", "capture"],
        "http" => &[
            "method",
            "url",
            "headers",
            "params",
            "body",
            "json",
            "form",
            "timeout_seconds",
            "follow_redirects",
            "response_type",
            "expose_response_headers",
            "auth",
        ],
        "playbook" => &["path", "args", "input", "return_result", "result_step"],
        "duckdb" => &["db", "db_path", "command", "query", "params"],
        // noetl-tools `PostgresConfig` (`query` aliased `command`) plus the
        // worker's credential slots `auth` / `credential` (string aliases).
        "postgres" => &[
            "command",
            "query",
            "params",
            "auth",
            "credential",
            "connection_string",
            "host",
            "port",
            "database",
            "user",
            "password",
            "schema",
            "as_objects",
        ],
        "rhai" => &["code", "args"],
        // noetl-tools `PythonConfig` (`args` aliased `input`).
        "python" => &[
            "code",
            "script",
            "args",
            "input",
            "python",
            "env",
            "timeout_seconds",
            "cwd",
        ],
        "noop" => &["message", "result"],
        "wasm" => &["module", "plugin", "entry", "input", "args"],
        // noetl-tools `SubscriptionConfig`.
        "subscription" => &[
            "source",
            "operation",
            "auth",
            "batch",
            "timeout_ms",
            "ack",
            "ack_ids",
            "nack_delay_ms",
            "url",
            "user",
            "password",
            "token",
            "stream",
            "consumer",
            "subscription",
            "endpoint",
            "brokers",
            "topic",
            "group",
            "every",
            "immediate",
            "payload",
            // Pub/Sub `publish` / `extend` (noetl-tools 6.4.0).
            "project",
            "data",
            "data_encoding",
            "attributes",
            "ordering_key",
            "messages",
            "ack_id",
            "ack_deadline_seconds",
        ],
        "agent" => &[
            "framework",
            "model",
            "prompt",
            "system",
            "max_turns",
            "max_tokens",
            "temperature",
            "endpoint",
            "tools",
            "auth",
            "claude_bin",
            "allowed_tools",
            "mcp_config",
            "workdir",
            "thinking",
            "effort",
            "prompt_cache",
            "mcp_servers",
            "agents",
            "remote",
            "input",
        ],
        "mcp" => &[
            "endpoint",
            "url",
            "server",
            "name",
            "method",
            "action",
            "tool",
            "tool_name",
            "arguments",
            "args",
            "params",
            "timeout",
            "headers",
            "auth",
            "on_provider_error",
            "protocol_version",
        ],
        _ => return None,
    })
}

/// Keys of a tool's `auth:` map the local runtime reads (review r7 #4):
/// `kind: http` decodes it into the executor's `AuthConfig` (`provider`, with
/// its aliases `source` / `type`, `scopes`, `credential`, `header`,
/// `username`, `password`); `agent`,
/// `mcp` and `provider` hand it to the noetl-tools `AuthConfig`. Neither
/// refuses an unknown key, so a misspelt one (`haeder:`) is dropped and a
/// different header or credential is used. `object_store` reads its own
/// grammar and refuses an unknown key itself. `None` for kinds whose `auth` the
/// local runtime does not read as a map. `tests/local_tool_keys.rs` keeps
/// these lists equal to both structs.
pub fn local_auth_keys(kind: &str) -> Option<&'static [&'static str]> {
    Some(match kind {
        "http" => &[
            "provider",
            "source",
            "type",
            "scopes",
            "credential",
            "header",
            "username",
            "password",
        ],
        "agent" | "mcp" | "provider" => &[
            "type",
            "credential",
            "token",
            "username",
            "password",
            "header",
            "scopes",
        ],
        OBJECT_STORE_KIND => object_store::AUTH_KEYS,
        _ => return None,
    })
}

/// Unknown keys in the fixed-shape `auth:` map of a tool (see
/// [`local_auth_keys`]): one `local_runtime` finding each, an error under
/// `--strict`. A non-map `auth` (an `mcp` credential alias) or a malformed
/// one is left to the tool's own decode.
fn unknown_nested_tool_keys(label: &str, path: &str, spec: &Value, kind: &str, out: &mut Vec<Finding>) {
    if kind == "python" {
        unknown_python_script_keys(label, path, spec, out);
    }
    if kind == OBJECT_STORE_KIND {
        // An unknown key there is an error, not ignored: `check_object_store`.
        return;
    }
    let (Some(auth), Some(fields)) = (spec.get("auth").and_then(Value::as_mapping), local_auth_keys(kind)) else {
        return;
    };
    for k in auth.keys() {
        let name = k.as_str().map_or_else(|| describe_yaml(k), str::to_string);
        if fields.contains(&name.as_str()) {
            continue;
        }
        let full = format!("{path}.auth.{name}");
        out.push(Finding {
            rule: RULE_LOCAL_RUNTIME,
            step: Some(label.to_string()),
            path: full.clone(),
            message: format!(
                "'{full}' is not read by the local `kind: {kind}` tool's `auth` block and is ignored locally (a \
                 misspelling?). Keys the `auth` block reads: {}",
                fields.join(", ")
            ),
        });
    }
}

/// Keys of a `kind: python` tool's `script:` block (`"script"`) and of its
/// `script.source:` block (`"source"`) the local runtime reads: the fields of
/// noetl-tools' `PythonScript` / `PythonScriptSource` (`tests/local_tool_keys.rs`
/// keeps them equal to the executor's models).  `None` for any other block.
pub fn python_script_keys(block: &str) -> Option<&'static [&'static str]> {
    Some(match block {
        "script" => &["uri", "source"],
        "source" => &["type", "code", "auth", "endpoint", "method", "timeout"],
        _ => return None,
    })
}

/// A literal optional string of a `kind: python` tool (`code`, a `script`
/// string) typed as at dispatch ([`crate::playbook_runner::python_script_string`]):
/// blank / `null` / `None` is unset, a non-string (`"7"`, `"true"`) is
/// refused with the dispatch error; a templated one is kept for dispatch.
fn python_literal_typed(key: &str, v: &Option<String>) -> Result<Option<String>, String> {
    match v {
        Some(s) if s.contains("{{") || s.contains("{%") => Ok(Some(s.clone())),
        Some(s) => crate::playbook_runner::python_script_string(key, s)
            .map(|t| t.map(|_| s.clone()))
            .map_err(|e| e.to_string()),
        None => Ok(None),
    }
}

/// `script` with each optional string that the server would type as null
/// (blank, `null`, `None`) unset, as at dispatch, so the load-time source
/// check sees what the worker sees (`source.type: ""` is the default
/// `inline`; a blank `source.endpoint` falls back to `script.uri`; a blank
/// `source.code` is no code).  A literal that types as a non-string
/// (`uri: "7"`, `endpoint: "true"`) is refused now, with the dispatch error,
/// rather than after earlier steps ran; a templated one is left to dispatch.
fn python_script_literal_typed(
    script: &noetl_executor::playbook::PythonScript,
) -> Result<noetl_executor::playbook::PythonScript, String> {
    let mut out = script.clone();
    out.uri = python_literal_typed("script.uri", &script.uri)?;
    if let Some(src) = out.source.as_mut() {
        src.source_type = python_literal_typed("script.source.type", &src.source_type)?;
        src.code = python_literal_typed("script.source.code", &src.code)?;
        src.endpoint = python_literal_typed("script.source.endpoint", &src.endpoint)?;
        src.method = python_literal_typed("script.source.method", &src.method)?;
        src.auth = python_literal_typed("script.source.auth", &src.auth)?;
    }
    Ok(out)
}

/// Whether a template can still repair a failed source classification of
/// the (literal-typed) `script`, so only the run can tell whether it loads.
/// Only a templated `source.type` can: a templated `uri` / `endpoint` is
/// present, so it never fails the check, and an unknown literal type or a
/// missing inline `code` stays wrong whatever renders.  Even then it defers
/// only when some type the template may render to (`inline`, which a blank
/// rendering also is, `file`, `gcs`, `http`) finds what it needs.
fn python_source_deferred(script: &noetl_executor::playbook::PythonScript) -> bool {
    let templated = script.source.as_ref().and_then(|s| s.source_type.as_deref());
    if !templated.is_some_and(|t| t.contains("{{") || t.contains("{%")) {
        return false;
    }
    ["inline", "file", "gcs", "http"].into_iter().any(|kind| {
        let mut candidate = script.clone();
        if let Some(src) = candidate.source.as_mut() {
            src.source_type = Some(kind.to_string());
        }
        noetl_executor::tools_bridge::python_source_kind(None, Some(&candidate)).is_ok()
    })
}

/// Unknown keys in a `kind: python` tool's `script:` and `script.source:`
/// maps: one `local_runtime` finding each (an error under `--strict`).  The
/// worker ignores them too, so a misspelt `endpiont:` would load nothing.
fn unknown_python_script_keys(label: &str, path: &str, spec: &Value, out: &mut Vec<Finding>) {
    let script = spec.get("script").and_then(Value::as_mapping);
    let source = script.and_then(|m| m.get("source")).and_then(Value::as_mapping);
    let blocks = [
        ("script", format!("{path}.script"), script),
        ("source", format!("{path}.script.source"), source),
    ];
    for (block, at, map) in blocks {
        let (Some(map), Some(fields)) = (map, python_script_keys(block)) else {
            continue;
        };
        for k in map.keys() {
            let name = k.as_str().map_or_else(|| describe_yaml(k), str::to_string);
            if fields.contains(&name.as_str()) {
                continue;
            }
            let full = format!("{at}.{name}");
            out.push(Finding {
                rule: RULE_LOCAL_RUNTIME,
                step: Some(label.to_string()),
                path: full.clone(),
                message: format!(
                    "'{full}' is not read by the `kind: python` tool's `{block}` block and is ignored (a \
                     misspelling?). Keys it reads: {}",
                    fields.join(", ")
                ),
            });
        }
    }
}

/// The database a `kind: duckdb` tool opens differs between the runtimes
/// unless `db_path` is set (review r11 #3, owner decision: keep the local
/// default, report it).  Without `db_path` / `db` the local runtime persists to
/// `.noetl/state.duckdb` next to the playbook while the worker uses an
/// in-memory database; the CLI-only `db:` is not a worker field, so the worker
/// ignores it and also runs in memory.  At most one `local_runtime` finding per
/// tool (`--strict` refuses it).
fn duckdb_database_finding(label: &str, path: &str, spec: &Value, kind: &str, out: &mut Vec<Finding>) {
    let Some(m) = spec.as_mapping().filter(|_| kind == "duckdb") else {
        return;
    };
    let has = |k: &str| m.get(Value::from(k)).is_some_and(|v| !v.is_null());
    let (field, message) = if has("db") {
        (
            "db",
            "`db:` is a CLI-only spelling, not a worker field: locally it names the database file, but the worker \
             ignores it and uses an in-memory database, so nothing persists there. Use `db_path:` (read by both)",
        )
    } else if has("db_path") {
        return;
    } else {
        (
            "db_path",
            "no `db_path`: locally this persists to `.noetl/state.duckdb` next to the playbook, but the worker uses \
             an in-memory database. Set `db_path` explicitly to get the same behaviour in both",
        )
    };
    out.push(Finding {
        rule: RULE_LOCAL_RUNTIME,
        step: Some(label.to_string()),
        path: format!("{path}.{field}"),
        message: message.to_string(),
    });
}

/// Connection keys of a `kind: postgres` tool that are set but not used (see
/// `tools_bridge::postgres_ignored_keys`): with `connection_string:`, the
/// worker passes it unchanged and ignores `auth` / `credential` and the
/// explicit host / port / user / password / database, and so does the local
/// runtime; with both aliases, `credential:` loses to `auth:`.  One
/// `local_runtime` finding per tool naming only the keys (`--strict` refuses
/// it).
fn postgres_ignored_keys_finding(label: &str, path: &str, spec: &Value, kind: &str, out: &mut Vec<Finding>) {
    let Some(m) = spec.as_mapping().filter(|_| kind == "postgres") else {
        return;
    };
    let set = |k: &str| m.get(Value::from(k)).is_some_and(|v| !v.is_null());
    let ignored = noetl_executor::tools_bridge::postgres_ignored_keys(&set);
    if ignored.is_empty() {
        return;
    }
    let keys = ignored.iter().map(|k| format!("`{k}`")).collect::<Vec<_>>().join(", ");
    let (field, message) = if set("connection_string") {
        (
            "connection_string",
            format!(
                "`connection_string:` is used as written (as on the worker), so {keys} on this tool are ignored; \
                 drop them, or drop `connection_string:` and use a credential alias and fields"
            ),
        )
    } else {
        (
            "credential",
            "both `auth:` and `credential:` are set; `auth:` is used (as on the worker) and `credential:` is \
             ignored"
                .to_string(),
        )
    };
    out.push(Finding {
        rule: RULE_LOCAL_RUNTIME,
        step: Some(label.to_string()),
        path: format!("{path}.{field}"),
        message,
    });
}

/// Keys of a shared-kind tool spec the local decode discards: one
/// `local_runtime` finding each (an error under `--strict`).  A misspelt
/// field (`commmand:`) would otherwise leave an empty tool that "succeeds"
/// without doing anything.  `also` holds the pipeline task keys.
fn discarded_shared_tool_keys(
    label: &str,
    path: &str,
    spec: &Value,
    kind: &str,
    also: &[&str],
    out: &mut Vec<Finding>,
) {
    let (Some(m), Some(fields)) = (spec.as_mapping(), local_tool_keys(kind)) else {
        return;
    };
    for k in m.keys() {
        let name = k.as_str().map_or_else(|| describe_yaml(k), str::to_string);
        if fields.contains(&name.as_str()) || TOOL_COMMON_KEYS.contains(&name.as_str()) || also.contains(&name.as_str())
        {
            continue;
        }
        let full = format!("{path}.{name}");
        out.push(Finding {
            rule: RULE_LOCAL_RUNTIME,
            step: Some(label.to_string()),
            path: full.clone(),
            message: format!(
                "'{full}' is not read by the local `kind: {kind}` tool and is ignored locally (a misspelling, or a \
                 field only the distributed worker reads). Keys the local tool reads: {}",
                fields.join(", ")
            ),
        });
    }
}

/// Push one `unknown_key` finding per key of `map` outside `known` (and
/// `also`), worded like the core's.
fn unknown_keys_in(
    map: &Mapping,
    known: &[&str],
    also: &[&str],
    path: &str,
    what: &str,
    step: Option<&str>,
    out: &mut Vec<Finding>,
) {
    for k in map.keys() {
        let name = k.as_str().map_or_else(|| describe_yaml(k), str::to_string);
        if known.contains(&name.as_str()) || also.contains(&name.as_str()) {
            continue;
        }
        let full = if path.is_empty() {
            name
        } else {
            format!("{path}.{name}")
        };
        out.push(Finding {
            rule: noetl_orchestrate_core::parse::RULE_UNKNOWN_KEY,
            step: step.map(str::to_string),
            path: full.clone(),
            message: format!(
                "unknown key '{full}' is ignored (not part of the CLI-only {what}). Known keys here: {}",
                known.join(", ")
            ),
        });
    }
}

/// Unknown keys in the CLI-only top-level `executor:` block.
fn unknown_executor_keys(ex: &Value, out: &mut Vec<Finding>) {
    let Some(m) = ex.as_mapping() else { return };
    unknown_keys_in(m, EXECUTOR_KEYS, &[], "executor", "`executor` block", None, out);
    if let Some(spec) = m.get("spec").and_then(Value::as_mapping) {
        unknown_keys_in(
            spec,
            EXECUTOR_SPEC_KEYS,
            &[],
            "executor.spec",
            "`executor` block",
            None,
            out,
        );
        // Known fields the local runner does not implement (review r6 #4):
        // say so once each, so `--strict` refuses them. `no_next_is_error:
        // false` is what the runner does anyway (a branch with no matching
        // `next` ends), so only `true` is reported.
        let get = |name: &str| spec.iter().find_map(|(k, v)| (k.as_str() == Some(name)).then_some(v));
        // A non-bool value fails the `Executor` decode (a load error).
        if get("no_next_is_error").and_then(Value::as_bool) == Some(true) {
            out.push(Finding {
                rule: RULE_LOCAL_RUNTIME,
                step: None,
                path: "executor.spec.no_next_is_error".to_string(),
                message: "`executor.spec.no_next_is_error` is not implemented by the local runtime: a branch whose \
                          `next` matches nothing ends quietly, it is not an error"
                    .to_string(),
            });
        }
        if get("policy").is_some_and(|v| !v.is_null()) {
            out.push(Finding {
                rule: RULE_LOCAL_RUNTIME,
                step: None,
                path: "executor.spec.policy".to_string(),
                message: "`executor.spec.policy` is not implemented by the local runtime: its defaults, result \
                          handling and limits are not applied"
                    .to_string(),
            });
        }
    }
    if let Some(req) = m.get("requires").and_then(Value::as_mapping) {
        unknown_keys_in(
            req,
            EXECUTOR_REQUIRES_KEYS,
            &[],
            "executor.requires",
            "`executor` block",
            None,
            out,
        );
    }
}

/// Unknown keys in a CLI-only tool spec that would ignore them (`provider`,
/// `auth`, `sink`). `also`
/// holds the pipeline task keys (`name`, `set`).
fn unknown_local_tool_keys(label: &str, path: &str, spec: &Value, kind: &str, also: &[&str], out: &mut Vec<Finding>) {
    let Some(m) = spec.as_mapping() else { return };
    let what = format!("`kind: {kind}` tool");
    let known = match kind {
        "provider" => PROVIDER_TOOL_KEYS,
        "auth" => AUTH_TOOL_KEYS,
        "sink" => SINK_TOOL_KEYS,
        // `object_store` refuses unknown keys: `check_object_store`.
        _ => return,
    };
    unknown_keys_in(m, known, also, path, &what, Some(label), out);
    if kind == "sink" {
        if let Some(target) = m.get("target").and_then(Value::as_mapping) {
            let target_keys: &[&str] = match target.get("type").and_then(Value::as_str) {
                Some("file") => &["type", "path"],
                Some("duckdb") => &["type", "db", "table"],
                Some("gcs") => &["type", "bucket", "path"],
                // An unknown type is a decode error already.
                _ => return,
            };
            unknown_keys_in(
                target,
                target_keys,
                &[],
                &format!("{path}.target"),
                &what,
                Some(label),
                out,
            );
        }
    }
}

/// Where step `args:` goes, with the worker's semantics.
///
/// The server does not render step `args` into the template context: it ships
/// the raw map with the command (`command.issued` `context.args`; noetl/server
/// `handlers/execute.rs::persist_engine_command`), and the worker copies it
/// into the tool config as the tool's own `args` for EVERY tool kind except
/// those that read `args` as a container command line (`kind: container`,
/// `tool_kind_treats_args_as_argv`), when the tool config has no `args` of its
/// own (a tool's `input:` is the same `ToolSpec` field, so it counts; noetl/worker
/// `executor/command.rs`). Each noetl-tools tool then reads that field with its
/// own meaning, after rendering it with the step's template context (which has
/// no `args` variable, on the worker or here). So, locally:
///
/// - a tool whose noetl-tools config reads `args` gets the step `args` there:
///   `kind: playbook` (`input`, the child's workload), `kind: mcp`
///   (`arguments`), `kind: rhai` (`args`, values as strings, the rhai tool's
///   type), `kind: agent` (`input`; noetl-tools `AgentConfig.input` has
///   `alias = "args"`, so it is the remote agent's input, and a non-empty one
///   on another framework is the tool's own configuration error, as on the
///   worker);
/// - a tool that sets its own input keeps it, and the step `args` is ignored,
///   as on the worker (finding);
/// - kinds whose config has no `args` field (`shell`, `http`, `duckdb`, ...)
///   receive it on the worker and drop it, and a tool pipeline's
///   `task_sequence` reads each task's own `input:`, not the envelope `args`,
///   so nothing reads it there or here (finding);
/// - `kind: container` reads `args` as argv, so the worker never injects step
///   `args` into it (finding; the local runtime does not run containers).
///
/// `field` is the step key the map came from: `args`, or the deprecated
/// CLI-only step `input:` alias (see [`load_local`]), which is bound
/// silently where a tool reads it and never reports "not read" (the local
/// runtime still binds it as `input.<key>` during the window).
///
/// Returns the finding, if any. Mutates `tool_val` (and sets `changed`) only
/// when the map becomes the tool's input.
fn bind_step_args(
    label: &str,
    path: &str,
    field: &str,
    args: &Value,
    tool_val: &mut Value,
    changed: &mut bool,
) -> Option<Finding> {
    let alias = field != "args";
    let no_effect = |message: String| {
        (!alias).then(|| Finding {
            rule: RULE_NO_EFFECT,
            step: Some(label.to_string()),
            path: format!("{path}.{field}"),
            message,
        })
    };
    let Value::Mapping(tool) = tool_val else {
        return no_effect(
            "step `args` is not read by a tool pipeline: the worker hands it to the pipeline as its `args`, but \
             `task_sequence` reads each task's own `input:`, not that field (same here). Give each task its own \
             `input:`"
                .to_string(),
        );
    };
    let kind = tool.get("kind").and_then(Value::as_str).unwrap_or_default().to_string();
    // (field the input goes to, fields that already count as the tool's input)
    let (target, own): (&str, &[&str]) = match kind.as_str() {
        "playbook" => ("input", &["input", "args"]),
        "mcp" => ("arguments", &["arguments", "args"]),
        "rhai" => ("args", &["args"]),
        "python" => ("args", &["args", "input"]),
        "agent" => ("input", &["input", "args"]),
        "container" => {
            return no_effect(
                "step `args` never reaches a `kind: container` tool: for containers `args` is the command line \
                 (argv), so the worker does not inject the step `args` map into it. Set the container's own \
                 `args:` list"
                    .to_string(),
            )
        }
        "provider" | "auth" | "sink" | OBJECT_STORE_KIND => {
            return no_effect(format!(
                "step `args` is not read by `kind: {kind}` (a CLI-only kind): its config has no `args` field, and \
                 templates do not see `args`. Reference the values in the tool directly, or write them with `set` \
                 on an earlier step"
            ))
        }
        _ => {
            return no_effect(format!(
                "step `args` is not read by `kind: {kind}`: the worker hands it to the tool as its `args`, but this \
                 kind's config has no `args` field, and templates do not see `args` (same here). Reference the \
                 values in the tool directly, or write them with `set` on an earlier step"
            ))
        }
    };
    // A null `kind: python` `args:` / `input:` is absent: the distributed
    // path omits it and injects the step `args`, so it is dropped here (the
    // tool reads one of the two names) and the step map binds.
    let null_is_absent = kind == "python";
    let owns = |v: &Value| !(null_is_absent && v.is_null());
    if let Some(have) = own.iter().find(|k| tool.get(**k).is_some_and(owns)) {
        return no_effect(format!(
            "step `args` is ignored because the tool sets its own `{have}` (the worker does the same); merge them \
             into the tool's `{have}`"
        ));
    }
    let value = if kind == "rhai" {
        let mut m = Mapping::new();
        for (k, v) in args.as_mapping().into_iter().flatten() {
            let s = match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                Value::Null => String::new(),
                other => serde_json::to_string(other).unwrap_or_default(),
            };
            m.insert(k.clone(), Value::String(s));
        }
        Value::Mapping(m)
    } else {
        args.clone()
    };
    for k in own {
        tool.remove(*k);
    }
    tool.insert(key(target), value);
    *changed = true;
    None
}

/// Which shape the core parser gives a pipeline item: asks serde for the
/// core's own untagged `PipelineItem` (it tries `Flat(ToolSpec)` first), the
/// same test orchestrate-core's `parse::pipeline_item_is_flat` makes, so the
/// shim cannot disagree with the parser: `{kind: {kind: noop}}` is a nested
/// task labelled `kind`, not a malformed flat one.  When neither variant
/// decodes (a CLI-only kind such as `provider`, which the core enum does not
/// know, or a gated kind), the core's fallback applies: flat exactly when
/// `kind` is a string.
fn pipeline_item_is_flat(item: &Value) -> bool {
    use noetl_orchestrate_core::playbook::PipelineItem;
    match serde_yaml::from_value::<PipelineItem>(item.clone()) {
        Ok(PipelineItem::Flat(_)) => true,
        Ok(PipelineItem::Nested(_)) => false,
        Err(_) => item.get("kind").is_some_and(Value::is_string),
    }
}

fn kind_of(spec: &Value) -> String {
    spec.get("kind")
        .and_then(Value::as_str)
        .unwrap_or("<missing>")
        .to_string()
}

fn decode_tool(label: &str, path: &str, spec: &Value, errors: &mut Vec<String>) -> Option<Tool> {
    // The tagged `Tool` enum loses the field path, so name it here.
    if kind_of(spec) == "shell" && matches!(spec.get("command"), Some(Value::Sequence(_))) {
        errors.push(format!(
            "step '{label}': {path}.command: a shell `command` is one script, run as one process (noetl/tools#126); \
             for a list of commands, one process each, use `cmds: [...]`"
        ));
        return None;
    }
    match serde_path_to_error::deserialize::<_, Tool>(spec.clone()) {
        Ok(t) => {
            if let Tool::Shell { command, cmds, .. } = &t {
                if let Err(e) = noetl_executor::tools_bridge::shell_processes(command.as_deref(), cmds) {
                    errors.push(format!("step '{label}': {path}: {e}"));
                    return None;
                }
            }
            // A python source that cannot load (no code, an unknown
            // `source.type`, a missing `uri`), unless a templated
            // `source.type` may still render to one that loads.
            if let Tool::Python { code, script, .. } = &t {
                // `code:` typed like the server: blank / `null` is no code.
                let code = match python_literal_typed("code", code) {
                    Ok(code) => code,
                    Err(e) => {
                        errors.push(format!("step '{label}': {path}: {e}"));
                        return None;
                    }
                };
                let typed = match script.as_ref().map(python_script_literal_typed).transpose() {
                    Ok(typed) => typed,
                    Err(e) => {
                        errors.push(format!("step '{label}': {path}: {e}"));
                        return None;
                    }
                };
                let checked = noetl_executor::tools_bridge::python_source_kind(code.as_deref(), typed.as_ref());
                let deferred = typed.as_ref().is_some_and(python_source_deferred);
                if let (Err(e), false) = (checked, deferred) {
                    errors.push(format!("step '{label}': {path}: {e}"));
                    return None;
                }
            }
            // At most one of `body` / `json` / `form` (checked again at dispatch).
            if let Tool::Http { body, json, form, .. } = &t {
                let (b, j, f) = (body.is_some(), json.is_some(), form.is_some());
                if let Err(e) = noetl_executor::tools_bridge::http_check_body_fields(b, j, f) {
                    errors.push(format!("step '{label}': {path}: {e}"));
                    return None;
                }
            }
            // A literal `schema:` is checked now; a template one at dispatch.
            if let Tool::Postgres {
                schema: Some(schema), ..
            } = &t
            {
                if !schema.contains("{{") && !schema.contains("{%") {
                    if let Err(e) = noetl_executor::tools_bridge::postgres_check_schema(schema) {
                        errors.push(format!("step '{label}': {path}.schema: {e}"));
                        return None;
                    }
                }
            }
            Some(t)
        }
        Err(e) => {
            let at = e.path().to_string();
            let at = if at == "." { String::new() } else { format!(".{at}") };
            errors.push(format!("step '{label}': {path}{at}: {}", e.into_inner()));
            None
        }
    }
}

/// Decode a `kind: object_store` tool after its load-time checks
/// ([`check_object_store`]).  `also` holds the pipeline task keys, which the
/// pipeline reads: they are not the tool's.
fn decode_object_store(label: &str, path: &str, spec: &Value, also: &[&str], errors: &mut Vec<String>) -> Option<Tool> {
    let mut own = spec.clone();
    if let Some(map) = own.as_mapping_mut() {
        map.retain(|k, v| match k.as_str() {
            // As for every kind, a null one is absent.
            Some("eval" | "spec") => !v.is_null(),
            Some(k) => k == "kind" || !also.contains(&k),
            None => true,
        });
    }
    let found = check_object_store(&own);
    if found.is_empty() {
        return decode_tool(label, path, &own, errors);
    }
    errors.extend(found.into_iter().map(|e| format!("step '{label}': {path}{e}")));
    None
}

/// What the tool would refuse before any request, as far as the unrendered
/// config shows it: `<.key>: <message>` or `: <message>` each, naming keys
/// but never values.
///
/// A templated value is left to the tool, and so is a blank one where blank
/// means unset (a template that switches providers can blank a key).  With no
/// template at all, the tool's own parser gives the verdict.
fn check_object_store(spec: &Value) -> Vec<String> {
    use object_store::{Operation, Provider};
    use serde_json::Value as Json;

    let Ok(Json::Object(config)) = serde_json::to_value(spec) else {
        return vec![": the tool must be a map with string keys".to_string()];
    };
    let mut out = Vec::new();
    // One key at a time, for every unknown key and the tool's own hint.
    for key in config.keys() {
        let one = serde_json::Map::from_iter([(key.clone(), Json::Null)]);
        if let Err(e) = object_store::check_keys(&one) {
            out.push(format!(": {e}. Known keys here: {}", OBJECT_STORE_TOOL_KEYS.join(", ")));
        }
    }

    let templated = |v: &Json| v.as_str().is_some_and(is_template);
    let blank = |v: &Json| v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty());
    // Set to something the tool will read; `content: null` is a payload.
    let set = |key: &str| {
        config
            .get(key)
            .is_some_and(|v| !blank(v) || (key == "content" && v.is_null()))
    };
    let provider = match config.get("provider") {
        Some(v) if templated(v) => None,
        Some(v) if !blank(v) => {
            let provider = v.as_str().and_then(Provider::parse);
            if provider.is_none() {
                out.push(".provider: unknown provider; expected `gcs` or `s3`".to_string());
            }
            provider
        }
        _ => None,
    };
    let operation = match config.get("operation") {
        Some(v) if templated(v) => None,
        Some(v) if !blank(v) => match Operation::parse(v.as_str().unwrap_or_default()) {
            Ok(operation) => Some(operation),
            Err(e) => {
                out.push(format!(".operation: {e}"));
                None
            }
        },
        _ => None,
    };
    for (key, value) in &config {
        if !object_store::TOOL_KEYS.contains(&key.as_str()) || !set(key) || templated(value) {
            continue;
        }
        if let Some(p) = provider.filter(|p| !p.accepts_key(key)) {
            out.push(format!(".{key}: not used by provider `{}`; remove it", p.as_str()));
        } else if let Some(op) = operation.filter(|op| !op.accepts_key(key)) {
            out.push(format!(".{key}: not used by operation `{}`; remove it", op.as_str()));
        }
    }
    let required = operation.map_or(&["provider", "operation"][..], Operation::required_keys);
    for key in required.iter().filter(|key| !set(key)) {
        out.push(format!(": `{key}` is required"));
    }
    if operation == Some(Operation::ObjectPut) && config.contains_key("content") == config.contains_key("file_path") {
        out.push(": object_put needs exactly one of `content` and `file_path`".to_string());
    }
    if let Some(auth) = config.get("auth") {
        check_object_store_auth(auth, &mut out);
        if config.get("anonymous") == Some(&Json::Bool(true)) {
            out.push(".anonymous: `anonymous: true` cannot be used with `auth`".to_string());
        }
    }

    // Everything is literal: the tool's parser checks the rest (values,
    // combinations, the auth grammar).  It does no I/O and looks up no
    // credential.
    if out.is_empty() && !config.values().any(any_template) {
        let own = noetl_tools::registry::ToolConfig {
            kind: OBJECT_STORE_KIND.to_string(),
            config: Json::Object(config),
            timeout: None,
            retry: None,
            auth: None,
        };
        let ctx = noetl_tools::context::ExecutionContext::default();
        if let Err(e) = object_store::credential_alias(&own, &ctx, &|_| None) {
            out.push(format!(": {e}"));
        }
    }
    out
}

/// The `auth:` part of [`check_object_store`]: an explicit but empty `auth`
/// is an error (it never means ambient credentials), and so is an unknown
/// key.  A Google service-account key given as the map has its own keys; with
/// `private_key` there, a templated `type` may still render to one, so the
/// tool checks the keys once it is rendered.
fn check_object_store_auth(auth: &serde_json::Value, out: &mut Vec<String>) {
    use serde_json::Value as Json;
    let empty = match auth {
        Json::Null => true,
        Json::String(s) => s.trim().is_empty(),
        Json::Object(map) => map.is_empty(),
        _ => false,
    };
    if empty {
        out.push(
            ".auth: set but blank or null; remove it to use ambient credentials, or set `auth: {mode: none}` for \
             anonymous access"
                .to_string(),
        );
    }
    let Json::Object(map) = auth else { return };
    let may_be_google_key = map
        .get("type")
        .and_then(Json::as_str)
        .is_some_and(|t| t == "service_account" || is_template(t));
    if may_be_google_key && map.contains_key("private_key") {
        return;
    }
    for key in map.keys().filter(|k| !object_store::AUTH_KEYS.contains(&k.as_str())) {
        out.push(format!(
            ".auth: unknown key {key:?}. Keys the `auth` block reads: {}",
            object_store::AUTH_KEYS.join(", ")
        ));
    }
}

/// Whether noetl-tools would render `s`.
fn is_template(s: &str) -> bool {
    s.contains("{{") || s.contains("{%")
}

/// Whether any string value of `value` is a template.
fn any_template(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(s) => is_template(s),
        serde_json::Value::Array(items) => items.iter().any(any_template),
        serde_json::Value::Object(map) => map.values().any(any_template),
        _ => false,
    }
}

/// Tool-level `eval:` and `spec.policy` drive the worker's flow control
/// (retry, jump, break, fail on an outcome). The local runtime does not
/// implement them, and skipping them would run something else than the
/// server, so they are refused when the playbook loads.
fn refuse_flow_control(label: &str, path: &str, spec: &Value, errors: &mut Vec<String>) {
    if matches!(spec.get("eval"), Some(v) if !v.is_null()) {
        errors.push(format!(
            "step '{label}': {path}.eval: tool `eval:` flow control (continue / retry / break / jump / fail) is not \
             supported by the local runtime; run it with --runtime distributed"
        ));
    }
    if matches!(spec.get("spec").and_then(|s| s.get("policy")), Some(v) if !v.is_null()) {
        errors.push(format!(
            "step '{label}': {path}.spec.policy: tool policy rules are not supported by the local runtime; run it \
             with --runtime distributed"
        ));
    }
}

/// A tool's own `retry:` block (noetl/tools#127), parsed with noetl-tools'
/// `RetryConfig`, the type the worker hands the same block to. A malformed
/// block is a load-time error instead of being ignored.
///
/// - `playbook` / `agent`: ignored with a finding, as in the tools' retry
///   engine (a retry would start a second child execution).
/// - `auth` / `sink` (CLI-only, never dispatched through noetl-tools): not
///   read here; the unknown-key check reports the key.
fn decode_retry(
    label: &str,
    path: &str,
    spec: &Value,
    kind: &str,
    local_only: &[String],
    errors: &mut Vec<String>,
    warnings: &mut Vec<Finding>,
) -> Option<RetryConfig> {
    let raw = match spec.get("retry") {
        None | Some(Value::Null) => return None,
        Some(v) => v,
    };
    if local_only.iter().any(|k| k == kind) && !matches!(kind, "provider" | OBJECT_STORE_KIND) {
        return None;
    }
    if matches!(kind, "playbook" | "agent") {
        warnings.push(Finding {
            rule: RULE_NO_EFFECT,
            step: Some(label.to_string()),
            path: format!("{path}.retry"),
            message: format!(
                "tool `retry:` is ignored for `kind: {kind}`: a retry would start a second child execution (the \
                 worker ignores it too)"
            ),
        });
        return None;
    }
    // A mapping only, as noetl-tools (tools#127) and the server's registration
    // check (server#611) require; serde alone would also take a sequence.
    if !raw.is_mapping() {
        errors.push(format!(
            "step '{label}': {path}.retry: expected a mapping, got {}; write it as e.g. `retry: {{max_retries: 2}}`, \
             or `retry: {{}}` for the defaults",
            describe_yaml(raw)
        ));
        return None;
    }
    let parsed = serde_json::to_value(raw)
        .map_err(|e| e.to_string())
        .and_then(|json| serde_json::from_value::<RetryConfig>(json).map_err(|e| e.to_string()));
    match parsed {
        Ok(retry) => Some(retry),
        Err(e) => {
            errors.push(format!(
                "step '{label}': {path}.retry: {e} (write it as a mapping, e.g. `retry: {{max_retries: 2}}`)"
            ));
            None
        }
    }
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

/// The router equivalent of a legacy `next:` list holding `{when, then}`
/// entries, or `None` when the list has none (it is then checked as is).
///
/// The pre-0.17 runner walked such a list in order: a `{when, then: [...]}`
/// entry whose condition held routed to its `then` targets, and a plain
/// `{step, when?}` entry routed to that step; exclusive mode stopped at the
/// first match.  A router with one arc per `then` target (carrying the entry's
/// `when`) and one per plain entry, in the same order and mode, routes the
/// same way.  Shapes that do not translate exactly (`then` targets with their
/// own `when` or `args`, `{next: ...}` entries, `args` on a plain entry) are an
/// error rather than a guess.
///
/// Every entry's keys are checked before the rewrite drops them (review r9
/// #2), with the core's rules for a canonical list target: a complex or
/// custom-tagged key directly on an entry or a `then` target is a hard error
/// (owner decision, the one exception to warn-only unknown keys); any other
/// key the entry does not use is an `unknown_key` finding (an error under
/// `--strict`), and `set` on a plain entry is an `ignored_field` finding, as
/// in a canonical list.
fn legacy_next_to_router(
    next: &Value,
    inclusive: bool,
    label: &str,
    path: &str,
    out: &mut Vec<Finding>,
) -> Option<Result<Value, String>> {
    let Value::Sequence(items) = next else {
        return None;
    };
    if !items.iter().any(|i| has_key(i, "then") && i.get("step").is_none()) {
        return None;
    }
    // `target`: a list target (`{step, ...}`), where `set` is an ignored field.
    let mut check_keys = |m: &Mapping, known: &[&str], at: &str, target: bool| -> Result<(), String> {
        for k in m.keys() {
            let name = match k {
                Value::String(s) if known.contains(&s.as_str()) => continue,
                Value::String(s) if s == "set" && target => {
                    out.push(Finding {
                        rule: noetl_orchestrate_core::parse::RULE_IGNORED_FIELD,
                        step: Some(label.to_string()),
                        path: format!("{path}.{at}.set"),
                        message: format!(
                            "Step '{label}': 'set' on a next list entry ({at}.set) is ignored. Use the router \
                             form: next: {{ arcs: [ {{ step, when, set }} ] }}."
                        ),
                    });
                    continue;
                }
                Value::String(s) => s.clone(),
                Value::Sequence(_) | Value::Mapping(_) | Value::Tagged(_) => {
                    return Err(format!(
                        "{at}: the key `{}` is a complex or custom-tagged key, which the server refuses directly \
                         on a `next` target; use a plain string key",
                        crate::local_dialect::flow(k)
                    ));
                }
                scalar => crate::local_dialect::flow(scalar),
            };
            let full = format!("{path}.{at}.{name}");
            out.push(Finding {
                rule: noetl_orchestrate_core::parse::RULE_UNKNOWN_KEY,
                step: Some(label.to_string()),
                path: full.clone(),
                message: format!(
                    "Step '{label}': unknown key '{full}' is ignored (not part of the {} grammar). Known keys \
                     here: {}",
                    noetl_orchestrate_core::dsl::API_VERSION,
                    known.join(", ")
                ),
            });
        }
        Ok(())
    };
    let arc = |step: &Value, when: Option<&Value>| {
        let mut m = Mapping::new();
        m.insert(key("step"), step.clone());
        if let Some(w) = when.filter(|w| !w.is_null()) {
            m.insert(key("when"), w.clone());
        }
        Value::Mapping(m)
    };
    let mut arcs = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let at = format!("next[{i}]");
        let Value::Mapping(entry) = item else {
            return Some(Err(format!(
                "{at}: a legacy `{{when, then}}` list may hold only maps, got {}",
                describe_yaml(item)
            )));
        };
        let checked = if entry.get("step").is_some() {
            check_keys(entry, &["step", "when", "args"], &at, true)
        } else if entry.get("next").is_some() {
            Ok(())
        } else {
            check_keys(entry, &["when", "then"], &at, false)
        };
        if let Err(why) = checked {
            return Some(Err(why));
        }
        if let Some(step) = entry.get("step") {
            if entry.get("args").is_some_and(|a| !a.is_null()) {
                return Some(Err(format!(
                    "{at}.args: `args` on a target cannot be kept when the legacy `{{when, then}}` list is run \
                     as a router; write `next: {{arcs: [...]}}` and pass values with arc `set:`"
                )));
            }
            arcs.push(arc(step, entry.get("when")));
            continue;
        }
        if entry.get("next").is_some() {
            return Some(Err(format!(
                "{at} is a legacy `{{next}}` entry, which the playbook grammar does not have; write \
                 `next: {{arcs: [{{step: <name>, when: ...}}]}}`"
            )));
        }
        let when = match entry.get("when") {
            Some(w @ Value::String(_)) => w,
            _ => {
                return Some(Err(format!(
                    "{at} is a legacy `{{when, then}}` entry without a `when` string; write \
                     `next: {{arcs: [{{step: <name>, when: ...}}]}}`"
                )))
            }
        };
        let targets: Vec<&Value> = match entry.get("then") {
            Some(Value::Sequence(t)) if !t.is_empty() => t.iter().collect(),
            Some(t @ Value::Mapping(_)) => vec![t],
            _ => {
                return Some(Err(format!(
                    "{at}.then must list at least one `{{step: <name>}}` target"
                )))
            }
        };
        for (j, t) in targets.into_iter().enumerate() {
            if let Value::Mapping(m) = t {
                if m.get("step").is_some() && m.get("when").is_none() && m.get("args").is_none() {
                    if let Err(why) = check_keys(m, &["step"], &format!("{at}.then[{j}]"), true) {
                        return Some(Err(why));
                    }
                }
            }
            let step = match t {
                Value::String(_) => t,
                Value::Mapping(m)
                    if m.get("step").is_some_and(Value::is_string)
                        && m.get("when").is_none()
                        && m.get("args").is_none() =>
                {
                    &m["step"]
                }
                _ => {
                    return Some(Err(format!(
                        "{at}.then[{j}]: only plain `{{step: <name>}}` targets can be run as router arcs; write \
                         `next: {{arcs: [{{step: <name>, when: ...}}]}}`"
                    )))
                }
            };
            arcs.push(arc(step, Some(when)));
        }
    }
    let mut spec = Mapping::new();
    spec.insert(key("mode"), key(if inclusive { "inclusive" } else { "exclusive" }));
    let mut router = Mapping::new();
    router.insert(key("spec"), Value::Mapping(spec));
    router.insert(key("arcs"), Value::Sequence(arcs));
    Some(Ok(Value::Mapping(router)))
}

/// Why the core refused a `next:` value, for the error message. It runs only
/// after the core's `NextSpec` decoder refused the value, so it never decides
/// validity (review r6 #2); `None` when it finds nothing to say, and the
/// core's message is used. The forms:
/// - a step name;
/// - a list of step names;
/// - a list of `{step, when?, args?}` targets;
/// - the router map `{spec: {mode}, arcs: [{step, when?, set?}]}`.
fn explain_next_shape(value: &Value) -> Option<String> {
    check_next_shape(value).err()
}

fn check_next_shape(value: &Value) -> Result<(), String> {
    let when_ok = |v: Option<&Value>, at: &str| -> Result<(), String> {
        match v {
            // A custom-tagged string (`when: !custom x`) is a string to the
            // core (tag dropped).
            None | Some(Value::Null) => Ok(()),
            Some(v) if v.as_str().is_some() => Ok(()),
            Some(other) => Err(format!(
                "{at}.when must be a string expression, got {}",
                describe_yaml(other)
            )),
        }
    };
    let map_ok = |v: Option<&Value>, at: &str| -> Result<(), String> {
        match v {
            None | Some(Value::Null) | Some(Value::Mapping(_)) => Ok(()),
            Some(other) => Err(format!("{at} must be a map, got {}", describe_yaml(other))),
        }
    };
    let step_ok = |v: &Value, at: &str| -> Result<(), String> {
        match v.get("step") {
            Some(s) if s.as_str().is_some() => Ok(()),
            Some(other) => Err(format!("{at}.step must be a step name, got {}", describe_yaml(other))),
            None => {
                if has_key(v, "then") || has_key(v, "next") {
                    Err(format!(
                        "{at} is a legacy `{{when, then}}` / `{{next}}` entry, which the playbook grammar does not \
                         have; write `next: {{arcs: [{{step: <name>, when: ...}}]}}`"
                    ))
                } else {
                    Err(format!("{at} has no `step`"))
                }
            }
        }
    };
    match value {
        Value::Null => Ok(()),
        Value::String(s) if s.trim().is_empty() => Err("a step name cannot be empty".to_string()),
        Value::String(_) => Ok(()),
        Value::Sequence(items) => {
            let names = items.iter().filter(|i| matches!(i, Value::String(_))).count();
            if names > 0 && names < items.len() {
                return Err("a list may hold step names or `{step: ...}` targets, not both".to_string());
            }
            if names > 0 {
                if items.iter().any(|i| i.as_str().is_some_and(|s| s.trim().is_empty())) {
                    return Err("a step name cannot be empty".to_string());
                }
                return Ok(());
            }
            for (i, item) in items.iter().enumerate() {
                let at = format!("next[{i}]");
                if !matches!(item, Value::Mapping(_)) {
                    return Err(format!(
                        "{at} must be a step name or a `{{step: <name>, when: ...}}` map, got {}",
                        describe_yaml(item)
                    ));
                }
                step_ok(item, &at)?;
                when_ok(item.get("when"), &at)?;
                map_ok(item.get("args"), &format!("{at}.args"))?;
            }
            Ok(())
        }
        Value::Mapping(map) => {
            match map.get("spec") {
                None | Some(Value::Null) => {}
                Some(Value::Mapping(spec)) => match spec.get("mode") {
                    None | Some(Value::Null) => {}
                    Some(m) if m.as_str().is_some() => {}
                    Some(other) => return Err(format!("`spec.mode` must be a string, got {}", describe_yaml(other))),
                },
                Some(other) => return Err(format!("`spec` must be a map, got {}", describe_yaml(other))),
            }
            let arcs = match map.get("arcs") {
                Some(Value::Sequence(a)) => a,
                Some(other) => return Err(format!("`arcs` must be a list, got {}", describe_yaml(other))),
                // A map with `step` and no `arcs` is target-shaped; core
                // 0.2.1 refuses it (with or without `spec`).
                None if map.contains_key("step") => {
                    return Err(
                        "`next` is a map with `step` but no `arcs`: a map is a router, and a router \
                                without `arcs` dispatches nothing. Write one target as `next: [{step: <name>}]` \
                                or `next: {arcs: [{step: <name>}]}`"
                            .to_string(),
                    )
                }
                // Any other router with no `arcs` is valid on the server
                // (`NextRouter.arcs` defaults to empty) and routes nowhere;
                // `load_local` reports it as a finding.
                None => return Ok(()),
            };
            for (i, arc) in arcs.iter().enumerate() {
                let at = format!("arcs[{i}]");
                if !matches!(arc, Value::Mapping(_)) {
                    return Err(format!(
                        "{at} must be a map `{{step: <name>, when: ...}}`, got {}",
                        describe_yaml(arc)
                    ));
                }
                step_ok(arc, &at)?;
                when_ok(arc.get("when"), &at)?;
                map_ok(arc.get("set"), &format!("{at}.set"))?;
            }
            Ok(())
        }
        other => Err(format!(
            "expected a step name, a list, or a `{{spec, arcs}}` router map, got {}",
            describe_yaml(other)
        )),
    }
}

/// The root `keychain:` entries of `core` in the shape the local resolver
/// reads ([`noetl_executor::keychain::KeychainSpec`]).
pub(crate) fn keychain_specs(core: &CorePlaybook) -> Vec<noetl_executor::keychain::KeychainSpec> {
    core.keychain
        .iter()
        .flatten()
        .map(|k| noetl_executor::keychain::KeychainSpec {
            name: k.name.clone(),
            provider: k.provider.clone(),
            credential: k.credential.clone(),
            map: k
                .map
                .as_ref()
                .map(|m| m.iter().map(|(a, b)| (a.clone(), b.clone())).collect()),
            region: k.region.clone(),
            residency: k.residency.as_label().to_string(),
            allowed_regions: k.allowed_regions.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: {name: t}\n";

    fn load(body: &str) -> Result<LocalPlaybook, Rejection> {
        load_local(&format!("{HEAD}{body}"))
    }

    fn rules(pb: &LocalPlaybook) -> Vec<(&'static str, String)> {
        pb.warnings.iter().map(|w| (w.rule, w.path.clone())).collect()
    }

    #[test]
    fn canonical_playbook_loads_without_findings() {
        let pb = load(
            "workflow:\n  - step: start\n    tool: {kind: shell, cmds: [echo hi]}\n    next: done\n  - step: done\n    tool: {kind: noop}\n",
        )
        .unwrap();
        assert!(pb.warnings.is_empty(), "{:?}", pb.warnings);
        assert_eq!(pb.entry_step(None).as_deref(), Some("start"));
        assert!(matches!(
            pb.tools["start"],
            LocalStepTool::Single {
                tool: Tool::Shell { .. },
                retry: None
            }
        ));
    }

    /// noetl/tools#126: `command` is its own field (one process), not an
    /// alias of `cmds`.
    #[test]
    fn shell_command_is_one_process_and_not_an_alias_of_cmds() {
        let pb = load("workflow:\n  - step: start\n    tool:\n      kind: shell\n      command: |\n        X=1\n        echo \"$X\"\n")
            .unwrap();
        match &pb.tools["start"] {
            LocalStepTool::Single {
                tool: Tool::Shell { command, cmds, .. },
                ..
            } => {
                assert_eq!(command.as_deref(), Some("X=1\necho \"$X\"\n"));
                assert!(matches!(cmds, noetl_executor::playbook::CmdsList::Multiple(v) if v.is_empty()));
            }
            other => panic!("expected a shell tool, got {other:?}"),
        }

        let err = load("workflow:\n  - step: start\n    tool: {kind: shell, command: 'echo a', cmds: [echo b]}\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("not both"), "{err}");
        assert!(err.contains("workflow[0].tool"), "{err}");

        // A list is the `cmds` form; `command` takes one script.
        let err = load("workflow:\n  - step: start\n    tool: {kind: shell, command: [echo a, echo b]}\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("workflow[0].tool.command"), "{err}");
        assert!(err.contains("cmds: [...]"), "{err}");
    }

    /// noetl/tools#127: a tool's `retry:` block is parsed with noetl-tools'
    /// `RetryConfig` when the playbook loads, for single tools and pipeline
    /// tasks, and handed to the runner.
    #[test]
    fn tool_retry_is_parsed_for_single_tools_and_pipeline_tasks() {
        let pb = load(
            r#"workflow:
  - step: start
    tool: {kind: http, url: "http://127.0.0.1:9", retry: {max_retries: 2, initial_delay_ms: 5}}
    next: p
  - step: p
    tool:
      - {name: a, kind: shell, cmds: [echo a], retry: {max_retries: 1}}
      - {name: b, kind: shell, cmds: [echo b]}
"#,
        )
        .unwrap();
        assert!(pb.warnings.is_empty(), "{:?}", pb.warnings);
        match &pb.tools["start"] {
            LocalStepTool::Single { retry: Some(r), .. } => {
                assert_eq!(r.max_retries, 2);
                assert_eq!(r.initial_delay_ms, 5);
            }
            other => panic!("expected a retry block on start, got {other:?}"),
        }
        match &pb.tools["p"] {
            LocalStepTool::Pipeline(tasks) => {
                assert_eq!(tasks[0].retry.as_ref().map(|r| r.max_retries), Some(1));
                assert!(tasks[1].retry.is_none());
            }
            other => panic!("expected a pipeline, got {other:?}"),
        }
    }

    #[test]
    fn malformed_tool_retry_is_a_load_error() {
        for retry in ["3", "true", "[1, 2]", "{max_retries: -1}"] {
            let err = load(&format!(
                "workflow:\n  - step: start\n    tool: {{kind: shell, cmds: [echo a], retry: {retry}}}\n"
            ))
            .unwrap_err()
            .to_string();
            assert!(err.contains("workflow[0].tool.retry"), "{retry}: {err}");
        }
        let err =
            load("workflow:\n  - step: start\n    tool:\n      - {name: a, kind: shell, cmds: [echo a], retry: 3}\n")
                .unwrap_err()
                .to_string();
        assert!(err.contains("workflow[0].tool[0].retry"), "{err}");
    }

    #[test]
    fn tool_retry_on_child_execution_and_cli_only_kinds() {
        // playbook / agent: ignored, as by the tools' retry engine.
        let pb =
            load("workflow:\n  - step: start\n    tool: {kind: playbook, path: child.yaml, retry: {max_retries: 2}}\n")
                .unwrap();
        assert!(matches!(&pb.tools["start"], LocalStepTool::Single { retry: None, .. }));
        assert_eq!(rules(&pb), vec![(RULE_NO_EFFECT, "workflow[0].tool.retry".to_string())]);

        // provider dispatches through noetl-tools, so `retry` is a known key.
        let pb = load(
            "workflow:\n  - step: start\n    tool: {kind: provider, provider: gcp, action: noop, retry: {max_retries: 1}}\n",
        )
        .unwrap();
        assert!(matches!(
            &pb.tools["start"],
            LocalStepTool::Single { retry: Some(_), .. }
        ));
        assert!(
            !rules(&pb)
                .iter()
                .any(|(r, _)| *r == noetl_orchestrate_core::parse::RULE_UNKNOWN_KEY),
            "{:?}",
            pb.warnings
        );

        // sink never reaches noetl-tools: `retry` is an unknown key there.
        let pb = load(
            "workflow:\n  - step: start\n    tool: {kind: sink, target: {type: file, path: o.json}, retry: {max_retries: 1}}\n",
        )
        .unwrap();
        assert!(matches!(&pb.tools["start"], LocalStepTool::Single { retry: None, .. }));
        assert!(
            rules(&pb).contains(&(
                noetl_orchestrate_core::parse::RULE_UNKNOWN_KEY,
                "workflow[0].tool.retry".to_string()
            )),
            "{:?}",
            pb.warnings
        );
    }

    #[test]
    fn missing_start_is_synthesized_for_validation_only() {
        let pb = load(
            "executor: {spec: {entry_step: b}}\nworkflow:\n  - step: a\n    tool: {kind: noop}\n  - step: b\n    tool: {kind: noop}\n",
        )
        .unwrap();
        assert_eq!(pb.core.workflow.len(), 2, "the synthetic start is removed");
        assert_eq!(pb.entry_step(None).as_deref(), Some("b"));
        assert_eq!(pb.entry_step(Some("a")).as_deref(), Some("a"));
        assert_eq!(rules(&pb), vec![(RULE_DEPRECATED, "workflow".to_string())]);
    }

    #[test]
    fn shim_lifts_case_tool_input_and_local_only_kinds() {
        let pb = load(
            r#"workflow:
  - step: start
    input: {a: 1}
    case:
      - when: "{{ true }}"
        then: [{step: s}]
    next: s
  - step: s
    tool: {kind: sink, target: {type: file, path: out.json}}
"#,
        )
        .unwrap();
        assert!(pb.cases.contains_key("start"));
        assert!(pb.step_input.contains_key("start"));
        assert!(matches!(
            pb.tools["start"],
            LocalStepTool::Single {
                tool: Tool::Noop { .. },
                ..
            }
        ));
        assert!(matches!(
            pb.tools["s"],
            LocalStepTool::Single {
                tool: Tool::Sink { .. },
                ..
            }
        ));
        let got: Vec<&str> = pb.warnings.iter().map(|w| w.path.as_str()).collect();
        assert_eq!(got, vec!["workflow[0].case", "workflow[0].input", "workflow[0].tool"]);
    }

    #[test]
    fn unsupported_kinds_and_flow_control_are_refused_together() {
        let err = load(
            "workflow:\n  - step: start\n    tool: {kind: container, image: x}\n  - step: b\n    tool: {kind: shell, cmds: [x], eval: [{expr: '{{ x }}', do: retry}]}\n",
        )
        .unwrap_err();
        let all = err.to_string();
        assert!(all.contains("step `start`: kind `container`"), "{all}");
        assert!(all.contains("eval"), "{all}");
    }

    #[test]
    fn cursor_is_refused_and_parallel_warns() {
        let err = load(
            "workflow:\n  - step: start\n    loop: {iterator: r, cursor: {claim: 'select 1'}, spec: {mode: cursor}}\n    tool: {kind: noop}\n",
        )
        .unwrap_err();
        assert!(err.to_string().contains("mode: cursor"), "{err}");
        let pb = load(
            "workflow:\n  - step: start\n    loop: {in: '{{ workload.items }}', iterator: r, spec: {mode: parallel}}\n    tool: {kind: noop}\n",
        )
        .unwrap();
        assert_eq!(
            rules(&pb),
            vec![(RULE_LOCAL_RUNTIME, "workflow[0].loop.spec.mode".to_string())]
        );
    }

    /// noetl/cli#113: a step-level `spec.policy` (the reported `admit`
    /// spellings, or any other non-null shape) is refused at load time, one
    /// error per step, without the core's `unknown_key` finding for the same
    /// path; `spec.policy: null` loads.
    #[test]
    fn step_spec_policy_is_refused() {
        for policy in [
            r#"{admit: {when: '{{ "a" == "b" }}'}}"#,
            "{admit: {allow: false, reason: denied}}",
            "{admit: {rules: [{allow: false, reason: denied}]}}",
            "{admit: null}",
        ] {
            let err = load(&format!(
                "workflow:\n  - step: start\n    tool: {{kind: noop}}\n    next: gated\n  - step: gated\n    spec: {{policy: {policy}}}\n    tool: {{kind: noop}}\n",
            ))
            .unwrap_err();
            assert_eq!(err.errors.len(), 1, "{policy}: {err}");
            let msg = &err.errors[0];
            assert!(
                msg.starts_with("step 'gated': workflow[1].spec.policy: "),
                "{policy}: {msg}"
            );
            assert!(msg.contains("`spec.policy.admit`"), "{policy}: {msg}");
            assert!(msg.contains("refusing to run it"), "{policy}: {msg}");
            assert!(
                !err.warnings.iter().any(|w| w.path == "workflow[1].spec.policy"),
                "{policy}: no duplicate core finding: {:?}",
                err.warnings
            );
        }
        // Another non-null shape: still refused, naming `spec.policy`.
        for policy in ["{rules: [{allow: false}]}", "deny", "[]", "false"] {
            let err = load(&format!(
                "workflow:\n  - step: start\n    spec: {{policy: {policy}}}\n    tool: {{kind: noop}}\n",
            ))
            .unwrap_err();
            assert_eq!(err.errors.len(), 1, "{policy}: {err}");
            let msg = &err.errors[0];
            assert!(
                msg.starts_with("step 'start': workflow[0].spec.policy: "),
                "{policy}: {msg}"
            );
            assert!(msg.contains("step-level `spec.policy`"), "{policy}: {msg}");
            assert!(!msg.contains("spec.policy.admit"), "{policy}: {msg}");
        }
        // One error per offending step, beside the step's other spec keys.
        let err = load(
            "workflow:\n  - step: start\n    spec: {next_mode: exclusive, policy: {admit: {allow: false}}}\n    tool: {kind: noop}\n    next: b\n  - step: b\n    spec: {policy: {admit: {allow: false}}}\n    tool: {kind: noop}\n",
        )
        .unwrap_err();
        assert_eq!(err.errors.len(), 2, "{err}");
        assert!(err.errors[0].contains("workflow[0].spec.policy"), "{err}");
        assert!(err.errors[1].contains("workflow[1].spec.policy"), "{err}");
        // A tagged key (`!t policy`) is normalized to `policy` first.
        let err = load(
            "workflow:\n  - step: start\n    spec: {!t policy: {admit: {allow: false}}}\n    tool: {kind: noop}\n",
        )
        .unwrap_err();
        assert!(err.to_string().contains("workflow[0].spec.policy"), "{err}");
        // A tagged policy map is looked into (the core reads a tagged map as
        // the map); the playbook is refused either way.
        let err = load(
            "workflow:\n  - step: start\n    spec: {policy: !custom {admit: {allow: false}}}\n    tool: {kind: noop}\n",
        );
        assert!(err.is_err(), "a tagged policy must not load");
        let doc: Value = serde_yaml::from_str(
            "workflow:\n  - !s {step: start, spec: !t {policy: !p {!a admit: {allow: false}}}}\n  - {step: b, spec: {policy: null}}\n",
        )
        .unwrap();
        let got = step_policy_refusals(&doc);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].0, "workflow[0].spec.policy");
        assert!(
            got[0].1.starts_with("step 'start': workflow[0].spec.policy: "),
            "{}",
            got[0].1
        );
        assert!(got[0].1.contains("`spec.policy.admit`"), "{}", got[0].1);
        // `null` is no policy.
        load("workflow:\n  - step: start\n    spec: {policy: null}\n    tool: {kind: noop}\n").expect("loads");
        load("workflow:\n  - step: start\n    spec: {policy: ~, next_mode: exclusive}\n    tool: {kind: noop}\n")
            .expect("loads");
    }

    /// Tool-level `spec.policy` keeps its own error; `executor.spec.policy`
    /// stays a finding (noetl/cli#113 changes neither).
    #[test]
    fn tool_and_executor_spec_policy_are_unchanged() {
        let err =
            load("workflow:\n  - step: start\n    tool: {kind: noop, spec: {policy: {rules: []}}}\n").unwrap_err();
        assert!(err.to_string().contains("tool policy rules are not supported"), "{err}");
        assert!(!err.to_string().contains("step admission policy"), "{err}");
        let pb = load(
            "executor: {profile: local, spec: {policy: {limits: {max_steps: 3}}}}\nworkflow:\n  - step: start\n    tool: {kind: noop}\n",
        )
        .expect("loads");
        assert!(
            pb.warnings
                .iter()
                .any(|w| w.path == "executor.spec.policy" && w.rule == RULE_LOCAL_RUNTIME),
            "{:?}",
            pb.warnings
        );
    }

    #[test]
    fn core_warnings_come_through_and_vars_keeps_the_local_message() {
        let pb = load(
            "workflow:\n  - step: start\n    retries: 3\n    vars: {x: '{{ result.a }}'}\n    tool: {kind: noop}\n",
        )
        .unwrap();
        let got = rules(&pb);
        assert!(
            got.contains(&("unknown_key", "workflow[0].retries".to_string())),
            "{got:?}"
        );
        let vars = pb.warnings.iter().find(|w| w.path == "workflow[0].vars").unwrap();
        assert_eq!(vars.rule, RULE_DEPRECATED);
        assert!(vars.message.contains("still applies"), "{}", vars.message);
        // Review r8: the 10.0.0 timeline, stated once, in the CASE_REMOVAL words.
        let window = "10.0.0 (the next major release, after at least two 9.x minor releases of warnings)";
        assert_eq!(vars.message.matches(window).count(), 1, "{}", vars.message);
        assert!(vars.message.contains("ignored like on the server"), "{}", vars.message);
    }

    /// Review r8 on this branch's loader: a non-string key on a case entry,
    /// a `then:` map or a route is an unknown key (a warning with a one-line
    /// path), never a parse error, and the case still loads.
    #[test]
    fn non_string_case_keys_warn_and_the_case_still_loads() {
        let pb = load(
            "workflow:\n  - step: start\n    tool: {kind: noop}\n    case:\n      - when: '{{ true }}'\n        42: x\n        then:\n          next: {step: b, 7: x}\n          ? [extension, key]\n          : ignored\n        else:\n          - step: b\n            true: y\n  - step: b\n    tool: {kind: noop}\n",
        )
        .unwrap_or_else(|r| panic!("{:?}", r.errors));
        assert_eq!(pb.cases["start"].len(), 1);
        let unknown: Vec<String> = pb
            .warnings
            .iter()
            .filter(|w| w.rule == noetl_orchestrate_core::parse::RULE_UNKNOWN_KEY)
            .map(|w| w.path.clone())
            .collect();
        assert_eq!(
            unknown,
            [
                "workflow[0].case[0].42",
                "workflow[0].case[0].then.[extension, key]",
                "workflow[0].case[0].then.next.7",
                "workflow[0].case[0].else[0].true",
            ]
        );
    }

    #[test]
    fn legacy_when_then_becomes_an_ordered_router() {
        let pb = load(
            "workflow:\n  - step: start\n    tool: {kind: noop}\n    next:\n      - when: x\n        then: [{step: a}, b]\n      - step: c\n  - step: a\n    tool: {kind: noop}\n  - step: b\n    tool: {kind: noop}\n  - step: c\n    tool: {kind: noop}\n",
        )
        .unwrap();
        let Some(noetl_orchestrate_core::playbook::NextSpec::Router(router)) = &pb.core.workflow[0].next else {
            panic!("{:?}", pb.core.workflow[0].next);
        };
        let arcs: Vec<(&str, Option<&str>)> = router
            .arcs
            .iter()
            .map(|a| (a.step.as_str(), a.when.as_deref()))
            .collect();
        assert_eq!(arcs, vec![("a", Some("x")), ("b", Some("x")), ("c", None)]);
        assert_eq!(router.spec.as_ref().and_then(|s| s.mode.as_deref()), Some("exclusive"));
        assert_eq!(pb.warnings.len(), 1, "{:?}", pb.warnings);
        assert_eq!(pb.warnings[0].rule, RULE_DEPRECATED);
    }

    /// Review r9 #2: the legacy rewrite drops keys it does not use, so each is
    /// reported first, with the core's rule and wording for a list target.
    #[test]
    fn legacy_when_then_reports_the_keys_it_drops() {
        let pb = load(
            "workflow:\n  - step: start\n    tool: {kind: noop}\n    next:\n      - when: x\n        whne: y\n        then: [{step: a, whem: z}, b]\n      - step: c\n        whem: w\n        set: {k: 1}\n        7: q\n  - step: a\n    tool: {kind: noop}\n  - step: b\n    tool: {kind: noop}\n  - step: c\n    tool: {kind: noop}\n",
        )
        .unwrap_or_else(|r| panic!("{:?}", r.errors));
        let got = rules(&pb);
        assert_eq!(
            got,
            vec![
                ("unknown_key", "workflow[0].next[0].whne".to_string()),
                ("unknown_key", "workflow[0].next[0].then[0].whem".to_string()),
                ("unknown_key", "workflow[0].next[1].whem".to_string()),
                ("ignored_field", "workflow[0].next[1].set".to_string()),
                ("unknown_key", "workflow[0].next[1].7".to_string()),
                (RULE_DEPRECATED, "workflow[0].next".to_string()),
            ],
            "{:?}",
            pb.warnings
        );
        let w = &pb.warnings[0];
        assert!(
            w.message.starts_with(
                "Step 'start': unknown key 'workflow[0].next[0].whne' is ignored (not part of the noetl.io/v2 grammar)"
            ),
            "{}",
            w.message
        );
        // The routes are the same as without the stray keys.
        let Some(noetl_orchestrate_core::playbook::NextSpec::Router(router)) = &pb.core.workflow[0].next else {
            panic!("{:?}", pb.core.workflow[0].next);
        };
        let arcs: Vec<&str> = router.arcs.iter().map(|a| a.step.as_str()).collect();
        assert_eq!(arcs, vec!["a", "b", "c"]);
    }

    #[test]
    fn next_shapes_get_precise_errors() {
        for (next, needle) in [
            ("42", "the number 42"),
            ("[a, {step: b}]", "not both"),
            ("[{next: [{step: a}]}]", "`{next}` entry"),
            (
                "[{when: x, then: [{step: a, args: {k: 1}}]}]",
                "only plain `{step: <name>}` targets",
            ),
            ("[{then: [{step: a}]}]", "without a `when` string"),
            // Review r9 #2: complex / custom-tagged keys on legacy entries and
            // `then` targets stay the hard error they are on canonical targets.
            (
                "[{when: x, then: [a], ? [k]: 1}]",
                "next[0]: the key `[k]` is a complex",
            ),
            (
                "[{when: x, then: [a]}, {step: a, !custom k: 1}]",
                "next[1]: the key `!custom k`",
            ),
            (
                "[{when: x, then: [{step: a, ? {m: 1}: 1}]}]",
                "next[0].then[0]: the key `{m: 1}`",
            ),
            ("{arcs: [{step: a, when: 1}]}", "arcs[0].when"),
        ] {
            let err = load(&format!(
                "workflow:\n  - step: start\n    tool: {{kind: noop}}\n    next: {next}\n  - step: a\n    tool: {{kind: noop}}\n"
            ))
            .unwrap_err();
            assert!(err.to_string().contains(needle), "{next}: {err}");
        }
    }

    /// A router map with no `arcs` (and no `step`) is server-valid (it routes
    /// nowhere), so it loads, with a finding (fix/local-dialect-loud-ignores
    /// semantics). A target-shaped map (`step`, no `arcs`) is refused, as by
    /// core 0.2.1.
    #[test]
    fn router_without_arcs_loads_with_a_finding() {
        for bad in ["{step: a}", "{step: a, spec: {mode: exclusive}}"] {
            let err = load(&format!(
                "workflow:\n  - step: start\n    tool: {{kind: noop}}\n    next: {bad}\n  - step: a\n    tool: {{kind: noop}}\n"
            ))
            .unwrap_err();
            assert!(err.to_string().contains("`step` but no `arcs`"), "{bad}: {err}");
        }
        let pb = load(
            "workflow:\n  - step: start\n    tool: {kind: noop}\n    next: {spec: {mode: exclusive}}\n  - step: a\n    tool: {kind: noop}\n",
        )
        .expect("server-valid");
        assert!(
            pb.warnings
                .iter()
                .any(|w| w.rule == RULE_NO_EFFECT && w.message.contains("router map with no `arcs`")),
            "{:?}",
            pb.warnings
        );
    }

    #[test]
    fn pipeline_tasks_keep_labels_order_and_set() {
        let pb = load(
            r#"workflow:
  - step: start
    tool:
      - name: first
        kind: shell
        cmds: [echo 1]
        set: {x: "{{ output }}"}
      - second:
          kind: auth
          provider: gcp
"#,
        )
        .unwrap();
        match &pb.tools["start"] {
            LocalStepTool::Pipeline(tasks) => {
                let labels: Vec<&str> = tasks.iter().map(|t| t.label.as_str()).collect();
                assert_eq!(labels, vec!["first", "second"]);
                assert!(tasks[0].set.is_some());
                assert!(matches!(tasks[1].tool, Tool::Auth { .. }));
            }
            other => panic!("{other:?}"),
        }
    }

    /// Codex r4 finding 2: step `args` goes where the worker puts it. `agent`
    /// reads it as `input` (noetl-tools `AgentConfig.input`, alias `args`).
    #[test]
    fn step_args_become_the_agent_input() {
        let pb = load(
            "workflow:\n  - step: start\n    args: {k: v}\n    tool: {kind: agent, framework: remote, remote: {endpoint: 'http://x'}}\n",
        )
        .unwrap();
        assert!(pb.warnings.is_empty(), "{:?}", pb.warnings);
        match &pb.tools["start"] {
            LocalStepTool::Single {
                tool: Tool::Agent { input: Some(input), .. },
                ..
            } => assert_eq!(input.get("k").and_then(Value::as_str), Some("v")),
            other => panic!("{other:?}"),
        }
    }

    /// The worker never injects step `args` into `kind: container` (there
    /// `args` is argv: `tool_kind_treats_args_as_argv`), so neither does the
    /// shim: a finding, and the tool is untouched.
    #[test]
    fn step_args_never_reach_a_container_tool() {
        let args: Value = serde_yaml::from_str("{k: v}").unwrap();
        let mut tool: Value = serde_yaml::from_str("{kind: container, image: busybox}").unwrap();
        let before = tool.clone();
        let mut changed = false;
        let f = bind_step_args("s", "workflow[0]", "args", &args, &mut tool, &mut changed)
            .expect("a finding for container");
        assert!(f.message.contains("argv"), "{}", f.message);
        assert_eq!(f.path, "workflow[0].args");
        assert!(!changed);
        assert_eq!(tool, before);

        // The deprecated step `input:` alias never reports "not read".
        assert!(bind_step_args("s", "workflow[0]", "input", &args, &mut tool, &mut changed).is_none());
    }

    /// A null `kind: python` `input:` / `args:` is absent, as on the
    /// distributed path: the step `args` bind (Codex r8), and the null alias
    /// is dropped so the tool has one input field.  A non-null one still owns
    /// the input.
    #[test]
    fn null_python_input_is_absent_for_step_args() {
        let args: Value = serde_yaml::from_str("{k: v}").unwrap();
        for tool_yaml in [
            "{kind: python, code: x, input: null}",
            "{kind: python, code: x, args: null}",
        ] {
            let mut tool: Value = serde_yaml::from_str(tool_yaml).unwrap();
            let mut changed = false;
            assert!(bind_step_args("s", "workflow[0]", "args", &args, &mut tool, &mut changed).is_none());
            assert!(changed, "{tool_yaml}");
            let want: Value = serde_yaml::from_str("{kind: python, code: x, args: {k: v}}").unwrap();
            assert_eq!(tool, want, "{tool_yaml}");
        }
        let mut tool: Value = serde_yaml::from_str("{kind: python, code: x, input: {a: b}}").unwrap();
        let before = tool.clone();
        let mut changed = false;
        let f = bind_step_args("s", "workflow[0]", "args", &args, &mut tool, &mut changed).expect("tool owns input");
        assert!(f.message.contains("`input`"), "{}", f.message);
        assert!(!changed);
        assert_eq!(tool, before);
    }

    #[test]
    fn local_only_kinds_are_derived_from_the_capability_lists() {
        let mut k = local_only_kinds();
        k.sort();
        assert_eq!(k, vec!["auth", "object_store", "provider", "sink"]);
    }

    #[test]
    fn object_store_keys_equal_the_tools_own() {
        let ours: HashSet<&str> = OBJECT_STORE_TOOL_KEYS.iter().copied().collect();
        let theirs: HashSet<&str> = object_store::TOOL_KEYS
            .iter()
            .chain(object_store::FRAMEWORK_KEYS)
            .copied()
            .collect();
        assert_eq!(ours, theirs);
        assert_eq!(ours.len(), OBJECT_STORE_TOOL_KEYS.len(), "duplicates");
        assert!(ours.contains("kind") && ours.contains("retry"));
    }

    fn load_tool(tool: &str) -> Result<LocalPlaybook, Rejection> {
        load_local(&format!(
            "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: {{ name: t }}\nworkflow:\n  - step: start\n    \
             tool: {tool}\n"
        ))
    }

    #[test]
    fn keychain_refs_of_local_only_tools_are_names_only() {
        let refs = |tool: &str| -> Vec<String> {
            let playbook = load_tool(tool).unwrap_or_else(|e| panic!("{tool}: {e}"));
            playbook
                .keychain_refs
                .get("start")
                .into_iter()
                .flatten()
                .cloned()
                .collect()
        };
        let list = "kind: object_store, provider: gcs, operation: object_list, bucket: acme";
        let auth = "auth: { token: \"{{ keychain.tenant_a.token }}\" }";
        assert_eq!(refs(&format!("{{ {list}, {auth} }}")), ["tenant_a"]);
        assert_eq!(
            refs(&format!("{{ {list}, prefix: \"{{{{ keychain.b.p }}}}\", {auth} }}")),
            ["b", "tenant_a"]
        );
        // Pipeline tasks, flat and named.
        assert_eq!(refs(&format!("[ {{ name: one, {list}, {auth} }} ]")), ["tenant_a"]);
        assert_eq!(refs(&format!("[ {{ one: {{ {list}, {auth} }} }} ]")), ["tenant_a"]);
        // A shared kind stays in the core step, where the runner reads it.
        assert!(refs("{ kind: shell, cmd: \"echo {{ keychain.a.b }}\" }").is_empty());
        assert!(refs(&format!("{{ {list}, auth: tenant_a }}")).is_empty());
    }

    /// Codex r1 P2: the map keys of an object_store tool are literal data.
    #[test]
    fn keychain_refs_skip_the_literal_map_keys_of_object_store() {
        let refs = |tool: &str| -> Vec<String> {
            let playbook = load_tool(tool).unwrap_or_else(|e| panic!("{tool}: {e}"));
            playbook
                .keychain_refs
                .values()
                .flat_map(|refs| refs.iter().cloned())
                .collect()
        };
        let put = "kind: object_store, provider: gcs, operation: object_put, bucket: acme, key: k";
        let missing = "\"{{ keychain.missing.value }}\"";
        for tool in [
            format!("{{ {put}, content: {{ {missing}: ok }} }}"),
            format!("{{ {put}, content: [ {{ a: {{ {missing}: ok }} }} ] }}"),
            format!("[ {{ name: one, {put}, content: {{ {missing}: ok }} }} ]"),
            format!("[ {{ one: {{ {put}, content: {{ {missing}: ok }} }} }} ]"),
        ] {
            assert!(refs(&tool).is_empty(), "{tool}");
        }
        // The value under a literal key is a template.
        let value = format!("{{ {put}, content: {{ {missing}: \"{{{{ keychain.tenant_a.note }}}}\" }} }}");
        assert_eq!(refs(&value), ["tenant_a"]);
        // A task's own `input` renders the keys inside its values.
        let input = format!("[ {{ name: one, {put}, content: x, input: {{ a: {{ {missing}: ok }} }} }} ]");
        assert_eq!(refs(&input), ["missing"]);
    }

    /// Codex r5 P2: the map keys of the other local-only kinds are literal
    /// too, except inside a pipeline task's own `input` / `args` / `set`
    /// values, whose keys the runner renders.
    #[test]
    fn keychain_refs_skip_the_literal_map_keys_of_every_local_only_kind() {
        let refs = |tool: &str| -> Vec<String> {
            let playbook = load_tool(tool).unwrap_or_else(|e| panic!("{tool}: {e}"));
            playbook
                .keychain_refs
                .values()
                .flat_map(|refs| refs.iter().cloned())
                .collect()
        };
        let shapes = |tool: &str| {
            [
                format!("{{ {tool} }}"),
                format!("[ {{ name: one, {tool} }} ]"),
                format!("[ {{ one: {{ {tool} }} }} ]"),
            ]
        };
        let missing = "\"{{ keychain.missing.value }}\"";
        let real = "\"{{ keychain.real.value }}\"";
        let provider = "kind: provider, provider: gcp, action: plan";
        for field in ["input", "poll", "known_desired", "guard"] {
            for tool in shapes(&format!("{provider}, {field}: {{ {missing}: x }}")) {
                assert!(refs(&tool).is_empty(), "{tool}");
            }
            // The value under a literal key is a template.
            for tool in shapes(&format!("{provider}, {field}: {{ {missing}: {real} }}")) {
                assert_eq!(refs(&tool), ["real"], "{tool}");
            }
        }
        // Nested keys: literal in the tool's own fields ...
        let nested = format!("{{ a: [ {{ {missing}: {real} }} ] }}");
        for tool in shapes(&format!("{provider}, guard: {nested}")) {
            assert_eq!(refs(&tool), ["real"], "{tool}");
        }
        let [single, flat, named] = shapes(&format!("{provider}, input: {nested}"));
        assert_eq!(refs(&single), ["real"]);
        // ... but a task's `input` is also bound, its values' keys rendered.
        for task in [flat, named] {
            assert_eq!(refs(&task), ["missing", "real"], "{task}");
        }
        // A key of the tool map itself is no template either.
        for tool in [
            provider,
            "kind: auth, provider: gcp",
            "kind: sink, target: { type: file, path: out.json }",
        ] {
            for tool in shapes(&format!("{tool}, {missing}: x")) {
                assert!(refs(&tool).is_empty(), "{tool}");
            }
        }
        for tool in shapes(&format!("kind: auth, provider: gcp, project: {real}")) {
            assert_eq!(refs(&tool), ["real"], "{tool}");
        }
        for tool in shapes(&format!("kind: sink, target: {{ type: file, path: {real} }}")) {
            assert_eq!(refs(&tool), ["real"], "{tool}");
        }
    }

    /// Codex r2 P2: a single object_store tool drops its framework keys
    /// unrendered; a pipeline renders its tasks' `input` / `args` / `set`.
    #[test]
    fn keychain_refs_skip_the_unrendered_keys_of_a_single_object_store() {
        let refs = |tool: &str| -> Vec<String> {
            let playbook = load_tool(tool).unwrap_or_else(|e| panic!("{tool}: {e}"));
            playbook
                .keychain_refs
                .values()
                .flat_map(|refs| refs.iter().cloned())
                .collect()
        };
        let list = "kind: object_store, provider: gcs, operation: object_list, bucket: acme";
        let missing = "{ x: \"{{ keychain.missing.value }}\" }";
        for field in ["input", "args"] {
            assert!(refs(&format!("{{ {list}, {field}: {missing} }}")).is_empty(), "{field}");
        }
        assert!(refs(&format!("{{ {list}, name: \"{{{{ keychain.missing.value }}}}\" }}")).is_empty());
        // What the tool does render is still scanned next to them.
        let prefix = format!("{{ {list}, input: {missing}, prefix: \"{{{{ keychain.b.p }}}}\" }}");
        assert_eq!(refs(&prefix), ["b"]);
        for field in ["input", "args", "set"] {
            let task = format!("{list}, {field}: {missing}");
            assert_eq!(refs(&format!("[ {{ name: one, {task} }} ]")), ["missing"], "{field}");
            assert_eq!(refs(&format!("[ {{ one: {{ {task} }} }} ]")), ["missing"], "{field}");
        }
    }

    /// Codex r4 P2: a pipeline task references what its loader and runner
    /// render: `input` over `args`, never its label.
    #[test]
    fn keychain_refs_of_pipeline_tasks_follow_the_loader() {
        let refs = |tool: &str| -> Vec<String> {
            let playbook = load_tool(tool).unwrap_or_else(|e| panic!("{tool}: {e}"));
            playbook
                .keychain_refs
                .values()
                .flat_map(|refs| refs.iter().cloned())
                .collect()
        };
        let missing = "\"{{ keychain.missing.value }}\"";
        let real = "\"{{ keychain.real.value }}\"";
        for tool in [
            "kind: object_store, provider: gcs, operation: object_list, bucket: acme",
            "kind: provider, provider: gcp, action: plan",
            "kind: auth, provider: gcp",
            "kind: sink, target: { type: file, path: out.json }",
        ] {
            for (fields, want) in [
                (format!("input: {{ a: 1 }}, args: {{ x: {missing} }}"), None),
                (
                    format!("args: {{ x: {missing} }}, input: {{ a: {real} }}"),
                    Some("real"),
                ),
                // A present `input` hides `args` whatever its shape.
                (format!("input: null, args: {{ x: {missing} }}"), None),
                (format!("input: {{}}, args: {{ x: {missing} }}"), None),
                (format!("input: text, args: {{ x: {missing} }}"), None),
                (format!("args: {{ x: {missing} }}"), Some("missing")),
                // Not a map: the task has no input.
                (format!("args: [ {missing} ]"), None),
                (format!("input: {{ a: 1 }}, set: {{ x: {missing} }}"), Some("missing")),
            ] {
                let flat = format!("[ {{ name: one, {tool}, {fields} }} ]");
                let nested = format!("[ {{ one: {{ {tool}, {fields} }} }} ]");
                for task in [flat, nested] {
                    assert_eq!(refs(&task), want.into_iter().collect::<Vec<_>>(), "{task}");
                }
            }
            // The label, in both shapes, and a `name` inside a nested task.
            for task in [
                format!("[ {{ name: {missing}, {tool} }} ]"),
                format!("[ {{ {missing}: {{ {tool} }} }} ]"),
                format!("[ {{ one: {{ name: {missing}, {tool} }} }} ]"),
            ] {
                assert!(refs(&task).is_empty(), "{task}");
            }
        }
        // An `input` that is no map is not bound, but `provider` has a field
        // of that name and renders it.
        for (tool, want) in [
            (
                "kind: object_store, provider: gcs, operation: object_list, bucket: acme",
                None,
            ),
            ("kind: provider, provider: gcp, action: plan", Some("missing")),
        ] {
            let task = format!("[ {{ one: {{ {tool}, input: [ {missing} ] }} }} ]");
            assert_eq!(refs(&task), want.into_iter().collect::<Vec<_>>(), "{task}");
        }
    }

    /// Codex r3 P2: `keychain.*` in a raw block, a string literal or a
    /// comment is content, not a reference.
    #[test]
    fn keychain_refs_of_local_only_tools_follow_the_template_syntax() {
        let put = "kind: object_store, provider: gcs, operation: object_put, bucket: acme, key: k";
        for (content, want) in [
            ("{% raw %}{{ keychain.missing.value }}{% endraw %}", None),
            ("{%- raw -%}{{ keychain.missing.value }}{%- endraw -%}", None),
            ("{{ 'keychain.missing.value' }}", None),
            ("{# keychain.missing.value #}", None),
            ("{{ 'keychain.missing.value ' ~ keychain.real.value }}", Some("real")),
            (
                "{% raw %}{{ keychain.missing.value }}{% endraw %}{{ keychain.real.value }}",
                Some("real"),
            ),
            ("{{ keychain['real'].value }}", Some("real")),
            // Codex r5 P2: `-` after a dot-form alias is a minus.
            ("{{ keychain.real-b.value }}", Some("real")),
            ("{{ keychain.real - b.value }}", Some("real")),
            ("{{ keychain['real-b'].value }}", Some("real-b")),
        ] {
            for tool in [
                format!("{{ {put}, content: \"{content}\" }}"),
                format!("[ {{ name: one, {put}, content: \"{content}\" }} ]"),
                format!("[ {{ one: {{ {put}, content: {{ a: [ \"{content}\" ] }} }} }} ]"),
            ] {
                let playbook = load_tool(&tool).unwrap_or_else(|e| panic!("{tool}: {e}"));
                let refs: Vec<&str> = playbook.keychain_refs.values().flatten().map(String::as_str).collect();
                assert_eq!(refs, want.into_iter().collect::<Vec<_>>(), "{tool}");
            }
        }
    }

    #[test]
    fn object_store_preflight_accepts_what_the_tool_may_accept() {
        let list = "kind: object_store, provider: s3, operation: object_list, bucket: acme";
        for tool in [
            format!("{{ {list} }}"),
            format!("{{ {list}, region: eu-west-1, auth: {{ mode: none }}, input: {{ a: 1 }} }}"),
            format!("[ {{ name: one, {list}, set: {{ n: 1 }} }} ]"),
            // Templates are checked where they are rendered.
            "{ kind: object_store, provider: \"{{ workload.p }}\", operation: object_get, bucket: b, key: k, \
             project: \"{{ workload.x }}\", region: \"{{ workload.y }}\" }"
                .to_string(),
            "{ kind: object_store, provider: gcs, operation: object_put, bucket: acme, key: k, content: null, \
             content_format: json }"
                .to_string(),
        ] {
            if let Err(e) = load_tool(&tool) {
                panic!("{tool}: {e}");
            }
        }
        let with_retry = format!("{{ {list}, retry: {{ max_retries: 2 }} }}");
        let playbook = load_tool(&with_retry).unwrap_or_else(|e| panic!("{e}"));
        let Some(LocalStepTool::Single { retry, .. }) = playbook.tools.get("start") else {
            panic!("a single tool");
        };
        assert_eq!(retry.as_ref().map(|r| r.max_retries), Some(2));
    }

    /// Codex r2 P2: a templated `type` can render to `service_account`, so a
    /// Google key's own fields are left to the tool.
    #[test]
    fn object_store_preflight_defers_a_templated_service_account_type() {
        let list = "kind: object_store, provider: gcs, operation: object_list, bucket: acme";
        let key = "project_id: p, private_key_id: i, private_key: S3NTINEL, client_email: a@b.c, client_id: c, \
                   token_uri: \"https://oauth2.googleapis.com/token\"";
        let tools = |auth: &str| {
            [
                format!("{{ {list}, auth: {{ {auth} }} }}"),
                format!("[ {{ one: {{ {list}, auth: {{ {auth} }} }} }} ]"),
            ]
        };
        for tool in tools(&format!("type: \"{{{{ workload.kind }}}}\", {key}")) {
            if let Err(e) = load_tool(&tool) {
                panic!("{tool}: {e}");
            }
        }
        for (auth, needle) in [
            // A literal type that is no Google key's.
            (format!("type: bearer, {key}"), "client_email"),
            (key.to_string(), "client_email"),
            // Without `private_key` no type makes it a Google key.
            ("type: \"{{ workload.kind }}\", tokne: S3NTINEL".to_string(), "tokne"),
        ] {
            for tool in tools(&auth) {
                let Err(e) = load_tool(&tool) else {
                    panic!("{tool} must be refused");
                };
                let e = e.to_string();
                assert!(e.contains(needle), "{tool}: {e}");
                assert!(!e.contains("S3NTINEL"), "{e}");
            }
        }
    }

    #[test]
    fn object_store_preflight_names_the_key_and_never_the_value() {
        let gcs = "kind: object_store, provider: gcs, operation: object_get, bucket: acme";
        for (fields, needle) in [
            ("key: k, bukcet: S3NTINEL", "bukcet"),
            ("key: k, region: S3NTINEL", ".region: not used by provider `gcs`"),
            (
                "key: k, prefix: S3NTINEL",
                ".prefix: not used by operation `object_get`",
            ),
            ("max_inline_bytes: 5", "`key` is required"),
            ("key: k, auth: null", ".auth: set but blank or null"),
            ("key: k, auth: {}", ".auth: set but blank or null"),
            ("key: k, auth: { tokne: S3NTINEL }", "tokne"),
            ("key: k, auth: { token: S3NTINEL }, anonymous: true", ".anonymous"),
            ("key: k, retry: 3", ".retry: expected a mapping"),
        ] {
            // The same verdict for a single tool and for a pipeline task.
            for tool in [
                format!("{{ {gcs}, {fields} }}"),
                format!("[ {{ one: {{ {gcs}, {fields} }} }} ]"),
            ] {
                let Err(e) = load_tool(&tool) else {
                    panic!("{tool} must be refused");
                };
                let e = e.to_string();
                assert!(e.contains(needle), "{tool}: {e}");
                assert!(!e.contains("S3NTINEL"), "{e}");
            }
        }
    }
}
