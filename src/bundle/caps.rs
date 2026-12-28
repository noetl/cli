//! Bundle capability enforcement: a bundled playbook may use only the tool
//! kinds and http/mcp hosts its manifest declares (`capabilities.tools`,
//! `capabilities.hosts`, recorded by `noetl compile`).
//!
//! Checked on the host side when a step's tool runs from a bundle. The host
//! of a `kind: http` URL and of a `kind: mcp` endpoint is checked after
//! templates are rendered, so a templated URL is checked by its real host;
//! so is the host of a `kind: python` `script.source.type: http` URL, and the
//! exact host a `kind: object_store` call contacts, taken from the tool's own
//! plan once its credential is resolved (a credential can name the endpoint).
//! `kind: python` is its own capability (it runs arbitrary code, like
//! `shell`). Other network access (redirects, agents, providers, databases, duckdb
//! httpfs, subscriptions, sinks) is limited by the tool kind only.
//! A manifest host `*` (a URL that was templated at compile time) allows any
//! host. Loose YAML is never checked.
//!
//! The local files of a `kind: object_store` step (`file_path`,
//! `auth.service_account_file`) must be inside the playbook's data directory
//! once symlinks are resolved ([`check_file`]).
//!
//! Modes (`--capabilities off|warn|enforce`, or
//! `NOETL_BUNDLE_CAPABILITIES`): `noetl serve` and `noetl subscribe`
//! enforce by default, `noetl run` warns. Operators widen a bundle with
//! `--allow-tool KIND` and `--allow-host HOST` (repeatable).
//!
//! Not covered yet: credential aliases, other filesystem paths, environment
//! variables, and the token requests object_store makes to Google (the
//! manifest does not record them).

use super::Mounted;
use anyhow::{bail, Result};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, RwLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Mode {
    Off,
    Warn,
    Enforce,
}

#[derive(Debug, Clone)]
struct Settings {
    mode: Mode,
    tools: Vec<String>,
    hosts: Vec<String>,
}

static SETTINGS: RwLock<Option<Settings>> = RwLock::new(None);
static WARNED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

fn env_mode() -> Result<Option<Mode>> {
    match std::env::var("NOETL_BUNDLE_CAPABILITIES") {
        Err(_) => Ok(None),
        Ok(v) => match v.trim().to_ascii_lowercase().as_str() {
            "" => Ok(None),
            "off" => Ok(Some(Mode::Off)),
            "warn" => Ok(Some(Mode::Warn)),
            "enforce" => Ok(Some(Mode::Enforce)),
            other => bail!("NOETL_BUNDLE_CAPABILITIES=`{other}`: expected off, warn or enforce"),
        },
    }
}

/// Tool kinds `--allow-tool` accepts (the DSL kinds `kind_of` returns).
pub const KINDS: &[&str] = &[
    "shell",
    "http",
    "playbook",
    "duckdb",
    "postgres",
    "auth",
    "sink",
    "rhai",
    "provider",
    "agent",
    "mcp",
    "subscription",
    "wasm",
    "python",
    "object_store",
];

/// Normalize a host the way `url::Url::host_str` reports it: lowercase,
/// punycode, IPv6 in brackets, no trailing dot. `*` stays `*` (any host).
/// `None` if it isn't a bare host (a scheme, port, userinfo or path).
pub fn normalize_host(h: &str) -> Option<String> {
    let h = h.trim();
    if h == "*" {
        return Some("*".into());
    }
    let bare = h.trim_end_matches('.');
    // No userinfo, path or query; a port only inside an IPv6 literal.
    if bare.is_empty() || bare.contains(['@', '/', '?', '#']) {
        return None;
    }
    let is_v6 = bare.parse::<std::net::Ipv6Addr>().is_ok() || (bare.starts_with('[') && bare.ends_with(']'));
    if bare.contains(':') && !is_v6 {
        return None;
    }
    let candidate = if bare.contains(':') && !bare.starts_with('[') && bare.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{bare}]")
    } else {
        bare.to_string()
    };
    let u = url::Url::parse(&format!("http://{candidate}/")).ok()?;
    if u.port().is_some() || u.username() != "" || u.path() != "/" {
        return None;
    }
    u.host_str().map(|s| s.trim_end_matches('.').to_ascii_lowercase())
}

/// Set the process settings: the flag, else the environment, else `default`.
/// An invalid `NOETL_BUNDLE_CAPABILITIES`, `--allow-tool` or `--allow-host`
/// value is an error.
pub fn configure(mode: Option<Mode>, default: Mode, allow_tools: &[String], allow_hosts: &[String]) -> Result<()> {
    let (mode, source) = match mode {
        Some(m) => (m, "--capabilities"),
        None => match env_mode()? {
            Some(m) => (m, "NOETL_BUNDLE_CAPABILITIES"),
            None => (default, "default"),
        },
    };
    let mut tools = Vec::new();
    for t in allow_tools {
        let t = t.trim().to_ascii_lowercase();
        if !KINDS.contains(&t.as_str()) {
            bail!("--allow-tool `{t}`: expected one of {}", KINDS.join(", "));
        }
        tools.push(t);
    }
    let mut hosts = Vec::new();
    for h in allow_hosts {
        match normalize_host(h) {
            Some(n) => hosts.push(n),
            None => {
                bail!("--allow-host `{h}`: expected a host name or IP address without a scheme, port, userinfo or path")
            }
        }
    }
    if mode != default || !tools.is_empty() || !hosts.is_empty() {
        eprintln!(
            "bundle capabilities: {} (from {source}){}{}",
            mode_name(mode),
            if tools.is_empty() {
                String::new()
            } else {
                format!("; extra tools: {}", tools.join(", "))
            },
            if hosts.is_empty() {
                String::new()
            } else {
                format!("; extra hosts: {}", hosts.join(", "))
            },
        );
    }
    *SETTINGS.write().unwrap_or_else(|e| e.into_inner()) = Some(Settings { mode, tools, hosts });
    Ok(())
}

fn mode_name(m: Mode) -> &'static str {
    match m {
        Mode::Off => "off",
        Mode::Warn => "warn",
        Mode::Enforce => "enforce",
    }
}

fn settings() -> Settings {
    if let Some(s) = SETTINGS.read().unwrap_or_else(|e| e.into_inner()).clone() {
        return s;
    }
    // Not configured by a command: the environment, else warn; an invalid
    // value enforces (fail closed).
    let mode = env_mode().map(|m| m.unwrap_or(Mode::Warn)).unwrap_or(Mode::Enforce);
    Settings {
        mode,
        tools: Vec::new(),
        hosts: Vec::new(),
    }
}

fn host_allowed(declared: &[String], extra: &[String], host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    declared.iter().chain(extra).any(|d| {
        let d = d.trim_end_matches('.').to_ascii_lowercase();
        d == "*" || d == host
    })
}

/// Most warnings kept per process, so a long-running `serve` in warn mode
/// can't grow the dedup set without bound.
const MAX_WARNED: usize = 1024;

/// Check one tool use by a playbook running from `bundle`: its kind, and
/// with `host: Some(..)` the rendered URL's host (`Some(None)` for a URL
/// without a host). `host: None` checks the kind only.
pub fn check(bundle: &Mounted, kind: &str, host: Option<Option<&str>>) -> Result<()> {
    let s = settings();
    if s.mode == Mode::Off {
        return Ok(());
    }
    let caps = &bundle.bundle.manifest.capabilities;
    let name = format!("{}@{}", bundle.bundle.manifest.name, bundle.bundle.manifest.version);
    let mut problems = Vec::new();
    // `noop` steps carry no capability.
    if kind != "noop" && !caps.tools.iter().chain(&s.tools).any(|t| t.eq_ignore_ascii_case(kind)) {
        problems.push(format!(
            "a step uses tool kind `{kind}`, which {name} does not declare (declared: {}); \
             pass --allow-tool {kind} to permit it",
            if caps.tools.is_empty() {
                "none".to_string()
            } else {
                caps.tools.join(", ")
            }
        ));
    }
    match host {
        None => {}
        Some(Some(h)) if host_allowed(&caps.hosts, &s.hosts, h) => {}
        Some(Some(h)) => problems.push(format!(
            "a `{kind}` step calls host `{h}`, which {name} does not declare (declared: {}); \
             pass --allow-host {h} to permit it{}",
            if caps.hosts.is_empty() {
                "none".to_string()
            } else {
                caps.hosts.join(", ")
            },
            if kind == "mcp" && predates_mcp_hosts(&bundle.bundle.manifest.noetl.built_with) {
                format!(
                    " (it was built with noetl {}, which may predate compile recording mcp \
                     hosts; if so, recompile it to declare them)",
                    bundle.bundle.manifest.noetl.built_with
                )
            } else {
                String::new()
            }
        )),
        Some(None) if host_allowed(&caps.hosts, &s.hosts, "*") => {}
        Some(None) => problems.push(format!(
            "a `{kind}` step calls a URL without a host, which {name} cannot declare"
        )),
    }
    report(bundle, s.mode, problems)
}

/// Check that a local file a tool is about to read or write is inside
/// `data_dir`, the directory the playbook's relative data paths resolve in,
/// after every symlink of both is resolved.  The file need not exist.
pub fn check_file(bundle: &Mounted, kind: &str, data_dir: &Path, path: &Path) -> Result<()> {
    let s = settings();
    if s.mode == Mode::Off || file_inside(data_dir, path) {
        return Ok(());
    }
    let problem = format!(
        "a `{kind}` step of {}@{} uses the local file `{}`, which is not inside the playbook's data directory `{}` \
         (symlinks resolved)",
        bundle.bundle.manifest.name,
        bundle.bundle.manifest.version,
        path.display(),
        data_dir.display()
    );
    report(bundle, s.mode, vec![problem])
}

/// Whether `path` is under `dir`, both resolved.  One that cannot be resolved
/// (no permission, a symlink loop) is not.
fn file_inside(dir: &Path, path: &Path) -> bool {
    match (resolve_links(dir), resolve_links(path)) {
        (Ok(dir), Ok(path)) => path.starts_with(dir),
        _ => false,
    }
}

/// `path` made absolute with every symlink followed the way the OS would, a
/// dangling one included.  Unlike `canonicalize`, components that do not
/// exist yet are kept, because a download may create them.
fn resolve_links(path: &Path) -> std::io::Result<PathBuf> {
    /// As many links as Linux follows in one path.
    const MAX_LINKS: usize = 40;
    // Joined, not `std::path::absolute`: `..` must apply after the links.
    let absolute = std::env::current_dir()?.join(path);
    let own = |c: Component<'_>| c.as_os_str().to_os_string();
    // Components still to walk, the next one last.
    let mut rest: Vec<OsString> = absolute.components().rev().map(own).collect();
    let mut out = PathBuf::new();
    let mut links = 0;
    while let Some(part) = rest.pop() {
        if part == ".." {
            out.pop();
            continue;
        }
        if part == "." {
            continue;
        }
        // A root or prefix replaces `out`.
        let next = out.join(&part);
        match std::fs::symlink_metadata(&next) {
            Ok(meta) if meta.file_type().is_symlink() => {
                links += 1;
                if links > MAX_LINKS {
                    return Err(std::io::Error::other("too many symbolic links"));
                }
                let target = std::fs::read_link(&next)?;
                rest.extend(target.components().rev().map(own));
            }
            Ok(_) => out = next,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => out = next,
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

/// Refuse (`enforce`) or print once (`warn`) the problems found.
fn report(bundle: &Mounted, mode: Mode, problems: Vec<String>) -> Result<()> {
    if problems.is_empty() {
        return Ok(());
    }
    match mode {
        Mode::Enforce => bail!("capability denied: {}", problems.join("; ")),
        Mode::Warn => {
            let mut warned = WARNED.lock().unwrap_or_else(|e| e.into_inner());
            for problem in problems {
                let key = format!("{}:{problem}", bundle.bundle.id);
                if warned.len() < MAX_WARNED && warned.insert(key) {
                    eprintln!(
                        "{}",
                        noetl_executor::secret_scrubber::scrub_str(&format!(
                            "warning: capability not declared: {problem} \
                             (pass --capabilities enforce to refuse it)"
                        ))
                    );
                }
            }
            Ok(())
        }
        Mode::Off => Ok(()),
    }
}

/// The first noetl whose `compile` records mcp endpoint hosts. A bundle built
/// before it declares no mcp hosts, so enforcement refuses its mcp steps
/// until it is recompiled (or the host is allowed); the error says so.
const FIRST_MCP_HOSTS: semver::Version = semver::Version::new(9, 21, 0);

fn predates_mcp_hosts(built_with: &str) -> bool {
    semver::Version::parse(built_with).is_ok_and(|v| v < FIRST_MCP_HOSTS)
}

/// The DSL kind name of a tool (as the manifest records it).
pub fn kind_of(tool: &noetl_executor::playbook::Tool) -> &'static str {
    use noetl_executor::playbook::Tool;
    match tool {
        Tool::Shell { .. } => "shell",
        Tool::Http { .. } => "http",
        Tool::Playbook { .. } => "playbook",
        Tool::DuckDb { .. } => "duckdb",
        Tool::Postgres { .. } => "postgres",
        Tool::Auth { .. } => "auth",
        Tool::Sink { .. } => "sink",
        Tool::Rhai { .. } => "rhai",
        Tool::Provider { .. } => "provider",
        Tool::Agent { .. } => "agent",
        Tool::Mcp { .. } => "mcp",
        Tool::Subscription { .. } => "subscription",
        Tool::Wasm { .. } => "wasm",
        Tool::Python { .. } => "python",
        Tool::ObjectStore { .. } => "object_store",
        Tool::Noop { .. } => "noop",
        Tool::Unsupported => "unsupported",
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn bundles_before_9_21_predate_mcp_hosts() {
        assert!(super::predates_mcp_hosts("9.20.0"));
        assert!(super::predates_mcp_hosts("9.15.3"));
        assert!(!super::predates_mcp_hosts("9.21.0"));
        assert!(!super::predates_mcp_hosts("10.0.0"));
        assert!(!super::predates_mcp_hosts("not-a-version"));
    }

    use super::*;

    #[test]
    fn host_matching() {
        let d = vec!["api.example.com".to_string(), "[::1]".to_string(), "x.org.".to_string()];
        assert!(host_allowed(&d, &[], "API.example.com"));
        assert!(host_allowed(&d, &[], "api.example.com."));
        assert!(host_allowed(&d, &[], "[::1]"));
        assert!(host_allowed(&d, &[], "x.org"));
        assert!(!host_allowed(&d, &[], "evil.com"));
        assert!(!host_allowed(&d, &[], "*"));
        assert!(host_allowed(&["*".to_string()], &[], "anything"));
        assert!(host_allowed(&[], &["evil.com".to_string()], "evil.com"));
    }

    #[test]
    fn allow_host_is_normalized() {
        assert_eq!(normalize_host("API.Example.com.").as_deref(), Some("api.example.com"));
        assert_eq!(normalize_host("::1").as_deref(), Some("[::1]"));
        assert_eq!(normalize_host("[::1]").as_deref(), Some("[::1]"));
        assert_eq!(normalize_host("bücher.de").as_deref(), Some("xn--bcher-kva.de"));
        assert_eq!(normalize_host("*").as_deref(), Some("*"));
        assert_eq!(normalize_host("localhost:5432"), None);
        assert_eq!(normalize_host("https://x.org"), None);
        assert_eq!(normalize_host("x.org/path"), None);
        assert_eq!(normalize_host("x.org:80"), None);
        assert_eq!(normalize_host(":pw@x.org"), None);
        assert_eq!(normalize_host("[::1]:80"), None);
    }

    #[cfg(unix)]
    #[test]
    fn files_are_confined_after_links_are_resolved() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let outside = root.path().join("outside");
        std::fs::create_dir_all(data.join("sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(data.join("in.txt"), "x").unwrap();
        std::fs::write(outside.join("secret"), "x").unwrap();
        symlink(&outside, data.join("out-dir")).unwrap();
        symlink(outside.join("secret"), data.join("out-file")).unwrap();
        symlink("../outside/new", data.join("dangling")).unwrap();
        symlink("sub", data.join("in-link")).unwrap();
        symlink("loop", data.join("loop")).unwrap();
        for ok in [
            "in.txt",
            "new/deep/file",
            "sub/../in.txt",
            "in-link/new",
            "in-link/../in.txt",
        ] {
            assert!(file_inside(&data, &data.join(ok)), "{ok}");
        }
        for bad in [
            "../outside/secret",
            "out-dir/new",
            "out-dir/../data-other",
            "out-file",
            "dangling",
            "sub/../../outside/secret",
            "loop",
        ] {
            assert!(!file_inside(&data, &data.join(bad)), "{bad}");
        }
        assert!(!file_inside(&data, Path::new("/etc/hosts")));
        // A sibling whose name starts with the directory's is outside.
        assert!(!file_inside(&data, &root.path().join("data-other/x")));
        // The data directory itself may be reached through a link.
        symlink(&data, root.path().join("alias")).unwrap();
        assert!(file_inside(&root.path().join("alias"), &data.join("in.txt")));
    }
}
