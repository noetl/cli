use anyhow::{Context as AnyhowContext, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Context {
    pub server_url: String,
    /// Default runtime mode: local, distributed, or auto
    #[serde(default = "default_runtime")]
    pub runtime: String,
    /// Cached gateway session token for authenticated /noetl/* proxy calls.
    #[serde(default)]
    pub gateway_session_token: Option<String>,
    /// Default Auth0 domain for gateway login command.
    #[serde(default)]
    pub gateway_auth0_domain: Option<String>,
    /// Auth0 application client_id used to construct the browser authorization URL.
    #[serde(default)]
    pub gateway_auth0_client_id: Option<String>,
    /// Auth0 redirect URI — the URL Auth0 sends the token to after login.
    #[serde(default)]
    pub gateway_auth0_redirect_uri: Option<String>,
    /// Optional Auth0 audience for password grant.
    #[serde(default)]
    pub gateway_auth0_audience: Option<String>,
    /// Auth0 client_secret for password grant (stored locally, used by 'noetl auth login --password').
    #[serde(default)]
    pub gateway_auth0_client_secret: Option<String>,
    /// Kubernetes context name to use for ``noetl context port-forward``.
    /// Pairs with ``kube_namespace`` + ``kube_service`` + ``kube_remote_port``
    /// to let the CLI spawn + manage a ``kubectl port-forward`` daemon
    /// against the cluster that backs this NoETL context.  When unset,
    /// ``noetl context port-forward`` refuses with a hint to either run
    /// the kubectl command manually or to ``noetl context update`` the
    /// kube fields.
    #[serde(default)]
    pub kube_context: Option<String>,
    /// Kubernetes namespace for ``noetl context port-forward``.
    #[serde(default)]
    pub kube_namespace: Option<String>,
    /// Kubernetes service name for ``noetl context port-forward``.
    /// Defaults to ``noetl`` when applied by the port-forward handler.
    #[serde(default)]
    pub kube_service: Option<String>,
    /// In-cluster port for the ``kubectl port-forward`` target.
    /// Defaults to 8082 when applied by the port-forward handler.
    #[serde(default)]
    pub kube_remote_port: Option<u16>,
}

fn default_runtime() -> String {
    "auto".to_string()
}

impl Context {
    pub fn new(server_url: String) -> Self {
        Self {
            server_url,
            runtime: default_runtime(),
            gateway_session_token: None,
            gateway_auth0_domain: None,
            gateway_auth0_client_id: None,
            gateway_auth0_redirect_uri: None,
            gateway_auth0_audience: None,
            gateway_auth0_client_secret: None,
            kube_context: None,
            kube_namespace: None,
            kube_service: None,
            kube_remote_port: None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct Config {
    pub current_context: Option<String>,
    pub contexts: HashMap<String, Context>,
}

impl Config {
    /// Load `~/.noetl/config.yaml` (an empty default when it does not exist).
    ///
    /// The file holds `gateway_session_token` and
    /// `gateway_auth0_client_secret`, so on Unix a config.yaml that is
    /// readable or writable by group/others is tightened to `0600` (with a
    /// warning on stderr) before it is read.  See [`Config::load_from`].
    pub fn load() -> Result<Self> {
        Self::load_from(&Self::get_config_path()?)
    }

    /// Save to `~/.noetl/config.yaml`, privately and atomically.
    /// See [`Config::save_to`].
    pub fn save(&self) -> Result<()> {
        self.save_to(&Self::get_config_path()?)
    }

    /// Load the config at `path`.  Warnings (permission tightening) go to
    /// stderr only, so machine-readable stdout is unaffected.
    pub fn load_from(path: &Path) -> Result<Self> {
        let mut warnings = Vec::new();
        let result = load_collecting_warnings(path, &mut warnings);
        // Emitted on the error path too: a config.yaml that was tightened
        // (or had its ACL removed) and then failed to read or parse must
        // still report that its permissions were changed.
        emit_warnings(&warnings);
        result
    }

    /// Write the config to `path` without ever exposing it to other users:
    ///
    /// * the parent directory is created with mode `0700` if missing (an
    ///   existing directory keeps its mode; a warning goes to stderr when it
    ///   is group/other-writable, which would let another user replace
    ///   config.yaml);
    /// * the YAML is written to a uniquely named temp file in the same
    ///   directory, created with `O_CREAT|O_EXCL` and mode `0600`.  Before
    ///   any content is written, an ACL the new inode inherited from the
    ///   directory is removed (macOS: fails the save if that is not
    ///   possible; Linux: best effort, see [`strip_inherited_acl`]).  On
    ///   macOS, when the directory itself has an extended ACL, the temp
    ///   file is instead created inside a fresh, ACL-free `0700` staging
    ///   directory so that it never has an inherited ACL at all (see
    ///   `macos_staged`); the staging directory is removed afterwards.  It is
    ///   then fsynced and renamed over `path` with `std::fs::rename`,
    ///   which replaces an existing file on Unix and Windows alike.  The
    ///   rename replaces the directory entry,
    ///   so whatever mode an old config.yaml had, the result is the new
    ///   `0600` inode.  If `path` is a symlink, the symlink itself is
    ///   replaced by a regular `0600` file; the secret is never written
    ///   through the link into its target.
    ///
    /// The mode and ACL handling above is Unix-only: on other targets
    /// (Windows) the temp file, and so the saved config, gets the platform
    /// default permissions, i.e. those inherited from the parent directory.
    pub fn save_to(&self, path: &Path) -> Result<()> {
        let warnings = self.save_to_with_warnings(path)?;
        emit_warnings(&warnings);
        Ok(())
    }

    fn save_to_with_warnings(&self, path: &Path) -> Result<Vec<String>> {
        let content = serde_yaml::to_string(self)?;
        let mut warnings = Vec::new();
        let dir = parent_dir(path);
        ensure_private_dir(dir, &mut warnings)?;
        write_private_atomic(path, content.as_bytes())?;
        Ok(warnings)
    }

    fn get_config_path() -> Result<PathBuf> {
        let home = dirs::home_dir().context("Could not find home directory")?;
        Ok(home.join(".noetl").join("config.yaml"))
    }

    pub fn get_current_context(&self) -> Option<(&String, &Context)> {
        self.current_context
            .as_ref()
            .and_then(|name| self.contexts.get(name).map(|ctx| (name, ctx)))
    }
}

fn emit_warnings(warnings: &[String]) {
    for w in warnings {
        eprintln!("warning: {w}");
    }
}

/// The directory a config file lives in (`.` for a bare file name).
fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

/// Load `path`, returning the warnings instead of printing them (testable).
#[cfg(test)]
fn load_from_with_warnings(path: &Path) -> Result<(Config, Vec<String>)> {
    let mut warnings = Vec::new();
    let config = load_collecting_warnings(path, &mut warnings)?;
    Ok((config, warnings))
}

/// Load `path`, appending permission warnings to `warnings`.  Warnings are
/// recorded before the fallible read and parse, so they survive (and are
/// emitted by [`Config::load_from`]) when either of those fails.
fn load_collecting_warnings(path: &Path, warnings: &mut Vec<String>) -> Result<Config> {
    // `File::open` follows a symlink; a missing file or a dangling symlink
    // means "no config yet", as before.
    let mut file = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    #[cfg(unix)]
    tighten_on_load(path, &file, warnings);
    #[cfg(not(unix))]
    let _ = &warnings;
    let mut content = String::new();
    std::io::Read::read_to_string(&mut file, &mut content).with_context(|| format!("reading {}", path.display()))?;
    let config: Config = serde_yaml::from_str(&content)?;
    Ok(config)
}

/// On load, chmod a group/other-accessible config.yaml to `0600` and, on
/// macOS, remove an extended ACL from it (even when the mode is already
/// `0600`: an ACL can grant another principal read access regardless of the
/// mode bits).
///
/// Both changes are made on the already-open file descriptor (`fchmod`,
/// `acl_set_fd_np`), and only after checking with `lstat` that `path` is a
/// regular file (not a symlink) and is the very inode we opened, so a
/// symlinked config.yaml can never cause another file to change.  Failures
/// only warn: the config is still loaded.
///
/// On Linux no separate ACL step is needed here: with a POSIX access ACL
/// the group bits of the mode *are* the ACL mask, so a mode with no
/// group/other bits (checked here, and forced by the `fchmod`) leaves every
/// named user/group entry without effective permissions.
#[cfg(unix)]
fn tighten_on_load(path: &Path, file: &fs::File, warnings: &mut Vec<String>) {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let Ok(opened) = file.metadata() else { return };
    let mode = opened.permissions().mode() & 0o777;
    let loose_mode = mode & 0o077 != 0;
    // An error reading the ACL (other than "none"/"unsupported", which are
    // `Ok(false)`) is treated as "no ACL": loading must not fail on it.
    #[cfg(target_os = "macos")]
    let has_acl = macos_acl::has_extended_acl(file).unwrap_or(false);
    #[cfg(not(target_os = "macos"))]
    let has_acl = false;
    if !loose_mode && !has_acl {
        return;
    }
    let link = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(_) => return,
    };
    if link.file_type().is_symlink() {
        let mut problems = Vec::new();
        if loose_mode {
            problems.push(format!("has mode {mode:o}, accessible by group/others"));
        }
        if has_acl {
            problems.push("has an extended ACL that may grant others access".to_string());
        }
        warnings.push(format!(
            "{} is a symlink to a file that {}; it holds a session token and client secret, \
             so fix the target with `chmod 600` / `chmod -N` (not changed automatically)",
            path.display(),
            problems.join(" and ")
        ));
        return;
    }
    if !link.file_type().is_file() || link.dev() != opened.dev() || link.ino() != opened.ino() {
        // Replaced between open and lstat: leave it alone.
        return;
    }
    if loose_mode {
        match file.set_permissions(fs::Permissions::from_mode(0o600)) {
            Ok(()) => warnings.push(format!(
                "{} had mode {mode:o} (accessible by group/others) and holds a session token; tightened it to 600",
                path.display()
            )),
            Err(e) => warnings.push(format!(
                "{} has mode {mode:o} (accessible by group/others) and holds a session token, \
                 but tightening it to 600 failed ({e}); chmod 600 it",
                path.display()
            )),
        }
    }
    #[cfg(target_os = "macos")]
    {
        if has_acl {
            match macos_acl::remove_extended_acl(file) {
                Ok(()) => warnings.push(format!(
                    "{} had an extended ACL (which can grant other users access) and holds a session token; removed it",
                    path.display()
                )),
                Err(e) => warnings.push(format!(
                    "{} has an extended ACL (which can grant other users access) and holds a session token, \
                     but removing it failed ({e}); run `chmod -N` on it",
                    path.display()
                )),
            }
        }
    }
}

/// Create `dir` (and any missing ancestors) with mode `0700` if it does not
/// exist.  An existing directory is never chmod-ed: `~/.noetl` also holds
/// non-secret state (plugins, local event buffers, port-forward PIDs, the
/// instance key directory) that other commands may already have created
/// with the umask default (commonly `0755`).
///
/// A readable directory (`0755`) does not expose the `0600` config file, so
/// it is not warned about (that would print on every save for most users).
/// A group/other-*writable* directory is: another user could delete or
/// replace config.yaml (sticky-bit directories aside), so a warning is
/// recorded.
fn ensure_private_dir(dir: &Path, warnings: &mut Vec<String>) -> Result<()> {
    if !dir.exists() {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(dir)
            .with_context(|| format!("creating {}", dir.display()))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::metadata(dir) {
            let mode = meta.permissions().mode() & 0o777;
            if meta.is_dir() && mode & 0o022 != 0 {
                warnings.push(format!(
                    "{} has mode {mode:o} (writable by group/others), so another user could replace \
                     the config file in it; consider `chmod 700 {}`",
                    dir.display(),
                    dir.display()
                ));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = warnings;
    Ok(())
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A fresh temp path next to `path`: `.<name>.<pid>.<counter>.<random>.tmp`.
/// Unique per process (pid), per call (counter) and against other
/// processes reusing a pid (random); it is still opened with `create_new`.
fn temp_path_for(path: &Path) -> PathBuf {
    parent_dir(path).join(unique_hidden_name(path, ".tmp"))
}

/// `.<name>.<pid>.<counter>.<random><suffix>` for the file name of `path`.
fn unique_hidden_name(path: &Path, suffix: &str) -> String {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config.yaml".to_string());
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let r: u64 = rand::random();
    format!(".{name}.{}.{n}.{r:016x}{suffix}", std::process::id())
}

/// Create `tmp` exclusively (`O_CREAT|O_EXCL`: an existing file or symlink,
/// even a dangling one, at that path is an `AlreadyExists` error and is
/// never followed or truncated) with mode `0600` from the start on Unix.
fn open_temp_exclusive(tmp: &Path) -> std::io::Result<fs::File> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(tmp)
}

/// Atomically replace `path` with `content`, as a private (`0600`) file.
///
/// On macOS, when the parent directory carries an extended ACL (which may
/// hand an inheritable ACE to every new file), the temp file is created in
/// a private staging directory instead, see `macos_staged`.  Otherwise
/// (and on every other platform) it is created directly next to `path`.
fn write_private_atomic(path: &Path, content: &[u8]) -> Result<()> {
    #[cfg(target_os = "macos")]
    let written = if macos_acl::dir_has_extended_acl(parent_dir(path)) {
        macos_staged::write(path, content)
    } else {
        write_temp_and_rename(path, content)
    };
    #[cfg(not(target_os = "macos"))]
    let written = write_temp_and_rename(path, content);
    written?;
    // Best effort: persist the rename itself.
    #[cfg(unix)]
    {
        if let Ok(d) = fs::File::open(parent_dir(path)) {
            let _ = d.sync_all();
        }
    }
    Ok(())
}

/// The direct path: an exclusive `0600` temp file next to `path`, renamed
/// over it.
fn write_temp_and_rename(path: &Path, content: &[u8]) -> Result<()> {
    let mut attempt = 0;
    let (tmp, mut file) = loop {
        let tmp = temp_path_for(path);
        match open_temp_exclusive(&tmp) {
            Ok(f) => break (tmp, f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 8 => attempt += 1,
            Err(e) => return Err(e).with_context(|| format!("creating {}", tmp.display())),
        }
    };
    let written = (|| -> Result<()> {
        // Must come before any content is written: the new inode may have
        // inherited an ACL from the directory that grants others access.
        strip_inherited_acl(&file).with_context(|| format!("removing inherited ACL from {}", tmp.display()))?;
        // The creation mode is masked by the umask (which can only remove
        // bits); fchmod pins it to exactly 0600 regardless.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(content)?;
        file.sync_all()?;
        drop(file);
        // `std::fs::rename` replaces an existing destination on both Unix
        // (`rename(2)`) and Windows (std uses `MoveFileExW` with
        // `MOVEFILE_REPLACE_EXISTING`), so a second save replaces
        // config.yaml everywhere and no platform-specific replace is needed.
        fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
        Ok(())
    })();
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("writing {}", path.display()));
    }
    Ok(())
}

/// Save through a private staging directory (macOS, parent directory with
/// an extended ACL).
///
/// A file created directly in such a directory may inherit a `file_inherit`
/// ACE (e.g. `everyone allow read`) at creation.  Removing it afterwards is
/// not enough: another principal who can search the directory may open the
/// new inode in between, and revoking the ACL does not revoke that open
/// descriptor, which would then see the YAML written later.  So the inode
/// must be born without the ACL:
///
/// 1. a uniquely named staging directory `.<name>.<pid>.<n>.<random>.d` is
///    created next to `path` with `mkdir(0700)`; an existing entry of that
///    name is never reused (a new name is tried);
/// 2. `mkdir`'s mode is masked by the umask, so a umask that removes owner
///    bits (e.g. `0400`, `0777`) leaves it `0300`/`0000`, which could not be
///    opened.  If the entry (checked with `lstat` to be a directory, not a
///    symlink, owned by us) lacks any owner bit, it is set to `0700` with
///    `fchmodat(AT_SYMLINK_NOFOLLOW)`, which never follows a symlink at the
///    final component.  It is then opened (`O_DIRECTORY|O_NOFOLLOW`),
///    checked to be the same inode (`dev`/`ino` from that `lstat`), a
///    directory owned by us, `fchmod`-ed to `0700`, and any extended ACL
///    it inherited (including `directory_inherit` entries) is removed and
///    verified gone.
///    It is still empty, so nothing secret is exposed by any race on it;
/// 3. the temp file is created *in that directory* with
///    `openat(O_CREAT|O_EXCL|O_NOFOLLOW, 0600)`, relative to the directory
///    descriptor we checked.  A directory without an ACL has nothing to
///    pass on, so the inode has no ACL from birth; this is verified before
///    any content is written (an ACL there fails the save);
/// 4. the content is written and fsynced, the file is moved to `path` with
///    `renameat` (same file system: the inode, and its ACL-free state, are
///    kept), and the empty staging directory is removed.
///
/// On failure the temp file is unlinked and the staging directory removed.
#[cfg(target_os = "macos")]
mod macos_staged {
    use super::{macos_acl, parent_dir, unique_hidden_name};
    use anyhow::{bail, Context as _, Result};
    use std::ffi::CString;
    use std::fs;
    use std::io::{self, Write};
    use std::os::raw::{c_char, c_int, c_uint};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::os::unix::io::{AsRawFd, FromRawFd};
    use std::path::{Path, PathBuf};

    // <sys/fcntl.h> (macOS values)
    const O_WRONLY: c_int = 0x0001;
    const O_NOFOLLOW: c_int = 0x0000_0100;
    const O_CREAT: c_int = 0x0000_0200;
    const O_EXCL: c_int = 0x0000_0800;
    const O_DIRECTORY: c_int = 0x0010_0000;
    const O_CLOEXEC: c_int = 0x0100_0000;
    const AT_FDCWD: c_int = -2;
    const AT_SYMLINK_NOFOLLOW: c_int = 0x0020;
    /// `0600`, passed through `openat`'s variadic mode argument as an
    /// `unsigned int` (C's default promotion of `mode_t`).
    const FILE_MODE: c_uint = 0o600;

    extern "C" {
        fn openat(fd: c_int, path: *const c_char, oflag: c_int, ...) -> c_int;
        fn renameat(fromfd: c_int, from: *const c_char, tofd: c_int, to: *const c_char) -> c_int;
        fn unlinkat(fd: c_int, path: *const c_char, flag: c_int) -> c_int;
        fn geteuid() -> u32;
        // `mode_t` is `__uint16_t` on macOS; not variadic.
        fn fchmodat(fd: c_int, path: *const c_char, mode: u16, flag: c_int) -> c_int;
    }

    /// A fresh staging directory path next to `path` (`….d`).
    pub(super) fn staging_path_for(path: &Path) -> PathBuf {
        parent_dir(path).join(unique_hidden_name(path, ".d"))
    }

    pub(super) fn write(path: &Path, content: &[u8]) -> Result<()> {
        let (staging, dir) = create_staging_dir(path)?;
        let result = write_in(&dir, path, content);
        drop(dir);
        // Empty by now: the temp file was renamed out, or unlinked on error.
        let _ = fs::remove_dir(&staging);
        result.with_context(|| format!("writing {}", path.display()))
    }

    /// Steps 1 and 2: create the staging directory (never reusing an
    /// existing entry) and make sure it is ours, `0700` and ACL-free.
    pub(super) fn create_staging_dir(path: &Path) -> Result<(PathBuf, fs::File)> {
        let mut attempt = 0;
        let staging = loop {
            let candidate = staging_path_for(path);
            // Not recursive: an existing entry (even a symlink) is EEXIST.
            match fs::DirBuilder::new().mode(0o700).create(&candidate) {
                Ok(()) => break candidate,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && attempt < 8 => attempt += 1,
                Err(e) => return Err(e).with_context(|| format!("creating {}", candidate.display())),
            }
        };
        match secure_staging_dir(&staging) {
            Ok(dir) => Ok((staging, dir)),
            Err(e) => {
                let _ = fs::remove_dir(&staging);
                Err(e)
            }
        }
    }

    /// Make the just-created `staging` usable and private; see step 2 of
    /// the module docs.  `pub(super)` for tests.
    pub(super) fn secure_staging_dir(staging: &Path) -> Result<fs::File> {
        // SAFETY: `geteuid` has no preconditions and cannot fail.
        let euid = unsafe { geteuid() };
        let created = fs::symlink_metadata(staging).with_context(|| format!("inspecting {}", staging.display()))?;
        if !created.file_type().is_dir() || created.uid() != euid {
            bail!("{} is not a directory owned by the current user", staging.display());
        }
        // The umask may have removed owner bits from mkdir's 0700 (a
        // directory without owner read cannot be opened below).  Restore
        // them by path, but without following a symlink: if the entry has
        // been swapped for one since the lstat, AT_SYMLINK_NOFOLLOW changes
        // the link itself (never its target), and the O_NOFOLLOW open below
        // then refuses it.  A swapped-in entry not owned by us cannot be
        // chmod-ed (EPERM); any swap is detected by the inode check below.
        if created.mode() & 0o700 != 0o700 {
            let c_path = CString::new(staging.as_os_str().as_bytes()).context("staging path contains a NUL byte")?;
            // SAFETY: `c_path` is NUL-terminated; plain syscall wrapper.
            let rc = unsafe { fchmodat(AT_FDCWD, c_path.as_ptr(), 0o700, AT_SYMLINK_NOFOLLOW) };
            if rc != 0 {
                return Err(io::Error::last_os_error()).with_context(|| format!("chmod 700 {}", staging.display()));
            }
        }
        let dir = fs::OpenOptions::new()
            .read(true)
            .custom_flags(O_DIRECTORY | O_NOFOLLOW)
            .open(staging)
            .with_context(|| format!("opening {}", staging.display()))?;
        let meta = dir.metadata()?;
        if !meta.is_dir() || meta.uid() != euid {
            bail!("{} is not a directory owned by the current user", staging.display());
        }
        if (meta.dev(), meta.ino()) != (created.dev(), created.ino()) {
            bail!("{} was replaced while it was being secured", staging.display());
        }
        dir.set_permissions(fs::Permissions::from_mode(0o700))
            .with_context(|| format!("chmod 700 {}", staging.display()))?;
        macos_acl::remove_extended_acl(&dir)
            .with_context(|| format!("removing inherited ACL from {}", staging.display()))?;
        if macos_acl::has_extended_acl(&dir)? {
            bail!("{} still has an extended ACL after removing it", staging.display());
        }
        Ok(dir)
    }

    /// Steps 3 and 4.
    fn write_in(dir: &fs::File, path: &Path, content: &[u8]) -> Result<()> {
        let dest = CString::new(path.as_os_str().as_bytes()).context("config path contains a NUL byte")?;
        let mut attempt = 0;
        let (name, mut file) = loop {
            let name = CString::new(unique_hidden_name(path, ".tmp")).expect("generated name has no NUL");
            // SAFETY: `dir` is an open directory descriptor for the whole
            // call; `name` is NUL-terminated; the variadic mode argument is
            // passed as an `unsigned int`, as C's default promotion of
            // `mode_t` would.
            let fd = unsafe {
                openat(
                    dir.as_raw_fd(),
                    name.as_ptr(),
                    O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC,
                    FILE_MODE,
                )
            };
            if fd >= 0 {
                // SAFETY: `fd` is a freshly opened descriptor that nothing
                // else owns.
                break (name, unsafe { fs::File::from_raw_fd(fd) });
            }
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::AlreadyExists && attempt < 8 {
                attempt += 1;
                continue;
            }
            return Err(e).context("creating the temp file in the staging directory");
        };
        let written = (|| -> Result<()> {
            // Verification: the staging directory has no ACL, so the inode
            // cannot have inherited one.  Never write the secret if it did.
            if macos_acl::has_extended_acl(&file)? {
                bail!("the new temp file has an extended ACL despite the ACL-free staging directory");
            }
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
            file.write_all(content)?;
            file.sync_all()?;
            // SAFETY: both descriptors/paths are valid and NUL-terminated.
            let rc = unsafe { renameat(dir.as_raw_fd(), name.as_ptr(), AT_FDCWD, dest.as_ptr()) };
            if rc != 0 {
                return Err(io::Error::last_os_error()).with_context(|| format!("replacing {}", path.display()));
            }
            Ok(())
        })();
        drop(file);
        if written.is_err() {
            // SAFETY: valid directory descriptor and NUL-terminated name.
            unsafe { unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) };
        }
        written
    }
}

/// Remove an ACL that the freshly created temp file inherited from its
/// directory, before any secret is written to it.
///
/// * **macOS:** a directory ACE with `file_inherit` is copied onto every new
///   file created in it, and the mode bits (our `0600`, the `fchmod`) do not
///   limit it, so an ACE such as `everyone allow read` would make the
///   session token readable.  The extended ACL is replaced by an empty one
///   on the fd and the result re-checked; any failure (other than the file
///   system not supporting ACLs at all) fails the save.
/// * **Linux:** a new file only gets ACL entries from the directory's
///   *default* ACL.  The kernel then ANDs the entries for owner, mask and
///   other with the creation mode (`0600`; the umask is not applied when a
///   default ACL exists), so the mask is `---` and every named user/group
///   entry is left without effective permissions; the later `fchmod(0600)`
///   sets the mask to `---` again.  So 0600 already masks inherited
///   entries.  The `system.posix_acl_access` attribute is nonetheless
///   removed so the file carries no named entries at all; this is best
///   effort (no ACL, or no xattr support, is fine) and never fails the save.
/// * Other targets: nothing to do (mode bits only, or not Unix).
#[cfg(target_os = "macos")]
fn strip_inherited_acl(file: &fs::File) -> std::io::Result<()> {
    macos_acl::remove_extended_acl(file)?;
    if macos_acl::has_extended_acl(file)? {
        return Err(std::io::Error::other(
            "an extended ACL is still present after removing it",
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn strip_inherited_acl(file: &fs::File) -> std::io::Result<()> {
    use std::os::raw::{c_char, c_int};
    use std::os::unix::io::AsRawFd;
    extern "C" {
        fn fremovexattr(fd: c_int, name: *const c_char) -> c_int;
    }
    const NAME: &[u8] = b"system.posix_acl_access\0";
    // SAFETY: `fd` is a valid open descriptor owned by `file` for the whole
    // call, and `NAME` is a NUL-terminated string.  The return value is
    // deliberately ignored (ENODATA: no ACL; ENOTSUP: no xattrs/ACLs), see
    // the doc comment for why the mode alone is already sufficient.
    let _ = unsafe { fremovexattr(file.as_raw_fd(), NAME.as_ptr().cast::<c_char>()) };
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn strip_inherited_acl(_file: &fs::File) -> std::io::Result<()> {
    Ok(())
}

/// Extended (NFSv4-style) ACLs on macOS, via the libSystem `acl_*` API.
///
/// Declared here rather than through the `libc` crate, which is only a
/// transitive dependency of this package.
#[cfg(target_os = "macos")]
mod macos_acl {
    use std::fs::File;
    use std::io;
    use std::os::raw::{c_int, c_void};
    use std::os::unix::io::AsRawFd;

    /// `acl_t` is `struct _acl *`; `acl_entry_t` is `struct _acl_entry *`.
    type AclT = *mut c_void;

    // <sys/acl.h>
    const ACL_TYPE_EXTENDED: c_int = 0x0000_0100;
    const ACL_FIRST_ENTRY: c_int = 0;
    // <sys/errno.h> (macOS values)
    const ENOENT: i32 = 2;
    const ENOTSUP: i32 = 45;
    const EOPNOTSUPP: i32 = 102;

    extern "C" {
        fn acl_init(count: c_int) -> AclT;
        fn acl_free(obj_p: *mut c_void) -> c_int;
        fn acl_get_fd_np(fd: c_int, acl_type: c_int) -> AclT;
        fn acl_set_fd_np(fd: c_int, acl: AclT, acl_type: c_int) -> c_int;
        fn acl_get_entry(acl: AclT, entry_id: c_int, entry_p: *mut *mut c_void) -> c_int;
    }

    /// "No ACL" (`ENOENT`) or "this file system has no ACLs" (`ENOTSUP`).
    fn means_no_acl(e: &io::Error) -> bool {
        matches!(e.raw_os_error(), Some(ENOENT | ENOTSUP | EOPNOTSUPP))
    }

    /// Whether the directory at `dir` (following a symlink) has an extended
    /// ACL that may be inherited by new entries.  Any error other than "no
    /// ACL" counts as "yes", so the caller takes the safe staged path.
    pub(super) fn dir_has_extended_acl(dir: &std::path::Path) -> bool {
        match File::open(dir) {
            Ok(d) => has_extended_acl(&d).unwrap_or(true),
            Err(_) => true,
        }
    }

    /// Whether the open file has an extended ACL with at least one entry.
    pub(super) fn has_extended_acl(file: &File) -> io::Result<bool> {
        // SAFETY: valid fd for the duration of the call; a non-null result
        // is an `acl_t` owned by us and freed below exactly once.
        let acl = unsafe { acl_get_fd_np(file.as_raw_fd(), ACL_TYPE_EXTENDED) };
        if acl.is_null() {
            let e = io::Error::last_os_error();
            return if means_no_acl(&e) { Ok(false) } else { Err(e) };
        }
        let mut entry: *mut c_void = std::ptr::null_mut();
        // SAFETY: `acl` is a valid `acl_t`; `entry` is a valid out pointer.
        let has_entry = unsafe { acl_get_entry(acl, ACL_FIRST_ENTRY, &mut entry) } == 0;
        // SAFETY: `acl` came from `acl_get_fd_np` and is not used afterwards.
        unsafe { acl_free(acl) };
        Ok(has_entry)
    }

    /// Replace the open file's extended ACL with an empty one (what
    /// `chmod -N` does).  A file without an ACL, or on a file system without
    /// ACL support, is a success.
    pub(super) fn remove_extended_acl(file: &File) -> io::Result<()> {
        // SAFETY: plain allocation; checked for null; freed below.
        let empty = unsafe { acl_init(1) };
        if empty.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: valid fd and a valid (empty) `acl_t`.
        let rc = unsafe { acl_set_fd_np(file.as_raw_fd(), empty, ACL_TYPE_EXTENDED) };
        let result = if rc == 0 {
            Ok(())
        } else {
            let e = io::Error::last_os_error();
            if means_no_acl(&e) {
                Ok(())
            } else {
                Err(e)
            }
        };
        // SAFETY: `empty` came from `acl_init` and is not used afterwards.
        unsafe { acl_free(empty) };
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(token: &str) -> Config {
        let mut ctx = Context::new("http://localhost:8082".to_string());
        ctx.gateway_session_token = Some(token.to_string());
        ctx.gateway_auth0_client_secret = Some("client-secret".to_string());
        let mut config = Config {
            current_context: Some("dev".to_string()),
            ..Config::default()
        };
        config.contexts.insert("dev".to_string(), ctx);
        config
    }

    fn token(config: &Config) -> Option<String> {
        config.contexts.get("dev").and_then(|c| c.gateway_session_token.clone())
    }

    /// Names in `dir` other than `keep`.
    fn leftovers(dir: &Path, keep: &[&str]) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| !keep.contains(&n.as_str()))
            .collect()
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    fn chmod(path: &Path, m: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(m)).unwrap();
    }

    #[test]
    fn save_creates_new_file_0600_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        sample("tok-1").save_to(&path).unwrap();
        #[cfg(unix)]
        assert_eq!(mode(&path), 0o600);
        let (loaded, warnings) = load_from_with_warnings(&path).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(loaded.current_context.as_deref(), Some("dev"));
        assert_eq!(token(&loaded).as_deref(), Some("tok-1"));
        assert_eq!(
            loaded.contexts["dev"].gateway_auth0_client_secret.as_deref(),
            Some("client-secret")
        );
    }

    #[test]
    fn load_missing_file_is_default() {
        let dir = tempfile::tempdir().unwrap();
        let (loaded, warnings) = load_from_with_warnings(&dir.path().join("config.yaml")).unwrap();
        assert!(loaded.contexts.is_empty() && loaded.current_context.is_none());
        assert!(warnings.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn overwrite_existing_0644_yields_0600_and_new_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        sample("old").save_to(&path).unwrap();
        chmod(&path, 0o644);
        sample("new").save_to(&path).unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(token(&Config::load_from(&path).unwrap()).as_deref(), Some("new"));
    }

    #[cfg(unix)]
    #[test]
    fn overwrite_existing_0666_yields_0600() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        fs::write(&path, "current_context: null\ncontexts: {}\n").unwrap();
        chmod(&path, 0o666);
        sample("new").save_to(&path).unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(token(&Config::load_from(&path).unwrap()).as_deref(), Some("new"));
    }

    #[test]
    fn no_temp_files_left_after_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        for i in 0..3 {
            sample(&format!("t{i}")).save_to(&path).unwrap();
        }
        assert!(leftovers(dir.path(), &["config.yaml"]).is_empty());
    }

    #[test]
    fn failed_save_removes_temp_file() {
        // A directory at config.yaml makes the final rename fail.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("keep"), "x").unwrap();
        assert!(sample("t").save_to(&path).is_err());
        assert!(leftovers(dir.path(), &["config.yaml"]).is_empty());
        assert!(path.join("keep").exists());
    }

    #[test]
    fn temp_names_are_unique_hidden_and_in_the_same_dir() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let a = temp_path_for(&path);
        let b = temp_path_for(&path);
        assert_ne!(a, b);
        for t in [&a, &b] {
            assert_eq!(t.parent(), Some(dir.path()));
            let name = t.file_name().unwrap().to_string_lossy();
            assert!(name.starts_with(".config.yaml.") && name.ends_with(".tmp"), "{name}");
            assert!(name.contains(&format!(".{}.", std::process::id())), "{name}");
        }
    }

    #[test]
    fn temp_open_refuses_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().join(".planted.tmp");
        fs::write(&tmp, "planted").unwrap();
        let err = open_temp_exclusive(&tmp).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&tmp).unwrap(), "planted");
    }

    #[cfg(unix)]
    #[test]
    fn temp_open_refuses_symlink_and_never_touches_target() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        fs::write(&victim, "victim content").unwrap();
        chmod(&victim, 0o644);
        let tmp = dir.path().join(".planted.tmp");
        std::os::unix::fs::symlink(&victim, &tmp).unwrap();
        let err = open_temp_exclusive(&tmp).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&victim).unwrap(), "victim content");
        assert_eq!(mode(&victim), 0o644);

        // A dangling symlink is refused too (O_EXCL never creates through it).
        let missing = dir.path().join("missing");
        let tmp2 = dir.path().join(".dangling.tmp");
        std::os::unix::fs::symlink(&missing, &tmp2).unwrap();
        assert_eq!(
            open_temp_exclusive(&tmp2).unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert!(!missing.exists());
    }

    #[cfg(unix)]
    #[test]
    fn temp_file_is_created_0600() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().join(".x.tmp");
        drop(open_temp_exclusive(&tmp).unwrap());
        // 0600 & !umask: never group/other accessible under any umask.
        assert_eq!(mode(&tmp) & 0o077, 0);
    }

    #[cfg(unix)]
    #[test]
    fn new_parent_dir_is_0700() {
        let dir = tempfile::tempdir().unwrap();
        let noetl = dir.path().join("home").join(".noetl");
        let path = noetl.join("config.yaml");
        let warnings = sample("t").save_to_with_warnings(&path).unwrap();
        assert_eq!(mode(&noetl), 0o700);
        assert_eq!(mode(&dir.path().join("home")), 0o700);
        assert_eq!(mode(&path), 0o600);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[cfg(unix)]
    #[test]
    fn existing_0755_parent_keeps_mode_and_does_not_warn() {
        // The common default for a ~/.noetl created by other commands with
        // the umask: readable but not writable by others, so no warning.
        let dir = tempfile::tempdir().unwrap();
        let noetl = dir.path().join(".noetl");
        fs::create_dir(&noetl).unwrap();
        chmod(&noetl, 0o755);
        let path = noetl.join("config.yaml");
        let warnings = sample("t").save_to_with_warnings(&path).unwrap();
        assert_eq!(mode(&noetl), 0o755);
        assert_eq!(mode(&path), 0o600);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[cfg(unix)]
    #[test]
    fn group_or_other_writable_parent_keeps_mode_and_warns() {
        for dir_mode in [0o775, 0o757, 0o770, 0o722] {
            let dir = tempfile::tempdir().unwrap();
            let noetl = dir.path().join(".noetl");
            fs::create_dir(&noetl).unwrap();
            chmod(&noetl, dir_mode);
            let path = noetl.join("config.yaml");
            let warnings = sample("t").save_to_with_warnings(&path).unwrap();
            assert_eq!(mode(&noetl), dir_mode, "directory mode must not change");
            assert_eq!(mode(&path), 0o600);
            assert_eq!(warnings.len(), 1, "{dir_mode:o}: {warnings:?}");
            assert!(warnings[0].contains(&noetl.display().to_string()), "{}", warnings[0]);
            assert!(
                warnings[0].contains(&format!("{dir_mode:o}"))
                    && warnings[0].contains("writable")
                    && warnings[0].contains("chmod 700"),
                "{}",
                warnings[0]
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn existing_0700_parent_does_not_warn() {
        let dir = tempfile::tempdir().unwrap();
        let noetl = dir.path().join(".noetl");
        fs::create_dir(&noetl).unwrap();
        chmod(&noetl, 0o700);
        let warnings = sample("t").save_to_with_warnings(&noetl.join("config.yaml")).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[cfg(unix)]
    #[test]
    fn load_tightens_0644_and_still_parses() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        sample("tok").save_to(&path).unwrap();
        chmod(&path, 0o644);
        let (loaded, warnings) = load_from_with_warnings(&path).unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(token(&loaded).as_deref(), Some("tok"));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("tightened") && warnings[0].contains("644"),
            "{}",
            warnings[0]
        );

        // Already private: no warning, mode unchanged.
        let (_, warnings) = load_from_with_warnings(&path).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(mode(&path), 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn malformed_0644_config_fails_to_load_but_is_tightened_and_warned() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        fs::write(&path, "contexts: [this is: not a map\n").unwrap();
        chmod(&path, 0o644);
        let mut warnings = Vec::new();
        assert!(load_collecting_warnings(&path, &mut warnings).is_err());
        assert_eq!(mode(&path), 0o600);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("tightened") && warnings[0].contains("644"),
            "{}",
            warnings[0]
        );
        // The public entry point fails too (and prints nothing more: the
        // file is already private now).
        assert!(Config::load_from(&path).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn load_tightens_group_writable_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        sample("tok").save_to(&path).unwrap();
        chmod(&path, 0o620);
        let (_, warnings) = load_from_with_warnings(&path).unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(warnings.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn load_through_symlink_does_not_change_target_mode() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("elsewhere.yaml");
        sample("via-link").save_to(&target).unwrap();
        chmod(&target, 0o644);
        let path = dir.path().join("config.yaml");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        let (loaded, warnings) = load_from_with_warnings(&path).unwrap();
        assert_eq!(token(&loaded).as_deref(), Some("via-link"));
        assert_eq!(mode(&target), 0o644, "symlink target must not be chmod-ed");
        assert!(fs::symlink_metadata(&path).unwrap().file_type().is_symlink());
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("symlink"), "{}", warnings[0]);
    }

    #[cfg(unix)]
    #[test]
    fn load_dangling_symlink_is_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::os::unix::fs::symlink(dir.path().join("nope.yaml"), &path).unwrap();
        let (loaded, _) = load_from_with_warnings(&path).unwrap();
        assert!(loaded.contexts.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn save_over_symlink_replaces_link_and_leaves_target_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("elsewhere.yaml");
        fs::write(&target, "untouched\n").unwrap();
        chmod(&target, 0o644);
        let path = dir.path().join("config.yaml");
        std::os::unix::fs::symlink(&target, &path).unwrap();

        sample("secret-token").save_to(&path).unwrap();

        let meta = fs::symlink_metadata(&path).unwrap();
        assert!(meta.file_type().is_file(), "config.yaml is now a regular file");
        assert_eq!(mode(&path), 0o600);
        assert_eq!(fs::read_to_string(&target).unwrap(), "untouched\n");
        assert_eq!(mode(&target), 0o644);
        assert_eq!(
            token(&Config::load_from(&path).unwrap()).as_deref(),
            Some("secret-token")
        );
    }

    /// `/bin/ls -led <path>` (the BSD ls: `ls` on PATH may be GNU coreutils,
    /// which has no `-e`).  Line 1 is the long listing; each ACL entry
    /// follows on its own line (` 0: group:everyone allow read`).
    #[cfg(target_os = "macos")]
    fn ls_le(path: &Path) -> String {
        let out = std::process::Command::new("/bin/ls")
            .arg("-led")
            .arg(path)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    #[cfg(target_os = "macos")]
    fn assert_no_acl_and_0600(path: &Path) {
        let listing = ls_le(path);
        let mut lines = listing.lines();
        let perms = lines.next().unwrap().split_whitespace().next().unwrap().to_string();
        let acl_lines: Vec<&str> = lines.collect();
        assert!(acl_lines.is_empty(), "unexpected ACL entries:\n{listing}");
        assert!(!perms.contains('+'), "ACL marker in {listing}");
        assert!(perms.starts_with("-rw-------"), "{listing}");
        assert_eq!(mode(path), 0o600);
    }

    /// BSD `chmod +a <ace> <path>` (not the GNU chmod that may be on PATH).
    #[cfg(target_os = "macos")]
    fn chmod_add_ace(path: &Path, ace: &str) {
        let out = std::process::Command::new("/bin/chmod")
            .arg("+a")
            .arg(ace)
            .arg(path)
            .output()
            .unwrap();
        assert!(out.status.success(), "chmod +a {ace:?} failed: {out:?}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn save_strips_acl_inherited_from_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let noetl = dir.path().join(".noetl");
        fs::create_dir(&noetl).unwrap();
        chmod(&noetl, 0o700);
        chmod_add_ace(&noetl, "everyone allow read,file_inherit");

        // Precondition: a file created there really does inherit the ACE.
        let probe = noetl.join("probe");
        fs::write(&probe, "x").unwrap();
        let probe_listing = ls_le(&probe);
        assert!(
            probe_listing.contains("everyone") && probe_listing.contains("inherited"),
            "test setup: expected an inherited ACE, got:\n{probe_listing}"
        );
        fs::remove_file(&probe).unwrap();

        let path = noetl.join("config.yaml");
        sample("first").save_to(&path).unwrap();
        assert_no_acl_and_0600(&path);
        // Replacing an existing private config keeps it private.
        sample("second").save_to(&path).unwrap();
        assert_no_acl_and_0600(&path);
        assert_eq!(token(&Config::load_from(&path).unwrap()).as_deref(), Some("second"));
        assert!(leftovers(&noetl, &["config.yaml"]).is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn load_removes_acl_from_existing_0600_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        sample("tok").save_to(&path).unwrap();
        chmod_add_ace(&path, "everyone allow read");
        assert_eq!(mode(&path), 0o600, "mode bits alone look private");
        assert!(ls_le(&path).contains("everyone"), "{}", ls_le(&path));

        let (loaded, warnings) = load_from_with_warnings(&path).unwrap();
        assert_eq!(token(&loaded).as_deref(), Some("tok"));
        assert_no_acl_and_0600(&path);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("ACL") && warnings[0].contains("removed"),
            "{}",
            warnings[0]
        );

        // Clean now: no further warnings.
        let (_, warnings) = load_from_with_warnings(&path).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn load_tightens_mode_and_removes_acl_together() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        sample("tok").save_to(&path).unwrap();
        chmod(&path, 0o644);
        chmod_add_ace(&path, "everyone allow read");
        let (_, warnings) = load_from_with_warnings(&path).unwrap();
        assert_no_acl_and_0600(&path);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn load_through_symlink_does_not_remove_target_acl() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("elsewhere.yaml");
        sample("via-link").save_to(&target).unwrap();
        chmod_add_ace(&target, "everyone allow read");
        let path = dir.path().join("config.yaml");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        let (loaded, warnings) = load_from_with_warnings(&path).unwrap();
        assert_eq!(token(&loaded).as_deref(), Some("via-link"));
        assert!(
            ls_le(&target).contains("everyone"),
            "symlink target must not be changed"
        );
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("symlink") && warnings[0].contains("ACL"),
            "{}",
            warnings[0]
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn acl_helpers_on_a_file_without_acl() {
        let dir = tempfile::tempdir().unwrap();
        let f = fs::File::create(dir.path().join("plain")).unwrap();
        assert!(!macos_acl::has_extended_acl(&f).unwrap());
        macos_acl::remove_extended_acl(&f).unwrap();
        assert!(!macos_acl::has_extended_acl(&f).unwrap());
    }

    /// A directory ACE with both inheritance flags: new files *and* new
    /// subdirectories (so also a staging directory) inherit it.
    #[cfg(target_os = "macos")]
    const INHERITABLE_ACE: &str = "everyone allow read,list,search,readattr,readextattr,file_inherit,directory_inherit";

    /// A `.noetl` directory (`0700`) carrying [`INHERITABLE_ACE`], with the
    /// inheritance checked on a probe file.
    #[cfg(target_os = "macos")]
    fn noetl_dir_with_inheritable_acl(root: &Path) -> PathBuf {
        let noetl = root.join(".noetl");
        fs::create_dir(&noetl).unwrap();
        chmod(&noetl, 0o700);
        chmod_add_ace(&noetl, INHERITABLE_ACE);
        let probe = noetl.join("probe");
        fs::write(&probe, "x").unwrap();
        let listing = ls_le(&probe);
        assert!(
            listing.contains("everyone") && listing.contains("inherited"),
            "test setup: expected an inherited ACE, got:\n{listing}"
        );
        fs::remove_file(&probe).unwrap();
        noetl
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn dir_acl_detection() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!macos_acl::dir_has_extended_acl(dir.path()));
        let noetl = noetl_dir_with_inheritable_acl(dir.path());
        assert!(macos_acl::dir_has_extended_acl(&noetl));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn staged_save_with_inheritable_dir_acl_is_private_and_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let noetl = noetl_dir_with_inheritable_acl(dir.path());
        let path = noetl.join("config.yaml");

        sample("first").save_to(&path).unwrap();
        assert_no_acl_and_0600(&path);
        assert!(
            leftovers(&noetl, &["config.yaml"]).is_empty(),
            "{:?}",
            leftovers(&noetl, &["config.yaml"])
        );

        // Overwriting: a loose old file is replaced by a fresh private inode.
        chmod(&path, 0o644);
        for t in ["second", "third"] {
            sample(t).save_to(&path).unwrap();
            assert_no_acl_and_0600(&path);
            assert!(
                leftovers(&noetl, &["config.yaml"]).is_empty(),
                "{:?}",
                leftovers(&noetl, &["config.yaml"])
            );
        }
        let (loaded, warnings) = load_from_with_warnings(&path).unwrap();
        assert_eq!(token(&loaded).as_deref(), Some("third"));
        assert!(warnings.is_empty(), "{warnings:?}");
        // The directory's own ACL is left alone.
        assert!(ls_le(&noetl).contains("everyone"), "{}", ls_le(&noetl));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn staging_dir_is_0700_acl_free_hidden_and_unique() {
        let dir = tempfile::tempdir().unwrap();
        let noetl = noetl_dir_with_inheritable_acl(dir.path());
        let path = noetl.join("config.yaml");

        // Precondition: a plain subdirectory there inherits the ACE.
        let plain = noetl.join("plain.d");
        fs::create_dir(&plain).unwrap();
        assert!(ls_le(&plain).contains("everyone"), "{}", ls_le(&plain));
        fs::remove_dir(&plain).unwrap();

        let (a, a_dir) = macos_staged::create_staging_dir(&path).unwrap();
        let (b, b_dir) = macos_staged::create_staging_dir(&path).unwrap();
        assert_ne!(a, b);
        for s in [&a, &b] {
            assert_eq!(s.parent(), Some(noetl.as_path()));
            let name = s.file_name().unwrap().to_string_lossy();
            assert!(name.starts_with(".config.yaml.") && name.ends_with(".d"), "{name}");
            let listing = ls_le(s);
            assert_eq!(listing.lines().count(), 1, "unexpected ACL entries:\n{listing}");
            assert!(listing.starts_with("drwx------") && !listing.split_whitespace().next().unwrap().contains('+'));
            assert_eq!(mode(s), 0o700);
        }
        assert!(!macos_acl::has_extended_acl(&a_dir).unwrap());
        drop((a_dir, b_dir));
        fs::remove_dir(&a).unwrap();
        fs::remove_dir(&b).unwrap();
    }

    /// A umask that masks owner bits leaves mkdir's `0700` as e.g. `0300` or
    /// `0000`.  The process umask is global (changing it would race other
    /// tests), so the result of such a mkdir is reproduced with chmod.
    #[cfg(target_os = "macos")]
    #[test]
    fn staging_dir_with_owner_bits_masked_by_umask_is_restored_to_0700() {
        let dir = tempfile::tempdir().unwrap();
        let noetl = noetl_dir_with_inheritable_acl(dir.path());
        for parent in [dir.path(), noetl.as_path()] {
            for masked in [0o300, 0o000, 0o500, 0o600, 0o100] {
                let staging = parent.join(format!(".config.yaml.test.{masked:o}.d"));
                fs::create_dir(&staging).unwrap();
                chmod(&staging, masked);
                let d = macos_staged::secure_staging_dir(&staging)
                    .unwrap_or_else(|e| panic!("mode {masked:o} in {}: {e:#}", parent.display()));
                assert_eq!(mode(&staging), 0o700, "from {masked:o}");
                assert!(!macos_acl::has_extended_acl(&d).unwrap());
                fs::write(staging.join("f"), "x").unwrap();
                fs::remove_file(staging.join("f")).unwrap();
                drop(d);
                fs::remove_dir(&staging).unwrap();
            }
        }
    }

    /// A symlink at the staging path is refused, and its target's mode is
    /// not changed (the owner-bit fix-up never follows a symlink).
    #[cfg(target_os = "macos")]
    #[test]
    fn securing_a_symlinked_staging_path_fails_and_leaves_target_mode_alone() {
        let dir = tempfile::tempdir().unwrap();
        for target_mode in [0o300, 0o000, 0o755] {
            let target = dir.path().join(format!("target-{target_mode:o}"));
            fs::create_dir(&target).unwrap();
            chmod(&target, target_mode);
            let staging = dir.path().join(format!(".config.yaml.link.{target_mode:o}.d"));
            std::os::unix::fs::symlink(&target, &staging).unwrap();
            assert!(macos_staged::secure_staging_dir(&staging).is_err());
            assert_eq!(mode(&target), target_mode);
            assert!(fs::symlink_metadata(&staging).unwrap().file_type().is_symlink());
            chmod(&target, 0o700);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn failed_staged_save_removes_staging_dir_and_temp_file() {
        // A directory at config.yaml makes the final renameat fail.
        let dir = tempfile::tempdir().unwrap();
        let noetl = noetl_dir_with_inheritable_acl(dir.path());
        let path = noetl.join("config.yaml");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("keep"), "x").unwrap();
        assert!(sample("t").save_to(&path).is_err());
        assert!(
            leftovers(&noetl, &["config.yaml"]).is_empty(),
            "{:?}",
            leftovers(&noetl, &["config.yaml"])
        );
        assert_eq!(leftovers(&path, &[]), vec!["keep".to_string()]);
    }

    /// Linux: a default ACL on the directory naming another user must not
    /// give that user access to the saved config.  Skipped (passes) when
    /// `setfacl`/`getfacl` are not installed or the file system has no ACLs.
    #[cfg(target_os = "linux")]
    #[test]
    fn save_masks_or_strips_default_acl_entries_on_linux() {
        use std::process::Command;
        let dir = tempfile::tempdir().unwrap();
        let noetl = dir.path().join(".noetl");
        fs::create_dir(&noetl).unwrap();
        chmod(&noetl, 0o700);
        let ok = Command::new("setfacl")
            .args(["-d", "-m", "u:nobody:r,g::r,o::r"])
            .arg(&noetl)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !ok {
            eprintln!("skipping: setfacl unavailable or ACLs unsupported here");
            return;
        }
        let path = noetl.join("config.yaml");
        sample("tok").save_to(&path).unwrap();
        assert_eq!(mode(&path), 0o600);
        let Ok(out) = Command::new("getfacl").args(["-c", "-p"]).arg(&path).output() else {
            return;
        };
        let acl = String::from_utf8_lossy(&out.stdout);
        // Either the access ACL was removed (no `user:nobody` line), or any
        // remaining named entry is masked to no effective permissions.
        for line in acl.lines().filter(|l| l.starts_with("user:nobody:")) {
            assert!(
                line.contains("#effective:---") || line.trim_end().ends_with("---"),
                "{acl}"
            );
        }
    }

    // Not tested: behaviour under `umask(0o000)`.  The umask is process-global
    // and tests in this binary run in parallel, so changing it here would race
    // every other test that creates files.  It cannot loosen the result: the
    // temp file is created with mode 0600 (a umask only removes bits) and then
    // fchmod-ed to exactly 0600, and a new directory is created with 0700.
}
