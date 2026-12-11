//! Signed bundles through the real binary: `noetl key new --publisher`,
//! `noetl compile --sign`, `noetl bundle sign`, and the trust policy
//! (`--trusted-keys`, `--require-signed`) on run and plugin install.
#![cfg(unix)]

use std::path::Path;
use std::process::{Command, Output};

fn noetl(home: &Path, cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_noetl"))
        .args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .env_remove("NOETL_TRUSTED_KEYS")
        .env_remove("NOETL_REQUIRE_SIGNED")
        .env_remove("NOETL_PLUGIN_HOME")
        .env_remove("NOETL_PLUGIN_PATH")
        .output()
        .expect("run noetl")
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

const FLOW: &str = "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: flow\n  version: 1.0.0\nworkflow:\n  - step: start\n    tool: { kind: shell, cmds: [ \"echo signed-ok\" ] }\n";

fn id_of(h: &Path, w: &Path, key: &str) -> String {
    let o = noetl(h, w, &["key", "id", key]);
    assert!(o.status.success(), "{}", text(&o));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

#[test]
fn sign_verify_and_trust() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let (h, w) = (home.path(), work.path());
    std::fs::write(w.join("flow.yaml"), FLOW).unwrap();
    for k in ["a.key", "b.key"] {
        let o = noetl(h, w, &["key", "new", "--publisher", "-o", k]);
        assert!(o.status.success(), "{}", text(&o));
    }
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(w.join("a.key")).unwrap().permissions().mode() & 0o777,
        0o600
    );
    // Never over an existing key.
    assert!(!noetl(h, w, &["key", "new", "--publisher", "-o", "a.key"])
        .status
        .success());
    let (a, b) = (id_of(h, w, "a.key"), id_of(h, w, "b.key"));
    assert!(a.starts_with("np-") && a != b);
    std::fs::write(w.join("trust-a"), format!("# release key\n{a}\n")).unwrap();
    std::fs::write(w.join("trust-b"), format!("{b}\n")).unwrap();

    let o = noetl(h, w, &["compile", "flow.yaml", "-o", "signed.noetl", "--sign", "a.key"]);
    assert!(o.status.success(), "{}", text(&o));
    let o = noetl(h, w, &["compile", "flow.yaml", "-o", "plain.noetl", "-q"]);
    assert!(o.status.success(), "{}", text(&o));
    let o = noetl(h, w, &["bundle", "inspect", "signed.noetl"]);
    assert!(text(&o).contains(&format!("signed:    {a}")), "{}", text(&o));
    // Same id signed or not: the signature covers the manifest.
    let id = |f: &str| {
        let o = noetl(h, w, &["bundle", "inspect", f, "--json"]);
        let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
        v["id"].as_str().unwrap().to_string()
    };
    assert_eq!(id("signed.noetl"), id("plain.noetl"));

    let run = |f: &str, extra: &[&str]| {
        let mut args = vec!["run", f, "-r", "local", "--json"];
        args.extend_from_slice(extra);
        noetl(h, w, &args)
    };
    // No policy: both run.
    assert!(run("signed.noetl", &[]).status.success());
    assert!(run("plain.noetl", &[]).status.success());
    // Trusted signer runs; another signer is refused.
    let o = run("signed.noetl", &["--trusted-keys", "trust-a", "--require-signed"]);
    assert!(o.status.success() && text(&o).contains("signed-ok"), "{}", text(&o));
    let o = run("signed.noetl", &["--trusted-keys", "trust-b"]);
    assert!(
        !o.status.success() && text(&o).contains("not in the trusted keys"),
        "{}",
        text(&o)
    );
    // Unsigned: refused whenever keys are trusted (a stripped signature must
    // not make a signed bundle runnable).
    let o = run("plain.noetl", &["--trusted-keys", "trust-a"]);
    assert!(
        !o.status.success() && text(&o).contains("is not signed"),
        "{}",
        text(&o)
    );
    // A trusted-keys file naming nobody is an error.
    std::fs::write(w.join("trust-none"), "# nobody\n").unwrap();
    let o = run("signed.noetl", &["--trusted-keys", "trust-none"]);
    assert!(
        !o.status.success() && text(&o).contains("lists no publisher ids"),
        "{}",
        text(&o)
    );
    let o = run("plain.noetl", &["--trusted-keys", "trust-a", "--require-signed"]);
    assert!(
        !o.status.success() && text(&o).contains("is not signed"),
        "{}",
        text(&o)
    );
    let o = run("plain.noetl", &["--require-signed"]);
    assert!(
        !o.status.success() && text(&o).contains("needs --trusted-keys"),
        "{}",
        text(&o)
    );

    // `bundle sign` signs in place; re-signing replaces the signer.
    let o = noetl(h, w, &["bundle", "sign", "plain.noetl", "--key", "b.key"]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(run("plain.noetl", &["--trusted-keys", "trust-b", "--require-signed"])
        .status
        .success());

    // A tampered signature is refused with no policy at all.
    let mut bytes = std::fs::read(w.join("signed.noetl")).unwrap();
    let at = bytes.windows(12).position(|x| x == b"\"signature\":").unwrap() + 20;
    bytes[at] = if bytes[at] == b'A' { b'B' } else { b'A' };
    std::fs::write(w.join("tampered.noetl"), &bytes).unwrap();
    let o = run("tampered.noetl", &[]);
    assert!(!o.status.success() && text(&o).contains("signature"), "{}", text(&o));

    // Env policy applies to plugin install.
    let o = Command::new(env!("CARGO_BIN_EXE_noetl"))
        .args(["plugin", "install", "signed.noetl"])
        .current_dir(w)
        .env("HOME", h)
        .env("NOETL_TRUSTED_KEYS", w.join("trust-b"))
        .output()
        .unwrap();
    assert!(
        !o.status.success() && text(&o).contains("not in the trusted keys"),
        "{}",
        text(&o)
    );

    // An unreadable env policy fails closed, also for a signed bundle.
    for (k, v) in [("NOETL_TRUSTED_KEYS", "missing"), ("NOETL_REQUIRE_SIGNED", "1")] {
        let o = Command::new(env!("CARGO_BIN_EXE_noetl"))
            .args(["plugin", "install", "signed.noetl"])
            .current_dir(w)
            .env("HOME", h)
            .env_remove("NOETL_TRUSTED_KEYS")
            .env(k, v)
            .output()
            .unwrap();
        assert!(
            !o.status.success() && text(&o).contains("trust settings are invalid"),
            "{k}: {}",
            text(&o)
        );
    }

    // A key file others can read is refused.
    std::fs::set_permissions(w.join("a.key"), std::fs::Permissions::from_mode(0o644)).unwrap();
    let o = noetl(h, w, &["bundle", "sign", "plain.noetl", "--key", "a.key"]);
    assert!(!o.status.success() && text(&o).contains("chmod 600"), "{}", text(&o));
}
