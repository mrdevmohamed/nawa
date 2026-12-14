//! `build` command handlers.

use crate::adapters::db;
use crate::adapters::lock;
use crate::application::context::Ctx;
use crate::application::features::package::plan;
use crate::application::recovery;
use crate::build;
use crate::build::buildenv;
use crate::build::profile;
use crate::cli::default_jobs;
use crate::cli::PlanFlags;
use crate::install;
use crate::presentation::color::Palette;
use crate::presentation::color::Stream;
use crate::recipe;
use crate::transaction;
use anyhow::{bail, Context, Result};
use std::path::PathBuf;

#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_build(
    ctx: &Ctx,
    name: &str,
    check: build::CheckMode,
    isolation: Option<&str>,
    rebuild_check: bool,
    allow_network: bool,
    allow_degraded: bool,
    timeout: Option<u64>,
    use_cache: bool,
    offline: bool,
    install_after: bool,
    install_force: bool,
    allow_unsigned: bool,
) -> Result<()> {
    // Source builds execute recipe scripts: system tree only, never
    // the per-user recipes cache, and an honest error when absent.
    ctx.require_system_recipes("building from source")?;
    let rec = recipe::load_by_name(&ctx.recipes, name)?;
    let opts = prepare_build(
        ctx,
        &rec,
        check,
        isolation,
        allow_network,
        allow_degraded,
        timeout,
        use_cache,
        offline,
        allow_unsigned,
    )?;
    if rebuild_check {
        build::rebuild_check(&rec, &opts)?;
    }
    let archive = if install_after {
        // --rebuild-check already produced the archive; otherwise ALWAYS
        // build — an archive left in out/ by an earlier run carries the same
        // name-version-rel even when the recipe or patches changed since.
        let expected = opts.outdir.join(format!("{}.nawa.tar.zst", rec.id()));
        if rebuild_check && expected.exists() {
            expected
        } else {
            build::build(&rec, &opts)?.archive
        }
    } else {
        build::build(&rec, &opts)?;
        return Ok(());
    };

    // ---- --install --------------------------------------------------------
    let pal = Palette::auto(Stream::Stdout);
    crate::nawa_info!(
        "installing {} into {}",
        pal.ver(&archive.display().to_string()),
        ctx.root.display()
    );
    // the library functions never lock; this command-level lock covers just
    // the install step (upgrade calls install_archive the same way)
    let _lock = lock::acquire(&ctx.root, lock::Mode::Exclusive)?;
    // this command locks per install step, so `main` has not run recovery; do
    // it before `begin_operation` writes the live transaction's TxWAL
    recovery::recover_and_report(&ctx.root);
    let mut op = transaction::begin_operation(
        &ctx.root,
        transaction::OperationCommand::BuildInstall,
        &[name.to_string()],
        &[],
    )?;
    let db = db::Db::new(&ctx.root);
    let before = db.entry(name)?;
    let target = install::inspect_archive_state(
        &archive,
        crate::adapters::db::InstallReason::Explicit,
        before.as_ref(),
    )?;
    let actual_name = crate::adapters::archive::load_pkginfo_map(&archive)
        .ok()
        .and_then(|info| info.get("pkgname").cloned())
        .unwrap_or_default();
    if actual_name != name {
        bail!(
            "built archive package name {actual_name:?} does not match requested recipe {name:?}"
        );
    }
    let action = match &before {
        None => transaction::history::StepAction::Install,
        Some(old)
            if old.version != target.version.clone().unwrap_or_default()
                || Some(old.rel) != target.rel =>
        {
            transaction::history::StepAction::Upgrade
        }
        Some(_) => transaction::history::StepAction::Reinstall,
    };
    let digest = target.artifact_sha256.clone();
    let mut recorder = op.recorder();
    let step_no =
        recorder.step_intent_state(name, action, before.as_ref(), Some(&target), &digest)?;
    let file_journal = install::FileJournalId::for_step(recorder.tx(), step_no);
    // This machine just built these bytes from the recipe: they are
    // trusted as a local build, not by signature. Recording them as
    // unsigned-bootstrap (the old standalone-policy outcome) both
    // misstates the provenance and, with bootstrap acceptance gone,
    // would refuse every build --install on an unseeded root.
    let result = install::install_archive_verified(
        &archive,
        &ctx.root,
        install::InstallOpts {
            force: install_force,
            allow_unsigned: false,
            key: None,
            reason: crate::adapters::db::InstallReason::Explicit,
            pinned_sha: None,
            file_journal,
        },
        &digest,
        install::InstallAuth::LocalBuild,
    );
    install::record_install_outcome(
        &mut recorder,
        &ctx.root,
        step_no,
        name,
        action,
        before.as_ref(),
        &target,
        "local-build",
        &result,
    )?;
    op.finish(result.as_ref().err())?;
    result?;
    // the payload's own success line is verbose-only, so this is the
    // default-mode confirmation for `build --install`
    crate::nawa_success!("installed {} into {}", name, ctx.root.display());
    Ok(())
}

/// Everything `build` derives from the profile and flags: jobs, flags env,
/// isolation level, timeout — shared by `build`, `install <name>` and `update`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_build(
    ctx: &Ctx,
    rec: &recipe::Recipe,
    check: build::CheckMode,
    isolation: Option<&str>,
    allow_network: bool,
    allow_degraded: bool,
    timeout: Option<u64>,
    use_cache: bool,
    offline_flag: bool,
    allow_unsigned: bool,
) -> Result<build::BuildOpts> {
    let arch = rec.arch();
    let profile = profile::Profile::load(&ctx.profiles, &arch)?;
    let env = profile.as_ref().map(|p| p.env()).unwrap_or_default();
    // precedence: --jobs > profile `jobs` > number of CPUs
    let jobs = ctx
        .jobs
        .or_else(|| profile.as_ref().and_then(|p| p.jobs))
        .unwrap_or_else(default_jobs);
    if !env.is_empty() {
        let flags: Vec<String> = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
        crate::nawa_verbose!("profile {arch}: {}", flags.join(" "));
    }

    // isolation precedence: --isolation > profile [build] isolation > env
    // (`env` is the default: build sections do not inherit nawa's
    // environment or see signing-key variables unless `none` is chosen
    // explicitly; Faseela CI passes --isolation sandbox itself)
    let build_profile = std::fs::read_to_string(ctx.profiles.join(format!("{arch}.toml")))
        .ok()
        .and_then(|raw| profile::Profile::parse_build(&raw).ok())
        .unwrap_or_default();
    let isolation = match isolation {
        Some(s) => buildenv::Isolation::parse(s)?,
        None => match build_profile.isolation.as_deref() {
            Some(s) if !s.trim().is_empty() => buildenv::Isolation::parse(s)?,
            _ => buildenv::Isolation::Env,
        },
    };
    let timeout_secs = timeout.or(build_profile.timeout).unwrap_or(0);

    // slimming: NAWA_SLIM (explicit) > profile [build] slim > on
    let slim = match std::env::var("NAWA_SLIM").ok().as_deref().map(str::trim) {
        Some("0" | "off" | "no" | "false") => false,
        Some("1" | "on" | "yes" | "true") => true,
        _ => build_profile.slim.unwrap_or(true),
    };

    let profile_flags = env
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(" ");

    // NAWA_OFFLINE is the environment equivalent of --offline (§15): the
    // dedicated flag wins when given; unknown values fail loudly instead
    // of silently degrading to online.
    let offline = offline_flag || offline_from_env()?;

    Ok(build::BuildOpts {
        jobs,
        builddir: ctx.builddir.clone(),
        outdir: ctx.builddir.join("out"),
        env,
        check,
        isolation,
        timeout_secs,
        allow_network,
        allow_degraded,
        root: ctx.root.clone(),
        recipes_root: ctx.recipes.clone(),
        allow_unsigned,
        profile_flags,
        use_cache,
        offline,
        slim,
    })
}

/// `NAWA_OFFLINE` → offline switch (`§15`); the parser lives in
/// `fetch::offline_from_env` so read-only recipe resolution shares it.
pub(crate) fn offline_from_env() -> Result<bool> {
    crate::fetch::offline_from_env()
}

/// Build one planned package from its recipe and return the archive.
pub(crate) fn build_one(
    ctx: &Ctx,
    it: &plan::Item,
    flags: &PlanFlags,
    n: usize,
    total: usize,
) -> Result<PathBuf> {
    let id = it.rec.id();
    crate::nawa_info!("[{n}/{total}] building {id}");
    let opts = prepare_build(
        ctx,
        &it.rec,
        build::CheckMode::Off,
        flags.isolation.as_deref(),
        false,
        flags.allow_degraded,
        None,
        flags.use_cache,
        flags.offline,
        flags.allow_unsigned,
    )?;
    Ok(build::build(&it.rec, &opts)
        .with_context(|| format!("[{n}/{total}] build of {id} failed"))?
        .archive)
}

#[cfg(test)]
mod tests {
    use super::offline_from_env;

    #[test]
    fn nawa_offline_env_values() {
        // process-global env var: no other test touches NAWA_OFFLINE, so a
        // set check pair is safe
        std::env::set_var("NAWA_OFFLINE", "1");
        assert!(offline_from_env().unwrap());
        std::env::set_var("NAWA_OFFLINE", "no");
        assert!(!offline_from_env().unwrap());
        std::env::set_var("NAWA_OFFLINE", "  ");
        assert!(!offline_from_env().unwrap(), "blank means off");
        std::env::set_var("NAWA_OFFLINE", "perhaps");
        let e = offline_from_env().unwrap_err().to_string();
        assert!(e.contains("NAWA_OFFLINE"), "{e}");
        std::env::remove_var("NAWA_OFFLINE");
        assert!(!offline_from_env().unwrap(), "unset means off");
    }
}
