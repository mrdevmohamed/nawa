//! ed25519 signing & trust management.
//!
//! Signature scheme (nawa-sig-v1):
//! * the signed message is the ASCII string `nawa-v1:sha256:<hex>` where
//!   `<hex>` is the sha256 of the payload file — one verification covers
//!   both integrity (hash) and authenticity (signature)
//! * signatures live in detached files next to the payload:
//!   `foo.nawa.tar.zst` -> `foo.nawa.tar.zst.sig`
//! * key files hold raw hex: `nawa.sec` = 64 hex chars (32-byte seed),
//!   `nawa.pub` = 64 hex chars (compressed verifier point)
//! * trusted public keys live in `<root>/etc/nawa/trusted-keys/*.pub`
//! * the signature file embeds the signer's public key (informational
//!   only — an embedded key is self-asserted and is NEVER trusted)
//!
//! Verification policy (enforced by `verify_for_install`):
//! 1. signature present + trusted keys configured
//!    -> must match one of the trusted keys, else refuse
//! 2. signature present + no trusted keys (self-signed archive)
//!    -> refuse unless --allow-unsigned; the embedded key never makes
//!    the archive trusted, so an accepted archive is recorded as
//!    unsigned, not as detached-signature provenance
//! 3. no signature -> refuse unless --allow-unsigned, whether or not
//!    trusted keys are configured (an empty trust store is not consent)

use anyhow::{bail, Context, Result};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};

pub(crate) const SEC_NAME: &str = "nawa.sec";
pub(crate) const PUB_NAME: &str = "nawa.pub";
pub(crate) const SIG_SUFFIX: &str = ".sig";
pub(crate) const DOMAIN: &str = "nawa-v1:sha256:";

/// Where signing keys live. `$NAWA_KEYS_DIR` wins, else `/etc/nawa/keys`
/// when creatable (root / writable system), else `~/.config/nawa/keys`.
pub(crate) fn default_key_dir() -> PathBuf {
    if let Ok(d) = std::env::var("NAWA_KEYS_DIR") {
        if !d.is_empty() {
            return PathBuf::from(d);
        }
    }
    let etc = PathBuf::from("/etc/nawa/keys");
    if std::fs::create_dir_all(&etc).is_ok() {
        return etc;
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(home)
        .join(".config")
        .join("nawa")
        .join("keys")
}

/// Resolve the signing key: `--key` > `$NAWA_SIGN_KEY` > `$NAWA_KEYS_DIR` >
/// `/etc/nawa/keys/nawa.sec` > `~/.config/nawa/keys/nawa.sec`.
pub(crate) fn resolve_signing_key(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        if !p.exists() {
            bail!("signing key not found: {}", p.display());
        }
        return Ok(p.to_path_buf());
    }
    if let Ok(p) = std::env::var("NAWA_SIGN_KEY") {
        if !p.is_empty() && PathBuf::from(&p).exists() {
            return Ok(PathBuf::from(p));
        }
    }
    let candidates = [
        default_key_dir().join(SEC_NAME),
        PathBuf::from("/etc/nawa/keys").join(SEC_NAME),
    ];
    for c in &candidates {
        if c.exists() {
            return Ok(c.clone());
        }
    }
    bail!("no signing key found — run `nawa keygen` or pass --key <nawa.sec>")
}

/// Generate a new ed25519 keypair into `dir` (`nawa.sec` 0600 + `nawa.pub` 0644).
pub(crate) fn keygen(dir: &Path) -> Result<(PathBuf, PathBuf)> {
    std::fs::create_dir_all(dir).with_context(|| format!("create key dir {}", dir.display()))?;
    let sec_path = dir.join(SEC_NAME);
    let pub_path = dir.join(PUB_NAME);
    if sec_path.exists() {
        bail!(
            "refusing to overwrite existing key {} (move it away first)",
            sec_path.display()
        );
    }
    let seed = random_32()?;
    let sk = SigningKey::from_bytes(&seed);
    // create the secret key with 0600 from the start (no window where it is
    // world-readable) and never clobber an existing file
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&sec_path)
            .with_context(|| format!("create {}", sec_path.display()))?;
        f.write_all((hex::encode(seed) + "\n").as_bytes())?;
    }
    std::fs::write(&pub_path, hex::encode(sk.verifying_key().to_bytes()) + "\n")?;
    Ok((sec_path, pub_path))
}

pub(crate) fn load_signing_key(path: &Path) -> Result<SigningKey> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("read signing key {}", path.display()))?;
    let seed = decode_hex32(raw.lines().next().unwrap_or_default())
        .with_context(|| format!("bad key hex in {}", path.display()))?;
    Ok(SigningKey::from_bytes(&seed))
}

pub(crate) fn load_verify_key(path: &Path) -> Result<VerifyingKey> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("read public key {}", path.display()))?;
    parse_pub_hex(&raw).with_context(|| format!("bad public key {}", path.display()))
}

/// Sign `file` (hash + sign) and write `<file>.sig`. Returns the sig path.
pub(crate) fn sign(file: &Path, key_path: &Path) -> Result<PathBuf> {
    let sk = load_signing_key(key_path)?;
    let hash = crate::adapters::checksum::sha256_of_file(file)?;
    let msg = format!("{DOMAIN}{hash}");
    let sig = sk.sign(msg.as_bytes());
    let sig_path = sig_path_for(file);
    let body = format!(
        "untrusted comment: nawa signature for {}\n{}\n{}\n",
        file.file_name().unwrap_or_default().to_string_lossy(),
        hex::encode(sig.to_bytes()),
        hex::encode(sk.verifying_key().to_bytes()),
    );
    crate::adapters::atomic::write_atomic(&sig_path, body.as_bytes(), 0o644)
        .with_context(|| format!("activate signature {}", sig_path.display()))?;
    Ok(sig_path)
}

pub(crate) fn sig_path_for(file: &Path) -> PathBuf {
    let mut s = file.as_os_str().to_os_string();
    s.push(SIG_SUFFIX);
    PathBuf::from(s)
}

pub(crate) struct SigFile {
    pub sig: Signature,
    pub embedded: VerifyingKey,
    // The human-readable first line of the sig file; parsed for completeness,
    // never displayed.
    #[allow(dead_code)]
    pub comment: String,
}

/// Parse a 3-line nawa signature file (comment / sig-hex / pubkey-hex).
pub(crate) fn read_sig_file(path: &Path) -> Result<SigFile> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("read signature {}", path.display()))?;
    let mut lines = raw.lines();
    let comment = lines.next().unwrap_or_default().to_string();
    let sig_hex = lines.next().unwrap_or_default().trim();
    let pub_hex = lines.next().unwrap_or_default().trim();
    let sig_bytes = decode_hex64(sig_hex).context("bad signature hex")?;
    let embedded =
        match VerifyingKey::from_bytes(&decode_hex32(pub_hex).context("bad embedded key hex")?) {
            Ok(vk) => vk,
            Err(_) => bail!("embedded key is not a valid ed25519 point"),
        };
    let sig = match Signature::from_slice(&sig_bytes) {
        Ok(s) => s,
        Err(_) => bail!("truncated signature"),
    };
    Ok(SigFile {
        sig,
        embedded,
        comment,
    })
}

/// Verify `file` against one key. Recomputes sha256 (integrity + authenticity).
pub(crate) fn verify(file: &Path, key: &VerifyingKey, sig: &Signature) -> Result<()> {
    let hash = crate::adapters::checksum::sha256_of_file(file)?;
    verify_hash(&hash, key, sig)
}

/// Verify a signature over an already-read byte buffer.
pub(crate) fn verify_bytes(data: &[u8], key: &VerifyingKey, sig: &Signature) -> Result<()> {
    let hash = hex::encode(Sha256::digest(data));
    verify_hash(&hash, key, sig)
}

fn verify_hash(hash: &str, key: &VerifyingKey, sig: &Signature) -> Result<()> {
    let msg = format!("{DOMAIN}{hash}");
    key.verify_strict(msg.as_bytes(), sig)
        .map_err(|_| anyhow::anyhow!("signature mismatch"))
}

/// Trust-store directory for a target root.
pub(crate) fn trust_dir(root: &Path) -> PathBuf {
    root.join("etc/nawa/trusted-keys")
}

/// Copy a public key into the trust store (validated first).
pub(crate) fn trust(pubfile: &Path, root: &Path) -> Result<PathBuf> {
    load_verify_key(pubfile)?; // validate
    let dir = trust_dir(root);
    std::fs::create_dir_all(&dir)?;
    let mut name = pubfile
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "key.pub".into());
    if !name.ends_with(".pub") {
        name.push_str(".pub");
    }
    let dest = dir.join(name);
    std::fs::copy(pubfile, &dest)
        .with_context(|| format!("copy into trust store {}", dest.display()))?;
    Ok(dest)
}

/// All trusted public keys for `root` as (key-file-name, key) pairs.
pub(crate) fn trusted_keys(root: &Path) -> Result<Vec<(String, VerifyingKey)>> {
    let dir = trust_dir(root);
    let mut out = Vec::new();
    if !dir.is_dir() {
        return Ok(out);
    }
    let mut paths: Vec<_> = std::fs::read_dir(&dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().map(|x| x == "pub").unwrap_or(false))
        .collect();
    paths.sort();
    for p in paths {
        let name = p
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        match load_verify_key(&p) {
            Ok(vk) => out.push((name, vk)),
            Err(e) => crate::nawa_warn!("skipping unparseable key {name}: {e:#}"),
        }
    }
    Ok(out)
}

/// Policy check before installing `archive` into `root`.
/// `key` = explicit `--key` override; `allow_unsigned` = --allow-unsigned.
pub(crate) fn verify_for_install(
    archive: &Path,
    root: &Path,
    key: Option<&Path>,
    allow_unsigned: bool,
) -> Result<()> {
    let sig_path = sig_path_for(archive);
    verify_for_install_with_sig(archive, &sig_path, root, key, allow_unsigned)
}

/// Verify bytes using a detached signature stored at an explicit path.
pub(crate) fn verify_for_install_with_sig(
    archive: &Path,
    sig_path: &Path,
    root: &Path,
    key: Option<&Path>,
    allow_unsigned: bool,
) -> Result<()> {
    verify_for_install_with_sig_reported(archive, sig_path, root, key, allow_unsigned).map(|_| ())
}

/// [`verify_for_install_with_sig`] reporting HOW the archive was
/// authenticated, so the installer can record provenance (roadmap §4.5):
/// `true` only for a signature verified against a trusted key or an
/// explicitly pinned `--key`; `false` when the archive was accepted
/// unauthenticated under an explicit `--allow-unsigned` (unsigned, or
/// self-signed with only its embedded key).
pub(crate) fn verify_for_install_with_sig_reported(
    archive: &Path,
    sig_path: &Path,
    root: &Path,
    key: Option<&Path>,
    allow_unsigned: bool,
) -> Result<bool> {
    if !sig_path.exists() {
        if !allow_unsigned {
            let trusted = trusted_keys(root)?;
            if trusted.is_empty() {
                bail!(
                    "{} is unsigned and no trusted keys are configured\n(add the signer's public key with `nawa trust <key.pub>`, produce a signature with `nawa sign`, or pass --allow-unsigned to install it unauthenticated)",
                    archive.file_name().unwrap_or_default().to_string_lossy()
                );
            }
            bail!(
                "{} is unsigned but {} trusted key(s) are configured\n(produce a signature with `nawa sign` or pass --allow-unsigned)",
                archive.file_name().unwrap_or_default().to_string_lossy(),
                trusted.len()
            );
        }
        crate::nawa_warn!(
            "accepting unsigned {} because --allow-unsigned was specified",
            archive.file_name().unwrap_or_default().to_string_lossy()
        );
        return Ok(false);
    }

    let sf = read_sig_file(sig_path)?;
    if let Some(kp) = key {
        let vk = load_verify_key(kp)?;
        verify(archive, &vk, &sf.sig)?;
        crate::nawa_success!("signature OK (explicit key {})", kp.display());
        return Ok(true);
    }

    let trusted = trusted_keys(root)?;
    if !trusted.is_empty() {
        for (name, vk) in &trusted {
            if verify(archive, vk, &sf.sig).is_ok() {
                crate::nawa_success!("signature OK (trusted key {name})");
                return Ok(true);
            }
        }
        bail!(
            "signature on {} does not match any of the {} trusted key(s)",
            archive.file_name().unwrap_or_default().to_string_lossy(),
            trusted.len()
        );
    }

    // No trust configured: the only key available is the one embedded in
    // the signature file itself. That key is self-asserted — anyone can
    // sign anything with a fresh keypair — so it must never authenticate
    // an install. Treat a self-signed archive exactly like an unsigned
    // one: refuse without an explicit --allow-unsigned, and when the
    // operator does opt in, report it as unauthenticated (`false`) so
    // provenance never claims a detached signature was trusted. The
    // embedded-key check still runs so a corrupt/tampered signature is
    // reported as such instead of being silently waved through.
    verify(archive, &sf.embedded, &sf.sig).context(
        "signature does not verify against its embedded key (corrupt or tampered archive)",
    )?;
    if !allow_unsigned {
        bail!(
            "{} is signed only by the key embedded in its signature file, and no trusted keys are configured — a self-signed archive is not trusted\n(add the signer's public key with `nawa trust <key.pub>`, pin it with --key, or pass --allow-unsigned to install it unauthenticated)",
            archive.file_name().unwrap_or_default().to_string_lossy()
        );
    }
    crate::nawa_warn!(
        "accepting self-signed {} unauthenticated because --allow-unsigned was specified (embedded key in {} is not trusted)",
        archive.file_name().unwrap_or_default().to_string_lossy(),
        sig_path.file_name().unwrap_or_default().to_string_lossy()
    );
    Ok(false)
}

/// How the repository index was authenticated. Only TrustedKey is strong
/// enough to authorize v2 package hashes in place of per-archive signatures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IndexTrust {
    TrustedKey { key_name: String },
    EmbeddedKeyOnly,
    UnsignedAllowed,
}

impl IndexTrust {
    pub fn is_trusted(&self) -> bool {
        matches!(self, Self::TrustedKey { .. })
    }
}

/// Verify a repository index using the same bytes that the caller will parse.
pub(crate) fn verify_index_bytes(
    bytes: &[u8],
    file: &Path,
    root: &Path,
    allow_unsigned: bool,
) -> Result<IndexTrust> {
    let sig_path = sig_path_for(file);
    let trusted = trusted_keys(root)?;
    if !sig_path.exists() {
        if !allow_unsigned {
            if trusted.is_empty() {
                bail!(
                    "repository index {} is unsigned and no trusted keys are configured\n(add the repository's public key with `nawa trust <key.pub>`, or pass --allow-unsigned to accept it unauthenticated)",
                    file.display()
                );
            }
            bail!(
                "repository index {} is unsigned but {} trusted key(s) are configured\n(pass --allow-unsigned to override)",
                file.display(),
                trusted.len()
            );
        }
        crate::nawa_warn!(
            "accepting unsigned repository index {} because --allow-unsigned was specified",
            file.display()
        );
        return Ok(IndexTrust::UnsignedAllowed);
    }

    let sf = read_sig_file(&sig_path)?;
    if !trusted.is_empty() {
        for (name, vk) in &trusted {
            if verify_bytes(bytes, vk, &sf.sig).is_ok() {
                crate::nawa_success!("repository index signature OK (trusted key {name})");
                return Ok(IndexTrust::TrustedKey {
                    key_name: name.clone(),
                });
            }
        }
        bail!(
            "repository index signature does not match any of the {} trusted key(s)",
            trusted.len()
        );
    }

    // Self-signed index: the embedded key is self-asserted and never
    // trusted (see verify_for_install). Without an explicit
    // --allow-unsigned this is refused exactly like an unsigned index;
    // with it, the index is unauthenticated (EmbeddedKeyOnly is not
    // trusted and cannot authorize package hashes).
    verify_bytes(bytes, &sf.embedded, &sf.sig).context(
        "repository index signature does not verify against its embedded key (corrupt or tampered index)",
    )?;
    if !allow_unsigned {
        bail!(
            "repository index {} is signed only by the key embedded in its signature file, and no trusted keys are configured — a self-signed index is not trusted\n(add the repository's public key with `nawa trust <key.pub>`, or pass --allow-unsigned to accept it unauthenticated)",
            file.display()
        );
    }
    crate::nawa_warn!(
        "accepting self-signed repository index {} unauthenticated because --allow-unsigned was specified (embedded key is not trusted)",
        file.display()
    );
    Ok(IndexTrust::EmbeddedKeyOnly)
}

/// Recheck an in-memory repository proof under a caller's mutation lock. This
/// does not touch the network or repository cache and requires the original
/// sidecar bytes plus a currently trusted matching signer.
pub(crate) fn verify_trusted_index_proof(
    bytes: &[u8],
    signature_bytes: &[u8],
    signer_sha256: &str,
    root: &Path,
) -> Result<()> {
    let raw = std::str::from_utf8(signature_bytes)
        .map_err(|_| anyhow::anyhow!("index signature is not UTF-8"))?;
    let mut lines = raw.lines();
    let _comment = lines.next().unwrap_or_default();
    let sig_hex = lines.next().unwrap_or_default().trim();
    let _embedded_hex = lines.next().unwrap_or_default().trim();
    let signature = Signature::from_slice(&decode_hex64(sig_hex).context("bad signature hex")?)
        .map_err(|_| anyhow::anyhow!("truncated signature"))?;
    for (name, key) in trusted_keys(root)? {
        let key_file = trust_dir(root).join(name);
        let key_bytes =
            std::fs::read(&key_file).context("read current trusted repository signer")?;
        let key_sha = crate::adapters::checksum::sha256_bytes(&key_bytes);
        if key_sha == signer_sha256 {
            verify_bytes(bytes, &key, &signature)
                .context("approved repository index signature changed")?;
            return Ok(());
        }
    }
    bail!("the approved repository signer is no longer in the current trust store")
}

/// `nawa verify` standalone: explicit key > trust store > embedded key.
/// The embedded-key fallback only proves the signature is internally
/// consistent; it never establishes trust and authorizes no install.
pub(crate) fn verify_standalone(file: &Path, root: &Path, key: Option<&Path>) -> Result<()> {
    if !file.exists() {
        bail!("file not found: {}", file.display());
    }
    let sig_path = sig_path_for(file);
    if !sig_path.exists() {
        bail!(
            "no signature file {} (run `nawa sign {}`)",
            sig_path.display(),
            file.display()
        );
    }
    let sf = read_sig_file(&sig_path)?;
    if let Some(kp) = key {
        let vk = load_verify_key(kp)?;
        verify(file, &vk, &sf.sig)?;
        crate::nawa_success!(
            "{}: signature OK (explicit key {})",
            file.display(),
            kp.display()
        );
        return Ok(());
    }
    for (name, vk) in trusted_keys(root)? {
        if verify(file, &vk, &sf.sig).is_ok() {
            crate::nawa_success!("{}: signature OK (trusted key {})", file.display(), name);
            return Ok(());
        }
    }
    if trusted_keys(root)?.is_empty() {
        verify(file, &sf.embedded, &sf.sig)?;
        crate::nawa_warn!(
            "no trusted keys configured — the embedded key is self-asserted and NOT trusted; this only proves the signature matches the key in the signature file"
        );
        crate::nawa_success!(
            "{}: signature internally consistent (embedded key, untrusted)",
            file.display()
        );
        return Ok(());
    }
    bail!("signature does not match any trusted key")
}

fn parse_pub_hex(s: &str) -> Result<VerifyingKey> {
    let line = s
        .lines()
        .map(|l| l.trim())
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .unwrap_or_default();
    let bytes = decode_hex32(line)?;
    match VerifyingKey::from_bytes(&bytes) {
        Ok(vk) => Ok(vk),
        Err(_) => bail!("invalid ed25519 public key"),
    }
}

fn random_32() -> Result<[u8; 32]> {
    let mut buf = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut buf)?;
    Ok(buf)
}

fn decode_hex32(s: &str) -> Result<[u8; 32]> {
    let v = hex::decode(s.trim())?;
    if v.len() != 32 {
        bail!("expected 32 bytes, got {}", v.len());
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&v);
    Ok(out)
}

fn decode_hex64(s: &str) -> Result<[u8; 64]> {
    let v = hex::decode(s.trim())?;
    if v.len() != 64 {
        bail!("expected 64 bytes, got {}", v.len());
    }
    let mut out = [0u8; 64];
    out.copy_from_slice(&v);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::tmpdir;

    fn fake_archive(dir: &Path, name: &str, body: &[u8]) -> PathBuf {
        let p = dir.join(format!("{name}.nawa.tar.zst"));
        std::fs::write(&p, body).unwrap();
        p
    }

    #[test]
    fn keygen_sign_verify_roundtrip() {
        let base = tmpdir("sign-rt");
        let keys = base.join("keys");
        let (sec, pub_) = keygen(&keys).unwrap();
        assert!(sec.exists() && pub_.exists());

        let archive = fake_archive(&base, "legit-1.0-1", b"payload-bytes-v1");
        let sigp = sign(&archive, &sec).unwrap();
        assert_eq!(sigp.to_string_lossy(), format!("{}.sig", archive.display()));

        // explicit key
        verify_standalone(&archive, &base, Some(&pub_)).unwrap();

        // embedded key (no trust store)
        verify_standalone(&archive, &base, None).unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn tampered_archive_is_rejected() {
        let base = tmpdir("sign-tamper");
        let (sec, _) = keygen(&base.join("keys")).unwrap();
        let archive = fake_archive(&base, "legit-1.0-1", b"payload-bytes-v1");
        sign(&archive, &sec).unwrap();

        // flip a byte after signing
        std::fs::write(&archive, b"payload-bytes-V1").unwrap();
        let sigp = sig_path_for(&archive);
        let sf = read_sig_file(&sigp).unwrap();
        assert!(verify(&archive, &sf.embedded, &sf.sig).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn wrong_key_is_rejected() {
        let base = tmpdir("wrongkey");
        let (sec_a, _) = keygen(&base.join("ka")).unwrap();
        let (_, pub_b) = keygen(&base.join("kb")).unwrap();
        let archive = fake_archive(&base, "legit-1.0-1", b"payload-bytes-v1");
        sign(&archive, &sec_a).unwrap();
        assert!(verify_standalone(&archive, &base, Some(&pub_b)).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn trust_store_policy() {
        let base = tmpdir("trust");
        let (sec, pub_) = keygen(&base.join("keys")).unwrap();
        let archive = fake_archive(&base, "legit-1.0-1", b"payload-bytes-v1");

        // no trust, no sig -> refuse: an empty trust store is not consent;
        // only an explicit --allow-unsigned accepts it, unauthenticated
        assert!(verify_for_install(&archive, &base, None, false).is_err());
        assert!(!verify_for_install_with_sig_reported(
            &archive,
            &sig_path_for(&archive),
            &base,
            None,
            true
        )
        .unwrap());

        // trust configured + unsigned -> refuse, --allow-unsigned passes
        let trusted_pub = trust(&pub_, &base).unwrap();
        assert!(verify_for_install(&archive, &base, None, false).is_err());
        verify_for_install(&archive, &base, None, true).unwrap();

        // signed + trusted -> pass
        sign(&archive, &sec).unwrap();
        verify_for_install(&archive, &base, None, false).unwrap();

        // tampered + trusted -> refuse even with --allow-unsigned
        std::fs::write(&archive, b"EVIL-payload-bytes").unwrap();
        assert!(verify_for_install(&archive, &base, None, true).is_err());

        // restored content + fresh signature -> trusted again
        std::fs::write(&archive, b"payload-bytes-v1").unwrap();
        std::fs::remove_file(sig_path_for(&archive)).unwrap();
        sign(&archive, &sec).unwrap();
        verify_for_install(&archive, &base, None, false).unwrap();

        // a rogue signer (not in the trust store) -> refuse
        let (sec3, _) = keygen(&base.join("k3")).unwrap();
        let rogue = fake_archive(&base, "rogue-1.0-1", b"rogue");
        sign(&rogue, &sec3).unwrap();
        assert!(verify_for_install(&rogue, &base, None, false).is_err());
        assert!(verify_for_install(&rogue, &base, None, true).is_err()); // sig exists: unsigned flag irrelevant

        // explicit --key still works
        verify_for_install(&archive, &base, Some(&trusted_pub), false).unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn keygen_refuses_overwrite() {
        let base = tmpdir("nooverwrite");
        keygen(&base).unwrap();
        assert!(keygen(&base).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }
    #[test]
    fn self_signed_archive_is_rejected_without_a_trust_store() {
        // Regression (review finding #1): an archive signed by a fresh
        // keypair whose public key is only embedded in the .sig file used
        // to verify as trusted when no trust store was configured.
        let base = tmpdir("self-signed");
        let (sec, _pub) = keygen(&base.join("attacker-keys")).unwrap();
        let archive = fake_archive(&base, "evil-1.0-1", b"evil-payload");
        sign(&archive, &sec).unwrap();

        // no trusted keys + self-signed -> refuse
        let err = verify_for_install(&archive, &base, None, false).unwrap_err();
        assert!(format!("{err:#}").contains("self-signed"), "{err:#}");

        // explicit --allow-unsigned accepts it, but NEVER as trusted:
        // provenance must record it as unauthenticated
        assert!(!verify_for_install_with_sig_reported(
            &archive,
            &sig_path_for(&archive),
            &base,
            None,
            true
        )
        .unwrap());

        // pinning the signer's key explicitly is the trusted path
        let pinned = base.join("attacker-keys").join(PUB_NAME);
        assert!(verify_for_install_with_sig_reported(
            &archive,
            &sig_path_for(&archive),
            &base,
            Some(&pinned),
            false
        )
        .unwrap());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn unsigned_and_self_signed_index_rejected_without_trust_store() {
        let base = tmpdir("index-self-signed");
        let (sec, _pub) = keygen(&base.join("keys")).unwrap();
        let index_path = base.join("index.toml");
        let bytes = b"generated = 10\nexpires = 20\npackage = []\n";
        std::fs::write(&index_path, bytes).unwrap();

        // unsigned index + empty trust store -> refuse without the flag
        assert!(verify_index_bytes(bytes, &index_path, &base, false).is_err());
        assert_eq!(
            verify_index_bytes(bytes, &index_path, &base, true).unwrap(),
            IndexTrust::UnsignedAllowed
        );

        // self-signed index + empty trust store -> refuse without the
        // flag; with it, still never trusted
        sign(&index_path, &sec).unwrap();
        assert!(verify_index_bytes(bytes, &index_path, &base, false).is_err());
        let trust = verify_index_bytes(bytes, &index_path, &base, true).unwrap();
        assert_eq!(trust, IndexTrust::EmbeddedKeyOnly);
        assert!(!trust.is_trusted());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn index_verification_uses_the_exact_supplied_bytes() {
        let base = tmpdir("index-bytes");
        let (sec, pub_) = keygen(&base.join("keys")).unwrap();
        trust(&pub_, &base).unwrap();
        let index_path = base.join("index.toml");
        let signed = b"generated = 10\nexpires = 20\npackage = []\n";
        std::fs::write(&index_path, signed).unwrap();
        sign(&index_path, &sec).unwrap();

        let bytes = std::fs::read(&index_path).unwrap();
        let verified = verify_index_bytes(&bytes, &index_path, &base, false).unwrap();
        assert!(verified.is_trusted());

        let mut changed = bytes.clone();
        changed.extend_from_slice(b"# changed after read\n");
        assert!(verify_index_bytes(&changed, &index_path, &base, false).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn malformed_signature_files_are_rejected() {
        let base = tmpdir("sign-malformed");
        let (sec, pub_) = keygen(&base.join("keys")).unwrap();
        let archive = fake_archive(&base, "legit-1.0-1", b"payload");
        let good_sig = sign(&archive, &sec).unwrap();
        let good = std::fs::read_to_string(&good_sig).unwrap();
        let mut lines = good.lines();
        let comment = lines.next().unwrap().to_string();
        let sig_hex = lines.next().unwrap().to_string();
        let pub_hex = lines.next().unwrap().to_string();
        for (tag, body) in [
            ("comment-only", format!("{comment}\n")),
            ("bad-sig-hex", format!("{comment}\nzz\n{pub_hex}\n")),
            // a 32-byte value where a 64-byte signature belongs
            ("short-sig", format!("{comment}\n{pub_hex}\n{pub_hex}\n")),
            ("bad-pub-hex", format!("{comment}\n{sig_hex}\nzz\n")),
            ("empty", String::new()),
        ] {
            let p = base.join(format!("{tag}.sig"));
            std::fs::write(&p, body).unwrap();
            assert!(read_sig_file(&p).is_err(), "{tag}");
        }
        assert!(read_sig_file(&base.join("missing.sig")).is_err());
        // key files: comments/blank lines and uppercase hex are accepted
        // for a public key, a truncated secret key is not
        let raw_pub = std::fs::read_to_string(&pub_).unwrap();
        let decorated = base.join("decorated.pub");
        std::fs::write(
            &decorated,
            format!("# signer\n\n{}\n", raw_pub.trim().to_uppercase()),
        )
        .unwrap();
        assert_eq!(
            load_verify_key(&decorated).unwrap().to_bytes(),
            load_verify_key(&pub_).unwrap().to_bytes()
        );
        let short_sec = base.join("short.sec");
        std::fs::write(&short_sec, "abcd\n").unwrap();
        assert!(load_signing_key(&short_sec).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn trust_store_skips_garbage_and_trust_validates_first() {
        let base = tmpdir("sign-trust-garbage");
        let (_sec, pub_) = keygen(&base.join("keys")).unwrap();
        // a key file without the .pub suffix gains it in the store
        let bare = base.join("mykey");
        std::fs::copy(&pub_, &bare).unwrap();
        let dest = trust(&bare, &base).unwrap();
        assert_eq!(dest.file_name().unwrap(), "mykey.pub");
        // garbage in the store is skipped, not fatal; non-.pub files are
        // not keys at all
        std::fs::write(trust_dir(&base).join("broken.pub"), "not hex\n").unwrap();
        std::fs::copy(&pub_, trust_dir(&base).join("ignored.txt")).unwrap();
        let keys = trusted_keys(&base).unwrap();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].0, "mykey.pub");
        // an invalid key is refused before anything is copied
        let bad = base.join("badkey");
        std::fs::write(&bad, "not hex\n").unwrap();
        assert!(trust(&bad, &base).is_err());
        assert!(!trust_dir(&base).join("badkey.pub").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn verify_bytes_and_standalone_missing_inputs() {
        let base = tmpdir("sign-verify-bytes");
        let (sec, pub_) = keygen(&base.join("keys")).unwrap();
        let (_, other_pub) = keygen(&base.join("other")).unwrap();
        let file = base.join("index.toml");
        std::fs::write(&file, b"index-bytes").unwrap();
        sign(&file, &sec).unwrap();
        let sf = read_sig_file(&sig_path_for(&file)).unwrap();
        let vk = load_verify_key(&pub_).unwrap();
        verify_bytes(b"index-bytes", &vk, &sf.sig).unwrap();
        assert!(verify_bytes(b"index-bytes!", &vk, &sf.sig).is_err());
        let wrong = load_verify_key(&other_pub).unwrap();
        assert!(verify_bytes(b"index-bytes", &wrong, &sf.sig).is_err());
        // standalone verify names its missing inputs instead of passing
        assert!(verify_standalone(&base.join("missing"), &base, None).is_err());
        let unsigned = fake_archive(&base, "unsigned-1.0-1", b"x");
        assert!(verify_standalone(&unsigned, &base, None).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }
}
