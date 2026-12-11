//! Plugins: compiled bundles found by name and semver range.
//!
//! `plugin://name[@range][#selector]` names a playbook in an installed or
//! discoverable bundle. It works in `kind: playbook path:`, an agent tool's
//! `playbook:` binding, and `noetl run`. The range is a Cargo-style semver
//! requirement (`^1`, `~1.2`, `>=1.4, <2`, `1.2.3` = `^1.2.3`; none = any).
//! The selector picks a member as for `app.noetl#sel` (default: the entry).
//!
//! Search path, in order:
//! 1. `--plugins-dir` of `noetl serve` / `noetl subscribe` / `noetl run`;
//! 2. `NOETL_PLUGIN_PATH` (`:`-separated directories);
//! 3. the plugin home, `~/.noetl/plugins` (`NOETL_PLUGIN_HOME` overrides),
//!    which `noetl plugin install` fills as `<name>/<version>/<name>-<version>.noetl`.
//!
//! A directory may hold `*.noetl` files directly (identified by their
//! manifest) and/or the installed `<name>/<version>/` layout. The highest
//! version satisfying the range wins; for the same version the earlier
//! directory wins. The choice is pinned for the life of the process, so a
//! long-running `serve` never switches versions under a running workload:
//! installing a newer version takes a restart.

use super::{mount, read_file, Mounted, MAX_BUNDLE_BYTES};
use anyhow::{anyhow, bail, Context, Result};
use semver::{Version, VersionReq};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

pub const SCHEME: &str = "plugin://";

/// A parsed `plugin://` reference.
#[derive(Debug, Clone, PartialEq)]
pub struct PluginRef {
    pub name: String,
    pub req: VersionReq,
    pub selector: Option<String>,
}

/// `None` when `reference` is not a `plugin://` reference.
pub fn parse(reference: &str) -> Option<Result<PluginRef>> {
    let rest = reference.strip_prefix(SCHEME)?;
    Some(parse_rest(rest).with_context(|| format!("invalid plugin reference `{reference}`")))
}

fn parse_rest(rest: &str) -> Result<PluginRef> {
    let (spec, selector) = match rest.split_once('#') {
        Some((s, sel)) if !sel.is_empty() => (s, Some(sel.to_string())),
        Some((_, _)) => bail!("empty selector after `#`"),
        None => (rest, None),
    };
    let (name, req) = match spec.split_once('@') {
        Some((n, r)) => (
            n,
            VersionReq::parse(r).map_err(|e| anyhow!("version range `{r}`: {e}"))?,
        ),
        None => (spec, VersionReq::STAR),
    };
    check_name(name)?;
    Ok(PluginRef {
        name: name.to_string(),
        req,
        selector,
    })
}

/// Plugin names are directory names in the plugin home: lowercase ASCII
/// letters, digits, `-`, `_`, `.`, starting with a letter or digit.
pub fn check_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 128
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'));
    if !ok {
        bail!(
            "plugin name `{name}` must be lowercase letters, digits, `-`, `_` or `.`, starting with a letter or digit"
        );
    }
    Ok(())
}

static EXTRA_DIRS: RwLock<Vec<PathBuf>> = RwLock::new(Vec::new());

/// Put `dir` (a `--plugins-dir`) first on the search path.
pub fn add_search_dir(dir: &Path) {
    let mut dirs = EXTRA_DIRS.write().unwrap_or_else(|e| e.into_inner());
    if !dirs.iter().any(|d| d == dir) {
        dirs.push(dir.to_path_buf());
    }
}

/// The plugin home: `NOETL_PLUGIN_HOME`, else `~/.noetl/plugins`.
pub fn home() -> Result<PathBuf> {
    if let Some(h) = std::env::var_os("NOETL_PLUGIN_HOME").filter(|h| !h.is_empty()) {
        return Ok(PathBuf::from(h));
    }
    let home = dirs::home_dir().context("no home directory; set NOETL_PLUGIN_HOME")?;
    Ok(home.join(".noetl").join("plugins"))
}

/// The directories searched, in order.
pub fn search_path() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = EXTRA_DIRS.read().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(p) = std::env::var_os("NOETL_PLUGIN_PATH") {
        out.extend(std::env::split_paths(&p).filter(|d| !d.as_os_str().is_empty()));
    }
    if let Ok(h) = home() {
        out.push(h);
    }
    let mut seen = Vec::new();
    out.retain(|d| {
        let new = !seen.contains(d);
        seen.push(d.clone());
        new
    });
    out
}

/// One bundle found on the search path.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub name: String,
    pub version: Version,
    pub file: PathBuf,
}

fn noetl_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut v: Vec<PathBuf> = rd
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("noetl") && p.is_file())
        .collect();
    v.sort();
    v
}

/// The bundles in `dir` called `name` (all names when `None`). Flat files
/// are identified by reading (and verifying) them; the installed layout by
/// its directory names, checked against the manifest when chosen.
pub fn candidates(dir: &Path, name: Option<&str>) -> Vec<Candidate> {
    let mut out = Vec::new();
    for f in noetl_files(dir) {
        let Ok(b) = read_file(&f) else { continue };
        if name.is_some_and(|n| n != b.manifest.name) {
            continue;
        }
        if let Ok(v) = Version::parse(&b.manifest.version) {
            out.push(Candidate {
                name: b.manifest.name.clone(),
                version: v,
                file: f,
            });
        }
    }
    let names: Vec<PathBuf> = match name {
        Some(n) => vec![dir.join(n)],
        None => {
            let Ok(rd) = std::fs::read_dir(dir) else {
                return out;
            };
            let mut v: Vec<PathBuf> = rd
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.is_dir())
                .collect();
            v.sort();
            v
        }
    };
    for ndir in names {
        let Some(n) = ndir.file_name().and_then(|n| n.to_str()).map(str::to_string) else {
            continue;
        };
        if check_name(&n).is_err() {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&ndir) else { continue };
        let mut vdirs: Vec<PathBuf> = rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_dir())
            .collect();
        vdirs.sort();
        for vdir in vdirs {
            let Some(v) = vdir
                .file_name()
                .and_then(|v| v.to_str())
                .and_then(|v| Version::parse(v).ok())
            else {
                continue;
            };
            // `noetl plugin install` writes `<name>-<version>.noetl`; a
            // hand-made folder may hold a single bundle under another name.
            let exact = vdir.join(format!("{n}-{v}.noetl"));
            let files = noetl_files(&vdir);
            let file = if exact.is_file() {
                Some(exact)
            } else if files.len() == 1 {
                files.into_iter().next()
            } else {
                None
            };
            if let Some(file) = file {
                out.push(Candidate {
                    name: n.clone(),
                    version: v,
                    file,
                });
            }
        }
    }
    out
}

type PinKey = (String, String);
static PINS: Mutex<Option<HashMap<PinKey, Arc<Mounted>>>> = Mutex::new(None);

/// A version of `name` already pinned in this process that satisfies `req`.
fn pinned(key: &PinKey, req: &VersionReq) -> Option<Arc<Mounted>> {
    let mut pins = PINS.lock().unwrap_or_else(|e| e.into_inner());
    let pins = pins.get_or_insert_with(HashMap::new);
    if let Some(m) = pins.get(key) {
        return Some(m.clone());
    }
    // Another spelling of a compatible range (`^1` vs `>=1, <2`) reuses the
    // version already running rather than starting a second one.
    pins.iter()
        .filter(|((n, _), _)| *n == key.0)
        .map(|(_, m)| m)
        .filter(|m| Version::parse(&m.bundle.manifest.version).is_ok_and(|v| req.matches(&v)))
        .max_by_key(|m| Version::parse(&m.bundle.manifest.version).ok())
        .cloned()
}

/// The bundle `r` resolves to: pinned on first resolution for the process
/// (see the module docs). The search runs without holding the pin lock; if
/// two threads resolve the same reference at once, the first pin wins.
pub fn resolve(r: &PluginRef) -> Result<Arc<Mounted>> {
    let key = (r.name.clone(), r.req.to_string());
    // A bundle this process serves (`--bundle`, `--plugins-dir`) decides the
    // version when it satisfies the range: routes and plugin calls agree.
    // Checked before earlier pins (the served set is fixed at startup), so
    // the answer does not depend on which reference was resolved first.
    let served = super::registered()
        .into_iter()
        .filter(|m| m.bundle.manifest.name == r.name)
        .filter_map(|m| Version::parse(&m.bundle.manifest.version).ok().map(|v| (v, m)))
        .filter(|(v, _)| r.req.matches(v))
        .max_by(|(a, _), (b, _)| a.cmp_precedence(b))
        .map(|(_, m)| m);
    if let Some(m) = served {
        return Ok(m);
    }
    if let Some(m) = pinned(&key, &r.req) {
        return Ok(m);
    }
    let dirs = search_path();
    let mut best: Option<Candidate> = None;
    let mut seen: Vec<String> = Vec::new();
    for d in &dirs {
        for c in candidates(d, Some(&r.name)) {
            seen.push(c.version.to_string());
            // Strictly greater: for an equal version the earlier directory wins.
            if r.req.matches(&c.version)
                && best
                    .as_ref()
                    .is_none_or(|b| c.version.cmp_precedence(&b.version).is_gt())
            {
                best = Some(c);
            }
        }
    }
    let Some(best) = best else {
        let searched: Vec<String> = dirs.iter().map(|d| d.display().to_string()).collect();
        if seen.is_empty() {
            bail!(
                "no plugin `{}` found (searched: {}); install it with `noetl plugin install <file|https://…|gs://…>`",
                r.name,
                searched.join(", ")
            );
        }
        seen.sort();
        seen.dedup();
        bail!(
            "no version of plugin `{}` matches `{}` (found: {}; searched: {}; a pre-release matches only a range \
             that names one, e.g. `@1.0.0-rc.1`)",
            r.name,
            r.req,
            seen.join(", "),
            searched.join(", ")
        );
    };
    // Checked on the copy that runs: `mount` may return one already in memory
    // (e.g. a `--plugins-dir` bundle mounted at startup) whose file has since
    // been replaced on disk.
    let m = mount(&best.file, false)?;
    let running = Version::parse(&m.bundle.manifest.version).ok();
    let chosen = running
        .as_ref()
        .is_some_and(|v| v.cmp_precedence(&best.version).is_eq());
    if m.bundle.manifest.name != r.name || !chosen || !running.as_ref().is_some_and(|v| r.req.matches(v)) {
        bail!(
            "{} was chosen as {}@{} but the loaded bundle is {}@{} (a version folder named differently from \
             its bundle's manifest, or a file replaced after it was loaded: fix the folder, or restart)",
            best.file.display(),
            best.name,
            best.version,
            m.bundle.manifest.name,
            m.bundle.manifest.version
        );
    }
    let mut pins = PINS.lock().unwrap_or_else(|e| e.into_inner());
    Ok(pins.get_or_insert_with(HashMap::new).entry(key).or_insert(m).clone())
}

/// A `plugin://` reference resolved to its bundle and the member's virtual
/// path; `None` for any other reference.
pub fn resolve_reference(reference: &str) -> Option<Result<(Arc<Mounted>, PathBuf)>> {
    let r = parse(reference)?;
    Some(r.and_then(|r| {
        let m = resolve(&r)?;
        let member = m.select(r.selector.as_deref())?;
        let path = m.path_of(&member);
        Ok((m, path))
    }))
}

// ---------------------------------------------------------------------------
// noetl plugin install | list | remove
// ---------------------------------------------------------------------------

async fn fetch(source: &str) -> Result<Vec<u8>> {
    if source.starts_with("http://") {
        bail!("refusing to install over plain http: use https:// (or download it and install the file)");
    }
    if source.starts_with("https://") {
        let resp = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(300))
            // A redirect to plain http is refused too.
            .https_only(true)
            .build()?
            .get(source)
            .send()
            .await
            .with_context(|| format!("downloading {source}"))?
            .error_for_status()
            .with_context(|| format!("downloading {source}"))?;
        if resp.content_length().is_some_and(|n| n > MAX_BUNDLE_BYTES) {
            bail!("{source} is larger than a bundle may be ({MAX_BUNDLE_BYTES} bytes)");
        }
        let mut resp = resp;
        let mut out = Vec::new();
        while let Some(chunk) = resp.chunk().await? {
            out.extend_from_slice(&chunk);
            if out.len() as u64 > MAX_BUNDLE_BYTES {
                bail!("{source} is larger than a bundle may be ({MAX_BUNDLE_BYTES} bytes)");
            }
        }
        return Ok(out);
    }
    if source.starts_with("gs://") {
        if source.contains(['*', '?', '[']) {
            bail!("{source}: name one object (wildcards would concatenate several)");
        }
        // The user's own gcloud credentials; nothing is stored by noetl.
        let out = tokio::process::Command::new("gcloud")
            .args(["storage", "cat", source])
            .stdin(std::process::Stdio::null())
            .output()
            .await
            .context("running `gcloud storage cat` (install the Google Cloud CLI for gs:// sources)")?;
        if !out.status.success() {
            bail!(
                "gcloud storage cat {source} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        if out.stdout.len() as u64 > MAX_BUNDLE_BYTES {
            bail!("{source} is larger than a bundle may be ({MAX_BUNDLE_BYTES} bytes)");
        }
        return Ok(out.stdout);
    }
    // Read through a cap: a pipe or device reports no length.
    let f = std::fs::File::open(source).with_context(|| format!("reading {source}"))?;
    let mut out = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(f, MAX_BUNDLE_BYTES + 1), &mut out)
        .with_context(|| format!("reading {source}"))?;
    if out.len() as u64 > MAX_BUNDLE_BYTES {
        bail!("{source} is larger than a bundle may be ({MAX_BUNDLE_BYTES} bytes)");
    }
    Ok(out)
}

/// `noetl plugin install`: verify the bundle, then file it in the plugin
/// home as `<name>/<version>/<name>-<version>.noetl` (atomically).
pub async fn install(source: &str, force: bool, quiet: bool) -> Result<PathBuf> {
    let bytes = fetch(source).await?;
    let b = super::read(&bytes).with_context(|| format!("{source} is not a valid bundle"))?;
    super::sign::check(b.signer.as_deref(), source)?;
    let name = b.manifest.name.clone();
    check_name(&name).with_context(|| format!("{source}: cannot install"))?;
    let version = Version::parse(&b.manifest.version)
        .with_context(|| format!("{source}: bundle version `{}` is not semver", b.manifest.version))?;
    let ndir = home()?.join(&name);
    if std::fs::symlink_metadata(&ndir).is_ok_and(|m| m.file_type().is_symlink()) {
        bail!(
            "{} is a symlink; plugins are installed only into plain directories",
            ndir.display()
        );
    }
    let dir = ndir.join(version.to_string());
    let dest = dir.join(format!("{name}-{version}.noetl"));
    if dest.exists() {
        let same = std::fs::read(&dest).map(|d| d == bytes).unwrap_or(false);
        if same {
            if !quiet {
                println!("{name}@{version} is already installed ({})", dest.display());
            }
            return Ok(dest);
        }
        if !force {
            bail!(
                "{name}@{version} is already installed with different contents ({}); bump the bundle \
                 version, or pass --force to replace it",
                dest.display()
            );
        }
    }
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let tmp = dir.join(format!(".{name}-{version}.noetl.{}.tmp", std::process::id()));
    let written = (|| -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        std::io::Write::write_all(&mut f, &bytes)?;
        f.sync_all()?;
        if force {
            std::fs::rename(&tmp, &dest)
        } else {
            // Fails if another install filed this version meanwhile.
            match std::fs::hard_link(&tmp, &dest) {
                Ok(()) => std::fs::remove_file(&tmp),
                // No hard links on this filesystem (FAT, some network mounts).
                Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
                    let mut d = std::fs::OpenOptions::new().write(true).create_new(true).open(&dest)?;
                    let copied = std::io::Write::write_all(&mut d, &bytes).and_then(|()| d.sync_all());
                    if let Err(e) = copied {
                        // Never leave a partial bundle filed under its version.
                        let _ = std::fs::remove_file(&dest);
                        return Err(e);
                    }
                    std::fs::remove_file(&tmp)
                }
                Err(e) => Err(e),
            }
        }
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        if !force && e.kind() == std::io::ErrorKind::AlreadyExists {
            bail!(
                "{name}@{version} was installed by another process meanwhile ({}); pass --force to replace it",
                dest.display()
            );
        }
        return Err(e).with_context(|| format!("writing {} (via {})", dest.display(), tmp.display()));
    }
    if !quiet {
        println!(
            "Installed {name}@{version} -> {} ({} playbook(s), sha256:{})",
            dest.display(),
            b.manifest.playbooks.len(),
            b.id
        );
    }
    Ok(dest)
}

/// `noetl plugin list`: every bundle on the search path.
pub fn list(json: bool) -> Result<()> {
    let mut rows = Vec::new();
    for d in search_path() {
        for c in candidates(&d, None) {
            rows.push(c);
        }
    }
    if json {
        let v: Vec<serde_json::Value> = rows
            .iter()
            .map(|c| serde_json::json!({"name": c.name, "version": c.version.to_string(), "file": c.file}))
            .collect();
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    if rows.is_empty() {
        println!(
            "No plugins found (searched: {}).",
            search_path()
                .iter()
                .map(|d| d.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
        return Ok(());
    }
    for c in rows {
        println!("{}@{}\t{}", c.name, c.version, c.file.display());
    }
    Ok(())
}

/// `noetl plugin remove name[@version]`: delete installed versions from the
/// plugin home only (never from `--plugins-dir` or `NOETL_PLUGIN_PATH`).
pub fn remove(spec: &str, force: bool, quiet: bool) -> Result<()> {
    let (name, version) = match spec.split_once('@') {
        Some((n, v)) => (
            n,
            Some(Version::parse(v).with_context(|| format!("version `{v}` is not semver"))?),
        ),
        None => (spec, None),
    };
    check_name(name)?;
    let home = home()?;
    let ndir = home.join(name);
    let is_real_dir = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    if std::fs::symlink_metadata(&ndir).is_ok_and(|m| m.file_type().is_symlink()) {
        bail!("{} is a symlink; remove it yourself", ndir.display());
    }
    let targets: Vec<PathBuf> = match &version {
        Some(v) => vec![ndir.join(v.to_string())],
        None => match std::fs::read_dir(&ndir) {
            Ok(rd) => {
                let mut v: Vec<PathBuf> = rd
                    .filter_map(|e| e.ok().map(|e| e.path()))
                    // Only version folders: `remove name` leaves anything else
                    // under <name>/ (and every dot-file) alone.
                    .filter(|p| {
                        p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| Version::parse(n).is_ok())
                    })
                    .collect();
                v.sort();
                v
            }
            Err(_) => Vec::new(),
        },
    };
    if targets.is_empty() || !targets.iter().all(|t| is_real_dir(t)) {
        bail!(
            "{spec} is not installed in {} (or is not a plain directory)",
            home.display()
        );
    }
    // A plugin's relative data paths (file sinks, DuckDB) resolve next to its
    // bundle, i.e. in these folders: never delete that silently.
    if !force {
        for t in &targets {
            let extra: Vec<String> = std::fs::read_dir(t)
                .with_context(|| format!("reading {}", t.display()))?
                .filter_map(|e| e.ok())
                .filter(|e| e.path().extension().and_then(|x| x.to_str()) != Some("noetl"))
                .filter(|e| {
                    let n = e.file_name();
                    let n = n.to_string_lossy();
                    // Finder metadata and a crashed install's temp file.
                    n != ".DS_Store" && !(n.starts_with('.') && n.ends_with(".tmp"))
                })
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            if !extra.is_empty() {
                bail!(
                    "{} holds more than the bundle ({}): data the plugin wrote? pass --force to delete it too",
                    t.display(),
                    extra.join(", ")
                );
            }
        }
    }
    for t in &targets {
        std::fs::remove_dir_all(t).with_context(|| format!("removing {}", t.display()))?;
    }
    if std::fs::read_dir(&ndir).is_ok_and(|mut r| r.next().is_none()) {
        let _ = std::fs::remove_dir(&ndir);
    }
    if !quiet {
        println!(
            "Removed {spec} ({})",
            targets
                .iter()
                .map(|t| t.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_name_range_and_selector() {
        let r = parse("plugin://orders@^1.2#sync").unwrap().unwrap();
        assert_eq!(r.name, "orders");
        assert!(r.req.matches(&Version::parse("1.9.0").unwrap()));
        assert!(!r.req.matches(&Version::parse("2.0.0").unwrap()));
        assert_eq!(r.selector.as_deref(), Some("sync"));
        let r = parse("plugin://orders").unwrap().unwrap();
        assert_eq!(r.req, VersionReq::STAR);
        assert_eq!(r.selector, None);
        // A bare version is a caret range, as in Cargo.
        let r = parse("plugin://orders@1.2.3").unwrap().unwrap();
        assert!(r.req.matches(&Version::parse("1.4.0").unwrap()));
        assert!(parse("orders.yaml").is_none());
        for bad in [
            "plugin://",
            "plugin://Orders",
            "plugin://a/b",
            "plugin://../x",
            "plugin://x@nope",
            "plugin://x#",
            "plugin://x@",
        ] {
            assert!(parse(bad).unwrap().is_err(), "{bad}");
        }
    }
}
