//! Small YAML-level compatibility shims applied before a playbook is
//! deserialized into the typed model, so the parser itself stays untouched.
//!
//! - [`normalize_shell_command_alias`]: `tool: { kind: shell, command: ... }`
//!   is accepted as an alias for `cmds`. Without it the local runtime's
//!   `Tool::Shell` (whose `cmds` defaults to empty) silently ran nothing.
//! - [`ensure_distributed_allowed`]: refuse to submit a playbook that declares
//!   `executor.profile: local` to the distributed runtime (the reverse of the
//!   local runtime's `executor.profile: distributed` check).

use anyhow::{bail, Result};
use serde_yaml::Value;

/// Rewrite every `kind: shell` mapping under `workflow` that has `command` and
/// no `cmds` so that `command` becomes `cmds`. A mapping with both is an error
/// naming the step, since it is ambiguous which one should run.
pub fn normalize_shell_command_alias(doc: &mut Value) -> Result<()> {
    if let Some(workflow) = doc.get_mut("workflow") {
        walk(workflow, None)?;
    }
    Ok(())
}

fn walk(value: &mut Value, step: Option<&str>) -> Result<()> {
    match value {
        Value::Mapping(map) => {
            let step_name = map.get("step").and_then(Value::as_str).map(str::to_string);
            let step = step_name.as_deref().or(step);

            if map.get("kind").and_then(Value::as_str) == Some("shell") && map.contains_key("command") {
                if map.contains_key("cmds") {
                    bail!(
                        "step `{}`: shell tool sets both `command` and `cmds`; use only one \
                         (`command` is an alias for `cmds`)",
                        step.unwrap_or("?")
                    );
                }
                if let Some(cmd) = map.remove("command") {
                    map.insert(Value::from("cmds"), cmd);
                }
            }

            for (_, child) in map.iter_mut() {
                walk(child, step)?;
            }
        }
        Value::Sequence(seq) => {
            for child in seq.iter_mut() {
                walk(child, step)?;
            }
        }
        Value::Tagged(tagged) => walk(&mut tagged.value, step)?,
        _ => {}
    }
    Ok(())
}

/// Fail when a playbook declaring `executor.profile: local` is about to be
/// submitted to the distributed runtime.
pub fn ensure_distributed_allowed(doc: &Value, path: &str) -> Result<()> {
    let profile = doc
        .get("executor")
        .and_then(|e| e.get("profile"))
        .and_then(Value::as_str);
    if profile == Some("local") {
        bail!(
            "Playbook '{}' declares executor.profile: local and must be run with --runtime local\n\
             Use: noetl run {} --runtime local",
            path,
            path
        );
    }
    Ok(())
}

/// Read and parse the playbook at `path`, then apply
/// [`ensure_distributed_allowed`]. Read or YAML errors are propagated (with
/// the path) rather than treated as an empty document, so the guard fails
/// closed instead of letting an unreadable playbook reach submission.
pub fn ensure_distributed_allowed_file(path: &std::path::Path) -> Result<()> {
    use anyhow::Context;
    let display = path.display().to_string();
    let src = std::fs::read_to_string(path).with_context(|| format!("failed to read playbook '{}'", display))?;
    let doc: Value =
        serde_yaml::from_str(&src).with_context(|| format!("failed to parse playbook '{}' as YAML", display))?;
    ensure_distributed_allowed(&doc, &display)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Value {
        serde_yaml::from_str(s).unwrap()
    }

    #[test]
    fn command_becomes_cmds() {
        let mut doc = parse("workflow:\n  - step: start\n    tool: { kind: shell, command: \"echo hi\" }\n");
        normalize_shell_command_alias(&mut doc).unwrap();
        let tool = &doc["workflow"][0]["tool"];
        assert_eq!(tool["cmds"].as_str(), Some("echo hi"));
        assert!(tool.get("command").is_none());
    }

    #[test]
    fn command_list_becomes_cmds_list() {
        let mut doc = parse("workflow:\n  - step: s\n    tool: { kind: shell, command: [a, b] }\n");
        normalize_shell_command_alias(&mut doc).unwrap();
        assert_eq!(doc["workflow"][0]["tool"]["cmds"][1].as_str(), Some("b"));
    }

    #[test]
    fn both_present_is_an_error_naming_the_step() {
        let mut doc = parse("workflow:\n  - step: build\n    tool: { kind: shell, command: a, cmds: [b] }\n");
        let err = normalize_shell_command_alias(&mut doc).unwrap_err().to_string();
        assert!(err.contains("step `build`"), "{err}");
        assert!(err.contains("`command` and `cmds`"), "{err}");
    }

    #[test]
    fn nested_pipeline_tasks_are_normalized() {
        let mut doc = parse(
            r#"
workflow:
  - step: pipe
    tool:
      - name: one
        kind: shell
        command: "echo 1"
      - name: two
        kind: shell
        cmds: ["echo 2"]
"#,
        );
        normalize_shell_command_alias(&mut doc).unwrap();
        let tasks = &doc["workflow"][0]["tool"];
        assert_eq!(tasks[0]["cmds"].as_str(), Some("echo 1"));
        assert!(tasks[0].get("command").is_none());
        assert_eq!(tasks[1]["cmds"][0].as_str(), Some("echo 2"));
    }

    #[test]
    fn nested_error_names_enclosing_step() {
        let mut doc =
            parse("workflow:\n  - step: pipe\n    tool:\n      - { name: t, kind: shell, command: a, cmds: b }\n");
        let err = normalize_shell_command_alias(&mut doc).unwrap_err().to_string();
        assert!(err.contains("step `pipe`"), "{err}");
    }

    #[test]
    fn non_shell_and_outside_workflow_untouched() {
        let src = r#"
workload: { kind: shell, command: keep }
workflow:
  - step: s
    tool: { kind: http, url: "http://x", command: keep }
"#;
        let mut doc = parse(src);
        normalize_shell_command_alias(&mut doc).unwrap();
        assert_eq!(doc, parse(src));
    }

    #[test]
    fn distributed_refused_for_local_profile() {
        let doc = parse("executor: { profile: local }\nworkflow: []\n");
        let err = ensure_distributed_allowed(&doc, "p.yaml").unwrap_err().to_string();
        assert!(
            err.contains("declares executor.profile: local and must be run with --runtime local"),
            "{err}"
        );
    }

    #[test]
    fn distributed_allowed_for_other_profiles() {
        for src in [
            "workflow: []\n",
            "executor: { profile: distributed }\n",
            "executor: { profile: auto }\n",
        ] {
            ensure_distributed_allowed(&parse(src), "p.yaml").unwrap();
        }
    }

    #[test]
    fn distributed_file_guard_fails_closed_on_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.yaml");
        let err = format!("{:#}", ensure_distributed_allowed_file(&path).unwrap_err());
        assert!(err.contains("failed to read playbook"), "{err}");
        assert!(err.contains("missing.yaml"), "{err}");
    }

    #[test]
    fn distributed_file_guard_fails_closed_on_invalid_yaml() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.yaml");
        std::fs::write(&path, "executor: { profile: local\nworkflow: [\n").unwrap();
        let err = format!("{:#}", ensure_distributed_allowed_file(&path).unwrap_err());
        assert!(err.contains("failed to parse playbook"), "{err}");
        assert!(err.contains("bad.yaml"), "{err}");
    }

    #[test]
    fn distributed_file_guard_reads_profile_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("local.yaml");
        std::fs::write(&local, "executor: { profile: local }\nworkflow: []\n").unwrap();
        let err = ensure_distributed_allowed_file(&local).unwrap_err().to_string();
        assert!(err.contains("must be run with --runtime local"), "{err}");

        let ok = dir.path().join("ok.yaml");
        std::fs::write(&ok, "executor: { profile: distributed }\nworkflow: []\n").unwrap();
        ensure_distributed_allowed_file(&ok).unwrap();
    }
}
