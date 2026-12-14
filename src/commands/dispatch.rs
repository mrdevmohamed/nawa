//! Top-level command orchestration: the package-database lock, recovery of
//! interrupted transactions, the installed-state snapshots around the
//! command, and the dispatch of every `Cmd` to its handler. Moved verbatim
//! out of `main.rs` so the imperative shell only bootstraps; no behaviour
//! change.

use std::path::Path;

use anyhow::Result;

use super::*; // sibling `commands` handlers, grouped by domain
use crate::application::context::{resolve_mode, resolve_repo, Ctx};
use crate::application::lifecycle::{lock_need, LockNeed};
use crate::cli::{completions_script, Cmd, ConfigCmd, GroupCmd, HistoryCmd, PluginCmd};

pub(crate) fn run(ctx: &Ctx, cmd: Cmd, track_package_changes: bool) -> (Result<()>, bool) {
    let mode = lock_need(&cmd.lock_request()).map(|need| match need {
        LockNeed::Exclusive => crate::adapters::lock::Mode::Exclusive,
        LockNeed::Shared => crate::adapters::lock::Mode::Shared,
    });
    let snapshot_needs_shared_lock = mode.is_none();
    // held until a whole-command transaction completes
    let _db_lock = match mode {
        Some(mode) => match crate::adapters::lock::acquire(&ctx.root, mode) {
            Ok(guard) => guard,
            Err(error) => return (Err(error), false),
        },
        None => None,
    };
    // commands that take one exclusive lock for the whole operation repair
    // what a killed nawa left behind; holding the lock guarantees no live
    // transaction is mistaken for a dead one. Per-step-lock commands run the
    // same combined pass before `begin_operation` instead.
    if mode == Some(crate::adapters::lock::Mode::Exclusive) {
        crate::application::recovery::recover_and_report(&ctx.root);
        // one-shot, idempotent migration of legacy nanosecond install dates
        // (roadmap §4.3): only clearly-nanosecond values are rewritten, each
        // with a .bak copy of the old desc
        let notes = match crate::adapters::db::migrate_install_dates(&ctx.root) {
            Ok(notes) => notes,
            Err(error) => return (Err(error), false),
        };
        for note in notes {
            crate::nawa_info_stderr!("migrated: {note}");
        }
    }

    // Commands with whole-operation locks already have a consistent view.
    // Install/update/build commands take short per-step locks, so take a
    // shared lock only while reading each snapshot (never across a full build).
    let package_state_before = if track_package_changes {
        match installed_snapshot(&ctx.root, snapshot_needs_shared_lock) {
            Ok(state) => Some(state),
            Err(error) => {
                return (
                    Err(error.context("read installed package state before command")),
                    false,
                );
            }
        }
    } else {
        None
    };

    let command_result = run_command(ctx, cmd);

    let package_state_changed = match package_state_before {
        Some(before) => match installed_snapshot(&ctx.root, snapshot_needs_shared_lock) {
            Ok(after) => installed_package_payload_changed(&before, &after),
            Err(error) => {
                crate::nawa_warn!(
                    "could not compare installed packages after command ({error:#}); running transaction triggers conservatively"
                );
                true
            }
        },
        None => false,
    };

    (command_result, package_state_changed)
}

/// Whether this command can change the installed package set. Post-transaction
/// triggers are dispatched after these commands, including partial failures.
pub(crate) fn should_run_post_transaction_hooks(cmd: &Cmd) -> bool {
    match cmd {
        Cmd::Build { install, .. } => *install,
        Cmd::Install { .. } | Cmd::Update { .. } => true,
        Cmd::Remove { dry_run, .. } => !*dry_run,
        Cmd::Rollback { dry_run, .. } => !*dry_run,
        Cmd::Autoremove { dry_run, .. } => !*dry_run,
        Cmd::Upgrade { dry_run, .. } => !*dry_run,
        Cmd::Group { action } => match action {
            GroupCmd::Install { flags, .. } => !flags.dry_run,
            GroupCmd::Remove { .. } => true,
            GroupCmd::List { .. } | GroupCmd::Info { .. } => false,
        },
        Cmd::History { action, .. } => {
            matches!(action, Some(HistoryCmd::Undo { .. }))
        }
        _ => false,
    }
}

/// Compare package payload identity, excluding ownership-only metadata such as
/// the explicit/dependency/group install reason. Shared cache triggers need to
/// run only when package payloads were installed, replaced, or removed.
fn installed_package_payload_changed(
    before: &[crate::adapters::db::Entry],
    after: &[crate::adapters::db::Entry],
) -> bool {
    if before.len() != after.len() {
        return true;
    }
    before.iter().zip(after).any(|(old, new)| {
        old.name != new.name
            || old.version != new.version
            || old.rel != new.rel
            || old.arch != new.arch
            || old.install_date != new.install_date
            || old.size != new.size
            || old.artifact_sha256 != new.artifact_sha256
    })
}

/// Read the installed package set. Commands with a whole-operation lock already
/// hold a consistent view; commands that lock per step take a shared lock only
/// for this read.
fn installed_snapshot(
    root: &Path,
    needs_shared_lock: bool,
) -> Result<Vec<crate::adapters::db::Entry>> {
    if needs_shared_lock {
        let _snapshot_lock =
            crate::adapters::lock::acquire(root, crate::adapters::lock::Mode::Shared)?;
        crate::adapters::db::Db::new(root).installed()
    } else {
        crate::adapters::db::Db::new(root).installed()
    }
}

/// Dispatch one parsed command. The match is split into three family
/// functions so each stays readable; a new `Cmd` variant belongs in
/// exactly one family, and the chain below forwards the rest.
fn run_command(ctx: &Ctx, cmd: Cmd) -> Result<()> {
    run_package_command(ctx, cmd)
}

/// Package lifecycle: build, install, query, remove, upgrade, history.
fn run_package_command(ctx: &Ctx, cmd: Cmd) -> Result<()> {
    match cmd {
        Cmd::Build {
            name,
            check,
            check_nonfatal,
            isolation,
            rebuild_check,
            allow_network,
            allow_degraded,
            timeout,
            use_cache,
            offline,
            install,
            force,
            allow_unsigned,
        } => {
            let mode = if check_nonfatal {
                crate::build::CheckMode::Warn
            } else if check {
                crate::build::CheckMode::Fatal
            } else {
                crate::build::CheckMode::Off
            };
            cmd_build(
                ctx,
                &name,
                mode,
                isolation.as_deref(),
                rebuild_check,
                allow_network,
                allow_degraded,
                timeout,
                use_cache,
                offline,
                install,
                force,
                allow_unsigned,
            )
        }
        Cmd::Install {
            targets,
            flags,
            no_deps,
            key,
            source,
        } => {
            let mode = resolve_mode(source.build, source.from_repo, source.from.as_deref())?;
            cmd_install(ctx, &targets, &flags, no_deps, key, mode, source.repo)
        }
        Cmd::Outdated {
            from,
            json,
            allow_unsigned,
        } => cmd_outdated(ctx, from.as_deref(), json, allow_unsigned),
        Cmd::Update {
            names,
            flags,
            source,
        } => {
            let mode = resolve_mode(source.build, source.from_repo, source.from.as_deref())?;
            cmd_update(ctx, &names, &flags, mode, source.repo)
        }
        Cmd::Autoremove {
            dry_run,
            yes,
            build_deps,
        } => cmd_autoremove(ctx, dry_run, yes, build_deps),
        Cmd::Search { term, glob, json } => cmd_search(ctx, &term, glob, json),
        Cmd::Info { name, json } => cmd_info(ctx, &name, json),
        Cmd::Why { name, tree } => cmd_why(ctx, &name, tree),
        Cmd::Deps { name } => cmd_deps(ctx, &name),
        Cmd::DepsAll { include_installed } => cmd_deps_all(ctx, include_installed),
        Cmd::Remove {
            names,
            force,
            dry_run,
            yes,
            json,
        } => cmd_remove(ctx, &names, force, dry_run, yes, json),
        Cmd::Query {
            pattern,
            explicit,
            deps,
            json,
        } => cmd_query(ctx, pattern.as_deref(), explicit, deps, json),
        Cmd::Files { name } => cmd_files(ctx, &name),
        Cmd::Owner { file } => cmd_owner(ctx, &file),
        Cmd::Revdep {
            names,
            lib_dirs,
            ignore,
            no_symlinks,
            unowned,
            scan_dirs,
            json,
            no_suggest,
        } => cmd_revdep(
            ctx,
            &names,
            &lib_dirs,
            &ignore,
            no_symlinks,
            unowned,
            &scan_dirs,
            json,
            no_suggest,
        ),
        Cmd::Upgrade {
            names,
            repo,
            dry_run,
            force,
            allow_unsigned,
            yes,
            json,
        } => {
            let repo_ref = resolve_repo(ctx, repo)?;
            crate::upgrade::upgrade(
                &ctx.root,
                &repo_ref,
                &ctx.recipes,
                &crate::upgrade::UpgradeOpts {
                    dry_run,
                    force,
                    allow_unsigned,
                    yes,
                    names,
                    json,
                },
            )
        }
        Cmd::Rollback {
            name,
            dry_run,
            yes,
            allow_unsigned,
        } => crate::install::rollback_with_allow_unsigned(
            &name,
            &ctx.root,
            &|prompt| crate::presentation::confirm::confirm(prompt, yes),
            dry_run,
            allow_unsigned,
        ),
        Cmd::History { action, limit } => cmd_history(ctx, action, limit),
        other => run_repo_command(ctx, other),
    }
}

/// Repository, signing and fetching commands.
fn run_repo_command(ctx: &Ctx, cmd: Cmd) -> Result<()> {
    match cmd {
        Cmd::RepoCreate {
            dir,
            publish,
            sign,
            key,
            index_version,
            locations,
        } => cmd_repo_create(
            &dir,
            publish.out,
            sign,
            key.as_deref(),
            index_version,
            locations.as_deref(),
            publish.recipes.as_deref(),
            publish.recipes_rev.as_deref(),
            publish.groups.as_deref(),
        ),
        Cmd::RepoUpdate {
            dir,
            base,
            trust_key,
            publish,
            add_entries,
            remove,
            drop,
            locations,
            key,
        } => cmd_repo_update(
            &dir,
            &base,
            &trust_key,
            publish.out,
            add_entries.as_deref(),
            remove,
            drop,
            locations.as_deref(),
            publish.recipes.as_deref(),
            publish.recipes_rev.as_deref(),
            publish.groups.as_deref(),
            key.as_deref(),
        ),
        Cmd::Keygen { out } => cmd_keygen(out),
        Cmd::Sign { file, key } => cmd_sign(&file, key.as_deref()),
        Cmd::Verify { file, key } => {
            crate::adapters::sign::verify_standalone(&file, &ctx.root, key.as_deref())?;
            Ok(())
        }
        Cmd::Trust { keyfile } => cmd_trust(ctx, &keyfile),
        Cmd::Sync {
            repo,
            force,
            allow_unsigned,
        } => {
            let repo_ref = resolve_repo(ctx, repo)?;
            crate::application::features::repository::sync::sync(
                &ctx.root,
                &repo_ref,
                &ctx.recipes,
                &crate::application::features::repository::sync::SyncOpts {
                    force,
                    allow_unsigned,
                },
            )
        }
        Cmd::Repolist { all } => crate::commands::repositories::cmd_repolist(&ctx.cfg, all),
        Cmd::Makecache {
            allow_unsigned,
            force,
        } => {
            crate::commands::repositories::cmd_makecache(&ctx.cfg, &ctx.root, allow_unsigned, force)
        }
        Cmd::Repoquery {
            name,
            repo_id,
            info,
            json,
        } => crate::commands::repositories::cmd_repoquery(
            &ctx.cfg,
            &ctx.root,
            &name,
            repo_id.as_deref(),
            info,
            json,
        ),
        Cmd::Fetch {
            names,
            all,
            isolation,
            sources_only,
            offline,
            allow_degraded,
            allow_unsigned,
        } => cmd_fetch_checked(
            ctx,
            &names,
            all,
            &FetchOptions {
                isolation: isolation.as_deref(),
                sources_only,
                offline,
                allow_degraded,
                allow_unsigned,
            },
        ),
        Cmd::Recipe { action } => cmd_recipe(ctx, action),
        Cmd::Clean { category, dry_run } => {
            crate::commands::repositories::cmd_clean(ctx, category, dry_run)
        }
        other => run_admin_command(ctx, other),
    }
}

/// Groups, plugins, configuration, system and misc commands.
fn run_admin_command(ctx: &Ctx, cmd: Cmd) -> Result<()> {
    match cmd {
        Cmd::Group { action } => match action {
            GroupCmd::List { available, json } => cmd_group_list(ctx, available, json),
            GroupCmd::Info { id, json } => cmd_group_info(ctx, &id, json),
            GroupCmd::Install {
                id,
                with_optional,
                flags,
            } => cmd_group_install(ctx, &id, &flags, with_optional),
            GroupCmd::Remove { id, yes } => cmd_group_remove(ctx, &id, yes),
        },
        Cmd::Plugin { action } => match action {
            PluginCmd::List => cmd_plugin_list(ctx),
            PluginCmd::Info { id } => cmd_plugin_info(ctx, &id),
            PluginCmd::Enable { id } => cmd_plugin_enable(ctx, &id, true),
            PluginCmd::Disable { id } => cmd_plugin_enable(ctx, &id, false),
            PluginCmd::Grant { id, capability } => cmd_plugin_grant(ctx, &id, &capability, true),
            PluginCmd::Revoke { id, capability } => cmd_plugin_grant(ctx, &id, &capability, false),
            PluginCmd::Run { id, command, args } => cmd_plugin_run(ctx, &id, &command, &args),
        },
        Cmd::External(values) => cmd_plugin_external(ctx, values),
        Cmd::Config { action } => match action {
            ConfigCmd::Show => cmd_config_show(ctx),
        },
        Cmd::Init { force, system } => cmd_init(force, system),
        Cmd::System { action } => cmd_system(ctx, action),
        Cmd::Completions { shell } => {
            print!("{}", completions_script(shell));
            Ok(())
        }
        Cmd::CompletePkgs => cmd_complete_pkgs(ctx),
        Cmd::SandboxInit { spec } => {
            let code = crate::sandbox::init(&spec)?;
            std::process::exit(code);
        }
        Cmd::SandboxProbe { op } => cmd_sandbox_probe(op),
        _other => unreachable!("every Cmd variant is handled by one dispatch family"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_entry(name: &str) -> crate::adapters::db::Entry {
        crate::adapters::db::Entry {
            name: name.to_string(),
            version: "1.0.0".to_string(),
            rel: 1,
            arch: "x86_64".to_string(),
            reason: "explicit".to_string(),
            run: vec!["glibc".to_string()],
            install_date: 1_700_000_000,
            size: 4096,
            artifact_sha256: "a".repeat(64),
        }
    }

    #[test]
    fn transaction_triggers_only_follow_installed_payload_changes() {
        let before = vec![sample_entry("desktop-file-utils")];

        let unchanged = vec![sample_entry("desktop-file-utils")];
        assert!(!installed_package_payload_changed(&before, &unchanged));

        let mut reason_only = sample_entry("desktop-file-utils");
        reason_only.reason = "group".to_string();
        assert!(!installed_package_payload_changed(&before, &[reason_only]));

        assert!(installed_package_payload_changed(&[], &before));
        assert!(installed_package_payload_changed(&before, &[]));

        let mut upgraded = sample_entry("desktop-file-utils");
        upgraded.rel = 2;
        upgraded.install_date += 1;
        upgraded.artifact_sha256 = "b".repeat(64);
        assert!(installed_package_payload_changed(&before, &[upgraded]));
    }
}
