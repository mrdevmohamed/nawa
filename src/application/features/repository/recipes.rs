//! Read-only recipe-tree resolution: the per-user recipes cache.
//!
//! The configured recipe tree (`recipes = "/usr/share/nawa/recipes"` in
//! the shipped system config) is populated only by privileged
//! `nawa sync`, and no package or ISO ships it — so on a fresh system
//! every read that needs recipes (`search`, `info`, dry-run plans, …)
//! used to fail with "recipe not found" for packages the repository
//! plainly has, even though the signed index publishes the whole tree
//! as the `[recipes]` bundle `sync` consumes.
//!
//! This module mirrors the repository-metadata user-cache fallback:
//! when the configured tree is missing, empty or unreadable, a
//! read-only command opens the configured repository through the same
//! authenticated path as `sync` (trusted key, index signature,
//! freshness/rollback marker), downloads the recipes bundle, verifies
//! it against the sha256 the signed index promised, and extracts it
//! into a cache keyed by repository and bundle revision —
//! `<root>/var/cache/nawa/recipes/<key>/<rev>-<sha16>` when that system
//! cache is writable, else `$XDG_CACHE_HOME/nawa/recipes/<key>/…` for
//! an unprivileged caller. A new bundle revision replaces the old
//! extracted tree. The configured tree itself is never written here;
//! that stays `nawa sync`'s privileged job, unchanged.
//!
//! Trust rules: the cache tree is for *reads only*. Privileged applies
//! and source builds never resolve recipes through here (they use the
//! configured tree and fail honestly when it is absent), and a root
//! process never reads the per-user cache — root uses the system cache
//! or nothing, so a privileged run cannot consume a tree planted by a
//! less-privileged user. Offline, an already-cached tree (verified
//! when it was fetched) is served as-is; offline with no cache is an
//! honest error naming the way out, never a bare "recipe not found"
//! for a package the repository has.

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

use super::sync;
use crate::fetch::{self, RemoteCacheAccess, RepoRef};
use crate::upgrade;

/// What a read-only command asks recipe resolution for.
pub(crate) struct ReadRecipes<'a> {
    /// target root filesystem (system cache + trust store live under it)
    pub root: &'a Path,
    /// the configured recipe tree; used as-is whenever it has recipes
    pub system_tree: &'a Path,
    /// the effective repository (flag beats config), if one is configured
    pub repo: Option<&'a str>,
    /// Fetching the bundle is allowed only when the repository was
    /// explicitly configured (flag/env/config file) or the tree is the
    /// system-managed one. With only the built-in default repository
    /// and a developer's missing local `recipes/` directory, resolution
    /// must not surprise anyone with a network fetch of the Faseela
    /// tree — the configured (empty) tree is returned unchanged.
    pub fetch_allowed: bool,
    /// accept an unsigned index (only where the command has the flag)
    pub allow_unsigned: bool,
    /// the command's `--offline` flag; `NAWA_OFFLINE` is honoured too
    pub offline: bool,
    /// false = serve only an already-cached tree, never fetch (shell
    /// completion and revdep suggestions must stay instant and local)
    pub allow_fetch: bool,
}

/// Resolve the recipe tree a read-only command should read.
pub(crate) fn resolve_read_recipes(opts: &ReadRecipes<'_>) -> Result<PathBuf> {
    let repo_id = opts.repo.map(repo_identity);
    let user_base = repo_id
        .as_deref()
        .and_then(fetch::user_recipes_cache_dir);
    resolve_inner(opts, crate::adapters::sys::is_root(), user_base.as_deref())
}

/// The stable identity a repository's caches are keyed by: the URL for a
/// remote repository, the absolute path for a local one. Lexical, not
/// canonicalized, so the identity — and therefore the cache location —
/// is the same whether or not the directory currently exists (offline
/// reads must find the tree an online read cached).
fn repo_identity(repo: &str) -> String {
    match RepoRef::parse(repo) {
        Ok(RepoRef::Remote(url)) => url,
        Ok(RepoRef::Local(dir)) => std::path::absolute(&dir)
            .unwrap_or(dir)
            .display()
            .to_string(),
        Err(_) => repo.trim().to_string(),
    }
}

fn resolve_inner(
    opts: &ReadRecipes<'_>,
    is_root: bool,
    user_base: Option<&Path>,
) -> Result<PathBuf> {
    // A populated configured tree is authoritative, stale or not:
    // updating it is `nawa sync`'s job, reads never second-guess it.
    if sync::count_recipes(opts.system_tree) > 0 {
        return Ok(opts.system_tree.to_path_buf());
    }
    let Some(repo) = opts.repo else {
        if opts.allow_fetch {
            bail!(
                "no recipes under {} and no repository is configured to fetch them from \
                 (run `nawa sync` privileged, point --recipes at a recipe tree, or set \
                 `repo` in nawa.toml / NAWA_REPO)",
                opts.system_tree.display()
            );
        }
        return Ok(opts.system_tree.to_path_buf());
    };
    let repo_ref = RepoRef::parse(repo)?;
    let repo_id = repo_identity(repo);
    let system_base = fetch::system_recipes_cache_dir(opts.root, &repo_id);
    let cached = cached_tree(&system_base, user_base, is_root);

    // Cached-only callers and the built-in-default-repository guard
    // never fetch; they take a previously verified tree or the
    // configured (empty) one, exactly as before this fallback existed.
    if !opts.allow_fetch || !opts.fetch_allowed {
        return Ok(cached.unwrap_or_else(|| opts.system_tree.to_path_buf()));
    }

    let offline = opts.offline || fetch::offline() || fetch::offline_from_env()?;
    if offline {
        // An already-verified cached tree is served without consulting
        // the repository at all. Without one, a local repository can
        // still be read below (it needs no network); a remote one
        // cannot, and says so honestly.
        if let Some(tree) = cached {
            return Ok(tree);
        }
        if matches!(repo_ref, RepoRef::Remote(_)) {
            bail!(
                "no recipes under {} and no cached recipe tree for repository {repo} — \
                 offline mode forbids fetching it (go online once, or run `nawa sync` \
                 privileged to install the tree under {})",
                opts.system_tree.display(),
                opts.system_tree.display()
            );
        }
    }

    // Where the extracted bundle may live, mirroring the metadata
    // cache: the system cache wins when writable; an unprivileged
    // caller falls back to the per-user cache; root never touches the
    // per-user cache.
    let (base, access) = match fetch::ensure_writable_dir(&system_base) {
        Ok(()) => (system_base.clone(), RemoteCacheAccess::SystemOnly),
        Err(e) if !is_root => {
            let Some(user) = user_base else {
                return Err(anyhow::Error::new(e).context(format!(
                    "no recipes under {} and the system recipes cache {} is not writable \
                     (and no per-user cache is available: set XDG_CACHE_HOME or HOME; \
                     or run `nawa sync` privileged)",
                    opts.system_tree.display(),
                    system_base.display()
                )));
            };
            fetch::ensure_writable_dir(user).map_err(|user_err| {
                anyhow::anyhow!(
                    "no recipes under {}: system recipes cache {} is unusable ({e}) and \
                     per-user recipes cache {} is also unusable ({user_err}); \
                     run `nawa sync` privileged",
                    opts.system_tree.display(),
                    system_base.display(),
                    user.display()
                )
            })?;
            crate::nawa_note_stderr!(
                "recipes tree {} is missing or empty; using per-user recipes cache {}",
                opts.system_tree.display(),
                user.display()
            );
            (user.to_path_buf(), RemoteCacheAccess::UserFallback)
        }
        Err(e) => {
            // Root with an unwritable system cache: a previously cached
            // system tree is still readable; anything else is honest.
            if let Some(tree) = cached.filter(|t| t.starts_with(&system_base)) {
                return Ok(tree);
            }
            return Err(anyhow::Error::new(e).context(format!(
                "no recipes under {} and the system recipes cache {} is not writable \
                 (run `nawa sync` privileged to install the recipe tree)",
                opts.system_tree.display(),
                system_base.display()
            )));
        }
    };

    // The same authenticated open `sync` performs: trusted key, index
    // signature, freshness/rollback. A failure here (offline with no
    // cached index, untrusted signature, …) is reported as what it is,
    // with the way out — never as "recipe not found".
    let open = upgrade::open_repo(opts.root, &repo_ref, opts.allow_unsigned, false, access)
        .with_context(|| {
            format!(
                "no recipes under {} and the recipe tree could not be fetched from \
                 repository {repo} (check the network and the trusted keys, or run \
                 `nawa sync` privileged to install it under {})",
                opts.system_tree.display(),
                opts.system_tree.display()
            )
        })?;
    let rec = sync::recipes_entry(&open).with_context(|| {
        format!(
            "no recipes under {} and repository {repo} publishes no usable recipe tree \
             (point --recipes at a recipe tree, or configure a repository that \
             publishes one)",
            opts.system_tree.display()
        )
    })?;
    let sha16 = rec
        .sha256
        .get(..16)
        .context("recipes bundle sha256 in the index is malformed")?;
    let dest = base.join(format!("{}-{sha16}", rec.rev));

    // Serialize publishers of this cache; readers only ever see a tree
    // appear by atomic rename, keyed by the bundle revision+digest.
    let _lock = fetch::lock_digest_entry(&base.join(".lock"))?;
    if sync::count_recipes(&dest) > 0 {
        prune_old_trees(&base, &dest);
        return Ok(dest);
    }
    let tarball = sync::fetch_recipe_tarball(opts.root, &open, &rec, access)?;
    // Remote downloads were verified while downloading; a local bundle
    // file was not. Verify unconditionally before extracting anything.
    fetch::verify_sha256(&tarball, &rec.sha256).with_context(|| {
        format!(
            "recipes bundle {} from repository {repo} does not match the sha256 \
             in the signed index — refusing to use it",
            rec.file
        )
    })?;
    publish_tree(&tarball, &base, &dest)?;
    prune_old_trees(&base, &dest);
    Ok(dest)
}

/// Extract a verified bundle beside its destination and rename it into
/// place, so no reader sees a half-extracted tree. An archive without
/// a single recipe is refused and publishes nothing.
fn publish_tree(tarball: &Path, base: &Path, dest: &Path) -> Result<()> {
    let staging = base.join(format!(
        ".staging-{}-{}",
        std::process::id(),
        crate::adapters::unique::next()
    ));
    crate::adapters::pathutil::remove_dir_quietly(&staging);
    let staged = (|| -> Result<()> {
        if sync::count_recipes(dest) > 0 {
            return Ok(()); // published meanwhile; keep the winner
        }
        fetch::extract_source_archive(tarball, &staging)?;
        if sync::count_recipes(&staging) == 0 {
            bail!("the downloaded recipes archive contains no recipe.toml");
        }
        // A corrupt/empty directory at the destination (interrupted
        // earlier publish) must not block the rename.
        if dest.exists() && sync::count_recipes(dest) == 0 {
            crate::adapters::pathutil::remove_dir_quietly(dest);
        }
        std::fs::rename(&staging, dest)
            .with_context(|| format!("publish cached recipes {}", dest.display()))
    })();
    if staged.is_err() {
        crate::adapters::pathutil::remove_dir_quietly(&staging);
    }
    staged
}

/// Drop extracted trees of older bundle revisions (and orphaned staging
/// directories) from one cache base, keeping `keep`. Best effort: a
/// tree another process is still reading may disappear under it, which
/// surfaces as an empty read on that one command, never as corrupt
/// data — the same replacement semantics as the metadata index cache.
fn prune_old_trees(base: &Path, keep: &Path) {
    for entry in crate::adapters::fswalk::read_dir_ok(base) {
        let path = entry.path();
        if path == keep || !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with(".staging-") || !name.starts_with('.') {
            crate::adapters::pathutil::remove_dir_quietly(&path);
        }
    }
}

/// The newest already-extracted tree in the system or (unprivileged
/// only) per-user cache for this repository, if any. Trees here were
/// verified against the signed index when they were fetched.
fn cached_tree(system_base: &Path, user_base: Option<&Path>, is_root: bool) -> Option<PathBuf> {
    let mut bases = vec![system_base];
    if !is_root {
        if let Some(user) = user_base {
            bases.push(user);
        }
    }
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for base in bases {
        for entry in crate::adapters::fswalk::read_dir_ok(base) {
            let path = entry.path();
            if !path.is_dir()
                || entry.file_name().to_string_lossy().starts_with('.')
                || sync::count_recipes(&path) == 0
            {
                continue;
            }
            let modified = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            if best.as_ref().is_none_or(|(t, _)| modified > *t) {
                best = Some((modified, path));
            }
        }
    }
    best.map(|(_, path)| path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo;
    use crate::testutil::tmpdir;

    struct Env {
        base: PathBuf,
        repo: PathBuf,
        root: PathBuf,
        system_tree: PathBuf,
        user_base: PathBuf,
    }

    fn env(tag: &str) -> Env {
        let base = tmpdir(&format!("recipes-cache-{tag}"));
        let e = Env {
            repo: base.join("repo"),
            root: base.join("root"),
            system_tree: base.join("root/usr/share/nawa/recipes"),
            user_base: base.join("usercache/nawa/recipes/key"),
            base,
        };
        std::fs::create_dir_all(&e.repo).unwrap();
        std::fs::create_dir_all(&e.root).unwrap();
        e
    }

    /// A recipe tree with one recipe, packed into the local repository
    /// as its `[recipes]` bundle at `rev`.
    fn publish(e: &Env, rev: &str, version: &str) {
        let tree = e.base.join(format!("tree-{rev}"));
        let dir = tree.join("tools/make");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("recipe.toml"),
            format!(
                "[package]\nname = \"make\"\nversion = \"{version}\"\nrel = 1\n\
                 summary = \"build tool\"\n[build]\ninstall = \"true\"\n"
            ),
        )
        .unwrap();
        repo::create_index_with(&e.repo, &e.repo.join("index.toml"), Some((&tree, rev))).unwrap();
    }

    fn opts<'a>(e: &'a Env, repo: &'a str) -> ReadRecipes<'a> {
        ReadRecipes {
            root: &e.root,
            system_tree: &e.system_tree,
            repo: Some(repo),
            fetch_allowed: true,
            allow_unsigned: true,
            offline: false,
            allow_fetch: true,
        }
    }

    /// Block the system cache at any euid: a regular file where the
    /// cache directory tree would be created.
    fn block_system_cache(e: &Env) {
        std::fs::create_dir_all(e.root.join("var")).unwrap();
        std::fs::write(e.root.join("var/cache"), b"not a directory").unwrap();
    }

    #[test]
    fn populated_system_tree_wins_without_fetching() {
        let e = env("system-wins");
        let dir = e.system_tree.join("tools/make");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("recipe.toml"), "# local\n").unwrap();
        // a repository that does not even exist must not be consulted
        let got = resolve_inner(
            &opts(&e, "https://invalid.example/repo"),
            false,
            Some(&e.user_base),
        )
        .unwrap();
        assert_eq!(got, e.system_tree);
        assert!(!e.user_base.exists());
        let _ = std::fs::remove_dir_all(&e.base);
    }

    #[test]
    fn missing_system_tree_fetches_bundle_into_user_cache() {
        let e = env("user-cache");
        publish(&e, "aaa111", "4.4");
        block_system_cache(&e);
        let repo = e.repo.display().to_string();
        let got = resolve_inner(&opts(&e, &repo), false, Some(&e.user_base)).unwrap();
        assert!(
            got.starts_with(&e.user_base),
            "tree must land in the per-user cache: {}",
            got.display()
        );
        assert!(
            got.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("aaa111-"),
            "cache dir is keyed by bundle rev+sha: {}",
            got.display()
        );
        let rec = crate::recipe::load_by_name(&got, "make").unwrap();
        assert_eq!(rec.package.version, "4.4");
        // the configured tree was not written: that is sync's job
        assert!(!e.system_tree.exists());
        let _ = std::fs::remove_dir_all(&e.base);
    }

    #[test]
    fn writable_system_cache_is_preferred_over_user_cache() {
        let e = env("system-cache");
        publish(&e, "aaa111", "4.4");
        let repo = e.repo.display().to_string();
        let got = resolve_inner(&opts(&e, &repo), false, Some(&e.user_base)).unwrap();
        assert!(
            got.starts_with(e.root.join("var/cache/nawa/recipes")),
            "tree must land in the system cache: {}",
            got.display()
        );
        assert!(!e.user_base.exists(), "user cache must not be created");
        let _ = std::fs::remove_dir_all(&e.base);
    }

    #[test]
    fn root_never_reads_the_user_cache() {
        let e = env("root");
        publish(&e, "aaa111", "4.4");
        block_system_cache(&e);
        // plant a tree in the per-user cache; root must ignore it
        let planted = e.user_base.join("aaa111-0123456789abcdef/tools/make");
        std::fs::create_dir_all(&planted).unwrap();
        std::fs::write(planted.join("recipe.toml"), "# planted\n").unwrap();
        let repo = e.repo.display().to_string();
        let err = resolve_inner(&opts(&e, &repo), true, Some(&e.user_base)).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("nawa sync"), "{msg}");
        let _ = std::fs::remove_dir_all(&e.base);
    }

    #[test]
    fn tampered_bundle_is_rejected_and_publishes_nothing() {
        let e = env("tamper");
        publish(&e, "aaa111", "4.4");
        block_system_cache(&e);
        let bundle = e.repo.join("recipes-aaa111.recipes.tar.zst");
        let mut bytes = std::fs::read(&bundle).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        std::fs::write(&bundle, bytes).unwrap();
        let repo = e.repo.display().to_string();
        let err = resolve_inner(&opts(&e, &repo), false, Some(&e.user_base)).unwrap_err();
        assert!(format!("{err:#}").contains("sha256"), "{err:#}");
        assert_eq!(
            cached_tree(
                &fetch::system_recipes_cache_dir(&e.root, &repo_identity(&repo)),
                Some(&e.user_base),
                false
            ),
            None,
            "a tampered bundle must not publish a tree"
        );
        let _ = std::fs::remove_dir_all(&e.base);
    }

    #[test]
    fn new_bundle_revision_replaces_the_old_tree() {
        let e = env("rev-replace");
        publish(&e, "aaa111", "4.4");
        block_system_cache(&e);
        let repo = e.repo.display().to_string();
        let first = resolve_inner(&opts(&e, &repo), false, Some(&e.user_base)).unwrap();
        publish(&e, "bbb222", "4.5");
        let second = resolve_inner(&opts(&e, &repo), false, Some(&e.user_base)).unwrap();
        assert_ne!(first, second);
        assert!(!first.exists(), "old revision tree is pruned");
        let rec = crate::recipe::load_by_name(&second, "make").unwrap();
        assert_eq!(rec.package.version, "4.5");
        let _ = std::fs::remove_dir_all(&e.base);
    }

    #[test]
    fn offline_serves_cached_tree_and_errors_honestly_without_one() {
        let e = env("offline");
        publish(&e, "aaa111", "4.4");
        block_system_cache(&e);
        let repo = e.repo.display().to_string();
        let cached = resolve_inner(&opts(&e, &repo), false, Some(&e.user_base)).unwrap();

        // offline: the verified cache is served without consulting
        // the repository at all (here: it no longer even exists)
        std::fs::remove_dir_all(&e.repo).unwrap();
        let mut local_offline = opts(&e, &repo);
        local_offline.offline = true;
        let got = resolve_inner(&local_offline, false, Some(&e.user_base)).unwrap();
        assert_eq!(got, cached);

        // offline with no cache at all: honest error, not "not found"
        let e2 = env("offline-cold");
        block_system_cache(&e2);
        let mut cold = opts(&e2, "https://invalid.example/repo");
        cold.offline = true;
        let err = resolve_inner(&cold, false, Some(&e2.user_base)).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("offline"), "{msg}");
        assert!(msg.contains("nawa sync"), "{msg}");
        assert!(!msg.contains("recipe not found"), "{msg}");
        let _ = std::fs::remove_dir_all(&e.base);
        let _ = std::fs::remove_dir_all(&e2.base);
    }

    #[test]
    fn default_repository_guard_never_fetches() {
        let e = env("guard");
        publish(&e, "aaa111", "4.4");
        block_system_cache(&e);
        let repo = e.repo.display().to_string();
        let mut guarded = opts(&e, &repo);
        guarded.fetch_allowed = false;
        let got = resolve_inner(&guarded, false, Some(&e.user_base)).unwrap();
        assert_eq!(got, e.system_tree, "no fetch without explicit config");
        assert!(!e.user_base.exists());
        let _ = std::fs::remove_dir_all(&e.base);
    }

    #[test]
    fn cached_only_never_fetches() {
        let e = env("cached-only");
        publish(&e, "aaa111", "4.4");
        block_system_cache(&e);
        let repo = e.repo.display().to_string();
        let mut cached_only = opts(&e, &repo);
        cached_only.allow_fetch = false;
        let got = resolve_inner(&cached_only, false, Some(&e.user_base)).unwrap();
        assert_eq!(got, e.system_tree);
        assert!(!e.user_base.exists());
        // after a fetching resolve, cached-only finds the tree
        let fetched = resolve_inner(&opts(&e, &repo), false, Some(&e.user_base)).unwrap();
        let got = resolve_inner(&cached_only, false, Some(&e.user_base)).unwrap();
        assert_eq!(got, fetched);
        let _ = std::fs::remove_dir_all(&e.base);
    }

    #[test]
    fn repository_without_recipes_bundle_is_an_honest_error() {
        let e = env("no-bundle");
        repo::create_index(&e.repo, &e.repo.join("index.toml")).unwrap();
        block_system_cache(&e);
        let repo = e.repo.display().to_string();
        let err = resolve_inner(&opts(&e, &repo), false, Some(&e.user_base)).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("no usable recipe tree"), "{msg}");
        let _ = std::fs::remove_dir_all(&e.base);
    }
}
