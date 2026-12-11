//! Plugins through the real binary: `noetl plugin install|list|remove`,
//! `noetl run plugin://…`, and `kind: playbook path: plugin://…` from loose
//! YAML and from a compiled bundle.
#![cfg(unix)]

use std::path::Path;
use std::process::{Command, Output};

fn noetl(home: &Path, cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_noetl"))
        .args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .env_remove("NOETL_PLUGIN_HOME")
        .env_remove("NOETL_PLUGIN_PATH")
        .env_remove("NOETL_LOCAL_STRICT")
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

/// Compile a `greeter` plugin at `version` that echoes `version`.
fn greeter(dir: &Path, version: &str) -> String {
    let src = dir.join(format!("src-{version}"));
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("greet.yaml"),
        format!(
            "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: greeter\n  version: {version}\nworkflow:\n  - step: start\n    tool:\n      kind: shell\n      cmds: [ \"echo greeter-{version}\" ]\n"
        ),
    )
    .unwrap();
    let out = dir.join(format!("greeter-{version}.noetl"));
    let o = Command::new(env!("CARGO_BIN_EXE_noetl"))
        .args(["compile", "-q"])
        .arg(src.join("greet.yaml"))
        .arg("-o")
        .arg(&out)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    out.to_string_lossy().into_owned()
}

const PARENT: &str = "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: parent\nworkflow:\n  - step: start\n    next:\n      - step: call\n  - step: call\n    tool:\n      kind: playbook\n      path: plugin://greeter@^1\n      return_result: true\n";

#[test]
fn install_run_pin_and_remove() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let (h, w) = (home.path(), work.path());
    for v in ["1.0.0", "1.2.0", "2.0.0"] {
        let f = greeter(w, v);
        let o = noetl(h, w, &["plugin", "install", &f]);
        assert!(o.status.success(), "{}", text(&o));
    }
    assert!(h.join(".noetl/plugins/greeter/1.2.0/greeter-1.2.0.noetl").is_file());

    // Installing the same bytes again is a no-op; different bytes need --force.
    let o = noetl(
        h,
        w,
        &["plugin", "install", &format!("{}/greeter-1.2.0.noetl", w.display())],
    );
    assert!(
        o.status.success() && text(&o).contains("already installed"),
        "{}",
        text(&o)
    );
    // Different bytes under an installed version need --force.
    let other = w.join("other");
    std::fs::create_dir_all(&other).unwrap();
    let imposter = greeter(&other, "1.2.0");
    std::fs::write(
        other.join("src-1.2.0/greet.yaml"),
        std::fs::read_to_string(other.join("src-1.2.0/greet.yaml"))
            .unwrap()
            .replace("echo greeter", "echo imposter"),
    )
    .unwrap();
    let o = Command::new(env!("CARGO_BIN_EXE_noetl"))
        .args(["compile", "-q", "src-1.2.0/greet.yaml", "-o"])
        .arg(&imposter)
        .current_dir(&other)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let o = noetl(h, w, &["plugin", "install", &imposter]);
    assert!(!o.status.success() && text(&o).contains("--force"), "{}", text(&o));
    let o = noetl(h, w, &["plugin", "install", "--force", &imposter]);
    assert!(o.status.success(), "{}", text(&o));
    let o = noetl(h, w, &["run", "plugin://greeter@=1.2.0", "-r", "local", "--json"]);
    assert!(text(&o).contains("imposter-1.2.0"), "{}", text(&o));
    let o = noetl(
        h,
        w,
        &[
            "plugin",
            "install",
            "--force",
            &format!("{}/greeter-1.2.0.noetl", w.display()),
        ],
    );
    assert!(o.status.success(), "{}", text(&o));

    let o = noetl(h, w, &["plugin", "list"]);
    let listed = text(&o);
    for v in ["greeter@1.0.0", "greeter@1.2.0", "greeter@2.0.0"] {
        assert!(listed.contains(v), "{listed}");
    }

    // Highest matching version.
    let o = noetl(h, w, &["run", "plugin://greeter@^1", "-r", "local", "--json"]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("greeter-1.2.0"), "{}", text(&o));
    let o = noetl(h, w, &["run", "plugin://greeter", "-r", "local", "--json"]);
    assert!(text(&o).contains("greeter-2.0.0"), "{}", text(&o));

    // From a loose parent playbook.
    std::fs::write(w.join("parent.yaml"), PARENT).unwrap();
    let o = noetl(h, w, &["run", "parent.yaml", "-r", "local", "--json"]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("greeter-1.2.0"), "{}", text(&o));

    // From a compiled parent: the plugin is not carried, it is resolved at run.
    let o = noetl(h, w, &["compile", "parent.yaml", "-o", "parent.noetl", "-q"]);
    assert!(o.status.success(), "{}", text(&o));
    let o = noetl(h, w, &["bundle", "inspect", "parent.noetl", "--json"]);
    assert!(!text(&o).contains("greeter"), "{}", text(&o));
    let o = noetl(h, w, &["run", "parent.noetl", "-r", "local", "--json"]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("greeter-1.2.0"), "{}", text(&o));

    // No match names what was found.
    let o = noetl(h, w, &["run", "plugin://greeter@^3", "-r", "local", "--json"]);
    assert!(!o.status.success());
    assert!(text(&o).contains("found: 1.0.0, 1.2.0, 2.0.0"), "{}", text(&o));

    // A selector picks a member (here the entry, by metadata.name).
    let o = noetl(h, w, &["run", "plugin://greeter@^1#greeter", "-r", "local", "--json"]);
    assert!(text(&o).contains("greeter-1.2.0"), "{}", text(&o));
    let o = noetl(h, w, &["run", "plugin://greeter@^1#nope", "-r", "local", "--json"]);
    assert!(!o.status.success(), "{}", text(&o));

    // Data next to an installed version is not deleted without --force.
    let vdir = h.join(".noetl/plugins/greeter/1.0.0");
    std::fs::write(vdir.join("state.duckdb"), b"x").unwrap();
    let o = noetl(h, w, &["plugin", "remove", "greeter@1.0.0"]);
    assert!(!o.status.success() && text(&o).contains("state.duckdb"), "{}", text(&o));
    std::fs::remove_file(vdir.join("state.duckdb")).unwrap();

    // Remove one version: ^1 now resolves to 1.0.0.
    let o = noetl(h, w, &["plugin", "remove", "greeter@1.2.0"]);
    assert!(o.status.success(), "{}", text(&o));
    let o = noetl(h, w, &["run", "plugin://greeter@^1", "-r", "local", "--json"]);
    assert!(text(&o).contains("greeter-1.0.0"), "{}", text(&o));
    let o = noetl(h, w, &["plugin", "remove", "greeter"]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(!h.join(".noetl/plugins/greeter").exists());
    let o = noetl(h, w, &["run", "plugin://greeter@^1", "-r", "local", "--json"]);
    assert!(
        !o.status.success() && text(&o).contains("no plugin `greeter` found"),
        "{}",
        text(&o)
    );
}

#[test]
fn plugins_dir_and_plugin_path_are_searched_first() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let (h, w) = (home.path(), work.path());
    let flat = w.join("flat");
    std::fs::create_dir_all(&flat).unwrap();
    let f = greeter(w, "1.5.0");
    std::fs::rename(&f, flat.join("anything.noetl")).unwrap();
    let o = noetl(
        h,
        w,
        &[
            "run",
            "plugin://greeter@^1",
            "-r",
            "local",
            "--json",
            "--plugins-dir",
            "flat",
        ],
    );
    assert!(o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("greeter-1.5.0"), "{}", text(&o));
    let o = Command::new(env!("CARGO_BIN_EXE_noetl"))
        .args(["run", "plugin://greeter@~1.5", "-r", "local", "--json"])
        .current_dir(w)
        .env("HOME", h)
        .env("NOETL_PLUGIN_PATH", &flat)
        .output()
        .unwrap();
    assert!(o.status.success() && text(&o).contains("greeter-1.5.0"), "{}", text(&o));
}

#[test]
fn refusals() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let (h, w) = (home.path(), work.path());
    let o = noetl(h, w, &["plugin", "install", "http://example.com/x.noetl"]);
    assert!(!o.status.success() && text(&o).contains("plain http"), "{}", text(&o));
    std::fs::write(w.join("bad.noetl"), b"nope").unwrap();
    let o = noetl(h, w, &["plugin", "install", "bad.noetl"]);
    assert!(
        !o.status.success() && text(&o).contains("not a valid bundle"),
        "{}",
        text(&o)
    );
    let o = noetl(h, w, &["plugin", "remove", "../etc"]);
    assert!(!o.status.success(), "{}", text(&o));
    let o = noetl(h, w, &["run", "plugin://Bad Name", "-r", "local", "--json"]);
    assert!(
        !o.status.success() && text(&o).contains("invalid plugin reference"),
        "{}",
        text(&o)
    );
    // Refused for the runtime, before any lookup (none is installed here).
    let o = noetl(h, w, &["run", "plugin://greeter@^1", "-r", "distributed", "--dry-run"]);
    assert!(
        !o.status.success() && text(&o).contains("plugins run on the local runtime"),
        "{}",
        text(&o)
    );
}

#[test]
fn remove_ignores_finder_metadata() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let (h, w) = (home.path(), work.path());
    let f = greeter(w, "1.0.0");
    assert!(noetl(h, w, &["plugin", "install", "-q", &f]).status.success());
    std::fs::write(h.join(".noetl/plugins/greeter/.DS_Store"), b"x").unwrap();
    std::fs::write(h.join(".noetl/plugins/greeter/1.0.0/.DS_Store"), b"x").unwrap();
    let o = noetl(h, w, &["plugin", "remove", "greeter"]);
    assert!(o.status.success(), "{}", text(&o));
    // A device reports no length: still capped.
    let o = noetl(h, w, &["plugin", "install", "/dev/zero"]);
    assert!(
        !o.status.success() && text(&o).contains("larger than a bundle"),
        "{}",
        text(&o)
    );
    let o = noetl(h, w, &["plugin", "install", "gs://bucket/*.noetl"]);
    assert!(!o.status.success() && text(&o).contains("wildcards"), "{}", text(&o));
}
