//! Signed bundles: an ML-DSA-87 publisher signature over the manifest.
//!
//! The manifest pins every file by sha256, so a signature over its exact
//! bytes covers the whole bundle; the bundle id (sha256 of the manifest) is
//! the same signed or unsigned. The signature travels in the bundle as the
//! member `signature.json` (after `manifest.json`, before `src/`):
//! `{alg, publisher, public_key, signature}`, where `publisher` is
//! `np-` + hex(sha256(public_key)[..16]) (self-certifying, like instance
//! ids) and the signature uses FIPS 204 context [`CONTEXT`], so it can never
//! be replayed as an instance-protocol signature by the same key type.
//!
//! [`super::read`] always verifies a present signature (a bad one refuses
//! the bundle). Whether an unsigned or unknown-publisher bundle may run is
//! the [`Policy`]: `--trusted-keys FILE` / `NOETL_TRUSTED_KEYS` and
//! `--require-signed` / `NOETL_REQUIRE_SIGNED=1`, checked whenever a bundle
//! is mounted (`noetl run`, `serve`, `subscribe`, plugins) or installed.

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use ml_dsa::{EncodedSignature, EncodedVerifyingKey, Keypair, MlDsa87, Signature, SigningKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::RwLock;

pub const ALG: &str = "ML-DSA-87";
/// FIPS 204 context. Bump the suffix on any change to what is signed.
pub const CONTEXT: &[u8] = b"noetl-bundle/v1";
/// The member that carries the signature.
pub const SIGNATURE: &str = "signature.json";
const KEY_KIND: &str = "noetl-publisher-key";
const B64: base64::engine::general_purpose::GeneralPurpose = base64::engine::general_purpose::STANDARD;

/// `signature.json`. Field order is the serialised order, so a signature
/// member has one byte form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleSignature {
    pub alg: String,
    pub publisher: String,
    pub public_key: String,
    pub signature: String,
}

/// `np-` + hex(sha256(public_key)[..16]).
pub fn publisher_id_for(public_key: &[u8]) -> String {
    let d = Sha256::digest(public_key);
    format!("np-{}", crate::instance::identity::to_hex(&d[..16]))
}

pub fn is_publisher_id(s: &str) -> bool {
    s.len() == 35 && s.starts_with("np-") && s[3..].bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A publisher's signing key (the 32-byte FIPS 204 seed).
pub struct PublisherKey {
    sk: SigningKey<MlDsa87>,
    public_key: Vec<u8>,
    id: String,
}

impl std::fmt::Debug for PublisherKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PublisherKey").field("id", &self.id).finish()
    }
}

#[derive(Serialize, Deserialize)]
struct KeyFile {
    kind: String,
    alg: String,
    id: String,
    public_key: String,
    seed: String,
}

impl PublisherKey {
    pub fn from_seed(seed: [u8; 32]) -> Self {
        let sk = SigningKey::<MlDsa87>::from_seed(&seed.into());
        let public_key = sk.verifying_key().encode().as_slice().to_vec();
        let id = publisher_id_for(&public_key);
        PublisherKey { sk, public_key, id }
    }

    pub fn generate() -> Self {
        use rand::RngCore;
        let mut seed = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut seed);
        let k = Self::from_seed(seed);
        seed.fill(0);
        k
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn public_key(&self) -> &[u8] {
        &self.public_key
    }

    /// Read a key file written by [`PublisherKey::save`].
    pub fn load(path: &Path) -> Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path)
                .with_context(|| format!("reading key {}", path.display()))?
                .permissions()
                .mode();
            if mode & 0o077 != 0 {
                bail!(
                    "{} is readable by others (mode {:o}); chmod 600 it",
                    path.display(),
                    mode & 0o777
                );
            }
        }
        let text = zeroize::Zeroizing::new(
            std::fs::read_to_string(path).with_context(|| format!("reading key {}", path.display()))?,
        );
        let f: KeyFile =
            serde_json::from_str(&text).with_context(|| format!("{} is not a publisher key", path.display()))?;
        if f.kind != KEY_KIND || f.alg != ALG {
            bail!(
                "{} is not an {ALG} publisher key (`noetl key new --publisher`)",
                path.display()
            );
        }
        let decoded = zeroize::Zeroizing::new(B64.decode(&f.seed).unwrap_or_default());
        let mut seed: [u8; 32] = decoded
            .as_slice()
            .try_into()
            .map_err(|_| anyhow!("{}: malformed seed", path.display()))?;
        let k = Self::from_seed(seed);
        zeroize::Zeroize::zeroize(&mut seed);
        if k.id != f.id {
            bail!("{}: the key id does not match its seed", path.display());
        }
        Ok(k)
    }

    /// Write the key file (mode 0600, never over an existing file).
    pub fn save(&self, path: &Path) -> Result<()> {
        let f = KeyFile {
            kind: KEY_KIND.into(),
            alg: ALG.into(),
            id: self.id.clone(),
            public_key: B64.encode(&self.public_key),
            seed: B64.encode(self.sk.to_seed().as_slice()),
        };
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut out = opts
            .open(path)
            .with_context(|| format!("creating {} (it must not exist yet)", path.display()))?;
        std::io::Write::write_all(&mut out, format!("{}\n", serde_json::to_string_pretty(&f)?).as_bytes())?;
        out.sync_all()?;
        Ok(())
    }

    /// The signature member for `manifest_bytes`.
    pub fn sign_manifest(&self, manifest_bytes: &[u8]) -> Vec<u8> {
        let sig = self
            .sk
            .expanded_key()
            .sign_deterministic(manifest_bytes, CONTEXT)
            .expect("ML-DSA context is a short constant");
        let s = BundleSignature {
            alg: ALG.into(),
            publisher: self.id.clone(),
            public_key: B64.encode(&self.public_key),
            signature: B64.encode(sig.encode().as_slice()),
        };
        let mut out = serde_json::to_vec(&s).expect("serialisable");
        out.push(b'\n');
        out
    }
}

/// Verify the signature member against `manifest_bytes`; the publisher id.
pub fn verify(member: &[u8], manifest_bytes: &[u8]) -> Result<String> {
    let s: BundleSignature = serde_json::from_slice(member).context("parsing the bundle signature")?;
    let mut canonical = serde_json::to_vec(&s)?;
    canonical.push(b'\n');
    if canonical != member {
        bail!("the bundle signature is not in canonical form");
    }
    if s.alg != ALG {
        bail!("the bundle signature uses `{}`; expected {ALG}", s.alg.escape_debug());
    }
    let pk = B64
        .decode(&s.public_key)
        .map_err(|_| anyhow!("the bundle signature has a malformed public key"))?;
    if publisher_id_for(&pk) != s.publisher {
        bail!("the bundle signature's publisher id does not match its public key");
    }
    let pk_arr = EncodedVerifyingKey::<MlDsa87>::try_from(pk.as_slice())
        .map_err(|_| anyhow!("the bundle signature's public key has the wrong length"))?;
    let sig = B64
        .decode(&s.signature)
        .map_err(|_| anyhow!("the bundle signature is malformed"))?;
    let sig_arr = EncodedSignature::<MlDsa87>::try_from(sig.as_slice())
        .map_err(|_| anyhow!("the bundle signature has the wrong length"))?;
    let sig = Signature::<MlDsa87>::decode(&sig_arr).ok_or_else(|| anyhow!("the bundle signature does not verify"))?;
    let vk = ml_dsa::VerifyingKey::<MlDsa87>::decode(&pk_arr);
    if !vk.verify_with_context(manifest_bytes, CONTEXT, &sig) {
        bail!("the bundle signature does not verify (the manifest changed after signing, or the signature is forged)");
    }
    Ok(s.publisher)
}

/// Which bundles may be mounted.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum Policy {
    /// No trust configured: any bundle; a present signature must verify.
    #[default]
    Open,
    /// Only bundles signed by one of these publishers (never unsigned: a
    /// stripped signature must not turn a signed bundle into a runnable one).
    Trusted(Vec<String>),
    /// The trust settings could not be read: refuse every bundle.
    DenyAll(String),
}

static POLICY: RwLock<Option<Policy>> = RwLock::new(None);

/// Parse a trusted-keys file: one publisher id per line; `#` comments. A
/// file naming no publisher is an error (it would otherwise trust no one, or
/// look like it trusted someone).
pub fn read_trusted(path: &Path) -> Result<Vec<String>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading trusted keys {}", path.display()))?;
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if !is_publisher_id(line) {
            bail!(
                "{}:{}: `{line}` is not a publisher id (np-…; `noetl key id <key>` prints one)",
                path.display(),
                n + 1
            );
        }
        out.push(line.to_string());
    }
    if out.is_empty() {
        bail!("{} lists no publisher ids", path.display());
    }
    Ok(out)
}

fn require_from_env() -> Result<bool> {
    match std::env::var("NOETL_REQUIRE_SIGNED") {
        Err(_) => Ok(false),
        Ok(v) => match v.trim().to_ascii_lowercase().as_str() {
            "" | "0" | "false" | "no" | "off" => Ok(false),
            "1" | "true" | "yes" | "on" => Ok(true),
            other => bail!("NOETL_REQUIRE_SIGNED=`{other}` is not a boolean"),
        },
    }
}

fn build(trusted_keys: Option<&Path>, require_signed: bool) -> Result<Policy> {
    // A flag wins over the environment.
    let env_file = std::env::var_os("NOETL_TRUSTED_KEYS").filter(|v| !v.is_empty());
    let file = trusted_keys.map(Path::to_path_buf).or(env_file.map(Into::into));
    let require = require_signed || require_from_env()?;
    match file {
        Some(f) => Ok(Policy::Trusted(read_trusted(&f)?)),
        None if require => {
            bail!("--require-signed (NOETL_REQUIRE_SIGNED) needs --trusted-keys (or NOETL_TRUSTED_KEYS) naming a publisher")
        }
        None => Ok(Policy::Open),
    }
}

/// Set the process policy from flags, falling back to the environment
/// (`NOETL_TRUSTED_KEYS` = a trusted-keys file, `NOETL_REQUIRE_SIGNED=1`).
/// Trusted keys always mean signed-only; `--require-signed` states it.
pub fn configure(trusted_keys: Option<&Path>, require_signed: bool) -> Result<()> {
    let p = build(trusted_keys, require_signed)?;
    *POLICY.write().unwrap_or_else(|e| e.into_inner()) = Some(p);
    Ok(())
}

fn policy() -> Policy {
    if let Some(p) = POLICY.read().unwrap_or_else(|e| e.into_inner()).clone() {
        return p;
    }
    // Not configured by a command: the environment alone, failing closed.
    let p = build(None, false).unwrap_or_else(|e| Policy::DenyAll(format!("{e:#}")));
    *POLICY.write().unwrap_or_else(|e| e.into_inner()) = Some(p.clone());
    p
}

/// Refuse a bundle the policy does not allow. `what` names it in errors.
pub fn check(signer: Option<&str>, what: &str) -> Result<()> {
    match (policy(), signer) {
        (Policy::Open, _) => Ok(()),
        (Policy::DenyAll(why), _) => bail!("refusing {what}: the bundle trust settings are invalid ({why})"),
        (Policy::Trusted(_), None) => bail!("{what} is not signed, and only signed bundles from trusted keys may run"),
        (Policy::Trusted(t), Some(id)) if !t.iter().any(|k| k == id) => {
            bail!("{what} is signed by {id}, which is not in the trusted keys")
        }
        (Policy::Trusted(_), Some(_)) => Ok(()),
    }
}

/// `noetl key new --publisher`.
pub fn new_key(output: &Path) -> Result<()> {
    let k = PublisherKey::generate();
    k.save(output)?;
    println!(
        "Wrote publisher key {} to {} (keep it secret)",
        k.id(),
        output.display()
    );
    println!("Trust it with a line `{}` in a --trusted-keys file.", k.id());
    Ok(())
}

/// `noetl key id`.
pub fn key_id(path: &Path) -> Result<()> {
    println!("{}", PublisherKey::load(path)?.id());
    Ok(())
}

/// Sign the bundle `bytes` (replacing any signature).
pub fn sign_bytes(bytes: &[u8], key: &PublisherKey) -> Result<Vec<u8>> {
    let b = super::read(bytes)?;
    let sig = key.sign_manifest(&b.manifest_bytes);
    let mut members = b.files.clone();
    members.insert(SIGNATURE.to_string(), sig);
    super::write(&b.manifest_bytes, &members)
}

/// `noetl bundle sign FILE --key KEY [-o OUT]` (in place by default, atomically).
pub fn sign_file(file: &Path, key: &Path, output: Option<&Path>) -> Result<()> {
    let key = PublisherKey::load(key)?;
    let bytes = std::fs::read(file).with_context(|| format!("reading {}", file.display()))?;
    let signed = sign_bytes(&bytes, &key)?;
    let out = output.unwrap_or(file);
    let tmp = out.with_extension(format!("noetl.{}.tmp", std::process::id()));
    let mut created = false;
    let written = (|| -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        created = true;
        std::io::Write::write_all(&mut f, &signed)?;
        f.sync_all()?;
        std::fs::rename(&tmp, out)
    })();
    if let Err(e) = written {
        if created {
            let _ = std::fs::remove_file(&tmp);
        }
        return Err(e).with_context(|| format!("writing {} (via {})", out.display(), tmp.display()));
    }
    println!("Signed {} as {}", out.display(), key.id());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signature_verifies_and_binds_the_manifest() {
        let k = PublisherKey::from_seed([9u8; 32]);
        let m = b"{\"format\":\"noetl-bundle/1\"}";
        let sig = k.sign_manifest(m);
        assert_eq!(verify(&sig, m).unwrap(), k.id());
        assert!(verify(&sig, b"{\"format\":\"noetl-bundle/2\"}").is_err());
        // Deterministic.
        assert_eq!(sig, k.sign_manifest(m));
        // Another key's id in the member is refused.
        let other = PublisherKey::from_seed([8u8; 32]);
        let mut s: BundleSignature = serde_json::from_slice(&sig).unwrap();
        s.publisher = other.id().to_string();
        let mut forged = serde_json::to_vec(&s).unwrap();
        forged.push(b'\n');
        assert!(verify(&forged, m).is_err());
        assert!(is_publisher_id(k.id()));
    }
}
