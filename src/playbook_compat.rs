//! Small YAML-level compatibility checks applied before a playbook is
//! submitted.
//!
//! - [`ensure_distributed_allowed`]: refuse to submit a playbook that declares
//!   `executor.profile: local` to the distributed runtime (the reverse of the
//!   local runtime's `executor.profile: distributed` check), or that uses a
//!   tool kind the server has retired.
//!
//! `tool: { kind: shell, command: ... }` needs no shim: the local runtime parses
//! `command` natively as one process (noetl/tools#126, see
//! `noetl_executor::tools_bridge::shell_processes`).

use anyhow::{bail, Result};
use serde_yaml::Value;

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
    // The same refusal `noetl dsl validate --runtime distributed` prints, so a
    // file submitted with `noetl run --runtime distributed` fails here instead
    // of at the server.
    if let Some(err) = crate::dsl::validate::retired_kind_errors(doc).into_iter().next() {
        bail!("{err}");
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

    #[test]
    fn distributed_refuses_a_retired_kind_before_submit() {
        let doc = parse("workflow:\n  - step: walk\n    tool: {kind: iterator}\n");
        let err = ensure_distributed_allowed(&doc, "p.yaml").unwrap_err().to_string();
        assert!(err.contains("retired tool kind"), "{err}");
        assert!(err.contains("step 'walk'"), "{err}");
        assert!(err.contains("use `loop:` on the step"), "{err}");
    }

    #[test]
    fn local_profile_is_reported_ahead_of_a_retired_kind() {
        let doc = parse("executor: {profile: local}\nworkflow:\n  - step: walk\n    tool: {kind: iterator}\n");
        let err = ensure_distributed_allowed(&doc, "p.yaml").unwrap_err().to_string();
        assert!(err.contains("executor.profile: local"), "{err}");
        assert!(!err.contains("retired tool kind"), "{err}");
    }
}
