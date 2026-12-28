use super::compile::{compile, CompileOptions};
use super::*;
use std::path::PathBuf;

fn pb(name: &str, extra_step: &str) -> String {
    format!(
        "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: {name}\nworkflow:\n  - step: start\n    next:\n      - step: work\n  - step: work\n{extra_step}"
    )
}

const SHELL: &str = "    tool:\n      kind: shell\n      command: echo hi\n";

fn call(path: &str) -> String {
    format!("    tool:\n      kind: playbook\n      path: {path}\n")
}

fn tree(files: &[(&str, String)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (rel, text) in files {
        let p = dir.path().join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
    dir
}

fn opts(input: PathBuf) -> CompileOptions {
    CompileOptions {
        input,
        ..Default::default()
    }
}

#[test]
fn same_inputs_give_the_same_bytes() {
    let dir = tree(&[
        ("main.yaml", pb("main", &call("lib/child.yaml"))),
        ("lib/child.yaml", pb("child", SHELL)),
    ]);
    let a = compile(&opts(dir.path().join("main.yaml"))).unwrap();
    // A touched file (new mtime) changes nothing.
    let child = dir.path().join("lib/child.yaml");
    std::fs::write(&child, std::fs::read(&child).unwrap()).unwrap();
    let b = compile(&opts(dir.path().join("main.yaml"))).unwrap();
    assert_eq!(a.bytes, b.bytes);
    assert_eq!(a.id, b.id);
}

#[test]
fn the_compile_location_does_not_leak_into_the_bundle() {
    let files = [
        ("main.yaml", pb("main", &call("lib/child.yaml"))),
        ("lib/child.yaml", pb("child", SHELL)),
    ];
    let a = tree(&files);
    let b = tree(&files);
    assert_ne!(a.path(), b.path());
    let x = compile(&opts(a.path().join("main.yaml"))).unwrap();
    let y = compile(&opts(b.path().join("./lib/../main.yaml"))).unwrap();
    assert_eq!(x.bytes, y.bytes);
}

#[test]
fn cycles_pipelines_and_loops_are_followed() {
    let pipeline = "    tool:\n      - name: one\n        kind: shell\n        command: echo 1\n      - name: two\n        kind: playbook\n        path: b.yaml\n";
    let looped = "    loop:\n      in: \"{{ [1, 2] }}\"\n      iterator: i\n    tool:\n      kind: playbook\n      path: a.yaml\n";
    let dir = tree(&[("a.yaml", pb("a", pipeline)), ("b.yaml", pb("b", looped))]);
    let c = compile(&opts(dir.path().join("a.yaml"))).unwrap();
    let m = &c.manifest;
    assert_eq!(m.playbooks[0].children, ["src/b.yaml"]);
    assert_eq!(m.playbooks[1].children, ["src/a.yaml"]);
}

#[test]
fn a_remote_reference_is_refused_clearly() {
    let dir = tree(&[("main.yaml", pb("main", &call("noetl://other/flow")))]);
    let err = compile(&opts(dir.path().join("main.yaml"))).unwrap_err();
    assert!(format!("{err:#}").contains("another NoETL instance"), "{err:#}");
}

#[cfg(unix)]
#[test]
fn a_symlink_out_of_the_root_is_refused() {
    let outside = tree(&[("secret.yaml", pb("s", SHELL))]);
    let dir = tree(&[("main.yaml", pb("main", &call("lib/x.yaml")))]);
    std::fs::create_dir_all(dir.path().join("lib")).unwrap();
    std::os::unix::fs::symlink(outside.path().join("secret.yaml"), dir.path().join("lib/x.yaml")).unwrap();
    let err = compile(&opts(dir.path().join("main.yaml"))).unwrap_err();
    assert!(format!("{err:#}").contains("through a symlink"), "{err:#}");
}

#[test]
fn writing_over_a_source_is_refused() {
    let dir = tree(&[("main.yaml", pb("main", SHELL))]);
    let main = dir.path().join("main.yaml");
    let err = super::compile::run(&opts(main.clone()), Some(&main), true, None).unwrap_err();
    assert!(format!("{err:#}").contains("being compiled"), "{err:#}");
    assert_eq!(std::fs::read_to_string(&main).unwrap(), pb("main", SHELL));
    let out = dir.path().join("out.noetl");
    super::compile::run(&opts(main), Some(&out), true, None).unwrap();
    let leftovers: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty());
    read_file(&out).unwrap();
}

#[test]
fn the_closure_pins_children() {
    let dir = tree(&[
        ("main.yaml", pb("main", &call("lib/child.yaml"))),
        ("lib/child.yaml", pb("child", SHELL)),
    ]);
    let c = compile(&opts(dir.path().join("main.yaml"))).unwrap();
    let m = &c.manifest;
    assert_eq!(m.entry, "src/main.yaml");
    assert_eq!(m.name, "main");
    assert_eq!(m.version, "0.1.0");
    let paths: Vec<&str> = m.playbooks.iter().map(|p| p.path.as_str()).collect();
    assert_eq!(paths, ["src/lib/child.yaml", "src/main.yaml"]);
    assert_eq!(m.playbooks[1].children, ["src/lib/child.yaml"]);
    assert_eq!(m.capabilities.tools, ["playbook", "shell"]);
    let bundle = read(&c.bytes).unwrap();
    assert_eq!(bundle.manifest, *m);
    assert_eq!(bundle.source("src/lib/child.yaml").unwrap(), pb("child", SHELL));
}

#[test]
fn agent_tool_bindings_are_part_of_the_closure() {
    let agent = "    tool:\n      kind: agent\n      framework: claude\n      model: m\n      prompt: p\n      tools:\n        - name: look\n          playbook: tools/look.yaml\n";
    let dir = tree(&[("main.yaml", pb("main", agent)), ("tools/look.yaml", pb("look", SHELL))]);
    let c = compile(&opts(dir.path().join("main.yaml"))).unwrap();
    let main = c.manifest.playbooks.iter().find(|p| p.path == "src/main.yaml").unwrap();
    assert_eq!(main.children, ["src/tools/look.yaml"]);
}

#[test]
fn a_templated_or_outside_child_is_refused() {
    let dir = tree(&[("main.yaml", pb("main", &call("\"{{ workload.which }}.yaml\"")))]);
    let err = compile(&opts(dir.path().join("main.yaml"))).unwrap_err();
    assert!(format!("{err:#}").contains("templated playbook path"), "{err:#}");

    let dir = tree(&[
        ("a/main.yaml", pb("main", &call("../shared.yaml"))),
        ("shared.yaml", pb("s", SHELL)),
    ]);
    let err = compile(&opts(dir.path().join("a/main.yaml"))).unwrap_err();
    assert!(format!("{err:#}").contains("climbs above"), "{err:#}");
    // Compiling the common directory with --entry carries both.
    let c = compile(&CompileOptions {
        input: dir.path().to_path_buf(),
        entry: Some("a/main.yaml".into()),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(c.manifest.entry, "src/a/main.yaml");
    assert_eq!(c.manifest.playbooks.len(), 2);
}

#[test]
fn an_invalid_playbook_or_unknown_kind_is_refused() {
    let bad = "    tool:\n      kind: teleport\n";
    let dir = tree(&[("main.yaml", pb("main", bad))]);
    let err = compile(&opts(dir.path().join("main.yaml"))).unwrap_err();
    assert!(format!("{err:#}").contains("local preflight"), "{err:#}");
    let dir = tree(&[("main.yaml", pb("main", &call("missing.yaml")))]);
    assert!(compile(&opts(dir.path().join("main.yaml"))).is_err());
}

#[test]
fn a_directory_needs_an_entry_when_it_has_several() {
    let dir = tree(&[
        ("a.yaml", pb("a", SHELL)),
        ("b.yaml", pb("b", SHELL)),
        ("notes.yaml", "kind: Other\n".into()),
    ]);
    let err = compile(&opts(dir.path().to_path_buf())).unwrap_err();
    assert!(format!("{err:#}").contains("--entry"), "{err:#}");
    let c = compile(&CompileOptions {
        input: dir.path().to_path_buf(),
        entry: Some("b".into()),
        version: Some("1.2.3".into()),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(c.manifest.entry, "src/b.yaml");
    assert_eq!(c.manifest.version, "1.2.3");
    assert_eq!(c.manifest.playbooks.len(), 2, "non-playbook YAML is not carried");
}

#[test]
fn http_hosts_are_summarised() {
    let http = "    tool:\n      kind: http\n      url: https://api.example.com/v1/x\n";
    let dir = tree(&[("main.yaml", pb("main", http))]);
    let c = compile(&opts(dir.path().join("main.yaml"))).unwrap();
    assert_eq!(c.manifest.capabilities.hosts, ["api.example.com"]);
}

fn store(fields: &str) -> String {
    format!("    tool: {{ kind: object_store, {fields} }}\n")
}

/// `kind: object_store` records the exact host the tool would contact.
#[test]
fn object_store_literal_hosts_are_recorded() {
    let list = "operation: object_list, bucket: acme";
    let t = "\"{{ workload.x }}\"";
    for (fields, host) in [
        (format!("provider: gcs, {list}"), "storage.googleapis.com"),
        (
            format!("provider: gcs, {list}, auth: {{ token: \"{{{{ workload.t }}}}\" }}"),
            "storage.googleapis.com",
        ),
        (
            format!("provider: gcs, {list}, endpoint: \"http://localhost:4443\""),
            "localhost",
        ),
        (
            format!("provider: s3, {list}, region: eu-west-1"),
            "acme.s3.eu-west-1.amazonaws.com",
        ),
        (
            format!("provider: s3, {list}, region: eu-west-1, addressing: path"),
            "s3.eu-west-1.amazonaws.com",
        ),
        // Codex r6 P2: a path-style host depends on neither the bucket nor
        // the operation.
        (
            format!("provider: s3, operation: object_list, bucket: {t}, region: eu-west-1, addressing: path"),
            "s3.eu-west-1.amazonaws.com",
        ),
        (
            format!("provider: s3, operation: {t}, bucket: {t}, region: eu-west-1, addressing: path"),
            "s3.eu-west-1.amazonaws.com",
        ),
        (
            "provider: s3, operation: bucket_list, region: eu-west-1, addressing: path".to_string(),
            "s3.eu-west-1.amazonaws.com",
        ),
        (
            "provider: s3, operation: bucket_list, region: eu-west-1".to_string(),
            "s3.eu-west-1.amazonaws.com",
        ),
        // Codex r7 P2: a templated operation does not hide the host. With a
        // literal bucket it is the bucket's; without one (absent or blank)
        // only `bucket_list` can run, so it is the service's.
        (
            format!("provider: s3, operation: {t}, bucket: acme, region: eu-west-1"),
            "acme.s3.eu-west-1.amazonaws.com",
        ),
        (
            format!("provider: s3, operation: {t}, bucket: acme, region: eu-west-1, addressing: path"),
            "s3.eu-west-1.amazonaws.com",
        ),
        (
            format!(
                "provider: s3, operation: {t}, bucket: acme, endpoint: \"https://minio.example\", addressing: virtual"
            ),
            "acme.minio.example",
        ),
        (
            format!("provider: s3, operation: {t}, region: eu-west-1"),
            "s3.eu-west-1.amazonaws.com",
        ),
        (
            format!("provider: s3, operation: {t}, bucket: \" \", region: eu-west-1"),
            "s3.eu-west-1.amazonaws.com",
        ),
        (
            format!("provider: s3, {list}, endpoint: \"https://minio.example/s3\""),
            "minio.example",
        ),
        (
            format!("provider: s3, {list}, endpoint: \"https://minio.example\", addressing: virtual"),
            "acme.minio.example",
        ),
    ] {
        let dir = tree(&[("main.yaml", pb("main", &store(&fields)))]);
        let c = compile(&opts(dir.path().join("main.yaml"))).unwrap();
        assert_eq!(c.manifest.capabilities.tools, ["object_store"], "{fields}");
        assert_eq!(c.manifest.capabilities.hosts, [host], "{fields}");
        assert!(c.warnings.is_empty(), "{fields}: {:?}", c.warnings);
    }
}

/// A host the playbook does not fix is not declared: no `*`, and a warning
/// naming the step.
#[test]
fn object_store_templated_hosts_record_nothing_and_warn() {
    let list = "operation: object_list";
    let t = "\"{{ workload.x }}\"";
    for fields in [
        format!("provider: {t}, {list}, bucket: acme"),
        format!("provider: gcs, {list}, bucket: acme, endpoint: {t}"),
        format!("provider: gcs, {list}, bucket: acme, auth: {{ mode: none, endpoint: {t} }}"),
        format!("provider: s3, {list}, bucket: {t}, region: eu-west-1"),
        format!("provider: s3, operation: {t}, bucket: {t}, region: eu-west-1"),
        format!("provider: s3, {list}, bucket: acme, region: {t}"),
        format!("provider: s3, {list}, bucket: acme"),
        format!("provider: s3, {list}, bucket: acme, region: eu-west-1, addressing: {t}"),
        format!("provider: s3, {list}, bucket: {t}, region: eu-west-1, addressing: auto"),
        format!("provider: s3, {list}, bucket: {t}, region: eu-west-1, addressing: virtual"),
        format!("provider: s3, {list}, bucket: {t}, endpoint: \"https://minio.example\", addressing: virtual"),
        format!("provider: s3, {list}, bucket: {t}, region: {t}, addressing: path"),
        format!("provider: s3, {list}, bucket: {t}, region: eu-west-1, endpoint: {t}, addressing: path"),
    ] {
        let pipeline = format!("    tool:\n      - {{ name: get, kind: object_store, {fields} }}\n");
        for tool in [store(&fields), pipeline] {
            let dir = tree(&[("main.yaml", pb("main", &tool))]);
            let c = compile(&opts(dir.path().join("main.yaml"))).unwrap();
            assert!(c.manifest.capabilities.hosts.is_empty(), "{fields}");
            assert_eq!(c.warnings.len(), 1, "{fields}: {:?}", c.warnings);
            assert!(c.warnings[0].contains("step `work`"), "{:?}", c.warnings);
        }
    }
}

// ---- reader safety -------------------------------------------------------

fn good() -> (Vec<u8>, Manifest, BTreeMap<String, Vec<u8>>) {
    let dir = tree(&[("main.yaml", pb("main", SHELL))]);
    let c = compile(&opts(dir.path().join("main.yaml"))).unwrap();
    let b = read(&c.bytes).unwrap();
    (c.bytes, b.manifest, b.files)
}

fn rewrite(manifest: &Manifest, files: &BTreeMap<String, Vec<u8>>) -> Vec<u8> {
    write(&serde_json::to_vec(manifest).unwrap(), files).unwrap()
}

/// A tar whose single extra entry has a raw name and type, bypassing the
/// `tar` crate's own path checks.
fn with_raw_entry(base: &[u8], name: &[u8], kind: tar::EntryType, data: &[u8]) -> Vec<u8> {
    // Drop the two zero end blocks, append the raw entry, end again.
    let mut out = base[..base.len() - 1024].to_vec();
    while out.len() >= 512 && out[out.len() - 512..].iter().all(|b| *b == 0) {
        out.truncate(out.len() - 512);
    }
    let mut h = tar::Header::new_gnu();
    h.as_old_mut().name[..name.len()].copy_from_slice(name);
    h.set_size(data.len() as u64);
    h.set_mode(0o644);
    h.set_entry_type(kind);
    h.set_cksum();
    out.extend_from_slice(h.as_bytes());
    out.extend_from_slice(data);
    out.resize(out.len().div_ceil(512) * 512, 0);
    out.extend_from_slice(&[0u8; 1024]);
    out
}

fn refused(bytes: &[u8], needle: &str) {
    let err = read(bytes).unwrap_err();
    assert!(format!("{err:#}").contains(needle), "expected `{needle}` in: {err:#}");
}

#[test]
fn a_tampered_file_is_refused() {
    let (_, m, mut files) = good();
    files
        .get_mut("src/main.yaml")
        .unwrap()
        .extend_from_slice(b"# changed\n");
    refused(&rewrite(&m, &files), "does not match its manifest hash");
}

#[test]
fn unlisted_traversal_absolute_and_link_entries_are_refused() {
    let (bytes, _, _) = good();
    refused(
        &with_raw_entry(&bytes, b"src/extra.yaml", tar::EntryType::Regular, b"x"),
        "not listed",
    );
    refused(
        &with_raw_entry(&bytes, b"src/../../etc/x", tar::EntryType::Regular, b"x"),
        "`..`",
    );
    refused(
        &with_raw_entry(&bytes, b"/etc/x", tar::EntryType::Regular, b"x"),
        "relative",
    );
    refused(
        &with_raw_entry(&bytes, b"src/link", tar::EntryType::Symlink, b""),
        "not a regular file",
    );
    refused(
        &with_raw_entry(&bytes, b"src/main.yaml", tar::EntryType::Regular, b"x"),
        "appears twice",
    );
}

#[test]
fn long_names_hardlinks_size_lies_and_trailing_bytes_are_refused() {
    let (bytes, _, _) = good();
    // A GNU long-name record that turns the next entry into `../x`.
    let long = with_raw_entry(&bytes, b"././@LongLink", tar::EntryType::GNULongName, b"src/../../x\0");
    let with_next = with_raw_entry(&long, b"src/ok.yaml", tar::EntryType::Regular, b"x");
    refused(&with_next, "`..`");
    refused(
        &with_raw_entry(&bytes, b"src/hard", tar::EntryType::Link, b""),
        "not a regular file",
    );
    refused(
        &with_raw_entry(&bytes, b"src/dev", tar::EntryType::Char, b""),
        "not a regular file",
    );
    // A header claiming more bytes than follow (the archive ends early).
    let mut lie = with_raw_entry(&bytes, b"src/main.yaml", tar::EntryType::Regular, b"abc");
    let header_at = lie.len() - 1024 - 512 - 512;
    let mut h = tar::Header::from_byte_slice(&lie[header_at..header_at + 512]).clone();
    h.set_size(4096);
    h.set_cksum();
    lie[header_at..header_at + 512].copy_from_slice(h.as_bytes());
    lie.truncate(lie.len() - 1024);
    let err = read(&lie).unwrap_err();
    assert!(format!("{err:#}").contains("does not hold the size"), "{err:#}");
    // A PAX record that renames the next, safe-looking entry to `../x`.
    let record = b"20 path=src/../../x\n";
    let pax = with_raw_entry(&bytes, b"PaxHeader", tar::EntryType::XHeader, record);
    let pax = with_raw_entry(&pax, b"src/ok.yaml", tar::EntryType::Regular, b"x");
    refused(&pax, "`..`");
    // Junk after the end marker changes nothing the id covers: refused.
    let mut junk = bytes.clone();
    junk.extend_from_slice(&[7u8; 512]);
    refused(&junk, "canonical");
}

#[test]
fn control_characters_in_the_manifest_are_refused() {
    let (_, m, files) = good();
    let mut evil = m.clone();
    evil.capabilities.hosts = vec!["\u{1b}]0;pwned\u{7}".into()];
    refused(&rewrite(&evil, &files), "control character");
    let mut evil = m;
    evil.name = "bad name".into();
    refused(&rewrite(&evil, &files), "bundle name");
}

#[test]
fn oversize_input_is_refused() {
    let big = vec![0u8; (MAX_BUNDLE_BYTES + 1) as usize];
    refused(&big, "the limit is");
}

#[test]
fn a_newer_format_or_noetl_is_refused() {
    let (_, m, files) = good();
    let mut newer = m.clone();
    newer.format = "noetl-bundle/2".into();
    refused(&rewrite(&newer, &files), "not supported");
    let mut newer = m.clone();
    newer.noetl.min = "999.0.0".into();
    refused(&rewrite(&newer, &files), "needs noetl 999.0.0");
    let mut gone = m;
    gone.entry = "src/other.yaml".into();
    refused(&rewrite(&gone, &files), "entry");
}

#[test]
fn member_paths_are_checked() {
    for bad in ["", "/a", "a//b", "a/./b", "a/../b", "a\\b", ".."] {
        assert!(check_member_path(bad).is_err(), "{bad}");
    }
    check_member_path("src/a/b.yaml").unwrap();
}

#[test]
fn the_canonical_bytes_are_defined_here() {
    // Golden: a change to the writer is a format change.
    let mut files = BTreeMap::new();
    files.insert("src/a.yaml".to_string(), b"kind: Playbook\n".to_vec());
    let long = format!("src/{}/{}.yaml", "d".repeat(120), "f".repeat(60));
    files.insert(long.clone(), b"x".to_vec());
    let bytes = write(b"{}\n", &files).unwrap();
    assert_eq!(bytes.len() % 512, 0);
    assert_eq!(sha256_hex(&bytes), GOLDEN, "the canonical writer changed");
    // The `tar` crate reads the long path back through the ustar prefix.
    let mut ar = tar::Archive::new(&bytes[..]);
    let names: Vec<String> = ar
        .entries()
        .unwrap()
        .map(|e| String::from_utf8(e.unwrap().path_bytes().into_owned()).unwrap())
        .collect();
    assert_eq!(names, [MANIFEST.to_string(), "src/a.yaml".to_string(), long]);
}

const GOLDEN: &str = "75d0f728b22d91355324020d7b38d9d4628b79131d6017f4f5dc842bd9ecfb67";

#[test]
fn a_long_member_path_survives_compile_and_read() {
    let deep = format!("{}/{}/child.yaml", "a".repeat(90), "b".repeat(40));
    let dir = tree(&[
        ("main.yaml", pb("main", &call(&deep))),
        (deep.as_str(), pb("child", SHELL)),
    ]);
    let c = compile(&opts(dir.path().join("main.yaml"))).unwrap();
    let b = read(&c.bytes).unwrap();
    assert!(b.source(&format!("src/{deep}")).is_some());
}

#[test]
fn non_ascii_member_paths_are_refused() {
    assert!(check_member_path("src/caf\u{e9}.yaml").is_err());
}
