//! `noetl dsl validate`: parse and validate playbooks with the shared core.
//!
//! - `--runtime local` (default): exactly what `noetl run --runtime local`
//!   accepts: the same preflight
//!   ([`crate::playbook_runner::preflight_local`]): the loader
//!   ([`super::load_local`], with the transition shim and the local runtime's
//!   limits), the deprecated `case:` route checks, the loop fan-in check and
//!   the `executor:` requirements. `executor:` notes are warnings with rule `executor`, which
//!   `--strict` does not refuse (nor does `noetl run --strict`).
//! - `--runtime distributed`: the server's verdict. The document is parsed by
//!   `noetl_orchestrate_core::parse::parse_playbook_with` unchanged, under the
//!   process-wide tool-kind gates (`NOETL_TOOL_KIND_MCP`,
//!   `NOETL_TOOL_KIND_AGENT`), exactly as the server parses it at execute time.
//!   CLI-only kinds and `case:` are therefore errors; the CLI adds a clearer
//!   message in front of the core's own for CLI-only kinds. A kind
//!   [`noetl_orchestrate_core::playbook::ToolKind::retirement`] retires still
//!   decodes (the parser keeps it so old catalog entries parse) and server
//!   4.x refuses it at admission; this path refuses it the same way, with
//!   [`ToolKind::admission_error`](noetl_orchestrate_core::playbook::ToolKind::admission_error).
//!
//! Directories are walked recursively; only YAML documents whose top-level
//! `kind` is `Playbook` are validated from a directory, so a tree with other
//! manifests can be checked in one go. A `*.yaml` / `*.yml` file that cannot
//! be read or is not well-formed YAML is reported as invalid, never skipped.
//! Files named explicitly are always validated.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::Result;
use noetl_orchestrate_core::parse::{parse_playbook_with, playbook_warnings, ParseOptions};
use serde_yaml::Value;

use super::{local_only_kinds, Finding, RULE_EXECUTOR};

/// Which runtime's verdict to compute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Runtime {
    /// The local runtime (`noetl run --runtime local`).
    Local,
    /// The server (`noetl run --runtime distributed`).
    Distributed,
}

/// The verdict for one file.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Verdict {
    pub file: String,
    pub runtime: Runtime,
    pub valid: bool,
    pub errors: Vec<String>,
    pub warnings: Vec<Finding>,
}

/// Validate one document for `runtime`. `strict` turns warnings into errors.
pub fn validate_str(content: &str, runtime: Runtime, strict: bool) -> (Vec<String>, Vec<Finding>) {
    validate_str_at(Path::new("<playbook>"), content, runtime, strict)
}

/// [`validate_str`] for the file at `path` (named in `executor:` messages,
/// as `noetl run` names it).
pub fn validate_str_at(path: &Path, content: &str, runtime: Runtime, strict: bool) -> (Vec<String>, Vec<Finding>) {
    let (mut errors, warnings) = match runtime {
        Runtime::Local => validate_local(path, content),
        Runtime::Distributed => validate_distributed(content),
    };
    // `executor:` notes are `Warning:` lines on `noetl run`; strict mode does
    // not refuse them there, so it does not here either.
    let dialect: Vec<&Finding> = warnings.iter().filter(|w| w.rule != RULE_EXECUTOR).collect();
    if strict && !dialect.is_empty() {
        errors.push(format!(
            "strict mode refuses {} warning(s): {}",
            dialect.len(),
            dialect.iter().map(|w| w.to_string()).collect::<Vec<_>>().join("; ")
        ));
    }
    (errors, warnings)
}

/// The local runtime's verdict: the same preflight `noetl run --runtime
/// local` makes before its first step
/// ([`crate::playbook_runner::preflight_local`]): the loader, the deprecated
/// `case:` route checks, the loop fan-in check and the `executor:`
/// requirements.
pub fn validate_local(path: &Path, content: &str) -> (Vec<String>, Vec<Finding>) {
    let executor_finding = |message: String| Finding {
        rule: RULE_EXECUTOR,
        step: None,
        path: "executor".to_string(),
        message,
    };
    match crate::playbook_runner::preflight_local(path, content) {
        Ok(pre) => {
            let mut warnings = pre.playbook.warnings;
            warnings.extend(pre.executor_warnings.into_iter().map(executor_finding));
            (Vec::new(), warnings)
        }
        Err(f) => {
            let mut warnings = f.warnings;
            warnings.extend(f.executor_warnings.into_iter().map(executor_finding));
            (f.errors, warnings)
        }
    }
}

/// The server's verdict on a document: errors and warnings.
pub fn validate_distributed(content: &str) -> (Vec<String>, Vec<Finding>) {
    let raw: Value = match serde_yaml::from_str(content) {
        Ok(v) => v,
        Err(e) => return (vec![format!("Parse error: {e}")], Vec::new()),
    };
    let mut errors = cli_only_kind_errors(&raw);
    // Retired kinds decode, so the parse above would accept `kind: iterator`.
    // Server 4.x refuses them after the parse; do the same here.
    errors.extend(retired_kind_errors(&raw));
    let core_warnings = match parse_playbook_with(content, &ParseOptions::default()) {
        Ok(parsed) => parsed.warnings,
        Err(e) => {
            errors.push(e.to_string());
            playbook_warnings(&raw)
        }
    };
    let warnings = core_warnings.into_iter().map(Finding::from).collect();
    (errors, warnings)
}

/// `kind 'provider' runs only on the local CLI runtime; the server rejects it`,
/// one per step (or pipeline task) using a CLI-only kind.
fn cli_only_kind_errors(raw: &Value) -> Vec<String> {
    let local_only = local_only_kinds();
    let mut out = Vec::new();
    let Some(Value::Sequence(steps)) = raw.get("workflow") else {
        return out;
    };
    for (i, step) in steps.iter().enumerate() {
        let label = super::step_label(step, i);
        let mut check = |spec: &Value, at: String| {
            if let Some(kind) = spec.get("kind").and_then(Value::as_str) {
                if local_only.iter().any(|k| k == kind) {
                    out.push(format!(
                        "step '{label}': {at}: kind '{kind}' runs only on the local CLI runtime; the server rejects it"
                    ));
                }
            }
        };
        match step.get("tool") {
            Some(t @ Value::Mapping(_)) => check(t, format!("workflow[{i}].tool")),
            Some(Value::Sequence(items)) => {
                for (j, item) in items.iter().enumerate() {
                    let at = format!("workflow[{i}].tool[{j}]");
                    if item.get("kind").is_some() {
                        check(item, at);
                    } else if let Some(m) = item.as_mapping() {
                        for v in m.values() {
                            check(v, at.clone());
                        }
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Retired tool kinds in `raw`, in the server's admission wording.
///
/// The core parser still decodes a retired kind, and server 4.x refuses it
/// afterwards. This is that refusal: one error when any authored `tool.kind`
/// — a step tool, either pipeline shape, a nested `steps:` block, or a
/// top-level `workbook[].tool`, referenced or not — is one
/// [`ToolKind::retirement`](noetl_orchestrate_core::playbook::ToolKind::retirement)
/// names. Each offender is [`ToolKind::admission_error`] so the step and the
/// migration hint match the core; the whole line matches what registration
/// prints (`retired tool kind(s): … Valid kinds: …`). Unknown and gated kinds
/// are left to the parser, and CLI-only kinds to [`cli_only_kind_errors`].
pub(crate) fn retired_kind_errors(raw: &Value) -> Vec<String> {
    use noetl_orchestrate_core::playbook::{ToolKind, ToolKindGates};

    let gates = ToolKindGates::current();
    let mut found = Vec::new();
    if let Some(workflow) = raw.get("workflow") {
        collect_tool_kinds(workflow, None, &mut found);
    }
    collect_workbook_tool_kinds(raw, &mut found);

    let mut messages: Vec<String> = found
        .into_iter()
        .filter_map(|(step, kind)| {
            let kind = ToolKind::parse_ungated(&kind)?;
            // `retirement()` is the oracle. A kind it does not retire is not
            // this function's to refuse.
            kind.retirement()?;
            kind.admission_error(&step, gates)
        })
        .collect();
    messages.dedup();
    if messages.is_empty() {
        return Vec::new();
    }
    // Admission messages end in a full stop; drop it so the join does not
    // print "..", the same trim the server applies.
    let bad = messages
        .iter()
        .map(|m| m.trim_end_matches('.'))
        .collect::<Vec<_>>()
        .join("; ");
    vec![format!(
        "retired tool kind(s): {bad}. Valid kinds: {}.",
        ToolKind::valid_set()
    )]
}

/// Every `(label, kind)` under `node`, labelled with the step — or, for a
/// pipeline item, the item's own name or label key.
fn collect_tool_kinds(node: &Value, step: Option<String>, out: &mut Vec<(String, String)>) {
    let mut blocks = Vec::new();
    collect_tool_blocks(node, step, &mut blocks);
    for (label, block) in blocks {
        if let Some(k) = block.get("kind").and_then(Value::as_str) {
            out.push((label, k.to_string()));
        }
    }
}

pub(crate) fn collect_tool_blocks<'a>(node: &'a Value, step: Option<String>, out: &mut Vec<(String, &'a Value)>) {
    match node {
        Value::Mapping(map) => {
            let here = node
                .get("step")
                .or_else(|| node.get("name"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .or(step);
            if let Some(tool) = node.get("tool") {
                collect_one_tool_blocks(tool, here.clone(), out);
            }
            for v in map.values() {
                collect_tool_blocks(v, here.clone(), out);
            }
        }
        Value::Sequence(seq) => {
            for v in seq {
                collect_tool_blocks(v, step.clone(), out);
            }
        }
        _ => {}
    }
}

/// The tool block(s) of one `tool:` value, in every shape the DSL accepts:
/// a mapping, a flat pipeline item (`{name, kind}`), or a nested
/// label-as-key item (`{label: {kind}}`).
fn collect_one_tool_blocks<'a>(tool: &'a Value, here: Option<String>, out: &mut Vec<(String, &'a Value)>) {
    let has_kind = |v: &Value| v.get("kind").is_some();
    let fallback = || here.clone().unwrap_or_else(|| "<unnamed>".to_string());
    match tool {
        Value::Sequence(items) => {
            for item in items {
                let Some(map) = item.as_mapping() else {
                    continue;
                };
                let nested: Vec<(String, &Value)> = if has_kind(item) {
                    Vec::new()
                } else {
                    map.iter()
                        .filter(|(_, spec)| spec.is_mapping() && has_kind(spec))
                        .map(|(label, spec)| {
                            let label = label.as_str().map(str::to_string).unwrap_or_else(fallback);
                            (label, spec)
                        })
                        .collect()
                };
                if nested.is_empty() {
                    let label = item
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(fallback);
                    out.push((label, item));
                } else {
                    out.extend(nested);
                }
            }
        }
        Value::Mapping(_) => out.push((fallback(), tool)),
        _ => {}
    }
}

/// Kinds of every top-level `workbook[].tool`. A `kind: workbook` step is
/// replaced at execute by that task's tool, so a retired kind there is refused
/// whether or not a step references the task.
fn collect_workbook_tool_kinds(yaml: &Value, out: &mut Vec<(String, String)>) {
    let Some(Value::Sequence(tasks)) = yaml.get("workbook") else {
        return;
    };
    for task in tasks {
        let Some(tool) = task.get("tool") else {
            continue;
        };
        let name = task.get("name").and_then(Value::as_str).unwrap_or("<unnamed>");
        let mut blocks = Vec::new();
        collect_one_tool_blocks(tool, Some(format!("workbook.{name}")), &mut blocks);
        for (label, block) in blocks {
            if let Some(k) = block.get("kind").and_then(Value::as_str) {
                out.push((label, k.to_string()));
            }
        }
    }
}

/// A path to give a verdict on, or a directory-walk problem to report as an
/// invalid entry (never skipped, so a broken file cannot turn a run green).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Candidate {
    /// A file to validate.
    File(PathBuf),
    /// A path the walk could not classify: an unreadable directory or entry,
    /// or a `*.yaml` file that cannot be read or is not well-formed YAML.
    Broken(PathBuf, String),
}

/// Expand the command-line paths: files as given, directories walked for
/// `*.yaml` / `*.yml` files that are playbooks.
///
/// From a directory, a well-formed YAML file whose `kind` is not `Playbook`
/// (a manifest, a multi-document file) is skipped; a file that cannot be read
/// or does not parse as YAML is returned as [`Candidate::Broken`], because it
/// may well be a playbook with a syntax error.
pub fn expand_paths(paths: &[PathBuf]) -> Vec<Candidate> {
    let mut out = Vec::new();
    for p in paths {
        if p.is_dir() {
            walk(p, &mut HashSet::new(), &mut out);
        } else {
            out.push(Candidate::File(p.clone()));
        }
    }
    out
}

/// Walk `dir` recursively. Symlinked directories are followed, but each real
/// directory is walked once: `visited` holds the canonical path of every
/// directory entered, so a symlink to the directory itself or to an ancestor
/// (a cycle) is not walked again instead of recursing until the stack or the
/// path length gives out.
fn walk(dir: &Path, visited: &mut HashSet<PathBuf>, out: &mut Vec<Candidate>) {
    match std::fs::canonicalize(dir) {
        Ok(real) => {
            if !visited.insert(real) {
                return;
            }
        }
        Err(e) => {
            out.push(Candidate::Broken(
                dir.to_path_buf(),
                format!("cannot resolve directory: {e}"),
            ));
            return;
        }
    }
    let read = match std::fs::read_dir(dir) {
        Ok(r) => r,
        Err(e) => {
            out.push(Candidate::Broken(
                dir.to_path_buf(),
                format!("cannot read directory: {e}"),
            ));
            return;
        }
    };
    let mut entries = Vec::new();
    for e in read {
        match e {
            Ok(e) => entries.push(e.path()),
            Err(e) => out.push(Candidate::Broken(
                dir.to_path_buf(),
                format!("cannot read a directory entry: {e}"),
            )),
        }
    }
    entries.sort();
    for p in entries {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        if name.starts_with('.') || name == "target" || name == "node_modules" {
            continue;
        }
        if p.is_dir() {
            walk(&p, visited, out);
        } else if matches!(p.extension().and_then(|e| e.to_str()), Some("yaml" | "yml")) {
            match classify_yaml_file(&p) {
                Ok(true) => out.push(Candidate::File(p)),
                Ok(false) => {}
                Err(why) => out.push(Candidate::Broken(p, why)),
            }
        }
    }
}

/// `Ok(true)`: a playbook; `Ok(false)`: well-formed YAML that is not one
/// (another `kind`, or several documents, which the parser does not take as a
/// playbook); `Err`: unreadable, or not well-formed YAML.
fn classify_yaml_file(p: &Path) -> std::result::Result<bool, String> {
    use serde::Deserialize;
    let text = std::fs::read_to_string(p).map_err(|e| format!("cannot read file: {e}"))?;
    let mut docs = Vec::new();
    for doc in serde_yaml::Deserializer::from_str(&text) {
        docs.push(Value::deserialize(doc).map_err(|e| format!("not well-formed YAML: {e}"))?);
    }
    if docs.len() != 1 {
        return Ok(false);
    }
    // A custom-tagged `kind` key is the field, as in the core (review r7 #2).
    let mut doc = docs.swap_remove(0);
    super::normalize_outer_keys(&mut doc);
    Ok(doc.get("kind").and_then(Value::as_str) == Some("Playbook"))
}

/// Validate every file and print the verdicts. Errors (non-zero exit) when any
/// file is invalid.
pub fn run(paths: &[PathBuf], runtime: Runtime, json: bool, strict: bool) -> Result<()> {
    let strict = strict || crate::local_dialect::strict_from_env();
    let files = expand_paths(paths);
    if files.is_empty() {
        anyhow::bail!("no playbook files found in {}", describe_paths(paths));
    }
    let mut verdicts = Vec::with_capacity(files.len());
    for c in &files {
        let (f, (errors, warnings)) = match c {
            Candidate::File(f) => (
                f,
                match std::fs::read_to_string(f) {
                    Ok(text) => validate_str_at(f, &text, runtime, strict),
                    Err(e) => (vec![format!("cannot read file: {e}")], Vec::new()),
                },
            ),
            Candidate::Broken(f, why) => (f, (vec![why.clone()], Vec::new())),
        };
        verdicts.push(Verdict {
            file: f.display().to_string(),
            runtime,
            valid: errors.is_empty(),
            errors,
            warnings,
        });
    }
    let invalid = verdicts.iter().filter(|v| !v.valid).count();
    if json {
        println!("{}", serde_json::to_string_pretty(&verdicts)?);
    } else {
        for v in &verdicts {
            println!("{} {}", if v.valid { "ok  " } else { "FAIL" }, v.file);
            for e in &v.errors {
                for (i, line) in e.lines().enumerate() {
                    println!("{}{}", if i == 0 { "  error: " } else { "    " }, line);
                }
            }
            for w in &v.warnings {
                println!("  {} {}", crate::local_dialect::WARNING_PREFIX, w);
            }
        }
        println!(
            "{} file(s), runtime {}: {} valid, {} invalid",
            verdicts.len(),
            match runtime {
                Runtime::Local => "local",
                Runtime::Distributed => "distributed",
            },
            verdicts.len() - invalid,
            invalid
        );
    }
    if invalid > 0 {
        anyhow::bail!("{invalid} of {} playbook(s) failed validation", verdicts.len());
    }
    Ok(())
}

fn describe_paths(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: {name: t}\n";

    #[test]
    fn case_is_a_warning_locally_and_an_error_on_the_server() {
        let doc = format!(
            "{HEAD}workflow:\n  - step: start\n    tool: {{kind: noop}}\n    case:\n      - when: '{{{{ true }}}}'\n        then: [{{step: start}}]\n"
        );
        let (le, lw) = validate_str(&doc, Runtime::Local, false);
        assert!(le.is_empty(), "{le:?}");
        assert_eq!(lw.len(), 1);
        let (de, _) = validate_str(&doc, Runtime::Distributed, false);
        assert!(de.iter().any(|e| e.contains("'case' blocks are not allowed")), "{de:?}");
        let (se, _) = validate_str(&doc, Runtime::Local, true);
        assert!(!se.is_empty(), "strict refuses the warning");
    }

    #[test]
    fn provider_is_local_only() {
        let doc =
            format!("{HEAD}workflow:\n  - step: start\n    tool: {{kind: provider, provider: gcp, action: noop}}\n");
        let (le, _) = validate_str(&doc, Runtime::Local, false);
        assert!(le.is_empty(), "{le:?}");
        let (de, _) = validate_str(&doc, Runtime::Distributed, false);
        assert!(
            de[0].contains("kind 'provider' runs only on the local CLI runtime; the server rejects it"),
            "{de:?}"
        );
    }

    /// Codex r4 finding 3: `--runtime local` runs the same preflight as
    /// `noetl run`, so what run refuses after loading (a `case:` route to an
    /// unknown step, `executor:` requirements the local runtime lacks) is
    /// invalid here too, with run's own messages.
    #[test]
    fn local_validation_refuses_what_run_refuses_after_loading() {
        for (name, body, needle) in [
            (
                "case-route-unknown-step",
                "workflow:\n  - step: start\n    tool: {kind: noop}\n    case:\n      - when: '{{ true }}'\n        then: [{step: nope}]\n",
                "references unknown step 'nope'",
            ),
            (
                "case-then-pipe",
                "workflow:\n  - step: start\n    tool: {kind: noop}\n    case:\n      - when: '{{ true }}'\n        then:\n          next: [{step: start}]\n          pipe: [a]\n",
                "`pipe` inside `case:` cannot run in the local runtime",
            ),
            (
                "executor-distributed-profile",
                "executor: {profile: distributed}\nworkflow:\n  - step: start\n    tool: {kind: noop}\n",
                "requires distributed runtime (executor.profile: distributed)",
            ),
            (
                "executor-missing-tool",
                "executor: {profile: local, requires: {tools: [snowflake]}}\nworkflow:\n  - step: start\n    tool: {kind: noop}\n",
                "requires tool 'snowflake' which is not supported by local runtime",
            ),
            (
                "executor-missing-feature",
                "executor: {profile: local, requires: {features: [teleport]}}\nworkflow:\n  - step: start\n    tool: {kind: noop}\n",
                "requires feature 'teleport' which is not supported by local runtime",
            ),
        ] {
            let doc = format!("{HEAD}{body}");
            let (errors, _) = validate_str_at(Path::new("pb.yaml"), &doc, Runtime::Local, false);
            assert!(errors.iter().any(|e| e.contains(needle)), "{name}: {errors:?}");
            // The same refusal `noetl run` makes, from the same function.
            let run = crate::playbook_runner::preflight_local(Path::new("pb.yaml"), &doc)
                .err()
                .unwrap_or_else(|| panic!("{name}: run's preflight accepted it"));
            assert!(run.message.contains(needle), "{name}: {}", run.message);
        }
    }

    /// `executor:` notes are warnings (rule `executor`) and, as on `noetl run
    /// --strict`, strict mode does not refuse them.
    #[test]
    fn executor_notes_are_warnings_strict_does_not_refuse() {
        let doc = format!("{HEAD}executor: {{profile: warp}}\nworkflow:\n  - step: start\n    tool: {{kind: noop}}\n");
        for strict in [false, true] {
            let (errors, warnings) = validate_str(&doc, Runtime::Local, strict);
            assert!(errors.is_empty(), "strict={strict}: {errors:?}");
            assert!(
                warnings
                    .iter()
                    .any(|w| w.rule == RULE_EXECUTOR && w.message.contains("Unknown executor profile 'warp'")),
                "{warnings:?}"
            );
        }
    }

    /// Review r2: a symlink to the directory itself and one to an ancestor
    /// do not make the walk recurse; every playbook is still found, once.
    #[cfg(unix)]
    #[test]
    fn directory_walk_survives_symlink_cycles() {
        let root = tempfile::tempdir().unwrap();
        let sub = root.path().join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let pb = format!("{HEAD}workflow:\n  - step: start\n    tool: {{kind: noop}}\n");
        std::fs::write(root.path().join("a.yaml"), &pb).unwrap();
        std::fs::write(sub.join("b.yaml"), &pb).unwrap();
        std::os::unix::fs::symlink(&sub, sub.join("self")).unwrap();
        std::os::unix::fs::symlink(root.path(), sub.join("up")).unwrap();

        let found = expand_paths(&[root.path().to_path_buf()]);
        let names: Vec<String> = found
            .iter()
            .map(|c| match c {
                Candidate::File(p) => p.file_name().unwrap().to_string_lossy().into_owned(),
                Candidate::Broken(p, why) => panic!("{}: {why}", p.display()),
            })
            .collect();
        assert_eq!(names, vec!["a.yaml", "b.yaml"], "{found:?}");
    }

    /// Server 4.x refuses a retired kind. The message is the core's
    /// `ToolKind::admission_error` (step + migration hint), wrapped the way
    /// registration wraps it.
    #[test]
    fn a_retired_kind_is_refused_with_the_core_hint() {
        use noetl_orchestrate_core::playbook::{ToolKind, ToolKindGates};

        let doc = format!("{HEAD}workflow:\n  - step: start\n    tool: {{kind: iterator}}\n");
        let (errors, _) = validate_str(&doc, Runtime::Distributed, false);
        assert_eq!(errors.len(), 1, "{errors:?}");
        let hint = ToolKind::Iterator
            .admission_error("start", ToolKindGates::OFF)
            .expect("iterator is retired");
        assert!(
            errors[0].contains(hint.trim_end_matches('.')),
            "core admission error missing from {errors:?}"
        );
        assert!(errors[0].starts_with("retired tool kind(s): "), "{errors:?}");
        assert!(!errors[0].contains(".."), "{errors:?}");
        assert!(!errors[0].contains("unknown tool kind"), "{errors:?}");
        let valid = errors[0].split("Valid kinds: ").nth(1).expect("valid set");
        assert!(
            !valid.split(", ").any(|k| k.trim_end_matches('.') == "iterator"),
            "{valid}"
        );

        // Every kind `retirement()` names is refused, and the hint is the one
        // core gives. A live kind is not.
        for k in ToolKind::ALL.iter().filter(|k| k.retirement().is_some()) {
            let doc = format!("{HEAD}workflow:\n  - step: s\n    tool: {{kind: {k}}}\n");
            let (errors, _) = validate_str(&doc, Runtime::Distributed, false);
            let hint = k.retirement().unwrap();
            assert!(
                errors
                    .iter()
                    .any(|e| e.contains(hint) && e.contains("retired tool kind")),
                "{k}: {errors:?}"
            );
        }
        let live = format!("{HEAD}workflow:\n  - step: start\n    tool: {{kind: noop}}\n");
        let (errors, _) = validate_str(&live, Runtime::Distributed, false);
        assert!(errors.is_empty(), "{errors:?}");
    }

    /// Retired kinds are found in the shapes the server walks: a nested
    /// pipeline item, a workbook task (referenced or not), and a workbook
    /// task written as a pipeline. Two retired kinds are one error.
    #[test]
    fn retired_kinds_are_found_in_pipelines_and_workbook_tools() {
        let cases = [
            (
                "nested pipeline item",
                "workflow:\n  - step: s\n    tool:\n      - fetch:\n          kind: gcs\n      - shape:\n          kind: python\n",
                "step 'fetch'",
            ),
            (
                "workbook task",
                "workbook:\n  - name: load\n    tool:\n      kind: snowflake_transfer\nworkflow:\n  - step: start\n    tool:\n      kind: workbook\n      name: load\n",
                "step 'workbook.load'",
            ),
            (
                "unreferenced workbook task",
                "workbook:\n  - name: load\n    tool:\n      kind: iterator\nworkflow:\n  - step: start\n    tool: {kind: noop}\n",
                "step 'workbook.load'",
            ),
            (
                "workbook task written as a nested pipeline",
                "workbook:\n  - name: load\n    tool:\n      - pull:\n          kind: secrets\nworkflow:\n  - step: start\n    tool: {kind: noop}\n",
                "step 'pull'",
            ),
        ];
        for (what, body, label) in cases {
            let doc = format!("{HEAD}{body}");
            let (errors, _) = validate_str(&doc, Runtime::Distributed, false);
            assert!(
                errors
                    .iter()
                    .any(|e| e.contains("retired tool kind") && e.contains(label)),
                "{what}: {errors:?}"
            );
            assert!(errors.iter().all(|e| !e.contains("..")), "{what}: {errors:?}");
        }

        let both = format!(
            "{HEAD}workflow:\n  - step: start\n    tool: {{kind: noop}}\n  - step: a\n    tool: {{kind: iterator}}\n  - step: b\n    tool: {{kind: secrets}}\n"
        );
        let (errors, _) = validate_str(&both, Runtime::Distributed, false);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("use `loop:` on the step"), "{errors:?}");
        assert!(errors[0].contains("use a `keychain:` entry"), "{errors:?}");
        assert!(errors[0].contains("; "), "{errors:?}");
    }

    /// An unknown kind stays the parser's error. It is not reported as retired.
    #[test]
    fn an_unknown_kind_is_not_reported_as_retired() {
        let doc = format!("{HEAD}workflow:\n  - step: start\n    tool: {{kind: not_a_kind}}\n");
        let (errors, _) = validate_str(&doc, Runtime::Distributed, false);
        assert!(errors.iter().all(|e| !e.contains("retired tool kind")), "{errors:?}");
        assert!(!errors.is_empty(), "{errors:?}");
    }

    /// The distributed capability list must not advertise a retired kind.
    /// `ToolKind::retirement` is the oracle, not a second copy of the names.
    #[test]
    fn distributed_capabilities_advertise_no_retired_kind() {
        use noetl_orchestrate_core::playbook::ToolKind;
        let tools = noetl_executor::playbook::RuntimeCapabilities::distributed().tools;
        assert!(!tools.iter().any(|t| t == "iterator"));
        for tool in &tools {
            if let Some(kind) = ToolKind::parse_ungated(tool) {
                assert!(
                    kind.retirement().is_none(),
                    "distributed runtime advertises retired kind {tool}: {}",
                    kind.retirement().unwrap()
                );
            }
        }
    }
}
