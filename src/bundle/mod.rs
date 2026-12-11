//! `.noetl` bundles: compiled, pinned playbook sets (PR 1.1 of the
//! playbook-to-wasm plan, option (a)).
//!
//! A bundle is a deterministic, uncompressed tar:
//!
//! * `manifest.json` first ([`Manifest`]);
//! * `src/<path>.yaml`: every playbook in the closure, byte for byte as it was
//!   compiled (YAML stays the source of truth, so a bundle can be rebuilt).
//!
//! Entries are sorted, with mtime 0, uid/gid 0 and mode 0644, so the same
//! inputs give byte-identical bundles. A bundle's identity is the sha256 of
//! its manifest bytes; the manifest lists the sha256 of every other file.
//!
//! [`read`] never touches the filesystem: it accepts regular-file entries
//! only (no links, devices or directories), refuses absolute paths, `..`,
//! duplicates, unlisted files and anything over the size caps, checks every
//! hash, and gates on the format major and the minimum noetl version. It
//! then requires the canonical layout: the bytes must be exactly what
//! [`write`] produces for the same members, so the manifest is first and
//! there is no PAX record, padding variation or trailing data a bundle id
//! does not cover.

pub mod caps;
pub mod compile;
pub mod plugin;
pub mod sign;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

/// The format this noetl writes and reads.
pub const FORMAT: &str = "noetl-bundle/1";
const FORMAT_NAME: &str = "noetl-bundle";
const FORMAT_MAJOR: &str = "1";
/// The `noetl.min` [`compile::compile`] writes: a lower bound, not the exact
/// release that added the reader (a noetl without a bundle reader never
/// consults it). Raise it to a real release when an addition to format 1
/// needs a newer reader.
pub const FORMAT_MIN_NOETL: &str = "9.15.0";
/// The manifest's member name.
pub const MANIFEST: &str = "manifest.json";
/// Where playbook sources live in the bundle.
pub const SRC_PREFIX: &str = "src/";
/// The largest bundle [`read`] accepts.
pub const MAX_BUNDLE_BYTES: u64 = 64 * 1024 * 1024;
/// The largest single member.
pub const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// The most members.
pub const MAX_FILES: usize = 4096;
/// The longest member path.
pub const MAX_PATH_LEN: usize = 240;

/// `manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// `noetl-bundle/1`.
    pub format: String,
    pub name: String,
    /// Semver.
    pub version: String,
    /// The member path of the playbook `noetl run x.noetl` runs.
    pub entry: String,
    pub noetl: NoetlVersions,
    /// Every playbook, sorted by path.
    pub playbooks: Vec<PlaybookEntry>,
    pub capabilities: Capabilities,
    /// Every member except the manifest, sorted by path.
    pub files: Vec<FileEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoetlVersions {
    /// The oldest noetl that may load the bundle.
    pub min: String,
    /// The noetl that compiled it.
    pub built_with: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaybookEntry {
    /// Member path (`src/...`).
    pub path: String,
    /// `metadata.name`.
    pub name: String,
    /// `sha256:<hex>` of the source bytes.
    pub digest: String,
    /// Member paths of the playbooks this one calls (`kind: playbook`, agent
    /// tool `playbook:` bindings), pinned at compile time; sorted.
    pub children: Vec<String>,
}

/// What the playbooks in the bundle can do, for review and (PR 1.6) for the
/// host to enforce. Informational only in this format revision.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    /// Every tool `kind`, sorted.
    pub tools: Vec<String>,
    /// Every literal `kind: http` host, sorted; `*` when a URL is templated.
    pub hosts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: String,
    /// Lowercase hex.
    pub sha256: String,
    pub size: u64,
}

/// A bundle [`read`] accepted.
#[derive(Debug, Clone)]
pub struct Bundle {
    pub manifest: Manifest,
    /// sha256 (hex) of the manifest bytes: the bundle's identity.
    pub id: String,
    /// Every member except the manifest and the signature, by path.
    pub files: BTreeMap<String, Vec<u8>>,
    /// The manifest's exact bytes (what the id hashes and a signature covers).
    pub manifest_bytes: Vec<u8>,
    /// The publisher id of a verified signature ([`sign`]); `None` unsigned.
    pub signer: Option<String>,
    /// The `signature.json` member, when signed.
    pub signature: Option<Vec<u8>>,
}

impl Bundle {
    /// The source of the playbook at member `path`.
    pub fn source(&self, path: &str) -> Option<&str> {
        self.files.get(path).and_then(|b| std::str::from_utf8(b).ok())
    }

    /// The manifest entry of the playbook at member `path`.
    pub fn playbook(&self, path: &str) -> Option<&PlaybookEntry> {
        self.manifest.playbooks.iter().find(|p| p.path == path)
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// A member path is relative, `/`-separated, and made of plain names only.
pub fn check_member_path(path: &str) -> Result<()> {
    if path.is_empty() || path.len() > MAX_PATH_LEN {
        let shown: String = path.chars().take(60).collect();
        bail!(
            "bundle member path `{}…` ({} bytes) is empty or longer than {MAX_PATH_LEN} bytes",
            shown.escape_debug(),
            path.len()
        );
    }
    if !path.is_ascii() || path.starts_with('/') || path.contains('\\') || path.chars().any(|c| c.is_ascii_control()) {
        bail!(
            "bundle member path `{}` is not a relative `/`-separated ASCII path",
            path.escape_debug()
        );
    }
    if path.split('/').any(|c| c.is_empty() || c == "." || c == "..") {
        bail!("bundle member path `{path}` has an empty, `.` or `..` component");
    }
    Ok(())
}

/// The deterministic tar of `manifest_bytes` and `files`.
pub fn write(manifest_bytes: &[u8], files: &BTreeMap<String, Vec<u8>>) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    append_member(&mut out, MANIFEST, manifest_bytes)?;
    for (path, data) in files {
        append_member(&mut out, path, data)?;
    }
    // End of archive: two zero blocks.
    out.extend_from_slice(&[0u8; 1024]);
    Ok(out)
}

/// One POSIX ustar member, written by this crate (not the `tar` crate), so
/// the canonical byte form of a bundle is defined here: a regular file, mode
/// 0644, uid/gid 0, mtime 0, empty user and group names, no extension
/// records. A path over 100 bytes is split at a `/` into the ustar `prefix`
/// (up to 155 bytes) and `name` (up to 100), at the first split that fits.
fn append_member(out: &mut Vec<u8>, path: &str, data: &[u8]) -> Result<()> {
    check_member_path(path)?;
    let (prefix, name) = ustar_split(path)
        .ok_or_else(|| anyhow::anyhow!("bundle member path `{path}` cannot be stored in a ustar header"))?;
    let mut h = [0u8; 512];
    h[..name.len()].copy_from_slice(name.as_bytes());
    let octal = |h: &mut [u8; 512], at: usize, width: usize, value: u64| {
        // `width - 1` octal digits, then NUL.
        let text = format!("{:0w$o}", value, w = width - 1);
        h[at..at + width - 1].copy_from_slice(text.as_bytes());
    };
    octal(&mut h, 100, 8, 0o644);
    octal(&mut h, 108, 8, 0);
    octal(&mut h, 116, 8, 0);
    if data.len() as u64 > MAX_FILE_BYTES {
        bail!(
            "bundle member `{path}` is {} bytes; the limit is {MAX_FILE_BYTES}",
            data.len()
        );
    }
    octal(&mut h, 124, 12, data.len() as u64);
    octal(&mut h, 136, 12, 0);
    h[156] = b'0';
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    h[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
    // Checksum: the byte sum with the checksum field read as spaces.
    h[148..156].copy_from_slice(b"        ");
    let sum: u32 = h.iter().map(|b| *b as u32).sum();
    let text = format!("{sum:06o}\0 ");
    h[148..156].copy_from_slice(text.as_bytes());
    out.extend_from_slice(&h);
    out.extend_from_slice(data);
    out.resize(out.len().div_ceil(512) * 512, 0);
    Ok(())
}

fn ustar_split(path: &str) -> Option<(&str, &str)> {
    if path.len() <= 100 {
        return Some(("", path));
    }
    path.match_indices('/')
        .map(|(i, _)| (&path[..i], &path[i + 1..]))
        .find(|(prefix, name)| prefix.len() <= 155 && !name.is_empty() && name.len() <= 100)
}

/// Parse and verify a bundle held in memory (see the module docs).
pub fn read(bytes: &[u8]) -> Result<Bundle> {
    if bytes.len() as u64 > MAX_BUNDLE_BYTES {
        bail!("the bundle is {} bytes; the limit is {MAX_BUNDLE_BYTES}", bytes.len());
    }
    let mut members: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut archive = tar::Archive::new(bytes);
    for entry in archive.entries().context("reading the bundle")? {
        let mut entry = entry.context("reading a bundle entry")?;
        let path = String::from_utf8(entry.path_bytes().into_owned())
            .map_err(|_| anyhow::anyhow!("a bundle member path is not UTF-8"))?;
        check_member_path(&path)?;
        let kind = entry.header().entry_type();
        if kind != tar::EntryType::Regular {
            bail!("bundle member `{path}` is not a regular file ({kind:?})");
        }
        let size = entry.size();
        if size > MAX_FILE_BYTES {
            bail!("bundle member `{path}` is {size} bytes; the limit is {MAX_FILE_BYTES}");
        }
        if members.len() >= MAX_FILES {
            bail!("the bundle has more than {MAX_FILES} members");
        }
        let mut data = Vec::with_capacity(size as usize);
        (&mut entry).take(MAX_FILE_BYTES + 1).read_to_end(&mut data)?;
        if data.len() as u64 != size {
            bail!("bundle member `{path}` does not hold the size its header gives");
        }
        if members.insert(path.clone(), data).is_some() {
            bail!("bundle member `{path}` appears twice");
        }
    }

    let manifest_bytes = members
        .remove(MANIFEST)
        .ok_or_else(|| anyhow::anyhow!("the bundle has no {MANIFEST}"))?;
    // A signature is not a manifest file; a present one must verify.
    let signature = members.remove(sign::SIGNATURE);
    let signer = match &signature {
        Some(s) => Some(sign::verify(s, &manifest_bytes)?),
        None => None,
    };
    let manifest: Manifest = serde_json::from_slice(&manifest_bytes).context("parsing the bundle manifest")?;
    for s in m_strings(&manifest) {
        if s.chars().any(char::is_control) {
            bail!("the bundle manifest has a control character in `{}`", s.escape_debug());
        }
    }
    check_format(&manifest)?;
    check_name(&manifest.name)?;

    let listed: BTreeSet<&str> = manifest.files.iter().map(|f| f.path.as_str()).collect();
    if listed.len() != manifest.files.len() {
        bail!("the bundle manifest lists a file twice");
    }
    for path in members.keys() {
        if !listed.contains(path.as_str()) {
            bail!("bundle member `{path}` is not listed in the manifest");
        }
    }
    for file in &manifest.files {
        check_member_path(&file.path)?;
        if !file.path.starts_with(SRC_PREFIX) {
            bail!(
                "bundle file `{}` is outside {SRC_PREFIX} (not in format {FORMAT})",
                file.path
            );
        }
        let data = members
            .get(&file.path)
            .ok_or_else(|| anyhow::anyhow!("bundle file `{}` is listed but missing", file.path))?;
        if data.len() as u64 != file.size || sha256_hex(data) != file.sha256 {
            bail!("bundle file `{}` does not match its manifest hash", file.path);
        }
    }

    let playbooks: BTreeSet<&str> = manifest.playbooks.iter().map(|p| p.path.as_str()).collect();
    if playbooks.len() != manifest.playbooks.len() {
        bail!("the bundle manifest lists a playbook twice");
    }
    for pb in &manifest.playbooks {
        let data = members
            .get(&pb.path)
            .ok_or_else(|| anyhow::anyhow!("bundle playbook `{}` is not a bundle file", pb.path))?;
        if std::str::from_utf8(data).is_err() {
            bail!("bundle playbook `{}` is not UTF-8", pb.path);
        }
        if pb.name.chars().any(char::is_control) {
            bail!("bundle playbook `{}` has a control character in its name", pb.path);
        }
        if pb.digest != format!("sha256:{}", sha256_hex(data)) {
            bail!("bundle playbook `{}` does not match its digest", pb.path);
        }
        for child in &pb.children {
            if !playbooks.contains(child.as_str()) {
                bail!(
                    "bundle playbook `{}` calls `{child}`, which the bundle does not carry",
                    pb.path
                );
            }
        }
    }
    if !playbooks.contains(manifest.entry.as_str()) {
        bail!("the bundle entry `{}` is not one of its playbooks", manifest.entry);
    }

    let canonical = match &signature {
        Some(s) => {
            let mut all = members.clone();
            all.insert(sign::SIGNATURE.to_string(), s.clone());
            write(&manifest_bytes, &all)?
        }
        None => write(&manifest_bytes, &members)?,
    };
    if canonical != bytes {
        bail!("the bundle is not in canonical form (rebuild it with `noetl compile`)");
    }

    Ok(Bundle {
        id: sha256_hex(&manifest_bytes),
        manifest,
        files: members,
        manifest_bytes,
        signer,
        signature,
    })
}

/// Read a bundle file from disk (size-capped before it is read).
pub fn read_file(path: &std::path::Path) -> Result<Bundle> {
    let meta = std::fs::metadata(path).with_context(|| format!("reading {}", path.display()))?;
    if !meta.is_file() {
        bail!("{} is not a file", path.display());
    }
    if meta.len() > MAX_BUNDLE_BYTES {
        bail!(
            "{} is {} bytes; the bundle limit is {MAX_BUNDLE_BYTES}",
            path.display(),
            meta.len()
        );
    }
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    read(&bytes).with_context(|| format!("{} is not a valid bundle", path.display()))
}

/// The free-text manifest fields `inspect` prints.
fn m_strings(m: &Manifest) -> impl Iterator<Item = &String> {
    [&m.format, &m.version, &m.entry, &m.noetl.min, &m.noetl.built_with]
        .into_iter()
        .chain(
            m.playbooks
                .iter()
                .flat_map(|p| [&p.path, &p.name, &p.digest].into_iter().chain(p.children.iter())),
        )
        .chain(m.files.iter().map(|f| &f.path))
        .chain(m.capabilities.tools.iter())
        .chain(m.capabilities.hosts.iter())
}

/// A bundle name: 1-128 of `[A-Za-z0-9._-]`, starting with a letter or digit.
pub(crate) fn check_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 128
        && name.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !ok {
        bail!(
            "bundle name `{}` must be 1-128 of [A-Za-z0-9._-], starting with a letter or digit",
            name.escape_debug()
        );
    }
    Ok(())
}

fn check_format(manifest: &Manifest) -> Result<()> {
    let (name, major) = manifest
        .format
        .split_once('/')
        .unwrap_or((manifest.format.as_str(), ""));
    if name != FORMAT_NAME || major != FORMAT_MAJOR {
        bail!(
            "bundle format `{}` is not supported by this noetl (it reads {FORMAT})",
            manifest.format
        );
    }
    let min = semver::Version::parse(&manifest.noetl.min)
        .with_context(|| format!("the bundle's noetl.min `{}` is not a version", manifest.noetl.min))?;
    let ours = semver::Version::parse(env!("CARGO_PKG_VERSION")).expect("the crate version is semver");
    if min > ours {
        bail!(
            "the bundle needs noetl {} or newer; this is noetl {ours}. Upgrade noetl, or rebuild the bundle from its src/",
            manifest.noetl.min
        );
    }
    semver::Version::parse(&manifest.version)
        .with_context(|| format!("the bundle version `{}` is not semver", manifest.version))?;
    Ok(())
}

/// A verified bundle mounted for `noetl run x.noetl`.
///
/// Its playbooks appear under the `.noetl` file itself, used as a virtual
/// directory: `src/lib/a.yaml` of `/work/app.noetl` is `/work/app.noetl/lib/a.yaml`.
/// No real file can be at such a path (the `.noetl` is a file), and two
/// bundles never share one. Sources are read from memory only: a path that is
/// not one of the bundle's playbooks is refused, never read from disk. Any of
/// the bundle's playbooks may be called as a child, not only the pinned
/// `children` (compile pins every literal child, so a compiled bundle carries
/// them all).
///
/// A bundle is verified, not sandboxed: its playbooks can do what YAML
/// playbooks can (shell, http, files). Relative data paths (a file sink, a
/// DuckDB file) resolve against the `.noetl` file's directory
/// ([`Self::real_dir`]), not where the sources were compiled from.
#[derive(Debug)]
pub struct Mounted {
    pub bundle: Bundle,
    /// The `.noetl` file, absolute and lexically normalised: the virtual root.
    pub root: PathBuf,
    /// Its directory.
    pub dir: PathBuf,
}

impl Mounted {
    /// [`read_file`], then mount it.
    pub fn open(file: &Path) -> Result<Arc<Mounted>> {
        let bundle = read_file(file)?;
        sign::check(bundle.signer.as_deref(), &file.display().to_string())?;
        let root = lexical(&std::path::absolute(file).with_context(|| format!("resolving {}", file.display()))?);
        let dir = root
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("/"));
        Ok(Arc::new(Mounted { bundle, root, dir }))
    }

    /// Where member `member` appears.
    pub fn path_of(&self, member: &str) -> PathBuf {
        self.root.join(member.strip_prefix(SRC_PREFIX).unwrap_or(member))
    }

    /// The member at `path`: the path is normalised lexically first (as
    /// compile resolves children), then taken relative to the virtual root.
    pub fn member_of(&self, path: &Path) -> Option<String> {
        let full = lexical(path);
        let rel = full.strip_prefix(&self.root).ok()?;
        let parts: Option<Vec<&str>> = rel.components().map(|c| c.as_os_str().to_str()).collect();
        let parts = parts?;
        if parts.is_empty() {
            return None;
        }
        Some(format!("{SRC_PREFIX}{}", parts.join("/")))
    }

    /// The source of the playbook at `path`, which must be one of the
    /// bundle's playbooks.
    pub fn source_at(&self, path: &Path) -> Result<&str> {
        let member = self.member_of(path);
        member
            .as_deref()
            .filter(|m| self.bundle.playbook(m).is_some())
            .and_then(|m| self.bundle.source(m))
            .ok_or_else(|| match &member {
                Some(m) => anyhow::anyhow!(
                    "`{m}` is not a playbook in the bundle {} (a bundle runs only the playbooks it carries)",
                    self.root.display()
                ),
                None => anyhow::anyhow!(
                    "{} is outside the bundle {} (a bundle runs only the playbooks it carries)",
                    path.display(),
                    self.root.display()
                ),
            })
    }

    /// The real directory for data paths of a playbook whose (virtual)
    /// directory is `virtual_dir`: the same place relative to the `.noetl`
    /// file's directory.
    pub fn real_dir(&self, virtual_dir: &Path) -> PathBuf {
        match lexical(virtual_dir).strip_prefix(&self.root) {
            Ok(rel) => self.dir.join(rel),
            Err(_) => virtual_dir.to_path_buf(),
        }
    }

    /// The member `noetl run x.noetl#<selector>` runs: the entry without a
    /// selector, else a member path (with or without `src/`) or a
    /// `metadata.name`.
    pub fn select(&self, selector: Option<&str>) -> Result<String> {
        let m = &self.bundle.manifest;
        let Some(sel) = selector.filter(|s| !s.is_empty()) else {
            return Ok(m.entry.clone());
        };
        for candidate in [sel.to_string(), format!("{SRC_PREFIX}{sel}")] {
            if self.bundle.playbook(&candidate).is_some() {
                return Ok(candidate);
            }
        }
        let named: Vec<&PlaybookEntry> = m.playbooks.iter().filter(|p| p.name == sel).collect();
        match named.as_slice() {
            [one] => Ok(one.path.clone()),
            [] => bail!("the bundle {} has no playbook `{sel}`", self.root.display()),
            _ => bail!(
                "`{sel}` names {} playbooks in {}; use its path",
                named.len(),
                self.root.display()
            ),
        }
    }
}

/// Bundles mounted for the life of the process (`noetl serve --bundle`,
/// `--plugins-dir`, `noetl subscribe --bundle`, `dispatch.playbook:
/// x.noetl#...`). A [`crate::PlaybookRunner`] created for a path under a
/// registered bundle's virtual root reads from that bundle, so code that only
/// knows a playbook path (the serve catalog, webhook and agent runs, the
/// subscription dispatcher) runs bundled playbooks unchanged. A mounted
/// bundle is held in memory: replacing the file on disk takes a restart.
///
/// Each entry records whether it is *served*: only bundles loaded at startup
/// (`--bundle`, `--plugins-dir`) expose routes; one a subscription names in
/// `dispatch.playbook` is runnable but never appears in the serve catalog.
static REGISTRY: std::sync::RwLock<Vec<Entry>> = std::sync::RwLock::new(Vec::new());

struct Entry {
    mounted: Arc<Mounted>,
    served: bool,
    /// The file's canonical path: the same file reached another way (a
    /// symlink, `..`) is one bundle, and the first path registered owns its
    /// data directory. Byte-identical copies are separate bundles.
    canonical: PathBuf,
}

fn read_registry() -> std::sync::RwLockReadGuard<'static, Vec<Entry>> {
    REGISTRY.read().unwrap_or_else(|e| e.into_inner())
}

/// The served bundles (loaded at startup), in registration order.
pub fn registered() -> Vec<Arc<Mounted>> {
    read_registry()
        .iter()
        .filter(|e| e.served)
        .map(|e| e.mounted.clone())
        .collect()
}

/// The registered bundle whose virtual root holds `path`.
pub fn mounted_for(path: &Path) -> Option<Arc<Mounted>> {
    let reg = read_registry();
    if reg.is_empty() {
        return None;
    }
    let full = lexical(&std::path::absolute(path).ok()?);
    reg.iter()
        .find(|e| full.starts_with(&e.mounted.root))
        .map(|e| e.mounted.clone())
}

/// Open (verify) and register a bundle file, or return the one already
/// registered for that file (by path, or by canonical path: a symlink to a
/// registered bundle reuses it rather than reading it again), so a re-mount
/// never swaps code. `served`: its exposed playbooks join the serve catalog
/// (only ever widened; a bundle a subscription names is mounted not-served).
pub fn mount(file: &Path, served: bool) -> Result<Arc<Mounted>> {
    let root = lexical(&std::path::absolute(file).with_context(|| format!("resolving {}", file.display()))?);
    // Already mounted at this path: no filesystem access, so a bundle whose
    // file was removed after startup keeps running from memory.
    {
        let mut reg = REGISTRY.write().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = reg.iter_mut().find(|e| e.mounted.root == root) {
            e.served |= served;
            return Ok(e.mounted.clone());
        }
    }
    let canonical = std::fs::canonicalize(file).with_context(|| format!("reading bundle {}", file.display()))?;
    let find = |reg: &mut Vec<Entry>| {
        reg.iter_mut()
            .find(|e| e.mounted.root == root || e.canonical == canonical)
            .map(|e| {
                e.served |= served;
                e.mounted.clone()
            })
    };
    if let Some(m) = find(&mut REGISTRY.write().unwrap_or_else(|e| e.into_inner())) {
        return Ok(m);
    }
    let mounted = Mounted::open(file)?;
    let mut reg = REGISTRY.write().unwrap_or_else(|e| e.into_inner());
    // Another thread may have mounted it while this one was reading.
    if let Some(m) = find(&mut reg) {
        return Ok(m);
    }
    reg.push(Entry {
        mounted: mounted.clone(),
        served,
        canonical,
    });
    Ok(mounted)
}

/// Mount every `--bundle` file and every `*.noetl` directly in `plugins_dir`
/// (sorted by name; not recursive). Any invalid bundle fails the whole call,
/// so a service never starts with part of its code missing.
pub fn mount_all(files: &[PathBuf], plugins_dir: Option<&Path>) -> Result<Vec<Arc<Mounted>>> {
    let mut all: Vec<PathBuf> = files.to_vec();
    if let Some(dir) = plugins_dir {
        let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
            .with_context(|| format!("reading --plugins-dir {}", dir.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("noetl") && p.is_file())
            .collect();
        found.sort();
        all.extend(found);
    }
    // Verify everything first (mounted not-served), then serve one bundle
    // per name: the highest version. The served copy is also what a
    // `plugin://` reference to that name resolves to (see `plugin::resolve`),
    // so routes and plugin calls in one process run the same version.
    let mut opened: Vec<(PathBuf, Arc<Mounted>)> = Vec::new();
    for f in &all {
        let m = mount(f, false)?;
        if !opened.iter().any(|(_, o)| Arc::ptr_eq(o, &m)) {
            opened.push((f.clone(), m));
        }
    }
    // Rank: a release over a pre-release (a plain `plugin://x@^1` never
    // matches a pre-release), then the higher version; for equal rank the
    // earlier file (`--bundle` before `--plugins-dir`, then by name) wins.
    let rank = |m: &Mounted| {
        let v = semver::Version::parse(&m.bundle.manifest.version).ok();
        (v.as_ref().is_some_and(|v| v.pre.is_empty()), v)
    };
    let better = |a: &Mounted, b: &Mounted| {
        let (sa, va) = rank(a);
        let (sb, vb) = rank(b);
        sa.cmp(&sb).then_with(|| match (va, vb) {
            (Some(x), Some(y)) => x.cmp_precedence(&y),
            (x, y) => x.is_some().cmp(&y.is_some()),
        })
    };
    let mut out: Vec<Arc<Mounted>> = Vec::new();
    for (f, m) in &opened {
        let mut best = m.clone();
        for (_, o) in opened
            .iter()
            .filter(|(_, o)| o.bundle.manifest.name == m.bundle.manifest.name)
        {
            if better(o, &best).is_gt() {
                best = o.clone();
            }
        }
        // Equal rank: the first in order.
        let first_equal = opened
            .iter()
            .find(|(_, o)| o.bundle.manifest.name == m.bundle.manifest.name && better(o, &best).is_eq())
            .map(|(_, o)| o.clone())
            .expect("best itself");
        if Arc::ptr_eq(&first_equal, m) {
            out.push(mount(f, true)?);
        } else {
            let why = if better(&first_equal, m).is_eq() {
                "the same version is loaded earlier"
            } else {
                "is newer"
            };
            eprintln!(
                "   bundle : not serving {} ({}@{}): {}@{} {why}",
                f.display(),
                m.bundle.manifest.name,
                m.bundle.manifest.version,
                first_equal.bundle.manifest.name,
                first_equal.bundle.manifest.version
            );
        }
    }
    Ok(out)
}

/// `p` with `.` and `..` removed lexically.
fn lexical(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `x.noetl` or `x.noetl#selector` as (file, selector). A reference that
/// itself ends in `.noetl` has no selector (a `#` in a directory name stays
/// part of the path); otherwise the last `#` splits.
pub fn split_reference(reference: &str) -> Option<(PathBuf, Option<String>)> {
    if reference.ends_with(".noetl") {
        return Some((PathBuf::from(reference), None));
    }
    let (file, selector) = reference.rsplit_once('#')?;
    file.ends_with(".noetl")
        .then(|| (PathBuf::from(file), Some(selector.to_string())))
}

/// `noetl bundle inspect`.
pub fn inspect(path: &std::path::Path, json: bool) -> Result<()> {
    let bundle = read_file(path)?;
    if json {
        let out = serde_json::json!({ "id": bundle.id, "signer": bundle.signer, "manifest": bundle.manifest });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }
    let m = &bundle.manifest;
    println!("{}@{}  ({})", m.name, m.version, m.format);
    println!("  id:        sha256:{}", bundle.id);
    match &bundle.signer {
        Some(s) => println!("  signed:    {s} (signature valid; trust is checked when it runs)"),
        None => println!("  signed:    no"),
    }
    println!("  entry:     {}", m.entry);
    println!("  noetl:     >= {} (built with {})", m.noetl.min, m.noetl.built_with);
    println!("  tools:     {}", m.capabilities.tools.join(", "));
    if !m.capabilities.hosts.is_empty() {
        println!("  hosts:     {}", m.capabilities.hosts.join(", "));
    }
    println!("  playbooks:");
    for pb in &m.playbooks {
        println!("    {}  {}  {}", pb.path, pb.name, pb.digest);
        for child in &pb.children {
            println!("      -> {child}");
        }
    }
    Ok(())
}

/// `noetl bundle verify`: the structure and hashes ([`read`]), then the same
/// local preflight `noetl run` makes, for every playbook.
pub fn verify(path: &std::path::Path, strict: bool) -> Result<()> {
    let bundle = read_file(path)?;
    let strict = strict || crate::local_dialect::strict_from_env();
    let mut problems = Vec::new();
    for pb in &bundle.manifest.playbooks {
        let src = bundle.source(&pb.path).unwrap_or_default();
        let (errors, _) = crate::dsl::validate::validate_str_at(
            std::path::Path::new(&pb.path),
            src,
            crate::dsl::validate::Runtime::Local,
            strict,
        );
        problems.extend(errors.into_iter().map(|e| format!("{}: {e}", pb.path)));
    }
    if !problems.is_empty() {
        bail!(
            "{} does not pass the local preflight:\n  {}",
            path.display(),
            problems.join("\n  ")
        );
    }
    println!(
        "OK {}@{} sha256:{} ({} playbook(s))",
        bundle.manifest.name,
        bundle.manifest.version,
        bundle.id,
        bundle.manifest.playbooks.len()
    );
    Ok(())
}

#[cfg(test)]
mod tests;
