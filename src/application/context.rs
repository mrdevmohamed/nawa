//! Per-command context: the resolved configuration plus the small helpers
//! every command handler needs (recipe cache, install mode, repository).

use anyhow::{bail, Result};
use std::path::{Path, PathBuf};

use crate::adapters::config::{Config, InstallMode};
use crate::application::features::repository::recipes::{resolve_read_recipes, ReadRecipes};

pub(crate) struct Ctx {
    pub(crate) root: PathBuf,
    pub(crate) recipes: PathBuf,
    pub(crate) builddir: PathBuf,
    pub(crate) profiles: PathBuf,
    pub(crate) jobs: Option<u32>,
    pub(crate) repo: Option<String>,
    pub(crate) install_mode: InstallMode,
    /// the resolved configuration, kept for `config show` (sources + file)
    pub(crate) cfg: Config,
    /// Per-command cache for `recipe::load_all` — cached after the first
    /// successful load so repeated lookups in the same `nawa` process
    /// (install/upgrade/build each walk the recipes tree multiple times)
    /// do not re-parse every `recipe.toml`. Keyed by the tree that was
    /// loaded: the configured tree and a read-only cached tree are
    /// different answers and must never be confused within a command.
    pub(crate) recipe_cache: std::cell::RefCell<
        Option<(PathBuf, std::collections::BTreeMap<String, crate::recipe::Recipe>)>,
    >,
    /// Per-command cache of read-only recipe resolution, keyed by the
    /// options that produced it, so one command fetches at most once.
    read_recipes_cache: std::cell::RefCell<Option<(String, PathBuf)>>,
}

/// Options for read-only recipe resolution (see
/// `features::repository::recipes`): which repository to fetch the
/// bundle from when the configured tree is absent, and under what
/// trust/offline rules. Defaults are the plain read (`search`, `info`):
/// configured repository, signed index required, fetching allowed.
#[derive(Default)]
pub(crate) struct ReadOpts<'a> {
    pub allow_unsigned: bool,
    /// `--repo` override for this run (beats the configured repository)
    pub repo: Option<&'a str>,
    pub offline: bool,
    /// false = only an already-cached tree, never fetch (completion,
    /// revdep suggestions)
    pub allow_fetch: bool,
}

impl Ctx {
    pub(crate) fn from_config(cfg: &Config) -> Self {
        Ctx {
            root: cfg.root.clone(),
            recipes: cfg.recipes.clone(),
            builddir: cfg.builddir.clone(),
            profiles: cfg.profiles.clone(),
            jobs: cfg.jobs,
            repo: cfg.repo.clone(),
            install_mode: cfg.install_mode,
            cfg: cfg.clone(),
            recipe_cache: std::cell::RefCell::new(None),
            read_recipes_cache: std::cell::RefCell::new(None),
        }
    }

    /// Cached [`recipe::load_all`] for the configured recipes root.
    /// This is the privileged/source view: applies and builds read the
    /// configured tree only and never the per-user recipes cache.
    pub(crate) fn load_all(
        &self,
    ) -> Result<std::collections::BTreeMap<String, crate::recipe::Recipe>> {
        self.load_all_from(&self.recipes.clone())
    }

    /// Cached [`recipe::load_all`] for the tree a read-only command
    /// should read: the configured tree when populated, else the
    /// verified bundle cache (see `recipes_for_read`).
    pub(crate) fn load_all_read(
        &self,
        opts: &ReadOpts<'_>,
    ) -> Result<std::collections::BTreeMap<String, crate::recipe::Recipe>> {
        let tree = self.recipes_for_read(opts)?;
        self.load_all_from(&tree)
    }

    fn load_all_from(
        &self,
        tree: &Path,
    ) -> Result<std::collections::BTreeMap<String, crate::recipe::Recipe>> {
        let cached = self.recipe_cache.borrow();
        if let Some((root, map)) = cached.as_ref() {
            if root == tree {
                return Ok(map.clone());
            }
        }
        drop(cached);
        let loaded = crate::recipe::load_all(tree)?;
        *self.recipe_cache.borrow_mut() = Some((tree.to_path_buf(), loaded.clone()));
        Ok(loaded)
    }

    /// The recipe tree a read-only command should read. The configured
    /// tree wins whenever it has recipes; on a fresh system (missing,
    /// empty or unreadable — it is populated only by privileged
    /// `nawa sync`) the signed recipes bundle is fetched into the
    /// system or per-user cache and read from there. Fetching happens
    /// only for an explicitly configured repository (flag, env or
    /// config file) or the system-managed tree, so a developer's
    /// missing local `recipes/` directory never triggers a surprise
    /// download of the built-in default repository's tree.
    pub(crate) fn recipes_for_read(&self, opts: &ReadOpts<'_>) -> Result<PathBuf> {
        let key = format!(
            "{:?}|{}|{}|{}",
            opts.repo,
            opts.allow_unsigned,
            opts.offline,
            opts.allow_fetch
        );
        if let Some((k, tree)) = self.read_recipes_cache.borrow().as_ref() {
            if *k == key {
                return Ok(tree.clone());
            }
        }
        let repo = opts.repo.or(self.repo.as_deref());
        let system_managed_tree = self.cfg.system_file.as_ref().is_some_and(|sys| {
            self.cfg.source_of("recipes") == sys.display().to_string()
        });
        let fetch_allowed =
            opts.repo.is_some() || self.cfg.source_of("repo") != "default" || system_managed_tree;
        let tree = resolve_read_recipes(&ReadRecipes {
            root: &self.root,
            system_tree: &self.recipes,
            repo,
            fetch_allowed,
            allow_unsigned: opts.allow_unsigned,
            offline: opts.offline,
            allow_fetch: opts.allow_fetch,
        })?;
        *self.read_recipes_cache.borrow_mut() = Some((key, tree.clone()));
        Ok(tree)
    }

    /// Whether the configured tree has any recipes at all.
    pub(crate) fn system_recipes_present(&self) -> bool {
        crate::application::features::repository::sync::count_recipes(&self.recipes) > 0
    }

    /// Honest failure for a privileged/source path that needs recipes
    /// when the configured tree is absent. Applies and builds never
    /// trust the per-user recipes cache, and they do not auto-sync:
    /// installing the system tree is `nawa sync`'s explicit,
    /// privileged job.
    pub(crate) fn require_system_recipes(&self, what: &str) -> Result<()> {
        if self.system_recipes_present() {
            return Ok(());
        }
        bail!(
            "no recipes under {} — {what} needs the system recipe tree, and \
             privileged applies and source builds never use the per-user \
             recipes cache (run `nawa sync` privileged to install the tree, \
             or point --recipes at a recipe tree)",
            self.recipes.display()
        )
    }
}

impl<'a> ReadOpts<'a> {
    /// The plain read (`search`, `info`, `outdated`, …): fetching the
    /// bundle into the cache is allowed.
    pub(crate) fn fetch() -> Self {
        ReadOpts {
            allow_fetch: true,
            ..Default::default()
        }
    }

    /// Only an already-cached tree, never a fetch (shell completion,
    /// revdep suggestions).
    pub(crate) fn cached_only() -> Self {
        ReadOpts::default()
    }

    /// A dry-run plan read, honouring the plan flags (`--repo`,
    /// `--allow-unsigned`, `--offline`).
    pub(crate) fn plan(allow_unsigned: bool, repo: Option<&'a str>, offline: bool) -> Self {
        ReadOpts {
            allow_unsigned,
            repo,
            offline,
            allow_fetch: true,
        }
    }
}

/// `--build` / `--from-repo` / `--from` collapse to one install mode.
/// Shared by `install` and `update` so flag precedence cannot drift.
pub(crate) fn resolve_mode(
    build: bool,
    from_repo: bool,
    from: Option<&str>,
) -> Result<Option<InstallMode>> {
    if build {
        Ok(Some(InstallMode::Build))
    } else if from_repo {
        Ok(Some(InstallMode::Repo))
    } else if let Some(m) = from {
        Ok(Some(InstallMode::parse(m)?))
    } else {
        Ok(None)
    }
}

/// The configured repository (flag beats config), parsed.
/// Shared by `upgrade` and `sync` so the "no repository" bail text
/// cannot drift.
pub(crate) fn resolve_repo(ctx: &Ctx, repo: Option<String>) -> Result<crate::fetch::RepoRef> {
    let repo = match repo.or_else(|| ctx.repo.clone()) {
        Some(r) => r,
        None => bail!(
            "no repository configured (it is switched off with `repo = \"\"`): \
             pass --repo <dir-or-url>, set `repo` in nawa.toml or \
             /etc/nawa/nawa.toml, or export NAWA_REPO"
        ),
    };
    crate::fetch::RepoRef::parse(&repo)
}
