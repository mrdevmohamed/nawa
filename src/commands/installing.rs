//! install / remove / update / autoremove / outdated handlers and the plan runner.

use crate::adapters::config::InstallMode;
use crate::adapters::db;
use crate::adapters::humanize::format_size;
use crate::adapters::lock;
use crate::adapters::pathutil::is_archive_arg;
use crate::application::context::{Ctx, ReadOpts};
use crate::application::features::package::apply_transaction::{
    apply_transaction, archive_name_of, Applied, ApplyRequest,
};
use crate::application::features::package::plan;
use crate::application::features::package::plan_execution;
use crate::application::features::package::revdep;
use crate::application::features::system::profile as sys_profile;
use crate::application::ports::user_interaction::{PlanView, UserInteraction};
use crate::application::recovery;
use crate::cli::PlanFlags;
use crate::commands::build_one;
use crate::commands::revdep_note;
use crate::domain::package::version;
use crate::groups;
use crate::install;
use crate::presentation::color::Palette;
use crate::presentation::color::Stream;
use crate::presentation::confirm;
use crate::presentation::humanize::format_date;
use crate::presentation::humanize::format_duration;
use crate::presentation::json;
use crate::suggest;
use crate::transaction;
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::path::Path;
use std::path::PathBuf;

pub(crate) fn cmd_install(
    ctx: &Ctx,
    targets: &[String],
    flags: &PlanFlags,
    no_deps: bool,
    key: Option<PathBuf>,
    mode: Option<InstallMode>,
    repo: Option<String>,
) -> Result<()> {
    cmd_install_with_why(
        ctx,
        targets,
        flags,
        no_deps,
        key,
        mode,
        repo,
        plan::Why::Explicit,
        None,
    )
}

#[allow(clippy::too_many_arguments)] // mirrors cmd_install and adds an explicit install reason
pub(crate) fn cmd_install_with_why(
    ctx: &Ctx,
    targets: &[String],
    flags: &PlanFlags,
    no_deps: bool,
    key: Option<PathBuf>,
    mode: Option<InstallMode>,
    repo: Option<String>,
    target_why: plan::Why,
    group_id: Option<&str>,
) -> Result<()> {
    let archives = targets.iter().filter(|t| is_archive_arg(t)).count();
    if archives == targets.len() {
        if flags.json {
            bail!("--json plans are for package names; archive installs have no plan document (install by name, or drop --json)");
        }
        if flags.dry_run {
            for t in targets {
                crate::nawa_info!("would install archive {t}");
            }
            crate::nawa_info!("dry run — nothing changed");
            return Ok(());
        }
        for t in targets {
            install_archive_file(
                ctx,
                Path::new(t),
                flags.force,
                flags.allow_unsigned,
                key.clone(),
            )?;
        }
        let changed: Vec<String> = targets
            .iter()
            .filter_map(|t| revdep::archive_name(Path::new(t)))
            .collect();
        // an archive install prints no per-package line (nothing goes
        // through install_one), so it gets its own summary here; the
        // revdep note rides on the summary instead of ending on a warning
        let note = revdep_note(ctx, &changed).unwrap_or_default();
        crate::nawa_success!(
            "done — {} installed{note}",
            crate::presentation::humanize::plural(changed.len(), "package")
        );
        return Ok(());
    }
    if archives > 0 {
        bail!("do not mix package names and archive files in one `nawa install`");
    }
    if key.is_some() {
        bail!("--key only applies to archive files (package names come from the repository or are built locally)");
    }

    // where packages come from: flag > install_mode (env / nawa.toml / default)
    let mode = mode.unwrap_or(ctx.install_mode);
    let repo_url = repo.or_else(|| ctx.repo.clone());
    // A dry-run plan is a read: on a fresh system it may fetch the
    // signed recipes bundle into the per-user cache. Applying (and any
    // source build it drives) reads the configured tree only — never
    // the user-writable cache — and binary repository installs keep
    // working with no tree at all.
    let known = if flags.dry_run {
        match ctx.load_all_read(&ReadOpts::plan(
            flags.allow_unsigned,
            repo_url.as_deref(),
            flags.offline,
        )) {
            Ok(known) => known,
            // A binary plan needs only repository metadata; when the
            // recipes bundle cannot be fetched (offline, cold cache)
            // plan from the index alone instead of failing a plan that
            // used to work. Building from source has no such fallback.
            Err(e) if mode != InstallMode::Build => {
                crate::nawa_note_stderr!(
                    "could not fetch the recipe tree ({e:#}); planning from \
                     repository metadata only"
                );
                std::collections::BTreeMap::new()
            }
            Err(e) => return Err(e),
        }
    } else {
        if mode == InstallMode::Build {
            ctx.require_system_recipes("building from source")?;
        }
        ctx.load_all()?
    };
    let installed = installed_map(ctx)?;

    // The effective target profile is an explicit plan input (§8.1). An
    // invalid profile fails closed: refuse rather than plan against a
    // broken desired state (§7).
    let effective = sys_profile::load_effective(&ctx.root)?;

    // Complete interrupted (or legacy, untracked) hooks before consulting the
    // repository. A retry must work for binary-only packages even if the
    // repository is temporarily unavailable, and must not reinstall payloads.
    // A dry run never retries a hook: that is a mutation under the exclusive
    // lock, and a plan must stay a read an unprivileged user can make.
    let mut remaining_targets = Vec::new();
    for t in targets {
        if !flags.dry_run && installed.contains_key(t) && install::hook_needs_retry(&ctx.root, t)? {
            crate::nawa_info!("retrying incomplete post-install hook for {t}");
            let _lock = lock::acquire(&ctx.root, lock::Mode::Exclusive)?;
            // repair a killed transaction before touching package state; this
            // command takes a short lock per transaction instead of one for
            // the whole command, so `main` cannot do it for us
            recovery::recover_and_report(&ctx.root);
            install::retry_pending_hook(t, &ctx.root)?;
            // Recipe-backed targets still go through normal source/version
            // selection after the hook is repaired.
            if known.contains_key(t) {
                remaining_targets.push(t.clone());
            }
        } else {
            remaining_targets.push(t.clone());
        }
    }
    if remaining_targets.is_empty() {
        if flags.json {
            print_empty_plan(flags.dry_run);
        }
        return Ok(());
    }

    let (sourcing, sourcing_notes) = plan_execution::open_sourcing(
        ctx,
        mode,
        repo_url.as_deref(),
        flags.allow_unsigned,
        flags.force,
        flags.dry_run,
    )?;
    for note in &sourcing_notes {
        note.emit();
    }

    // plan the recipe-backed part and split the repository-only targets.
    // The notices print even when planning fails, exactly as the inline
    // version printed them before the planner bailed.
    let mut notices = Vec::new();
    let planned = plan_execution::plan(
        &remaining_targets,
        &known,
        &installed,
        &sourcing,
        &effective,
        target_why,
        !no_deps,
        &mut notices,
    );
    for notice in &notices {
        notice.emit();
    }
    // Applying with no system tree: a target the repository cannot
    // provide has no recipe to build from. Say so honestly (and how to
    // fix it) instead of a bare "no recipe for …".
    let outcome = planned.map_err(|e| {
        if !ctx.system_recipes_present() && format!("{e:#}").contains("no recipe for") {
            e.context(format!(
                "no recipes under {} — the repository does not provide every                  target and there is no system recipe tree to build from                  (run `nawa sync` privileged to install it; read-only plans                  use the per-user recipes cache, applies never do)",
                ctx.recipes.display()
            ))
        } else {
            e
        }
    })?;
    let plan = outcome.plan;
    let extras = outcome.extras;
    if plan.items.is_empty() && extras.is_empty() {
        if flags.json {
            print_empty_plan(flags.dry_run);
        }
        // A group install still changes durable membership even when every
        // selected package is already present, so keep it visible in history.
        if let Some(id) = group_id.filter(|_| !flags.dry_run) {
            let _lock = lock::acquire(&ctx.root, lock::Mode::Exclusive)?;
            // recover before `begin_operation`: its own TxWAL must never be
            // mistaken for an abandoned transaction
            recovery::recover_and_report(&ctx.root);
            let mut op = transaction::begin_operation(
                &ctx.root,
                transaction::OperationCommand::GroupInstall,
                &remaining_targets,
                &[],
            )?;
            op.record_group(id);
            op.finish(None)?;
        }
        return Ok(());
    }
    // A dry-run plan opens no transaction and takes no exclusive lock: the
    // whole command already runs under the shared read lock (see
    // `Cmd::lock_request`), which an unprivileged user can hold on a
    // root-owned database. Opening a transaction here — journal writes
    // under the exclusive lock — is what used to make store install plans
    // fail with "cannot open the package database lock … Permission denied".
    if flags.dry_run {
        let build = |ctx: &Ctx, it: &plan::Item, n: usize, total: usize| {
            build_one(ctx, it, flags, n, total)
        };
        let request = ApplyRequest {
            build: &build,
            force: flags.force,
            allow_unsigned: flags.allow_unsigned,
            dry_run: true,
            extras_why: target_why,
        };
        let ui = interaction(flags.yes, flags.json, true);
        apply_transaction(ctx, &plan, &extras, &sourcing, None, &request, &ui)?;
        return Ok(());
    }
    // one transaction for the whole command (roadmap §5.1): the id is
    // allocated under the exclusive db lock inside begin_operation
    let repo_ids: Vec<String> = sourcing
        .open
        .as_ref()
        .and_then(|o| o.base_url.clone())
        .into_iter()
        .collect();
    {
        let _lock = lock::acquire(&ctx.root, lock::Mode::Exclusive)?;
        // this command locks per install step, so `main` has not run recovery;
        // do it before the transaction's state and intents exist
        recovery::recover_and_report(&ctx.root);
        let command = if group_id.is_some() {
            transaction::OperationCommand::GroupInstall
        } else {
            transaction::OperationCommand::Install
        };
        let mut op =
            transaction::begin_operation(&ctx.root, command, &remaining_targets, &repo_ids)?;
        if let Some(id) = group_id {
            op.record_group(id);
        }
        drop(_lock);
        let build = |ctx: &Ctx, it: &plan::Item, n: usize, total: usize| {
            build_one(ctx, it, flags, n, total)
        };
        let request = ApplyRequest {
            build: &build,
            force: flags.force,
            allow_unsigned: flags.allow_unsigned,
            dry_run: flags.dry_run,
            extras_why: target_why,
        };
        let ui = interaction(flags.yes, flags.json, flags.dry_run);
        let result =
            apply_transaction(ctx, &plan, &extras, &sourcing, Some(&mut op), &request, &ui);
        let outcome = match result {
            Ok(applied) => applied,
            Err(err) => {
                let _lock = lock::acquire(&ctx.root, lock::Mode::Exclusive)?;
                op.finish(Some(&err))?;
                return Err(err);
            }
        };
        {
            let _lock = lock::acquire(&ctx.root, lock::Mode::Exclusive)?;
            op.finish(None)?;
        }
        match outcome {
            Applied::Done { changed, seconds } => {
                // the summary carries the revdep note instead of ending
                // on a warning
                let note = revdep_note(ctx, &changed).unwrap_or_default();
                crate::nawa_success!(
                    "done — {} installed in {}{note}",
                    crate::presentation::humanize::plural(changed.len(), "package"),
                    format_duration(seconds)
                );
            }
            Applied::NothingToDo => {}
        }
        Ok(())
    }
}

/// Render a use-case notice through the standard status macros. The method
/// lives in the presentation layer (`commands`) on purpose: the application
/// layer *returns* notices, it never prints them.
impl crate::application::features::package::plan_execution::Notice {
    pub(crate) fn emit(&self) {
        match self {
            Self::Note(text) => crate::nawa_note!("{}", text),
            Self::Info(text) => crate::nawa_info!("{}", text),
        }
    }
}

/// The presentation adapter for [`apply_transaction`]: own boxed closures
/// wired to the real prompts, status macros and the plan-table renderer, so
/// the port object is self-contained. `yes` pre-answers every confirmation.
/// With `json` the plan renders as the one JSON document on stdout instead
/// of the table (progress lines already move to stderr in JSON mode).
fn interaction(yes: bool, json_out: bool, dry_run: bool) -> UserInteraction {
    UserInteraction {
        stderr_line: Box::new(|line| eprintln!("{line}")),
        info: Box::new(|line| crate::nawa_info!("{}", line)),
        warn: Box::new(|line| crate::nawa_warn!("{}", line)),
        show_plan: if json_out {
            Box::new(move |view: &PlanView| {
                json::print_document(&plan_document(view, dry_run));
            })
        } else {
            Box::new(render_plan)
        },
        choose: Box::new(confirm::choose),
        confirm: Box::new(move |prompt| confirm::confirm(prompt, yes)),
    }
}

/// The install/update plan as a JSON document: one object per package in
/// install order, sizes in bytes (`null` when unknown — source builds),
/// plus totals. `source` is `"repo"` or `"build"`, so a store can refuse
/// a plan that would compile from source.
fn plan_document(view: &PlanView, dry_run: bool) -> Value {
    let packages: Vec<Value> = view
        .rows
        .iter()
        .map(|r| {
            // PlanRow.ver is "version-rel"; rel is the numeric suffix
            let (version, rel) = match r.ver.rsplit_once('-') {
                Some((v, rel)) if rel.parse::<u32>().is_ok() => {
                    (v.to_string(), json!(rel.parse::<u32>().unwrap()))
                }
                _ => (r.ver.clone(), Value::Null),
            };
            json!({
                "name": r.name,
                "version": version,
                "rel": rel,
                "source": r.tag,
                "download_size": json::size_or_null(r.dl),
                "installed_size": json::size_or_null(r.inst),
                "sha256": r.sha256,
                "reason": r.note,
            })
        })
        .collect();
    let mut doc = json::document("plan");
    doc.insert("dry_run".to_string(), json!(dry_run));
    doc.insert("repository".to_string(), json!(view.repository));
    doc.insert("packages".to_string(), Value::Array(packages));
    doc.insert(
        "totals".to_string(),
        json!({
            "download_size": view.rows.iter().map(|r| r.dl).sum::<u64>(),
            "installed_size": view.rows.iter().map(|r| r.inst).sum::<u64>(),
            "unknown_installed_size": view.rows.iter().filter(|r| r.inst == 0).count(),
        }),
    );
    Value::Object(doc)
}

/// The empty plan document: `--json` always answers with one document,
/// even when there is nothing to do.
fn print_empty_plan(dry_run: bool) {
    let view = PlanView {
        repository: None,
        rows: Vec::new(),
    };
    json::print_document(&plan_document(&view, dry_run));
}

/// Render the plan table from the port's display data (the dnf-style table
/// with sizes and the totals line). Moved verbatim from the former
/// `print_plan`; the use case now supplies the rows, the header info line
/// and the exact wording.
fn render_plan(view: &PlanView) {
    let pal = Palette::auto(Stream::Stdout);
    let rows = &view.rows;
    let size_cell = |n: u64| {
        if n == 0 {
            "-".to_string()
        } else {
            format_size(n)
        }
    };
    let wn = rows
        .iter()
        .map(|r| crate::presentation::table::truncate(&r.name, 40).len())
        .max()
        .unwrap_or(0)
        .max("Package".len());
    let wv = rows
        .iter()
        .map(|r| r.ver.len())
        .max()
        .unwrap_or(0)
        .max("Version".len());
    let wd = rows
        .iter()
        .map(|r| size_cell(r.dl).len())
        .max()
        .unwrap_or(0)
        .max("Download".len());
    let wi = rows
        .iter()
        .map(|r| size_cell(r.inst).len())
        .max()
        .unwrap_or(0)
        .max("Installed".len());
    let wh = rows
        .iter()
        .map(|r| {
            r.sha256
                .as_ref()
                .map(|s| crate::presentation::table::short_hash(s).len())
                .unwrap_or(1)
        })
        .max()
        .unwrap_or(1)
        .max("SHA-256".len());
    if let Some(repository) = &view.repository {
        println!("Repository: {repository}");
    }
    println!();
    println!(
        "{}",
        pal.header(&format!(
            "  {:>3}  {:<wn$}  {:<wv$}  {:<6}  {:>wd$}  {:>wi$}  {:<wh$}  Reason",
            "#", "Package", "Version", "Source", "Download", "Installed", "SHA-256"
        ))
    );
    for (i, r) in rows.iter().enumerate() {
        let (dl, inst) = (size_cell(r.dl), size_cell(r.inst));
        println!(
            "  {:>3}  {}  {}  {}  {dl:>wd$}  {inst:>wi$}  {:<wh$}  {}",
            i + 1,
            pal.name(&format!(
                "{:<wn$}",
                crate::presentation::table::truncate(&r.name, 40)
            )),
            pal.ver(&format!("{:<wv$}", r.ver)),
            pal.dim(&format!("{:<6}", r.tag)),
            r.sha256
                .as_deref()
                .map(crate::presentation::table::short_hash)
                .unwrap_or("-"),
            pal.dim(&r.note),
        );
    }
    let dl_sum: u64 = rows.iter().map(|r| r.dl).sum();
    let inst_sum: u64 = rows.iter().map(|r| r.inst).sum();
    let unknown = rows.iter().filter(|r| r.inst == 0).count();
    println!();
    let mut line = format!(
        "nawa: download size {}, installed size {}",
        format_size(dl_sum),
        format_size(inst_sum)
    );
    if unknown > 0 {
        line.push_str(&format!(
            " (not counting {} of unknown size)",
            crate::presentation::humanize::plural(unknown, "package")
        ));
    }
    println!("{line}");
}

/// The installed packages by name, read under a brief shared lock.
pub(crate) fn installed_map(ctx: &Ctx) -> Result<std::collections::HashMap<String, db::Entry>> {
    let _lock = lock::acquire(&ctx.root, lock::Mode::Shared)?;
    Ok(db::Db::new(&ctx.root)
        .installed()?
        .into_iter()
        .map(|e| (e.name.clone(), e))
        .collect())
}

/// `nawa outdated [--from recipes|repo] [--json]`: installed packages with
/// a newer version. `recipes` (the default) compares against the local
/// recipe tree; `repo` compares against the binary repository index — the
/// list `nawa upgrade` would apply, which is what a store's updates page
/// wants. Exit 0 either way; an empty list is a successful answer.
pub(crate) fn cmd_outdated(
    ctx: &Ctx,
    from: Option<&str>,
    json_out: bool,
    allow_unsigned: bool,
) -> Result<()> {
    let source = match from {
        None | Some("recipes") => "recipes",
        Some("repo") => "repo",
        Some(other) => bail!("unknown --from {other:?} (expected recipes or repo)"),
    };

    // (name, installed version, installed rel, available version, available rel)
    let updates: Vec<(String, String, u32, String, u32)> = if source == "repo" {
        let repo_ref = crate::application::context::resolve_repo(ctx, None)?;
        crate::upgrade::repo_outdated(&ctx.root, &repo_ref, allow_unsigned)?
            .into_iter()
            .map(|u| {
                (
                    u.name,
                    u.installed_version,
                    u.installed_rel,
                    u.available_version,
                    u.available_rel,
                )
            })
            .collect()
    } else {
        let known = ctx.load_all_read(&ReadOpts::fetch())?;
        let installed = db::Db::new(&ctx.root).installed()?;
        plan::outdated(&installed, &known)?
            .into_iter()
            .map(|(e, r)| {
                (
                    e.name.clone(),
                    e.version.clone(),
                    e.rel,
                    r.package.version.clone(),
                    r.package.rel,
                )
            })
            .collect()
    };

    if json_out {
        let mut doc = json::document("outdated");
        doc.insert("source".to_string(), json!(source));
        doc.insert(
            "updates".to_string(),
            Value::Array(
                updates
                    .iter()
                    .map(|(name, iv, ir, av, ar)| {
                        json!({
                            "name": name,
                            "installed": { "version": iv, "rel": ir },
                            "available": { "version": av, "rel": ar },
                        })
                    })
                    .collect(),
            ),
        );
        json::print_document(&Value::Object(doc));
        return Ok(());
    }

    if updates.is_empty() {
        let installed = db::Db::new(&ctx.root).installed()?.len();
        crate::nawa_info!("everything is up to date ({installed} installed)");
        return Ok(());
    }
    let pal = Palette::auto(Stream::Stdout);
    for (name, iv, ir, av, ar) in &updates {
        println!(
            "{} {} -> {}",
            pal.name(&format!(
                "{:<24}",
                crate::presentation::table::truncate(name, 24)
            )),
            pal.dim(&format!("{:<14}", format!("{iv}-{ir}"))),
            pal.ver(&format!("{av}-{ar}")),
        );
    }
    let hint = if source == "repo" {
        "nawa upgrade"
    } else {
        "nawa update"
    };
    crate::nawa_info!(
        "{} can be updated — run `{hint}`",
        crate::presentation::humanize::plural(updates.len(), "package")
    );
    Ok(())
}

pub(crate) fn cmd_update(
    ctx: &Ctx,
    names: &[String],
    flags: &PlanFlags,
    mode: Option<InstallMode>,
    repo: Option<String>,
) -> Result<()> {
    let mode = mode.unwrap_or_else(|| {
        if repo.is_some() {
            InstallMode::Repo
        } else {
            InstallMode::Build
        }
    });
    let repo_url = repo.or_else(|| ctx.repo.clone());
    // Dry-run update plans are reads (per-user recipes cache allowed);
    // applying derives its targets from the system tree only and
    // fails honestly when there is none, instead of reporting a
    // fresh system "up to date" against an empty tree.
    let known = if flags.dry_run {
        ctx.load_all_read(&ReadOpts::plan(
            flags.allow_unsigned,
            repo_url.as_deref(),
            flags.offline,
        ))?
    } else {
        ctx.require_system_recipes("updating from recipes")?;
        ctx.load_all()?
    };
    let installed = installed_map(ctx)?;
    // The effective target profile is an explicit plan input (§8.1); an
    // invalid profile fails closed (§7).
    let effective = sys_profile::load_effective(&ctx.root)?;
    for n in names {
        if !installed.contains_key(n) {
            bail!("`{n}` is not installed (use `nawa install {n}`)");
        }
    }
    let list: Vec<db::Entry> = installed.values().cloned().collect();
    let mut targets: Vec<String> = plan::outdated(&list, &known)?
        .into_iter()
        .map(|(e, _)| e.name.clone())
        .filter(|n| names.is_empty() || names.contains(n))
        .collect();
    targets.sort(); // deterministic update plan even though installed_map is a HashMap
    if targets.is_empty() {
        if flags.json {
            print_empty_plan(flags.dry_run);
        }
        crate::nawa_info!("everything is up to date");
        return Ok(());
    }
    let (sourcing, sourcing_notes) = plan_execution::open_sourcing(
        ctx,
        mode,
        repo_url.as_deref(),
        flags.allow_unsigned,
        flags.force,
        flags.dry_run,
    )?;
    for note in &sourcing_notes {
        note.emit();
    }

    // Strict repository updates must validate every requested package before
    // resolving or opening the transaction. A stale archive is never a
    // successful update merely because it can be installed.
    if mode == InstallMode::Repo {
        for name in &targets {
            let recipe = known
                .get(name)
                .ok_or_else(|| anyhow::anyhow!("no recipe for {name}"))?;
            let re = sourcing.entry(name).ok_or_else(|| {
                anyhow::anyhow!("{name} has no package for this architecture in the repository")
            })?;
            let available = format!("{}-{}", re.version, re.rel);
            let wanted = format!("{}-{}", recipe.package.version, recipe.package.rel);
            if version::vercmp(&available, &wanted) == std::cmp::Ordering::Less {
                bail!(
                    "repository has {name} {available}, but the recipe requires {wanted}; publish the newer package first, or use --from auto / --build"
                );
            }
        }
    }

    let mut notices = Vec::new();
    let planned = plan_execution::plan(
        &targets,
        &known,
        &installed,
        &sourcing,
        &effective,
        plan::Why::Update,
        true,
        &mut notices,
    );
    for notice in &notices {
        notice.emit();
    }
    let outcome = planned?;
    let plan = outcome.plan;
    let extras = outcome.extras;
    if let Some(note) = plan_execution::provider_note(&plan) {
        note.emit();
    }
    if plan.items.is_empty() && extras.is_empty() {
        if flags.json {
            print_empty_plan(flags.dry_run);
        }
        crate::nawa_info!("everything is up to date");
        return Ok(());
    }

    // A dry-run update plan is a read under the shared lock (see
    // `Cmd::lock_request`): no transaction, no exclusive lock.
    if flags.dry_run {
        let build = |ctx: &Ctx, it: &plan::Item, n: usize, total: usize| {
            build_one(ctx, it, flags, n, total)
        };
        let request = ApplyRequest {
            build: &build,
            force: flags.force,
            allow_unsigned: flags.allow_unsigned,
            dry_run: true,
            extras_why: plan::Why::Update,
        };
        let ui = interaction(flags.yes, flags.json, true);
        apply_transaction(ctx, &plan, &extras, &sourcing, None, &request, &ui)?;
        return Ok(());
    }

    let repo_ids: Vec<String> = sourcing
        .open
        .as_ref()
        .and_then(|o| o.base_url.clone())
        .into_iter()
        .collect();
    let mut op = {
        let _lock = lock::acquire(&ctx.root, lock::Mode::Exclusive)?;
        // `update` locks per install step; recover before opening its own
        // transaction so a prior crash cannot be reconciled as this one
        recovery::recover_and_report(&ctx.root);
        transaction::begin_operation(
            &ctx.root,
            transaction::OperationCommand::Update,
            &targets,
            &repo_ids,
        )?
    };
    let build =
        |ctx: &Ctx, it: &plan::Item, n: usize, total: usize| build_one(ctx, it, flags, n, total);
    let request = ApplyRequest {
        build: &build,
        force: flags.force,
        allow_unsigned: flags.allow_unsigned,
        dry_run: flags.dry_run,
        extras_why: plan::Why::Update,
    };
    let ui = interaction(flags.yes, flags.json, flags.dry_run);
    let result = apply_transaction(ctx, &plan, &extras, &sourcing, Some(&mut op), &request, &ui);
    let changed: Vec<String> = plan
        .items
        .iter()
        .map(|it| it.rec.package.name.clone())
        .chain(extras.iter().map(|entry| entry.name.clone()))
        .collect();
    let outcome = match result {
        Ok(applied) => applied,
        Err(err) => {
            let _lock = lock::acquire(&ctx.root, lock::Mode::Exclusive)?;
            op.finish(Some(&err))?;
            // also after a partial run: whatever was installed is worth
            // checking — the note prints as a warning on the failure path
            if let Some(note) = revdep_note(ctx, &changed) {
                crate::nawa_warn!("{}", note.trim_start_matches(" — "));
            }
            return Err(err);
        }
    };
    {
        let _lock = lock::acquire(&ctx.root, lock::Mode::Exclusive)?;
        op.finish(None)?;
    }
    if let Applied::Done { seconds, .. } = outcome {
        let note = revdep_note(ctx, &changed).unwrap_or_default();
        crate::nawa_success!(
            "done — {} installed in {}{note}",
            crate::presentation::humanize::plural(plan.items.len() + extras.len(), "package"),
            format_duration(seconds)
        );
    }
    Ok(())
}

pub(crate) fn cmd_autoremove(ctx: &Ctx, dry_run: bool, yes: bool, build_deps: bool) -> Result<()> {
    // Dry-run is a read (per-user recipes cache allowed); applying
    // decides what to delete from the system tree only.
    let known = if dry_run {
        ctx.load_all_read(&ReadOpts::fetch())?
    } else {
        ctx.load_all()?
    };
    if known.is_empty() && !build_deps {
        bail!(
            "no recipes under {} — cannot tell which dependencies are build tools to keep \
             (run `nawa sync` privileged to install the tree, point --recipes at a \
             recipe tree, or pass --build-deps to ignore build tools)",
            ctx.recipes.display()
        );
    }
    let installed = db::Db::new(&ctx.root).installed()?;
    // Membership files are the authoritative roots for package groups. Do
    // not let autoremove discard a direct group member merely because it was
    // originally pulled in as a dependency before the group was installed.
    let group_owned = groups::membership::group_owned_packages(&ctx.root, None)?;
    let mut orphan_view = installed.clone();
    for entry in &mut orphan_view {
        if group_owned.contains(&entry.name) && entry.reason == "dependency" {
            entry.reason = "group".to_string();
        }
    }
    let orphans = plan::orphans(&orphan_view, &known, build_deps);
    if orphans.is_empty() {
        crate::nawa_info!("nothing to remove");
        return Ok(());
    }
    let order = plan::removal_order(&orphans, &installed);
    let pal = Palette::auto(Stream::Stdout);
    crate::nawa_info!(
        "{}:",
        crate::presentation::humanize::plural(order.len(), "unneeded dependency package")
    );
    for n in &order {
        println!("  {}", pal.name(n));
    }
    if dry_run {
        crate::nawa_info!("dry run — nothing was removed");
        return Ok(());
    }
    confirm::confirm(
        &format!(
            "nawa: remove {}?",
            crate::presentation::humanize::plural(order.len(), "package")
        ),
        yes,
    )?;
    // the command holds the exclusive db lock for its whole duration
    // (see cli::lock_mode), so no per-step locking happens here
    let mut op = transaction::begin_operation(
        &ctx.root,
        transaction::OperationCommand::Autoremove,
        &[],
        &[],
    )?;
    for (i, n) in order.iter().enumerate() {
        crate::adapters::interrupt::check()?;
        crate::nawa_info!("[{}/{}] removing {n}", i + 1, order.len());
        let db = db::Db::new(&ctx.root);
        let before = db.entry(n)?;
        let mut recorder = op.recorder();
        let step_no = recorder.step_intent(
            n,
            transaction::history::StepAction::Remove,
            before.as_ref(),
            None,
            "",
        )?;
        let file_journal = install::FileJournalId::for_step(recorder.tx(), step_no);
        let result = install::remove_package_with_linked(n, &ctx.root, false, file_journal);
        install::record_remove_outcome(
            &mut recorder,
            &ctx.root,
            step_no,
            n,
            transaction::history::StepAction::Remove,
            before.as_ref(),
            "autoremove",
            &result,
        )?;
        if let Err(err) = result {
            op.finish(Some(&err))?;
            return Err(err);
        }
    }
    op.finish(None)?;
    crate::nawa_success!(
        "done — {} removed",
        crate::presentation::humanize::plural(order.len(), "package")
    );
    Ok(())
}

pub(crate) fn install_archive_file(
    ctx: &Ctx,
    file: &Path,
    force: bool,
    allow_unsigned: bool,
    key: Option<PathBuf>,
) -> Result<()> {
    if !file.exists() {
        // a near-miss hint saves a trip to `ls build/out`
        let dir = match file.parent() {
            Some(d) if !d.as_os_str().is_empty() => d,
            _ => Path::new("."),
        };
        let wanted = file
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| file.display().to_string());
        let names: Vec<String> = crate::adapters::fswalk::read_dir_ok(dir)
            .into_iter()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        bail!(
            "archive not found: {}{}",
            file.display(),
            suggest::hint(&wanted, &names)
        );
    }
    // the caller (cmd_install) holds the exclusive lock for archive installs
    let db = db::Db::new(&ctx.root);
    let pkg_name = archive_name_of(file)
        .ok_or_else(|| anyhow::anyhow!("cannot read package name from {}", file.display()))?;
    let before = db.entry(&pkg_name)?;
    let target = install::inspect_archive_state(
        file,
        crate::adapters::db::InstallReason::Explicit,
        before.as_ref(),
    )?;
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
    let mut op = transaction::begin_operation(
        &ctx.root,
        transaction::OperationCommand::ArchiveInstall,
        std::slice::from_ref(&pkg_name),
        &[],
    )?;
    let mut recorder = op.recorder();
    let step_no =
        recorder.step_intent_state(&pkg_name, action, before.as_ref(), Some(&target), &digest)?;
    let file_journal = install::FileJournalId::for_step(recorder.tx(), step_no);
    let result = install::install_archive_pinned(
        file,
        &ctx.root,
        install::InstallOpts {
            force,
            allow_unsigned,
            key: key.as_deref(),
            reason: crate::adapters::db::InstallReason::Explicit,
            pinned_sha: Some(&digest),
            file_journal,
        },
    );
    install::record_install_outcome(
        &mut recorder,
        &ctx.root,
        step_no,
        &pkg_name,
        action,
        before.as_ref(),
        &target,
        "archive",
        &result,
    )?;
    op.finish(result.as_ref().err())?;
    result?;
    Ok(())
}

/// `nawa remove NAME... [--dry-run] [--json]`: remove one or more
/// installed packages in a single transaction, dependents first. Every
/// name is validated before anything is removed: an unknown package, a
/// protected package (`nawa`/`glibc`) or one it requires (even with
/// `--force`), or a dependent outside the removal set (without
/// `--force`), refuses the whole invocation.
#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_remove(
    ctx: &Ctx,
    names: &[String],
    force: bool,
    dry_run: bool,
    yes: bool,
    json_out: bool,
) -> Result<()> {
    // de-duplicate, keeping the caller's order
    let mut targets: Vec<String> = Vec::new();
    for n in names {
        if !targets.contains(n) {
            targets.push(n.clone());
        }
    }

    let db = db::Db::new(&ctx.root);
    let installed = db.installed()?;
    let by_name: std::collections::HashMap<&str, &db::Entry> =
        installed.iter().map(|e| (e.name.as_str(), e)).collect();
    for name in &targets {
        if !by_name.contains_key(name.as_str()) {
            bail!("`{name}` is not installed");
        }
    }
    // Protected packages (nawa/glibc) and anything they require are
    // refused before any plan is shown or applied — `--force`, `--json`
    // (the store path) and `--dry-run` make no difference.
    if let Some(refusal) = plan::removal_refusal(&targets, &installed) {
        bail!("{refusal}");
    }
    let target_set: std::collections::HashSet<&str> = targets.iter().map(|n| n.as_str()).collect();
    // dependents that are NOT being removed in the same invocation
    let dependents_of = |name: &str| -> Vec<String> {
        installed
            .iter()
            .filter(|e| {
                !target_set.contains(e.name.as_str())
                    && e.run
                        .iter()
                        .any(|r| crate::domain::package::relations::depends_on(r, name))
            })
            .map(|e| e.name.clone())
            .collect()
    };
    let order = plan::removal_order(&targets, &installed);
    let blocked: Vec<(String, Vec<String>)> = order
        .iter()
        .map(|n| (n.clone(), dependents_of(n)))
        .filter(|(_, deps)| !deps.is_empty())
        .collect();

    if json_out {
        let packages: Vec<Value> = order
            .iter()
            .map(|name| {
                let e = by_name[name.as_str()];
                json!({
                    "name": name,
                    "version": e.version,
                    "rel": e.rel,
                    "size": json::size_or_null(e.size),
                    "files": db.files(name).map(|f| f.len()).unwrap_or(0),
                    "dependents": dependents_of(name),
                })
            })
            .collect();
        let mut doc = json::document("remove");
        doc.insert("dry_run".to_string(), json!(dry_run));
        doc.insert("packages".to_string(), Value::Array(packages));
        json::print_document(&Value::Object(doc));
    } else {
        let pal = Palette::auto(Stream::Stdout);
        for name in &order {
            let e = by_name[name.as_str()];
            let nfiles = db.files(name)?.len();
            crate::nawa_info!(
                "{} {} ({} file(s))",
                pal.warn("removing"),
                pal.name(name),
                nfiles
            );
            println!(
                "     {} {} — {}",
                pal.dim("version"),
                pal.ver(&e.version_full()),
                pal.dim(&format_date(e.install_date))
            );
            let deps = dependents_of(name);
            if !deps.is_empty() {
                println!(
                    "     {} {}",
                    pal.warn("required by:"),
                    pal.name(&deps.join(", "))
                );
            }
        }
    }

    if dry_run {
        if !blocked.is_empty() && !force {
            let names: Vec<&str> = blocked.iter().map(|(n, _)| n.as_str()).collect();
            crate::nawa_warn!(
                "removal would fail for {} (still required by other packages) unless --force is passed",
                names.join(", ")
            );
        }
        crate::nawa_info!("dry run — nothing was removed");
        return Ok(());
    }
    if !blocked.is_empty() && !force {
        let detail: Vec<String> = blocked
            .iter()
            .map(|(n, deps)| format!("{n} (required by {})", deps.join(", ")))
            .collect();
        bail!(
            "cannot remove {}: still required by installed packages; remove the dependents too, or pass --force",
            detail.join("; ")
        );
    }

    confirm::confirm(
        &format!(
            "nawa: remove {} from {}?",
            order.join(", "),
            ctx.root.display()
        ),
        yes,
    )?;
    let mut op = transaction::begin_operation(
        &ctx.root,
        transaction::OperationCommand::Remove,
        &order,
        &[],
    )?;
    let mut failure: Option<anyhow::Error> = None;
    for name in &order {
        let before = db.entry(name)?;
        let (step_no, file_journal) = {
            let mut recorder = op.recorder();
            let step_no = recorder.step_intent(
                name,
                transaction::history::StepAction::Remove,
                before.as_ref(),
                None,
                before
                    .as_ref()
                    .map(|b| b.artifact_sha256.as_str())
                    .unwrap_or(""),
            )?;
            (
                step_no,
                install::FileJournalId::for_step(recorder.tx(), step_no),
            )
        };
        let result = install::remove_package_with_linked(name, &ctx.root, force, file_journal);
        {
            let mut recorder = op.recorder();
            install::record_remove_outcome(
                &mut recorder,
                &ctx.root,
                step_no,
                name,
                transaction::history::StepAction::Remove,
                before.as_ref(),
                "remove",
                &result,
            )?;
        }
        if let Err(err) = result {
            failure = Some(err);
            break;
        }
    }
    op.finish(failure.as_ref())?;
    if let Some(err) = failure {
        return Err(err);
    }
    // the removed packages are gone: this checks what depended on them;
    // the note rides on the summary instead of ending on a warning
    let note = revdep_note(ctx, &order).unwrap_or_default();
    crate::nawa_success!("removed {}{note}", order.join(", "));
    Ok(())
}
