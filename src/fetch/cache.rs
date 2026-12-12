//! Content-addressed cache, remote repository cache, and mirror handling.

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use super::http::{download, offline, validate_offline};
use crate::adapters::checksum::verify_sha256;

pub(crate) fn digest_cache_dir(src_cache: &Path) -> PathBuf {
    src_cache.join("sha256")
}

/// Hold-open lock file: closing the descriptor (on drop or process exit)
/// releases the `flock`, the way `lock.rs` does it.
pub(crate) struct CacheLock {
    _file: File,
}

/// Take the advisory exclusive `flock` for one digest. Waiting (not
/// `try_*`): a concurrent build is *publishing* the entry we want, so
/// waiting is the fast path and a timeout cannot be reported by flock.
///
/// Shared with `fetchrun.rs` (§11): the ecosystem cache entries use the
/// same hold-open `flock` discipline on `<key>.lock`.
pub(crate) fn lock_digest_entry(path: &Path) -> Result<CacheLock> {
    use rustix::fs::{flock, FlockOperation};
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .read(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("open cache lock {}", path.display()))?;
    // flock(2) can return EINTR when a signal handler runs (nawa's own
    // interrupt handler); retry it like lock.rs does
    loop {
        match flock(&file, FlockOperation::LockExclusive) {
            Ok(()) => return Ok(CacheLock { _file: file }),
            Err(err) if err == rustix::io::Errno::INTR => continue,
            Err(err) => bail!("flock on the source cache lock failed: {err}"),
        }
    }
}

/// Unique transfer-side `.part` name (§11): unlike the legacy downloader —
/// which shares one `<file>.part` per destination — every new-form transfer
/// gets its own file name so two concurrent builds of the same digest can
/// never corrupt each other's partial bytes.
pub(crate) fn unique_part_path(dest: &Path) -> PathBuf {
    let seq = crate::adapters::unique::next();
    let base = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "digest".to_string());
    dest.with_file_name(format!("{base}.{}-{seq}.part", std::process::id()))
}

/// A published cache entry must never be modified again (§11 "immutability"):
/// strip the write bits, best effort — the cache is re-verified before a hit
/// anyway, so a world-writable entry is a permissions smell, not a trust hole.
fn strip_write_permission(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::symlink_metadata(path).and_then(|md| {
        let mode = md.permissions().mode() & 0o777 & !0o222;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    });
}

/// Download one new-schema source into the content-addressed cache at
/// `dest = <srccache>/sha256/<digest>` and publish it only after the bytes
/// verify (§10.1: a mirror is an alternate transport for identical bytes).
///
/// Cache-first, like [`download_cached_with_mirrors`]: a hit is re-verified,
/// so a truncated/corrupted entry is transparently re-downloaded. Around the
/// miss path:
///
///  * [`lock_digest_entry`] on `<dest>.lock` serialises builds racing for
///    the same digest, followed by a runner-up cache recheck — the other
///    build may have published the entry while we waited;
///  * the §11 legacy fallback: `<srccache>/<sha16>-<url-basename>` is
///    verified against the full digest and *copied* (not hard-linked) into
///    the new path, keeping the legacy entry untouched and shareable;
///  * the transfer lands in a unique `.part` sibling and is renamed
///    atomically after verification; the published entry is marked
///    read-only.
pub(crate) fn download_content_addressed(
    url: &str,
    mirrors: &[String],
    sha256: &str,
    dest: &Path,
) -> Result<()> {
    // the digest doubles as a path component — refuse anything but the
    // recipe-parse shape (defence in depth: validate() already enforces it)
    if !crate::recipe::is_lower_hex64(sha256) {
        bail!("new-form source sha256 must be 64 lowercase hex, got `{sha256}`");
    }
    if dest.exists() {
        if verify_sha256(dest, sha256).is_ok() {
            return Ok(());
        }
        crate::nawa_info_stderr!("cached {} failed sha256 — re-downloading", dest.display());
    }
    // offline with a cold cache: one clean error here beats one per mirror
    // candidate (mirrors [download_cached_with_mirrors] for message shape)
    validate_offline(url, offline())?;
    let dir = dest
        .parent()
        .context("content-addressed cache entry needs a parent directory")?;
    std::fs::create_dir_all(dir)
        .with_context(|| format!("create digest cache {}", dir.display()))?;
    let _lock = lock_digest_entry(&dest.with_file_name(format!("{}.lock", sha256)))?;

    // runner-up cache hit: another build published this digest while we
    // were waiting on the lock
    if dest.exists() && verify_sha256(dest, sha256).is_ok() {
        return Ok(());
    }

    // §11 migration: a legacy `<sha16>-<file>` entry whose bytes verify is
    // adopted into the new layout
    if let Some(parent) = dir.parent() {
        let fname = url.rsplit('/').next().unwrap_or("source.bin");
        let legacy = parent.join(format!("{}-{}", &sha256[..16], fname));
        if legacy.is_file() {
            match verify_sha256(&legacy, sha256) {
                Ok(()) => {
                    // same publication discipline as a download: copy to a
                    // unique `.part` sibling, then rename. A direct copy onto
                    // `dest` is not atomic and fails with EACCES when a
                    // corrupt, read-only entry (0444) already sits there.
                    let part = unique_part_path(dest);
                    let migrated =
                        std::fs::copy(&legacy, &part).and_then(|_| std::fs::rename(&part, dest));
                    if let Err(e) = migrated {
                        crate::adapters::pathutil::remove_file_quietly(&part);
                        return Err(anyhow::Error::new(e)
                            .context(format!("migrate legacy cache entry {}", legacy.display())));
                    }
                    strip_write_permission(dest);
                    crate::nawa_info!(
                        "source cached (migrated legacy entry {}): {}",
                        legacy.display(),
                        dest.display()
                    );
                    return Ok(());
                }
                Err(_) => {
                    crate::nawa_info_stderr!(
                        "legacy cache entry {} failed sha256 — downloading",
                        legacy.display()
                    );
                }
            }
        }
    }

    // url, then built-in GNU mirrors, then the recipe's — every candidate
    // is checked against the digest, so a mirror serving wrong bytes lets
    // the next one speak
    let tmp = unique_part_path(dest);
    try_candidates(url, mirrors, &tmp, |tmp| verify_sha256(tmp, sha256))?;
    std::fs::rename(&tmp, dest)
        .with_context(|| format!("activate cached download {}", dest.display()))?;
    strip_write_permission(dest);
    Ok(())
}

// ---- package repositories ----------------------------------------------------

/// A package repository location: a local directory or an http(s) URL.
///
/// Remote repositories are materialized into a per-URL cache directory under
/// `<root>/var/cache/nawa/remote/` (index fetched fresh, archives cached and
/// sha256-verified), after which the normal upgrade path runs unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]

// ---- package repositories ----------------------------------------------------
pub(crate) enum RepoRef {
    Local(PathBuf),
    /// Base URL without a trailing slash, e.g. `https://mirror/stable`
    Remote(String),
}

impl RepoRef {
    pub fn parse(s: &str) -> Result<Self> {
        let s = s.trim();
        if s.starts_with("http://") || s.starts_with("https://") {
            let parsed =
                url::Url::parse(s).map_err(|_| anyhow::anyhow!("invalid remote repository URL"))?;
            if parsed.host_str().is_none()
                || !parsed.username().is_empty()
                || parsed.password().is_some()
                || parsed.query().is_some()
                || parsed.fragment().is_some()
            {
                bail!("remote repository URLs must not contain credentials, query parameters, or fragments; configure secrets outside the URL");
            }
            Ok(RepoRef::Remote(s.trim_end_matches('/').to_string()))
        } else if s.contains("://") {
            bail!("unsupported repository `{s}` — use http(s):// or a local path");
        } else {
            Ok(RepoRef::Local(PathBuf::from(s)))
        }
    }
}

/// Stable per-URL cache key: first 12 hex chars of sha256(base_url), so the
/// same repository always maps to the same cache and different URLs never
/// clash. Shared by the system and per-user cache layouts.
fn remote_cache_key(base_url: &str) -> String {
    let mut h = Sha256::new();
    h.update(base_url.as_bytes());
    hex::encode(&h.finalize()[..6])
}

/// Stable per-URL cache directory: `<root>/var/cache/nawa/remote/<key>`.
pub(crate) fn remote_cache_dir(root: &Path, base_url: &str) -> PathBuf {
    root.join("var/cache/nawa/remote")
        .join(remote_cache_key(base_url))
}

/// Which remote-repository cache a command may use.
///
/// `SystemOnly` is the privileged path (install/upgrade apply, sync): the
/// metadata cache lives under `<root>/var/cache/nawa/remote/`, owned by
/// whoever owns the root. `UserFallback` is for read-only commands (the
/// store's browse/search/updates pages, dry-run plans): when the system
/// cache is not writable by this unprivileged user — the fresh-system case,
/// where `/var/cache/nawa` is root-owned or absent — the same metadata is
/// cached under the per-user cache instead, so a GUI never needs root just
/// to *look* at the repository.
///
/// The fallback changes only where bytes are stored, never how they are
/// trusted: index signature, freshness, group-catalog digest and archive
/// sha256/signature checks run identically on either location, and a root
/// process never reads the user-writable cache even when a caller asks for
/// the fallback — privileged installs must not consume metadata a
/// less-privileged user could have planted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemoteCacheAccess {
    SystemOnly,
    UserFallback,
}

/// Per-user remote cache directory for `base_url`:
/// `$XDG_CACHE_HOME/nawa/remote/<key>`, else `$HOME/.cache/nawa/remote/<key>`.
/// `None` when neither variable names an absolute path (a relative
/// `XDG_CACHE_HOME` is ignored, per the XDG spec).
pub(crate) fn user_remote_cache_dir(base_url: &str) -> Option<PathBuf> {
    user_cache_base(
        std::env::var_os("XDG_CACHE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .map(|base| base.join("nawa/remote").join(remote_cache_key(base_url)))
}

fn user_cache_base(
    xdg_cache_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    if let Some(xdg) = xdg_cache_home.filter(|v| !v.is_empty()) {
        let xdg = PathBuf::from(xdg);
        if xdg.is_absolute() {
            return Some(xdg);
        }
    }
    let home = home.filter(|v| !v.is_empty())?;
    let home = PathBuf::from(home);
    home.is_absolute().then(|| home.join(".cache"))
}

/// The per-user `remote/` cache root (`$XDG_CACHE_HOME/nawa/remote`), for
/// `nawa clean metadata`. `None` under the same conditions as
/// [`user_remote_cache_dir`].
pub(crate) fn user_remote_cache_root() -> Option<PathBuf> {
    user_cache_base(
        std::env::var_os("XDG_CACHE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .map(|base| base.join("nawa/remote"))
}

/// System cache directory for one repository's extracted recipe tree:
/// `<root>/var/cache/nawa/recipes/<key>` (same per-repository key as the
/// remote metadata cache). Read-only commands extract the signed recipes
/// bundle here when it is writable; the configured recipe tree itself is
/// only ever written by privileged `nawa sync`.
pub(crate) fn system_recipes_cache_dir(root: &Path, repo_id: &str) -> PathBuf {
    root.join("var/cache/nawa/recipes")
        .join(remote_cache_key(repo_id))
}

/// Per-user recipes cache directory for one repository:
/// `$XDG_CACHE_HOME/nawa/recipes/<key>`, else
/// `$HOME/.cache/nawa/recipes/<key>`. `None` under the same conditions as
/// [`user_remote_cache_dir`].
pub(crate) fn user_recipes_cache_dir(repo_id: &str) -> Option<PathBuf> {
    user_cache_base(
        std::env::var_os("XDG_CACHE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .map(|base| base.join("nawa/recipes").join(remote_cache_key(repo_id)))
}

/// The per-user `recipes/` cache root (`$XDG_CACHE_HOME/nawa/recipes`),
/// for `nawa clean metadata`. `None` under the same conditions as
/// [`user_recipes_cache_dir`].
pub(crate) fn user_recipes_cache_root() -> Option<PathBuf> {
    user_cache_base(
        std::env::var_os("XDG_CACHE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .map(|base| base.join("nawa/recipes"))
}

/// Create `dir` and prove this process can write inside it. Existence is not
/// enough: a root-owned cache directory left by a privileged run "creates"
/// fine for everyone and only fails later, mid-refresh, so writability is
/// probed with a uniquely named throwaway file.
pub(crate) fn ensure_writable_dir(dir: &Path) -> std::io::Result<()> {
    crate::adapters::pathutil::create_managed_dirs(dir)?;
    let probe = dir.join(format!(
        ".nawa-write-probe-{}-{}",
        std::process::id(),
        crate::adapters::unique::next()
    ));
    match OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(file) => {
            drop(file);
            crate::adapters::pathutil::remove_file_quietly(&probe);
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Resolve (creating as needed) the remote cache directory for `base_url`
/// under `access`. The system cache wins whenever it is writable, so a
/// user who can write it shares the privileged cache and its freshness
/// marker; the per-user cache is only a fallback for read-only commands
/// run unprivileged against a root-owned system cache. Each location keeps
/// its own `index.seen` rollback marker: the user marker governs only that
/// user's reads, and the privileged marker is never advanced (or read)
/// from user-writable storage.
pub(crate) fn resolve_remote_cache_dir(
    root: &Path,
    base_url: &str,
    access: RemoteCacheAccess,
) -> Result<PathBuf> {
    resolve_remote_cache_dir_inner(
        &remote_cache_dir(root, base_url),
        user_remote_cache_dir(base_url).as_deref(),
        access,
        crate::adapters::sys::is_root(),
    )
}

fn resolve_remote_cache_dir_inner(
    system: &Path,
    user: Option<&Path>,
    access: RemoteCacheAccess,
    is_root: bool,
) -> Result<PathBuf> {
    match ensure_writable_dir(system) {
        Ok(()) => Ok(system.to_path_buf()),
        // Any failure to make the system cache writable (root-owned,
        // read-only filesystem, blocked path) falls back for read-only
        // commands; the privileged path reports the error unchanged.
        Err(e) if access == RemoteCacheAccess::UserFallback && !is_root => {
            let Some(user) = user else {
                return Err(anyhow::Error::new(e).context(format!(
                    "create cache {} (and no per-user cache is available: \
                     set XDG_CACHE_HOME or HOME)",
                    system.display()
                )));
            };
            ensure_writable_dir(user).map_err(|user_err| {
                anyhow::anyhow!(
                    "create cache {}: {e}; per-user cache {} is also unusable: {user_err}",
                    system.display(),
                    user.display()
                )
            })?;
            crate::nawa_note_stderr!(
                "system repository cache {} is not writable; using per-user cache {}",
                system.display(),
                user.display()
            );
            Ok(user.to_path_buf())
        }
        Err(e) => Err(anyhow::Error::new(e).context(format!("create cache {}", system.display()))),
    }
}

// ---- mirrors ------------------------------------------------------------------

/// The URL itself, then equivalent mirrors for well-known GNU hosts, so one
/// unreachable mirror does not fail the whole build. Content is always
/// checked against the recipe's pinned sha256, so mirrors need no trust.
pub(crate) fn candidate_urls(url: &str) -> Vec<String> {
    let mut v = vec![url.to_string()];
    for prefix in [
        "https://mirrors.kernel.org/gnu/",
        "https://ftp.gnu.org/gnu/",
        "https://ftpmirror.gnu.org/",
        "https://mirror.us-midwest-1.nexcess.net/gnu/",
        "https://mirrors.ocf.berkeley.edu/gnu/",
    ] {
        if let Some(rest) = url.strip_prefix(prefix) {
            for alt in [
                "https://ftpmirror.gnu.org/",
                "https://ftp.gnu.org/gnu/",
                "https://mirrors.kernel.org/gnu/",
                "https://mirrors.ocf.berkeley.edu/gnu/",
            ] {
                let u = format!("{alt}{rest}");
                if !v.contains(&u) {
                    v.push(u);
                }
            }
            break;
        }
    }
    v
}

/// [`candidate_urls`] plus the recipe's own `mirrors`, appended in order
/// (duplicates dropped). Built-in GNU fallbacks come first, then the recipe's.
pub(crate) fn candidate_urls_with(url: &str, extra: &[String]) -> Vec<String> {
    let mut v = candidate_urls(url);
    for m in extra {
        if !v.contains(m) {
            v.push(m.clone());
        }
    }
    v
}

/// Download `url` (then every candidate mirror) into `tmp`, running
/// `verify` on each transfer. Shared by the legacy and
/// content-addressed paths so mirror/verify policy (log, tmp
/// cleanup, last error wins) cannot drift. On success `tmp` holds
/// the verified bytes; the caller renames it into place.
fn try_candidates(
    url: &str,
    mirrors: &[String],
    tmp: &Path,
    verify: impl Fn(&Path) -> Result<()>,
) -> Result<()> {
    let mut last_err = None;
    for cand in candidate_urls_with(url, mirrors) {
        if cand != url {
            crate::nawa_info_stderr!("trying alternate mirror {cand}");
        }
        let res = download(&cand, tmp).and_then(|_| verify(tmp));
        match res {
            Ok(()) => {
                last_err = None;
                break;
            }
            Err(e) => {
                crate::nawa_info_stderr!("{e}");
                crate::adapters::pathutil::remove_file_quietly(tmp);
                last_err = Some(e);
            }
        }
    }
    if let Some(e) = last_err {
        return Err(e);
    }
    Ok(())
}

/// Download `url` into `dest` unless a copy is already cached.
/// With `expect_sha256`, a cached copy is reused only after re-verifying it,
/// so a corrupted or truncated cache entry is transparently re-downloaded.
/// The transfer lands in a `.part` sibling first and is renamed atomically.
pub(crate) fn download_cached(url: &str, dest: &Path, expect_sha256: Option<&str>) -> Result<()> {
    download_cached_with_mirrors(url, &[], dest, expect_sha256)
}

/// Like [`download_cached`], but after `url` (and the built-in GNU mirrors)
/// fails it also tries `mirrors` — the recipe's `package.mirrors`. Every
/// candidate is checked against `expect_sha256`, so a mirror serving the
/// wrong bytes is rejected and the next one is tried.
pub(crate) fn download_cached_with_mirrors(
    url: &str,
    mirrors: &[String],
    dest: &Path,
    expect_sha256: Option<&str>,
) -> Result<()> {
    if dest.exists() {
        match expect_sha256 {
            Some(expected) => {
                if verify_sha256(dest, expected).is_ok() {
                    return Ok(()); // cache hit
                }
                crate::nawa_info_stderr!(
                    "cached {} failed sha256 — re-downloading",
                    dest.display()
                );
            }
            None => return Ok(()), // unpinned cache hit (index: signature checked separately)
        }
    }
    // offline with a cold cache: one clean error here beats one per
    // mirror candidate (the download/download_opt guards would fire for
    // each candidate and the last error would name a fallback mirror)
    validate_offline(url, offline())?;
    let tmp = unique_part_path(dest);
    try_candidates(url, mirrors, &tmp, |tmp| match expect_sha256 {
        Some(e) => verify_sha256(tmp, e),
        None => Ok(()),
    })?;
    std::fs::rename(&tmp, dest)
        .with_context(|| format!("activate cached download {}", dest.display()))?;
    Ok(())
}

// ---- source tarballs (native extraction, replaces the external `tar`) --------

#[cfg(test)]
mod user_cache_tests {
    use super::*;
    use crate::testutil::tmpdir;

    /// A system cache path that cannot be created at any euid: a regular
    /// file blocks the path (chmod-based unwritable dirs are still writable
    /// for the root CI matrix).
    fn blocked_system(base: &Path) -> PathBuf {
        let blocker = base.join("var-cache-blocker");
        std::fs::write(&blocker, b"not a directory").unwrap();
        blocker.join("remote/key")
    }

    #[test]
    fn writable_system_cache_is_preferred() {
        let base = tmpdir("usercache-system");
        let system = base.join("system/remote/key");
        let user = base.join("user/remote/key");
        let got = resolve_remote_cache_dir_inner(
            &system,
            Some(&user),
            RemoteCacheAccess::UserFallback,
            false,
        )
        .unwrap();
        assert_eq!(got, system);
        assert!(system.is_dir());
        assert!(!user.exists(), "user cache must not be created needlessly");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn unwritable_system_cache_falls_back_to_user_cache_for_reads() {
        let base = tmpdir("usercache-fallback");
        let system = blocked_system(&base);
        let user = base.join("user/remote/key");
        let got = resolve_remote_cache_dir_inner(
            &system,
            Some(&user),
            RemoteCacheAccess::UserFallback,
            false,
        )
        .unwrap();
        assert_eq!(got, user);
        assert!(user.is_dir());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn privileged_access_never_uses_the_user_cache() {
        let base = tmpdir("usercache-privileged");
        let system = blocked_system(&base);
        let user = base.join("user/remote/key");
        let err = resolve_remote_cache_dir_inner(
            &system,
            Some(&user),
            RemoteCacheAccess::SystemOnly,
            false,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("create cache"), "{err:#}");
        assert!(!user.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn root_never_reads_the_user_cache_even_for_reads() {
        let base = tmpdir("usercache-root");
        let system = blocked_system(&base);
        let user = base.join("user/remote/key");
        let err = resolve_remote_cache_dir_inner(
            &system,
            Some(&user),
            RemoteCacheAccess::UserFallback,
            true,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("create cache"), "{err:#}");
        assert!(!user.exists(), "root must not create or read user cache");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn missing_user_cache_location_reports_both_problems() {
        let base = tmpdir("usercache-nohome");
        let system = blocked_system(&base);
        let err =
            resolve_remote_cache_dir_inner(&system, None, RemoteCacheAccess::UserFallback, false)
                .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("create cache"), "{msg}");
        assert!(msg.contains("XDG_CACHE_HOME"), "{msg}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn user_cache_base_follows_xdg_then_home() {
        use std::ffi::OsStr;
        assert_eq!(
            user_cache_base(Some(OsStr::new("/xdg")), Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/xdg"))
        );
        // relative XDG_CACHE_HOME is ignored per the XDG spec
        assert_eq!(
            user_cache_base(Some(OsStr::new("relative")), Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/home/u/.cache"))
        );
        assert_eq!(
            user_cache_base(Some(OsStr::new("")), Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/home/u/.cache"))
        );
        assert_eq!(user_cache_base(None, None), None);
        assert_eq!(user_cache_base(None, Some(OsStr::new("relative"))), None);
    }

    #[test]
    fn system_and_user_caches_share_the_url_key() {
        let url = "https://mirror.example.com/stable-v5";
        let system = remote_cache_dir(Path::new("/"), url);
        assert_eq!(
            system,
            PathBuf::from("/var/cache/nawa/remote").join(remote_cache_key(url))
        );
        assert_ne!(
            remote_cache_key(url),
            remote_cache_key("https://x.example/y")
        );
    }
}
