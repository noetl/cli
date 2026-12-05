//! `noetl dsl validate`: parse and validate playbooks with the shared core.
//!
//! - `--runtime local` (default): exactly what `noetl run --runtime local`
//!   loads ([`super::load_local`]), including the transition shim and the local
//!   runtime's limits.
//! - `--runtime distributed`: the server's verdict. The document is parsed by
//!   `noetl_orchestrate_core::parse::parse_playbook_with` unchanged, under the
//!   process-wide tool-kind gates (`NOETL_TOOL_KIND_MCP`,
//!   `NOETL_TOOL_KIND_AGENT`), exactly as the server parses it at execute time.
//!   CLI-only kinds and `case:` are therefore errors; the CLI adds a clearer
//!   message in front of the core's own for CLI-only kinds.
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

use super::{load_local, local_only_kinds, Finding};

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
    let (mut errors, warnings) = match runtime {
        Runtime::Local => match load_local(content) {
            Ok(pb) => (Vec::new(), pb.warnings),
            Err(rej) => (rej.errors, rej.warnings),
        },
        Runtime::Distributed => validate_distributed(content),
    };
    if strict && !warnings.is_empty() {
        errors.push(format!(
            "strict mode refuses {} warning(s): {}",
            warnings.len(),
            warnings.iter().map(|w| w.to_string()).collect::<Vec<_>>().join("; ")
        ));
    }
    (errors, warnings)
}

/// The server's verdict on a document: errors and warnings.
pub fn validate_distributed(content: &str) -> (Vec<String>, Vec<Finding>) {
    let raw: Value = match serde_yaml::from_str(content) {
        Ok(v) => v,
        Err(e) => return (vec![format!("Parse error: {e}")], Vec::new()),
    };
    let mut errors = cli_only_kind_errors(&raw);
    let core_warnings = match parse_playbook_with(content, &ParseOptions::default()) {
        Ok(parsed) => parsed.warnings,
        Err(e) => {
            errors.push(e.to_string());
            playbook_warnings(&raw)
        }
    };
    let warnings = core_warnings
        .into_iter()
        .filter(|w| super::keep_warning(&raw, w))
        .map(Finding::from)
        .collect();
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
    Ok(docs.len() == 1 && docs[0].get("kind").and_then(Value::as_str) == Some("Playbook"))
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
                    Ok(text) => validate_str(&text, runtime, strict),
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
}
