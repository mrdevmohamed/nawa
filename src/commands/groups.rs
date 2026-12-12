//! `nawa group` command handlers (roadmap Phase 5). Groups are metadata
//! that resolve to ordinary package names; installs go through the normal
//! planner (cmd_install), removals recompute reachability from the
//! remaining explicit/group roots.

use crate::adapters::db;
use crate::adapters::lock;
use crate::application::context::Ctx;
use crate::application::features::package::plan;
use crate::cli::PlanFlags;
use crate::fetch;
use crate::groups;
use crate::install;
use crate::presentation::confirm;
use crate::presentation::json;
use crate::transaction;
use crate::upgrade;
use anyhow::{Context, Result};
use serde_json::{json, Value};

use anyhow::bail;

/// Open the repository and return its signed group catalog, with the
/// definition revision and source identity an install records. Shared by
/// `group install` and `group list --available` so both read the catalog
/// under exactly the same trust rules.
fn open_group_catalog(
    ctx: &Ctx,
    allow_unsigned: bool,
    cache_access: fetch::RemoteCacheAccess,
) -> Result<(groups::GroupCatalog, String, String)> {
    let repo_url = ctx
        .repo
        .as_deref()
        .filter(|url| !url.is_empty())
        .with_context(|| "no repository configured; set repo in /etc/nawa/nawa.toml")?;
    let repo_ref = fetch::RepoRef::parse(repo_url)?;
    let open = upgrade::open_repo(&ctx.root, &repo_ref, allow_unsigned, false, cache_access)
        .with_context(|| format!("cannot read group metadata from repository {repo_url}"))?;
    if open.signer_public.is_none() {
        bail!("package groups require a repository index signed by a key in the configured trusted-key store");
    }
    let catalog = open.groups.clone().with_context(|| {
        format!("repository {repo_url} does not publish groups.toml in its signed index")
    })?;
    let definition_revision = open
        .index
        .groups
        .as_ref()
        .map(|entry| entry.sha256.clone())
        .unwrap_or_default();
    let source_repository = open
        .base_url
        .clone()
        .unwrap_or_else(|| open.dir.display().to_string());
    Ok((catalog, definition_revision, source_repository))
}

/// One available group as machine-API JSON (`group list --available
/// --json`, schema 1). The optional bilingual fields (`name_en`,
/// `description_en`, `name_ar`, `description_ar`) are emitted only when
/// the catalog declares them — omitted, never `null`, when absent, the
/// same omit-if-absent convention as the serde structs'
/// `skip_serializing_if = "Option::is_none"`. Consumers fall back to
/// `name`/`description`.
fn available_group_json(g: &groups::GroupDefinition, installed: bool) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("id".to_string(), json!(g.id));
    obj.insert("name".to_string(), json!(g.name));
    obj.insert("description".to_string(), json!(g.description));
    for (key, value) in [
        ("name_en", &g.name_en),
        ("description_en", &g.description_en),
        ("name_ar", &g.name_ar),
        ("description_ar", &g.description_ar),
    ] {
        if let Some(value) = value {
            obj.insert(key.to_string(), json!(value));
        }
    }
    obj.insert("installed".to_string(), json!(installed));
    obj.insert("mandatory".to_string(), json!(g.mandatory));
    obj.insert("default".to_string(), json!(g.default));
    obj.insert("optional".to_string(), json!(g.optional));
    Value::Object(obj)
}

pub(crate) fn cmd_group_list(ctx: &Ctx, available: bool, json_out: bool) -> Result<()> {
    let installed = groups::membership::load_all(&ctx.root)?;

    if available {
        // `group list --available` is a read: the per-user cache fallback
        // keeps it working unprivileged on a fresh system.
        let (catalog, _, _) =
            open_group_catalog(ctx, false, fetch::RemoteCacheAccess::UserFallback)?;
        let installed_ids: std::collections::HashSet<&str> =
            installed.iter().map(|g| g.group_id.as_str()).collect();
        if json_out {
            let mut doc = json::document("group list");
            doc.insert(
                "groups".to_string(),
                Value::Array(
                    catalog
                        .groups
                        .iter()
                        .map(|g| available_group_json(g, installed_ids.contains(g.id.as_str())))
                        .collect(),
                ),
            );
            json::print_document(&Value::Object(doc));
            return Ok(());
        }
        let header = format!("{:<14}  {:<10}  {}", "ID", "Installed", "Name");
        println!("{header}");
        println!("{}", crate::presentation::table::separator(header.len()));
        for g in &catalog.groups {
            println!(
                "{:<14}  {:<10}  {}",
                g.id,
                if installed_ids.contains(g.id.as_str()) {
                    "yes"
                } else {
                    "no"
                },
                g.name
            );
        }
        return Ok(());
    }

    if json_out {
        let mut doc = json::document("group list");
        doc.insert(
            "groups".to_string(),
            Value::Array(
                installed
                    .iter()
                    .map(|g| {
                        json!({
                            "id": g.group_id,
                            "installed": true,
                            "installed_at": g.installed_at,
                            "source_repository": g.source_repository,
                            "packages": g.packages,
                        })
                    })
                    .collect(),
            ),
        );
        json::print_document(&Value::Object(doc));
        return Ok(());
    }
    if installed.is_empty() {
        crate::nawa_info!("no groups installed");
        return Ok(());
    }
    let header = format!("{:<14}  {:<10}  Packages", "ID", "Installed");
    println!("{header}");
    println!("{}", crate::presentation::table::separator(header.len()));
    for g in &installed {
        println!(
            "{:<14}  {:<10}  {}",
            g.group_id,
            crate::presentation::humanize::format_date(g.installed_at),
            g.packages.join(" ")
        );
    }
    Ok(())
}

pub(crate) fn cmd_group_info(ctx: &Ctx, id: &str, json_out: bool) -> Result<()> {
    groups::validate_group_id(id)?;
    let Some(g) = groups::membership::load(&ctx.root, id)? else {
        bail!("group {id} is not installed (install it with `nawa group install {id}`)");
    };
    let db = db::Db::new(&ctx.root);
    if json_out {
        let mut packages = Vec::new();
        for p in &g.packages {
            let entry = db.entry(p)?;
            packages.push(json!({
                "name": p,
                "installed": entry.is_some(),
                "version": entry.as_ref().map(|e| format!("{}-{}", e.version, e.rel)),
                "reason": entry.as_ref().map(|e| e.reason.clone()),
            }));
        }
        let mut doc = json::document("group info");
        doc.insert(
            "group".to_string(),
            json!({
                "id": g.group_id,
                "installed_at": g.installed_at,
                "source_repository": g.source_repository,
                "packages": packages,
            }),
        );
        json::print_document(&Value::Object(doc));
        return Ok(());
    }
    println!("Group:     {} ({})", g.group_id, g.packages.len());
    println!(
        "Installed: {}",
        crate::presentation::humanize::format_date(g.installed_at)
    );
    if !g.source_repository.is_empty() {
        println!("Source:    {}", g.source_repository);
    }
    println!();
    for p in &g.packages {
        let state = match db.entry(p)? {
            Some(e) => format!("{} ({})", e.version_full(), e.reason),
            None => "MISSING".to_string(),
        };
        println!(
            "  {:<24} {}",
            crate::presentation::table::truncate(p, 24),
            state
        );
    }
    Ok(())
}

pub(crate) fn cmd_group_install(
    ctx: &Ctx,
    id: &str,
    flags: &PlanFlags,
    with_optional: bool,
) -> Result<()> {
    groups::validate_group_id(id)?;
    // A dry-run group plan is a read; applying stays on the system cache.
    let cache_access = if flags.dry_run {
        fetch::RemoteCacheAccess::UserFallback
    } else {
        fetch::RemoteCacheAccess::SystemOnly
    };
    let (catalog, definition_revision, source_repository) =
        open_group_catalog(ctx, flags.allow_unsigned, cache_access)?;
    let definition = catalog
        .find(id)
        .cloned()
        .with_context(|| format!("the repository has no group named {id}"))?;
    let packages = definition.effective_packages(with_optional);
    if packages.is_empty() {
        bail!("group {id} has no packages selected for installation");
    }
    if let Some(existing) = groups::membership::load(&ctx.root, id)? {
        if existing.packages == packages {
            crate::nawa_info!("group {id} is already installed");
            return Ok(());
        }
        bail!(
            "group {id} is already installed with a different package selection; \
             remove it first with `nawa group remove {id}`, then install it again"
        );
    }
    crate::nawa_info!(
        "installing group {} — {}{}",
        definition.name,
        crate::presentation::humanize::plural(packages.len(), "package"),
        if with_optional {
            " (including optional)"
        } else {
            ""
        }
    );
    crate::commands::installing::cmd_install_with_why(
        ctx,
        &packages,
        flags,
        false,
        None,
        None,
        None,
        plan::Why::Group,
        Some(id),
    )?;
    if !flags.dry_run {
        let _lock = lock::acquire(&ctx.root, lock::Mode::Exclusive)?;
        let installed_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        groups::membership::save(
            &ctx.root,
            &groups::membership::MembershipRecord {
                schema: 1,
                group_id: id.to_string(),
                definition_revision,
                installed_at,
                source_repository,
                packages,
            },
        )?;
        crate::nawa_success!("group {id} installed");
    }
    Ok(())
}

pub(crate) fn cmd_group_remove(ctx: &Ctx, id: &str, yes: bool) -> Result<()> {
    groups::validate_group_id(id)?;
    let Some(record) = groups::membership::load(&ctx.root, id)? else {
        bail!("group {id} is not installed");
    };
    let db = db::Db::new(&ctx.root);
    let installed = db.installed()?;
    let installed_names: std::collections::BTreeSet<String> =
        installed.iter().map(|entry| entry.name.clone()).collect();
    let other_groups = groups::membership::group_owned_packages(&ctx.root, Some(id))?;
    let explicit: std::collections::BTreeSet<&str> = installed
        .iter()
        .filter(|entry| entry.reason == "explicit")
        .map(|entry| entry.name.as_str())
        .collect();
    let mut candidates: Vec<String> = record
        .packages
        .iter()
        .filter(|name| installed_names.contains(*name))
        .filter(|name| !other_groups.contains(*name) && !explicit.contains(name.as_str()))
        .filter(|name| !crate::domain::planning::removal::is_protected_package(name))
        .cloned()
        .collect();
    candidates = plan::removal_order(&candidates, &installed);
    let candidate_set: std::collections::BTreeSet<String> = candidates.iter().cloned().collect();
    candidates.retain(|package| {
        installed
            .iter()
            .filter(|entry| !candidate_set.contains(&entry.name))
            .all(|entry| {
                !entry.run.iter().any(|dependency| {
                    crate::domain::package::relations::depends_on(dependency, package)
                })
            })
    });

    crate::nawa_info!("removing group {} (membership record)", id);
    for package in &candidates {
        println!("  remove {package}");
    }
    if !candidates.is_empty() {
        confirm::confirm(
            &format!(
                "nawa: remove {} of group {id}?",
                crate::presentation::humanize::plural(candidates.len(), "package")
            ),
            yes,
        )?;
    }

    let mut op = transaction::begin_operation(
        &ctx.root,
        transaction::OperationCommand::GroupRemove,
        &[id.to_string()],
        &[],
    )?;
    op.record_group(id);
    let mut failure: Option<anyhow::Error> = None;
    for package in &candidates {
        let before = db.entry(package)?;
        let (step_no, file_journal) = {
            let mut recorder = op.recorder();
            let step_no = recorder.step_intent(
                package,
                transaction::history::StepAction::Remove,
                before.as_ref(),
                None,
                before
                    .as_ref()
                    .map(|entry| entry.artifact_sha256.as_str())
                    .unwrap_or(""),
            )?;
            (
                step_no,
                install::FileJournalId::for_step(recorder.tx(), step_no),
            )
        };
        let result = install::remove_package_with_linked(package, &ctx.root, false, file_journal);
        {
            let mut recorder = op.recorder();
            install::record_remove_outcome(
                &mut recorder,
                &ctx.root,
                step_no,
                package,
                transaction::history::StepAction::Remove,
                before.as_ref(),
                "group-remove",
                &result,
            )?;
        }
        if let Err(error) = result {
            failure = Some(error);
            break;
        }
    }
    match failure {
        Some(error) => {
            op.finish(Some(&error))?;
            Err(error)
        }
        None => {
            // Persist history first. A retry can safely clean up membership if
            // interruption happens between the two durable operations.
            op.finish(None)?;
            groups::membership::remove_membership(&ctx.root, id)?;
            crate::nawa_info!(
                "group {id} removed ({})",
                crate::presentation::humanize::plural(candidates.len(), "package")
            );
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn definition(bilingual: bool) -> groups::GroupDefinition {
        let raw = if bilingual {
            r#"
[[group]]
schema = 1
id = "dev"
name = "Development"
description = "Compilers and build tools"
name_en = "Development"
description_en = "Compilers and build tools"
name_ar = "التطوير"
description_ar = "المترجمات وأدوات البناء"
mandatory = ["git"]
default = ["cmake"]
optional = ["gdb"]
"#
        } else {
            r#"
[[group]]
schema = 1
id = "dev"
name = "Development"
description = "Compilers and build tools"
mandatory = ["git"]
default = ["cmake"]
optional = ["gdb"]
"#
        };
        groups::GroupCatalog::from_toml(raw)
            .unwrap()
            .groups
            .into_iter()
            .next()
            .unwrap()
    }

    #[test]
    fn available_group_json_emits_bilingual_fields_when_present() {
        let value = available_group_json(&definition(true), true);
        assert_eq!(value["id"], "dev");
        assert_eq!(value["name"], "Development");
        assert_eq!(value["description"], "Compilers and build tools");
        assert_eq!(value["name_en"], "Development");
        assert_eq!(value["description_en"], "Compilers and build tools");
        assert_eq!(value["name_ar"], "التطوير");
        assert_eq!(value["description_ar"], "المترجمات وأدوات البناء");
        assert_eq!(value["installed"], true);
        assert_eq!(value["mandatory"], json!(["git"]));
        assert_eq!(value["default"], json!(["cmake"]));
        assert_eq!(value["optional"], json!(["gdb"]));
    }

    #[test]
    fn available_group_json_omits_bilingual_fields_when_absent() {
        // Old catalogs (no bilingual fields) keep the exact pre-existing
        // shape: the fields are omitted, not emitted as null.
        let value = available_group_json(&definition(false), false);
        let obj = value.as_object().unwrap();
        for key in ["name_en", "description_en", "name_ar", "description_ar"] {
            assert!(!obj.contains_key(key), "{key} must be omitted, got {value}");
        }
        assert_eq!(value["name"], "Development");
        assert_eq!(value["installed"], false);
    }
}
