//! `noetl provider <verb>` reports the playbook loader's findings exactly as
//! `noetl run --runtime local` does (Codex cli-core r4 finding 5): a
//! `warning[dialect]:` line on stderr by default, nothing under `--json`, and
//! a refusal before any provider call under `--strict` / NOETL_LOCAL_STRICT=1.

use std::path::Path;
use std::process::{Command, Output};

const PLAYBOOK: &str = "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: {name: provider_findings}\nworkflow:\n  \
- step: start\n    tool: {kind: provider, provider: gcp, action: noop, bogus_key: 1}\n";

fn noetl(home: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_noetl"));
    cmd.args(args)
        .env("HOME", home)
        .env("NOETL_LOCAL_DIR", home.join("local"))
        .env_remove("NOETL_LOCAL_STRICT")
        .env_remove("NOETL_SERVER_URL");
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().expect("noetl binary runs")
}

fn setup() -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let pb = dir.path().join("pb.yaml");
    std::fs::write(&pb, PLAYBOOK).unwrap();
    let pb = pb.display().to_string();
    (dir, pb)
}

fn dialect_lines(stderr: &str) -> Vec<&str> {
    stderr.lines().filter(|l| l.starts_with("warning[dialect]:")).collect()
}

#[test]
fn provider_plan_warns_about_an_unknown_provider_key() {
    let (dir, pb) = setup();
    let out = noetl(dir.path(), &["provider", "plan", "--playbook", &pb], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let lines = dialect_lines(&stderr);
    assert!(
        lines.iter().any(|l| l.contains(&pb) && l.contains("bogus_key")),
        "no warning for the unknown provider key:\n{stderr}"
    );

    // `--json` keeps stderr free of dialect warnings, as `noetl run --json`.
    let out = noetl(dir.path(), &["provider", "plan", "--json", "--playbook", &pb], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(dialect_lines(&stderr).is_empty(), "{stderr}");
}

#[test]
fn every_provider_verb_refuses_findings_in_strict_mode() {
    let (dir, pb) = setup();
    // An unroutable endpoint: nothing may be called anyway, the load refuses.
    let endpoint = "http://127.0.0.1:9";
    let verbs: [&[&str]; 4] = [
        &["provider", "plan"],
        &["provider", "drift", "--auth-token", "t", "--endpoint", endpoint],
        &["provider", "orphans", "--endpoint", endpoint],
        &["provider", "adopt", "--auth-token", "t", "--endpoint", endpoint],
    ];
    for verb in verbs {
        for (flag, env) in [(Some("--strict"), None), (None, Some(("NOETL_LOCAL_STRICT", "1")))] {
            let mut args: Vec<&str> = verb.to_vec();
            args.extend(["--playbook", &pb]);
            args.extend(flag);
            let env: Vec<(&str, &str)> = env.into_iter().collect();
            let out = noetl(dir.path(), &args, &env);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{args:?}: strict accepted it:\n{stderr}");
            assert!(
                stderr.contains("error[dialect]:") && stderr.contains("strict mode") && stderr.contains("bogus_key"),
                "{args:?}:\n{stderr}"
            );
            assert!(
                out.stdout.is_empty(),
                "{args:?}: printed a result: {}",
                String::from_utf8_lossy(&out.stdout)
            );
        }
    }
}
