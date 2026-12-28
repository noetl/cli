//! `noetl compile`: playbooks to a `.noetl` bundle (see [`super`]).
//!
//! Every playbook must pass the local preflight `noetl run` makes. The
//! closure of `kind: playbook` children (and agent tool `playbook:`
//! bindings) is followed from every playbook and pinned: each child is
//! carried in the bundle and listed, by member path, in its parent's
//! `children`. A templated child path cannot be pinned and is refused, as is
//! a child outside the compile root (a file's directory, or the directory
//! given) and a reference to another NoETL instance.
//!
//! A child path must be relative and must not climb above the root, even on
//! the way back in, so it resolves the same wherever the bundle is run.
//! Member paths are ASCII. Digests cover the bytes as read: a checkout with
//! different line endings (`core.autocrlf`) gives a different bundle, and a
//! child named with the wrong case compiles on a case-insensitive filesystem
//! only.
//!
//! Paths are resolved lexically, the way the runner joins a child path onto
//! its parent's directory, so a bundle runs the same children `noetl run`
//! would. Each file must also really be under the root once symlinks are
//! followed.

use super::{
    check_member_path, check_name, sha256_hex, write, Capabilities, FileEntry, Manifest, NoetlVersions, PlaybookEntry,
    FORMAT, FORMAT_MIN_NOETL, MAX_FILE_BYTES, SRC_PREFIX,
};
use crate::dsl::validate::{self, Candidate, Runtime};
use anyhow::{anyhow, bail, Context, Result};
use serde_yaml::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Default)]
pub struct CompileOptions {
    /// A playbook file, or a directory of playbooks.
    pub input: PathBuf,
    /// With a directory: the entry playbook, as a path under it or a
    /// `metadata.name`. Required when the directory has several playbooks.
    pub entry: Option<String>,
    /// Bundle name; default: the entry's `metadata.name`.
    pub name: Option<String>,
    /// Bundle version (semver); default: the entry's `metadata.version`,
    /// else `0.1.0`.
    pub version: Option<String>,
    /// Refuse dialect warnings, as `noetl run --strict` does.
    pub strict: bool,
}

/// A compiled bundle.
#[derive(Debug, Clone)]
pub struct Compiled {
    pub bytes: Vec<u8>,
    pub manifest: Manifest,
    /// sha256 (hex) of the manifest bytes.
    pub id: String,
    /// The files compiled (canonical paths).
    pub sources: Vec<PathBuf>,
    /// What the manifest cannot declare: one line per `kind: object_store`
    /// step whose host is only known where it runs.
    pub warnings: Vec<String>,
}

struct Source {
    text: String,
    doc: Value,
}

/// Compile `opts.input` into bundle bytes. Nothing is written.
pub fn compile(opts: &CompileOptions) -> Result<Compiled> {
    let input = lexical(&opts.input)?;
    let (root, seeds, entry) = if input.is_dir() {
        let mut seeds = Vec::new();
        for c in validate::expand_paths(std::slice::from_ref(&input)) {
            match c {
                Candidate::File(p) => seeds.push(lexical(&p)?),
                Candidate::Broken(p, why) => bail!("{}: {why}", p.display()),
            }
        }
        seeds.sort();
        seeds.dedup();
        if seeds.is_empty() {
            bail!(
                "{} has no playbooks (`*.yaml` / `*.yml` with `kind: Playbook`)",
                input.display()
            );
        }
        let entry = pick_entry(&input, &seeds, opts.entry.as_deref())?;
        (input, seeds, entry)
    } else {
        if opts.entry.is_some() {
            bail!("--entry applies to a directory; {} is a file", input.display());
        }
        let root = input
            .parent()
            .ok_or_else(|| anyhow!("{} has no parent directory", input.display()))?
            .to_path_buf();
        (root, vec![input.clone()], input)
    };
    let real_root = canonical(&root)?;

    let mut sources: BTreeMap<String, Source> = BTreeMap::new();
    let mut real_paths = Vec::new();
    let mut children: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut tools = BTreeSet::new();
    let mut hosts = BTreeSet::new();
    let mut warnings = Vec::new();
    let mut queue: VecDeque<PathBuf> = seeds.into_iter().collect();
    while let Some(path) = queue.pop_front() {
        let member = member_path(&root, &path)?;
        if sources.contains_key(&member) {
            continue;
        }
        let real = canonical(&path)?;
        if !real.starts_with(&real_root) {
            bail!(
                "{} resolves, through a symlink, to {}, outside {}",
                path.display(),
                real.display(),
                root.display()
            );
        }
        let meta = std::fs::metadata(&real).with_context(|| format!("reading {}", path.display()))?;
        if !meta.is_file() {
            bail!("{} is not a file", path.display());
        }
        if meta.len() > MAX_FILE_BYTES {
            bail!(
                "{} is {} bytes; a bundle file is at most {MAX_FILE_BYTES}",
                path.display(),
                meta.len()
            );
        }
        let text = std::fs::read_to_string(&real).with_context(|| format!("reading {}", path.display()))?;
        let (errors, _) = validate::validate_str_at(&path, &text, Runtime::Local, opts.strict);
        if !errors.is_empty() {
            bail!(
                "{} does not pass the local preflight:\n  {}",
                path.display(),
                errors.join("\n  ")
            );
        }
        let mut doc: Value = serde_yaml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        crate::dsl::normalize_outer_keys(&mut doc);

        let mut blocks = Vec::new();
        validate::collect_tool_blocks(&doc, None, &mut blocks);
        let dir = path.parent().unwrap_or(&root).to_path_buf();
        let kids = children.entry(member.clone()).or_default();
        for (label, block) in blocks {
            let Some(kind) = block.get("kind").and_then(Value::as_str) else {
                continue;
            };
            if kind == "wasm" {
                bail!(
                    "{} step `{label}`: kind: wasm in a bundle is not supported yet: a bundle does not carry module files",
                    path.display()
                );
            }
            tools.insert(kind.to_string());
            let mut refs = Vec::new();
            match kind {
                // The hosts a step calls: an http `url`, or an mcp `endpoint`
                // URL (a named `server` resolves where it runs). A templated
                // or host-less URL records `*`.
                "http" | "mcp" => {
                    // mcp accepts `url` as another name for `endpoint`.
                    let url = if kind == "http" {
                        block.get("url")
                    } else {
                        block.get("endpoint").or_else(|| block.get("url"))
                    };
                    record_url_host(url, &mut hosts);
                }
                // The exact storage host when the playbook fixes it. Never
                // `*`: an operator allows any other host by name.
                "object_store" => match object_store_host(block) {
                    Ok(host) => {
                        hosts.insert(host);
                    }
                    Err(why) => {
                        // `label` is the task's own name in a pipeline.
                        let step = step_of(&doc, block).unwrap_or(&label);
                        warnings.push(format!(
                            "{}: step `{step}`: the bundle does not declare the storage host of this step's `kind: \
                             object_store` tool, because {why}; where capabilities are enforced, allow it with \
                             --allow-host <host>",
                            path.display()
                        ));
                    }
                },
                // Inline code needs nothing more; a `file` source is not
                // carried in the bundle; an `http` source records its host.
                // A templated `type` may render to `http` (the runner renders
                // it), so it records the host its URL would have.
                "python" => {
                    let script = block.get("script");
                    let source = script.and_then(|s| s.get("source"));
                    let source_type = source.and_then(|s| s.get("type")).and_then(Value::as_str);
                    match source_type.map(str::trim) {
                        _ if python_code_always_set(block.get("code")) => {}
                        Some("file") => bail!(
                            "{} step `{label}`: kind: python with `script.source.type: file` in a bundle is not \
                             supported yet: a bundle does not carry script files; use `code:`",
                            path.display()
                        ),
                        Some(t) if t == "http" || is_templated(t) => {
                            // The http loader's URL: `source.endpoint`, else
                            // `script.uri`, each typed like the runtime types
                            // it (a blank or `null` string is unset).
                            let endpoint = python_optional_string(source.and_then(|s| s.get("endpoint")));
                            let uri = python_optional_string(script.and_then(|s| s.get("uri")));
                            let url = endpoint.or(uri);
                            // Under a templated type, a literal `gs://` URL or
                            // file path is a gcs / file source, never fetched
                            // over http: it records nothing.
                            let fetchable = t == "http" || url.and_then(Value::as_str).is_none_or(may_be_http_url);
                            if fetchable {
                                record_url_host(url, &mut hosts);
                            }
                        }
                        _ => {}
                    }
                }
                "playbook" => {
                    if let Some(p) = block.get("path") {
                        refs.push(p);
                    }
                }
                "agent" => {
                    if let Some(t) = block.get("tools") {
                        collect_playbook_bindings(t, &mut refs);
                    }
                }
                _ => {}
            }
            for r in refs {
                let rel = r.as_str().ok_or_else(|| {
                    anyhow!(
                        "{}: step `{label}` names a child playbook that is not a string",
                        path.display()
                    )
                })?;
                // A plugin is resolved where the bundle runs, not carried in it.
                if rel.starts_with(super::plugin::SCHEME) {
                    super::plugin::parse(rel)
                        .expect("plugin scheme")
                        .with_context(|| format!("{}: step `{label}`", path.display()))?;
                    continue;
                }
                crate::playbook_runner::refuse_remote_reference(rel)
                    .with_context(|| format!("{}: step `{label}`", path.display()))?;
                if is_templated(rel) {
                    bail!(
                        "{}: step `{label}` calls the templated playbook path `{rel}`; a bundle pins its \
                         children, so use a literal path",
                        path.display()
                    );
                }
                if Path::new(rel).is_absolute() || climbs_above(&member, rel) {
                    bail!(
                        "{}: step `{label}` calls `{rel}`, which is absolute or climbs above the compile root; \
                         a bundle is moved as a whole, so use a path relative to the calling playbook that stays \
                         under {}",
                        path.display(),
                        root.display()
                    );
                }
                let child = lexical(&dir.join(rel))?;
                // `noetl run` lets the OS resolve `..` after symlinks; the
                // bundle resolves it lexically. Refuse where they differ.
                {
                    let os = std::fs::canonicalize(dir.join(rel)).ok();
                    let lex = std::fs::canonicalize(&child).ok();
                    if os != lex && (os.is_some() || lex.is_some()) {
                        bail!(
                            "{}: step `{label}` calls `{rel}`, which a symlinked directory resolves differently \
                             from its plain path; use a path without `..` through the link",
                            path.display()
                        );
                    }
                }
                let child_member = member_path(&root, &child).with_context(|| {
                    format!(
                        "{}: step `{label}` calls `{rel}`, outside {}; compile a directory that holds both \
                         (with --entry)",
                        path.display(),
                        root.display()
                    )
                })?;
                if !child.is_file() {
                    bail!("{}: step `{label}` calls `{rel}`, which is not a file", path.display());
                }
                kids.insert(child_member);
                queue.push_back(child);
            }
        }
        sources.insert(member, Source { text, doc });
        real_paths.push(real);
    }

    let entry_member = member_path(&root, &entry)?;
    let entry_doc = &sources[&entry_member].doc;
    let name = match &opts.name {
        Some(n) => n.clone(),
        None => meta_str(entry_doc, "name")
            .ok_or_else(|| anyhow!("the entry playbook has no metadata.name; pass --name"))?,
    };
    match &opts.name {
        Some(_) => check_name(&name)?,
        None => check_name(&name).map_err(|e| anyhow!("{e} (from metadata.name; pass --name)"))?,
    }
    let version = match &opts.version {
        Some(v) => v.clone(),
        None => meta_str(entry_doc, "version").unwrap_or_else(|| "0.1.0".to_string()),
    };
    semver::Version::parse(&version)
        .with_context(|| format!("bundle version `{version}` is not semver (pass --bundle-version X.Y.Z)"))?;

    let mut files = BTreeMap::new();
    let mut playbooks = Vec::new();
    for (member, src) in &sources {
        playbooks.push(PlaybookEntry {
            path: member.clone(),
            name: meta_str(&src.doc, "name").unwrap_or_default(),
            digest: format!("sha256:{}", sha256_hex(src.text.as_bytes())),
            children: children
                .get(member)
                .map(|c| c.iter().cloned().collect())
                .unwrap_or_default(),
        });
        files.insert(member.clone(), src.text.as_bytes().to_vec());
    }
    let manifest = Manifest {
        format: FORMAT.to_string(),
        name,
        version,
        entry: entry_member,
        noetl: NoetlVersions {
            min: FORMAT_MIN_NOETL.to_string(),
            built_with: env!("CARGO_PKG_VERSION").to_string(),
        },
        playbooks,
        capabilities: Capabilities {
            tools: tools.into_iter().collect(),
            hosts: hosts.into_iter().collect(),
        },
        files: files
            .iter()
            .map(|(path, data)| FileEntry {
                path: path.clone(),
                sha256: sha256_hex(data),
                size: data.len() as u64,
            })
            .collect(),
    };
    let mut manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
    manifest_bytes.push(b'\n');
    let bytes = write(&manifest_bytes, &files)?;
    // What we wrote must be what `noetl run` accepts.
    let check = super::read(&bytes).context("the compiled bundle does not read back")?;
    Ok(Compiled {
        bytes,
        manifest,
        id: check.id,
        sources: real_paths,
        warnings,
    })
}

/// `noetl compile`: compile, then write `output` (default
/// `<name>-<version>.noetl` in the current directory) atomically.
pub fn run(
    opts: &CompileOptions,
    output: Option<&Path>,
    quiet: bool,
    key: Option<&super::sign::PublisherKey>,
) -> Result<PathBuf> {
    let mut compiled = compile(opts)?;
    for w in &compiled.warnings {
        eprintln!("warning: {w}");
    }
    // Signed before the one atomic write: never an unsigned file at `-o`.
    if let Some(k) = key {
        compiled.bytes = super::sign::sign_bytes(&compiled.bytes, k)?;
    }
    let m = &compiled.manifest;
    let out = match output {
        Some(p) => p.to_path_buf(),
        None => PathBuf::from(format!("{}-{}.noetl", m.name, m.version)),
    };
    if let Ok(real) = std::fs::canonicalize(&out) {
        if compiled.sources.contains(&real) {
            bail!(
                "{} is one of the playbooks being compiled; choose another -o",
                out.display()
            );
        }
    }
    let file_name = out
        .file_name()
        .ok_or_else(|| anyhow!("{} is not a file path", out.display()))?
        .to_string_lossy()
        .into_owned();
    let tmp = out.with_file_name(format!(".{file_name}.{}.tmp", std::process::id()));
    let mut created = false;
    let written = (|| -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        created = true;
        std::io::Write::write_all(&mut f, &compiled.bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, &out)
    })();
    if let Err(e) = written {
        if created {
            let _ = std::fs::remove_file(&tmp);
        }
        return Err(e).with_context(|| format!("writing {}", out.display()));
    }
    if !quiet {
        println!(
            "Compiled {}@{} -> {} ({} playbook(s), sha256:{})",
            m.name,
            m.version,
            out.display(),
            m.playbooks.len(),
            compiled.id
        );
        if let Some(k) = key {
            println!("Signed by {}", k.id());
        }
    }
    Ok(out)
}

fn canonical(p: &Path) -> Result<PathBuf> {
    std::fs::canonicalize(p).with_context(|| format!("{} not found", p.display()))
}

/// `p` made absolute, with `.` and `..` removed lexically (symlinks are not
/// followed), as the runner joins child paths.
fn lexical(p: &Path) -> Result<PathBuf> {
    let abs = std::path::absolute(p).with_context(|| format!("resolving {}", p.display()))?;
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    Ok(out)
}

/// `path` (lexical) as a bundle member path under `root` (lexical).
fn member_path(root: &Path, path: &Path) -> Result<String> {
    let rel = path
        .strip_prefix(root)
        .map_err(|_| anyhow!("{} is outside {}", path.display(), root.display()))?;
    let mut parts = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(s) => parts.push(
                s.to_str()
                    .ok_or_else(|| anyhow!("{} is not a UTF-8 path", path.display()))?
                    .to_string(),
            ),
            _ => bail!("{} is not a plain path under {}", path.display(), root.display()),
        }
    }
    let member = format!("{SRC_PREFIX}{}", parts.join("/"));
    check_member_path(&member)?;
    Ok(member)
}

fn pick_entry(root: &Path, seeds: &[PathBuf], entry: Option<&str>) -> Result<PathBuf> {
    let Some(entry) = entry else {
        return match seeds {
            [one] => Ok(one.clone()),
            _ => bail!(
                "{} has {} playbooks; pass --entry <path or metadata.name>",
                root.display(),
                seeds.len()
            ),
        };
    };
    if let Ok(p) = lexical(&root.join(entry)) {
        if seeds.contains(&p) {
            return Ok(p);
        }
    }
    let named: Vec<&PathBuf> = seeds
        .iter()
        .filter(|p| {
            std::fs::read_to_string(p)
                .ok()
                .and_then(|t| serde_yaml::from_str::<Value>(&t).ok())
                .map(|mut d| {
                    crate::dsl::normalize_outer_keys(&mut d);
                    d
                })
                .and_then(|d| meta_str(&d, "name"))
                .as_deref()
                == Some(entry)
        })
        .collect();
    match named.as_slice() {
        [one] => Ok((*one).clone()),
        [] => bail!(
            "--entry `{entry}` is neither a playbook under {} nor a metadata.name",
            root.display()
        ),
        _ => bail!("--entry `{entry}` names {} playbooks; pass its path", named.len()),
    }
}

fn meta_str(doc: &Value, key: &str) -> Option<String> {
    match doc.get("metadata")?.get(key)? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Whether `rel`, joined to the directory of `member`, ever goes above the
/// compile root (`src/`) on the way.
fn climbs_above(member: &str, rel: &str) -> bool {
    let mut depth = member.trim_start_matches(SRC_PREFIX).matches('/').count() as i64;
    for c in Path::new(rel).components() {
        match c {
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return true;
                }
            }
            Component::Normal(_) => depth += 1,
            _ => {}
        }
    }
    false
}

fn is_templated(s: &str) -> bool {
    s.contains("{{") || s.contains("{%")
}

/// Record the host a step calls: a literal URL's host, or `*` for a templated
/// or host-less one. A blank or missing URL records nothing.
fn record_url_host(url: Option<&Value>, hosts: &mut BTreeSet<String>) {
    match url.and_then(Value::as_str) {
        Some(url) if url.trim().is_empty() => {}
        Some(url) if is_templated(url) => {
            hosts.insert("*".to_string());
        }
        Some(url) => match url::Url::parse(url.trim())
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
        {
            Some(h) => {
                hosts.insert(h);
            }
            None => {
                hosts.insert("*".to_string());
            }
        },
        None => {}
    }
}

/// The name of the workflow step whose `tool:` is, or whose pipeline holds,
/// `block` (the same node of `doc`, not an equal one).
fn step_of<'a>(doc: &'a Value, block: &Value) -> Option<&'a str> {
    let is_block = |v: &Value| std::ptr::eq(v, block);
    let holds = |tool: &Value| {
        is_block(tool)
            || tool.as_sequence().is_some_and(|items| {
                items
                    .iter()
                    .any(|item| is_block(item) || item.as_mapping().is_some_and(|m| m.values().any(is_block)))
            })
    };
    doc.get("workflow")?
        .as_sequence()?
        .iter()
        .find(|step| step.get("tool").is_some_and(holds))?
        .get("step")?
        .as_str()
}

/// The host a `kind: object_store` step contacts, as the tool's own planner
/// computes it (a virtual-hosted S3 name includes the bucket), or why the
/// playbook alone does not fix it.
///
/// An endpoint that comes from a credential or from the environment
/// (`STORAGE_EMULATOR_HOST`, `AWS_ENDPOINT_URL`) is not visible here: the
/// provider's own host is recorded, and the dispatch check refuses the other.
fn object_store_host(block: &Value) -> std::result::Result<String, String> {
    use noetl_tools::tools::object_store;
    let set = |v: Option<&Value>| match v {
        Some(Value::String(s)) if s.trim().is_empty() => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    };
    let literal = |key: &str, value: Option<String>| match value {
        Some(v) if is_templated(&v) => Err(format!("`{key}` is a template")),
        v => Ok(v),
    };
    let own = |key: &str| set(block.get(key));
    let in_auth = |key: &str| set(block.get("auth").and_then(|a| a.get(key)));

    let provider = literal("provider", own("provider"))?;
    let endpoint = literal("endpoint", own("endpoint").or_else(|| in_auth("endpoint")))?;
    let mut config = serde_json::Map::new();
    let mut bucket = None;
    if provider.as_deref() == Some("s3") {
        let addressing = literal("addressing", own("addressing"))?;
        if endpoint.is_none() {
            let region = literal("region", own("region").or_else(|| in_auth("region")))?
                .ok_or("`region` is not set, so the environment or the credential decides it")?;
            config.insert("region".to_string(), region.into());
        }
        // The bucket is part of a virtual-hosted name, which is also what the
        // default addressing uses on the provider's own endpoint. A path-style
        // host is the same for every bucket and operation.
        //
        // `operation` may be a template: the bucket alone decides the host.
        // `bucket_list` refuses a bucket and every other operation needs one,
        // so a step with a bucket only ever contacts the bucket's host, and a
        // step without one only the service's.
        let bucket_in_host = match addressing.as_deref() {
            Some("path") => false,
            Some("virtual") => true,
            _ => endpoint.is_none(),
        };
        if bucket_in_host {
            bucket = literal("bucket", own("bucket"))?;
        }
        if let Some(addressing) = addressing {
            config.insert("addressing".to_string(), addressing.into());
        }
    }
    let operation = if bucket.is_some() { "object_list" } else { "bucket_list" };
    config.insert("operation".to_string(), operation.into());
    for (key, value) in [("provider", provider), ("endpoint", endpoint), ("bucket", bucket)] {
        if let Some(value) = value {
            config.insert(key.to_string(), value.into());
        }
    }
    config.insert("anonymous".to_string(), true.into());
    let config = noetl_tools::registry::ToolConfig {
        kind: "object_store".to_string(),
        config: serde_json::Value::Object(config),
        timeout: None,
        retry: None,
        auth: None,
    };
    let ctx = noetl_tools::context::ExecutionContext::default();
    object_store::plan(&config, &ctx, &|_| None)
        .map(|plan| plan.host)
        .map_err(|e| e.to_string())
}

/// An optional `kind: python` `script:` string as the runtime sees it (the
/// server types it before noetl-tools reads it): absent, YAML null, or a
/// string that is blank or `null` / `None` is unset, so the http loader
/// falls back to `script.uri`.  A non-string value (refused at run time)
/// is unset here too.
fn python_optional_string(v: Option<&Value>) -> Option<&Value> {
    let typed_string = |s: &str| noetl_executor::template::typed_value(s).is_string();
    v.filter(|v| v.as_str().is_some_and(typed_string))
}

/// Whether a `kind: python` `code:` always wins over `script:` at run time.
/// The runner types the rendered code (`python_script_string`): blank or
/// `null` / `None` is unset and `script` runs instead, so absent or null
/// code, a string that types to null, or a template (it may render to one)
/// can fall back.  Anything else that types to a non-string is refused at
/// run time, never falling back.
fn python_code_always_set(code: Option<&Value>) -> bool {
    match code {
        None | Some(Value::Null) => false,
        Some(Value::String(c)) => !is_templated(c) && !noetl_executor::template::typed_value(c).is_null(),
        Some(_) => true,
    }
}

/// Whether `url` may be an `http(s)` URL once rendered: it is templated, or
/// it parses with an `http` / `https` scheme.
fn may_be_http_url(url: &str) -> bool {
    let scheme = url::Url::parse(url.trim()).map(|u| u.scheme().to_string());
    is_templated(url) || matches!(scheme.as_deref(), Ok("http" | "https"))
}

/// The `playbook:` binding of each agent tool (a list of tool entries, or a
/// map of name to entry), as the runner reads it: top-level keys only.
fn collect_playbook_bindings<'a>(tools: &'a Value, out: &mut Vec<&'a Value>) {
    let items: Vec<&Value> = match tools {
        Value::Sequence(seq) => seq.iter().collect(),
        Value::Mapping(map) => map.values().collect(),
        _ => Vec::new(),
    };
    for item in items {
        if let Some(p) = item.get("playbook").filter(|p| p.is_string()) {
            out.push(p);
        }
    }
}
