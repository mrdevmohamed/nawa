//! Historical undo (roadmap §5.9): a compensating transaction, not time
//! travel. Every required artifact is resolved and re-verified BEFORE the
//! first package mutation; a package changed by a later operation conflicts
//! and fails the whole preflight rather than silently performing a partial
//! undo.

use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::path::Path;

use crate::transaction::history::{PackageState, StepAction, TransactionRecord, TxStatus};

/// What undo will do to one package.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum UndoAction {
    /// The transaction installed it (and nothing needed it before): remove.
    Remove,
    /// The transaction upgraded/downgraded/reinstalled it: restore the exact
    /// previous artifact.
    RestorePrevious { digest: String },
    /// The transaction removed it: reinstall the recorded artifact.
    Reinstall { digest: String },
    /// The step never committed: nothing to compensate.
    // No plan step constructs this today (a no-op step is simply absent);
    // kept so the action set stays complete for a plan that records one.
    #[allow(dead_code)]
    Nothing,
}

/// One planned compensation.
#[derive(Debug, Clone)]
pub(crate) struct UndoStep {
    pub package: String,
    pub action: UndoAction,
    /// The before-state recorded by the original transaction.
    pub before: Option<PackageState>,
    /// The after-state recorded by the original transaction (what undo
    /// expects to find on disk right now).
    // Recorded for the history entry; the conflict check reads the
    // history record's after-state, never this snapshot.
    #[allow(dead_code)]
    pub after: Option<PackageState>,
    /// Reason to restore (from the before-state).
    pub reason: String,
}

/// A fully preflighted undo plan.
#[derive(Debug)]
pub(crate) struct UndoPlan {
    pub original_id: u64,
    pub steps: Vec<UndoStep>,
}

/// Build the undo plan for transaction `id` against the current database.
/// Every package the transaction changed is compared with its after-state;
/// a mismatch (later operation touched it) is a conflict. All required
/// archive objects are located and digest-verified here, before any
/// mutation. Must be called while holding the exclusive db lock.
pub(crate) fn plan_undo(root: &Path, id: u64) -> Result<UndoPlan> {
    let record = load_undoable_record(root, id)?;
    let committed: Vec<&crate::transaction::history::PackageChange> = record
        .package_changes
        .iter()
        .filter(|c| c.status == "committed" || c.status == "committed-hook-failed")
        .collect();
    if committed.is_empty() {
        bail!("transaction {id} has no committed package changes to compensate");
    }

    let db = crate::adapters::db::Db::new(root);
    let prior_undos: Vec<_> = crate::transaction::history::list_records(root)?
        .into_iter()
        .filter(|candidate| candidate.undoes == Some(id))
        .collect();
    let mut steps = Vec::new();
    for change in &committed {
        if let Some(step) = plan_step(root, &db, id, change, &prior_undos)? {
            steps.push(step);
        }
    }
    if steps.is_empty() {
        bail!("transaction {id} has no compensable package changes");
    }
    let ordered = order_steps(&db, steps)?;
    Ok(UndoPlan {
        original_id: id,
        steps: ordered,
    })
}

/// Load transaction `id` and check it can be undone at all: a supported
/// schema, a completed/partial/undone status and no earlier successful undo.
fn load_undoable_record(root: &Path, id: u64) -> Result<TransactionRecord> {
    let record: TransactionRecord = crate::transaction::history::load_record(root, id)?;
    if record.schema != crate::transaction::history::SCHEMA_VERSION {
        bail!("transaction {id} uses unsupported schema {}", record.schema);
    }
    let status = record.status()?;
    if !matches!(
        status,
        TxStatus::Completed | TxStatus::Partial | TxStatus::Undone
    ) {
        bail!(
            "transaction {id} is {} — only completed or partial operations can be undone",
            status.as_str()
        );
    }
    if let Some(by) = record.undone_by {
        bail!("transaction {id} was already undone by transaction {by}");
    }
    for undo in crate::transaction::history::list_records(root)? {
        if undo.undoes == Some(id)
            && crate::transaction::history::undo_restored_original(root, id, undo.id)?
        {
            bail!(
                "transaction {id} was already undone by transaction {}",
                undo.id
            );
        }
    }
    Ok(record)
}

/// The undo step for one committed package change, or `None` when a previous
/// partial undo already restored it. Fails on a conflict with a later
/// operation and when the archived original cannot be verified.
fn plan_step(
    root: &Path,
    db: &crate::adapters::db::Db,
    id: u64,
    change: &crate::transaction::history::PackageChange,
    prior_undos: &[TransactionRecord],
) -> Result<Option<UndoStep>> {
    let current = db.entry(&change.name)?;
    let was_compensated = prior_undos.iter().any(|undo| {
        undo.package_changes.iter().any(|step| {
            step.name == change.name
                && (step.status == "committed" || step.status == "committed-hook-failed")
        })
    });
    if was_compensated {
        let desired_before = change.before.clone().unwrap_or(PackageState::absent());
        let already_at_before = if desired_before.is_installed() {
            current
                .as_ref()
                .is_some_and(|entry| desired_before.matches_entry(entry))
        } else {
            current.is_none()
        };
        if already_at_before {
            // A previous partial undo committed this compensation. Do not
            // compare it against the original after-state or apply it twice.
            return Ok(None);
        }
    }
    // optimistic concurrency (roadmap §5.9): the current state must still
    // correspond to the after-state this transaction created
    let after = change.after.clone().unwrap_or(PackageState::absent());
    match (&current, after.is_installed()) {
        (Some(cur), true) if !after.matches_entry(cur) => bail!(
            "conflict: `{}` was changed by a later operation (now {}-{}), \
             but transaction {id} left it at {} — refusing to undo",
            change.name,
            cur.version,
            cur.rel,
            after.version.clone().unwrap_or_default()
        ),
        (None, true) => bail!(
            "conflict: `{}` is no longer installed, so transaction {id}'s \
             result has been superseded — refusing to undo",
            change.name
        ),
        (Some(_), false) => bail!(
            "conflict: `{}` is installed although transaction {id} removed it — \
             refusing to undo",
            change.name
        ),
        _ => {}
    }
    let before = change.before.clone().unwrap_or(PackageState::absent());
    let action = if !before.is_installed() {
        // the transaction installed it new
        // (a removal below rechecks current reverse dependencies)
        UndoAction::Remove
    } else if before.artifact_sha256.is_empty() {
        bail!(
            "transaction {id} records no artifact digest for the previous \
             version of `{}` (legacy record) — cannot restore exact bytes; \
             use `nawa rollback {name}` instead",
            change.name,
            name = change.name
        );
    } else if after.is_installed() {
        UndoAction::RestorePrevious {
            digest: before.artifact_sha256.clone(),
        }
    } else {
        UndoAction::Reinstall {
            digest: before.artifact_sha256.clone(),
        }
    };
    // Undoing an install must never remove a protected package
    // (nawa/glibc) or anything one of them requires.
    if matches!(action, UndoAction::Remove) {
        if let Some(refusal) = crate::application::features::package::plan::removal_refusal(
            std::slice::from_ref(&change.name),
            &db.installed()?,
        ) {
            bail!("cannot undo transaction {id}: {refusal}");
        }
    }
    let before_snapshot = before.clone();
    // preflight every required archive object right here, before the
    // first mutation (roadmap §5.9 step 8)
    if let UndoAction::RestorePrevious { digest } | UndoAction::Reinstall { digest } = &action {
        crate::adapters::artifact::verify_stored(root, digest).with_context(|| {
            format!(
                "cannot undo transaction {id}: the archived original of `{}` \
                 is missing or fails verification",
                change.name
            )
        })?;
    }
    Ok(Some(UndoStep {
        package: change.name.clone(),
        action,
        before: Some(before_snapshot),
        after: Some(after),
        reason: before.reason.clone(),
    }))
}

/// Preserve dependency-first order for upgrades. Undoing removals
/// reinstalls dependencies first (reverse original removal order).
/// Undoing new installs removes dependents first using the shared planner.
fn order_steps(db: &crate::adapters::db::Db, steps: Vec<UndoStep>) -> Result<Vec<UndoStep>> {
    let mut restore_previous = Vec::new();
    let mut reinstall = Vec::new();
    let mut remove = Vec::new();
    for step in steps {
        match &step.action {
            UndoAction::RestorePrevious { .. } => restore_previous.push(step),
            UndoAction::Reinstall { .. } => reinstall.push(step),
            UndoAction::Remove => remove.push(step),
            UndoAction::Nothing => {}
        }
    }
    reinstall.reverse();
    let installed = db.installed()?;
    let names: Vec<String> = remove.iter().map(|step| step.package.clone()).collect();
    let ordered_names =
        crate::application::features::package::plan::removal_order(&names, &installed);
    let mut by_name: BTreeMap<String, UndoStep> = remove
        .into_iter()
        .map(|step| (step.package.clone(), step))
        .collect();
    let mut ordered = restore_previous;
    ordered.extend(reinstall);
    for name in ordered_names {
        if let Some(step) = by_name.remove(&name) {
            ordered.push(step);
        }
    }
    ordered.extend(by_name.into_values());
    Ok(ordered)
}

/// Apply a preflighted undo plan through the ordinary installer/remover.
/// Each step rechecks its preconditions under the exclusive db lock right
/// before mutating. Returns the per-step outcomes for the history record.
pub(crate) struct AppliedStep {
    pub package: String,
    // Recorded for the history entry; callers only check `committed`
    // (and `package` for the failure list).
    #[allow(dead_code)]
    pub action: StepAction,
    pub committed: bool,
    // Recorded for the history entry; the failure message is reported
    // from the local at the call site, never read back from this field.
    #[allow(dead_code)]
    pub failure: Option<String>,
}

#[cfg(test)]
pub(crate) fn apply_undo(
    root: &Path,
    plan: &UndoPlan,
    recorder: &mut crate::transaction::context::RecorderHandle<'_>,
    force: bool,
) -> Result<Vec<AppliedStep>> {
    apply_undo_with_allow_unsigned(root, plan, recorder, force, false)
}

/// [`apply_undo`] with the operator's explicit `--allow-unsigned`
/// decision, required only to restore an object that has a recorded
/// digest but no provenance record (nothing says how its bytes were
/// ever authenticated — review finding #5).
pub(crate) fn apply_undo_with_allow_unsigned(
    root: &Path,
    plan: &UndoPlan,
    recorder: &mut crate::transaction::context::RecorderHandle<'_>,
    force: bool,
    allow_unsigned: bool,
) -> Result<Vec<AppliedStep>> {
    let db = crate::adapters::db::Db::new(root);
    let mut applied = Vec::new();
    for step in &plan.steps {
        let before_entry = db.entry(&step.package)?;
        let (action, target) = match &step.action {
            UndoAction::Nothing => (
                StepAction::Reinstall,
                before_entry.as_ref().map(PackageState::from_entry),
            ),
            UndoAction::Remove => (StepAction::Remove, None),
            UndoAction::RestorePrevious { .. } | UndoAction::Reinstall { .. } => {
                (StepAction::Restore, step.before.clone())
            }
        };
        let target_digest = target
            .as_ref()
            .map(|state| state.artifact_sha256.as_str())
            .unwrap_or("");
        // WAL must be durable before touching package files or the database.
        let step_no = recorder.step_intent_state(
            &step.package,
            action,
            before_entry.as_ref(),
            target.as_ref(),
            target_digest,
        )?;
        let file_journal = crate::install::FileJournalId::for_step(recorder.tx(), step_no);
        let (mut status, mut failure, mut hook) = (true, None, None);
        match &step.action {
            UndoAction::Nothing => {}
            UndoAction::Remove => {
                let dependents: Vec<String> = db
                    .installed()?
                    .into_iter()
                    .filter(|entry| {
                        entry.name != step.package
                            && entry
                                .run
                                .iter()
                                .any(|dependency| dependency == &step.package)
                    })
                    .map(|entry| entry.name)
                    .collect();
                if !dependents.is_empty() && !force {
                    status = false;
                    failure = Some(format!("still required by {}", dependents.join(", ")));
                } else if let Err(error) = crate::install::remove_package_with_linked(
                    &step.package,
                    root,
                    force,
                    file_journal,
                ) {
                    failure = Some(format!("{error:#}"));
                    if before_entry.is_some() && db.entry(&step.package)?.is_none() {
                        status = true;
                        hook = Some("failed".to_string());
                    } else {
                        status = false;
                    }
                }
            }
            UndoAction::RestorePrevious { digest } | UndoAction::Reinstall { digest } => {
                if let Err(error) = crate::adapters::artifact::verify_stored(root, digest)
                    .map_err(|error| anyhow::anyhow!("object verification failed: {error:#}"))
                    .and_then(|object| {
                        let reason = crate::adapters::db::InstallReason::parse(&step.reason)
                            .unwrap_or(crate::adapters::db::InstallReason::Explicit);
                        restore_object(root, &object, digest, reason, file_journal, allow_unsigned)
                    })
                {
                    failure = Some(format!("{error:#}"));
                    let current = db.entry(&step.package)?;
                    if target.as_ref().is_some_and(|expected| {
                        current
                            .as_ref()
                            .is_some_and(|entry| expected.matches_entry(entry))
                    }) {
                        status = true;
                        hook = Some("failed".to_string());
                    } else {
                        status = false;
                    }
                }
            }
        }
        let after_entry = db.entry(&step.package)?;
        let step_status = if !status {
            crate::transaction::history::StepStatus::Failed
        } else if hook.is_some() {
            crate::transaction::history::StepStatus::CommittedHookFailed
        } else {
            crate::transaction::history::StepStatus::Committed
        };
        recorder.step_result(
            step_no,
            &step.package,
            action,
            step_status,
            before_entry.as_ref(),
            after_entry.as_ref(),
            "history-undo",
            failure.clone(),
            hook,
        )?;
        applied.push(AppliedStep {
            package: step.package.clone(),
            action,
            committed: status,
            failure,
        });
    }
    let failed: Vec<String> = applied
        .iter()
        .filter(|step| !step.committed)
        .map(|step| step.package.clone())
        .collect();
    if !failed.is_empty() {
        bail!("undo of transaction {} partially failed for: {} (completed steps remain in effect and are recorded)",
            plan.original_id, failed.join(", "));
    }
    Ok(applied)
}

/// Restore one object through the installer, honouring the recorded
/// authentication kind (roadmap §4.7 rules apply here too). The exact
/// bytes are pinned by digest and the recorded authentication is carried
/// through, so provenance is never downgraded by re-running the
/// standalone-archive policy. An object with no provenance record is
/// refused unless the operator explicitly passed --allow-unsigned; an
/// unknown authentication kind is always refused.
fn restore_object(
    root: &Path,
    object: &Path,
    digest: &str,
    reason: crate::adapters::db::InstallReason,
    file_journal: Option<crate::install::FileJournalId>,
    allow_unsigned: bool,
) -> Result<()> {
    let opts = crate::install::InstallOpts {
        force: false,
        allow_unsigned: false,
        key: None,
        reason,
        pinned_sha: None,
        file_journal,
    };
    let prov = crate::adapters::artifact::load_provenance(root, digest)?;
    match prov.as_ref().map(|p| p.authentication.as_str()) {
        Some("signed-index") => {
            crate::install::verify_retained_index_proof(root, digest)?;
            crate::install::install_archive_from_index_proof(
                object,
                root,
                opts,
                crate::install::IndexProofOpts {
                    expected_sha256: digest,
                    proof: None,
                },
            )?;
            Ok(())
        }
        Some("detached-signature") => {
            crate::install::verify_retained_detached_proof(root, digest)?;
            crate::install::install_archive_verified(
                object,
                root,
                opts,
                digest,
                crate::install::InstallAuth::Detached { trusted: true },
            )?;
            Ok(())
        }
        Some("local-build") => {
            crate::install::install_archive_verified(
                object,
                root,
                opts,
                digest,
                crate::install::InstallAuth::LocalBuild,
            )?;
            Ok(())
        }
        Some("unsigned-bootstrap") => {
            // Recorded as accepted unauthenticated at install time (an
            // explicit --allow-unsigned then); restoring the exact
            // pinned bytes introduces nothing new.
            crate::install::install_archive_verified(
                object,
                root,
                opts,
                digest,
                crate::install::InstallAuth::Detached { trusted: false },
            )?;
            Ok(())
        }
        None => {
            if !allow_unsigned {
                bail!(
                    "no provenance record for artifact {digest} — undo refused\n(pass --allow-unsigned to restore it unauthenticated)"
                );
            }
            crate::nawa_warn!(
                "restoring artifact {digest} with no provenance record because --allow-unsigned was specified"
            );
            crate::install::install_archive_verified(
                object,
                root,
                opts,
                digest,
                crate::install::InstallAuth::Detached { trusted: false },
            )?;
            Ok(())
        }
        Some(other) => bail!("unsupported provenance authentication {other:?}"),
    }
}

/// `nawa history undo <ID>`: plan, confirm, then apply as a new transaction
/// linked to the original. Returns Ok(()) even when the user declined.
pub(crate) fn history_undo(root: &Path, id: u64, yes: bool, allow_unsigned: bool) -> Result<()> {
    // main::run owns the exclusive database lock for history commands.
    // A second flock on another open file description would deadlock here.
    let plan = plan_undo(root, id)?;
    crate::nawa_info!(
        "undoing transaction {id} ({}) — compensating steps:",
        plan.steps.len()
    );
    for step in &plan.steps {
        match &step.action {
            UndoAction::Remove => println!("  remove     {}", step.package),
            UndoAction::RestorePrevious { .. } => println!(
                "  restore    {} to {}",
                step.package,
                step.before
                    .as_ref()
                    .and_then(|b| b.version.clone())
                    .unwrap_or_default()
            ),
            UndoAction::Reinstall { .. } => println!(
                "  reinstall  {} ({})",
                step.package,
                step.before
                    .as_ref()
                    .and_then(|b| b.version.clone())
                    .unwrap_or_default()
            ),
            UndoAction::Nothing => {}
        }
    }
    crate::nawa_note!("package hooks and other external side effects are not reversed");
    if !yes {
        crate::presentation::confirm::confirm(&format!("nawa: undo transaction {id}?"), false)?;
    }
    let mut op = crate::transaction::context::begin_operation(
        root,
        crate::transaction::context::OperationCommand::HistoryUndo,
        &[],
        &[],
    )?;
    op.link_undo(id)?;
    let undo_id = op.tx().expect("history undo always records a transaction");
    let result = {
        let mut recorder = op.recorder();
        apply_undo_with_allow_unsigned(root, &plan, &mut recorder, false, allow_unsigned)
    };
    match result {
        Ok(_) => {
            op.finish(None)?;
            crate::transaction::history::mark_undone_by(root, id, undo_id)?;
            crate::nawa_info!("transaction {id} undone (recorded as transaction {undo_id})");
            Ok(())
        }
        Err(error) => {
            op.finish(Some(&error))?;
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::db::Db;
    use crate::testutil::{entry, tmpdir};
    use crate::transaction::context::{begin_operation, OperationCommand};
    use crate::transaction::history::{PackageChange, PackageState, StepStatus, SCHEMA_VERSION};
    use std::path::PathBuf;

    fn make_pkg(dir: &Path, name: &str, version: &str, body: &[u8]) -> PathBuf {
        let staging = dir.join(format!("st-{name}-{version}"));
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("bin"), body).unwrap();
        let pkginfo = format!(
            "pkgname = {name}\npkgver = {version}\npkgrel = 1\narch = any\nrundeps = \nsize = 1\n"
        );
        let out = dir.join(format!("{name}-{version}-1.nawa.tar.zst"));
        crate::adapters::archive::create(&staging, &pkginfo, &out).unwrap();
        out
    }

    #[test]
    fn undo_of_install_removes_dependents_before_their_dependencies() {
        let base = tmpdir("dependency-order");
        let root = base.join("root");
        let zlib = entry("zlib", "1.0", &"a".repeat(64));
        let mut curl = entry("curl", "1.0", &"b".repeat(64));
        curl.run = vec!["zlib".to_string()];
        let db = Db::new(&root);
        db.add(&zlib, &[], &Default::default()).unwrap();
        db.add(&curl, &[], &Default::default()).unwrap();
        let record = crate::transaction::history::TransactionRecord {
            schema: SCHEMA_VERSION,
            id: 1,
            command: "install".into(),
            status: "completed".into(),
            started_at: 1,
            finished_at: Some(2),
            duration_seconds: Some(1),
            initiated_by: "uid:0".into(),
            requested_packages: vec!["curl".into()],
            repository_ids: vec![],
            package_changes: vec![
                PackageChange {
                    name: "zlib".into(),
                    action: "install".into(),
                    status: "committed".into(),
                    before: None,
                    after: Some(PackageState::from_entry(&zlib)),
                    source: "local-build".into(),
                    failure: None,
                    hook: None,
                },
                PackageChange {
                    name: "curl".into(),
                    action: "install".into(),
                    status: "committed".into(),
                    before: None,
                    after: Some(PackageState::from_entry(&curl)),
                    source: "local-build".into(),
                    failure: None,
                    hook: None,
                },
            ],
            undone_by: None,
            undoes: None,
            groups: vec![],
        };
        crate::transaction::history::write_record(&root, &record).unwrap();
        let plan = plan_undo(&root, 1).unwrap();
        assert_eq!(
            plan.steps
                .iter()
                .map(|step| step.package.as_str())
                .collect::<Vec<_>>(),
            vec!["curl", "zlib"]
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn undo_refuses_to_remove_protected_package() {
        let base = tmpdir("protected-undo");
        let root = base.join("root");
        let glibc = entry("glibc", "2.40", &"c".repeat(64));
        Db::new(&root)
            .add(&glibc, &[], &Default::default())
            .unwrap();
        let record = crate::transaction::history::TransactionRecord {
            schema: SCHEMA_VERSION,
            id: 1,
            command: "install".into(),
            status: "completed".into(),
            started_at: 1,
            finished_at: Some(2),
            duration_seconds: Some(1),
            initiated_by: "uid:0".into(),
            requested_packages: vec!["glibc".into()],
            repository_ids: vec![],
            package_changes: vec![PackageChange {
                name: "glibc".into(),
                action: "install".into(),
                status: "committed".into(),
                before: None,
                after: Some(PackageState::from_entry(&glibc)),
                source: "local-build".into(),
                failure: None,
                hook: None,
            }],
            undone_by: None,
            undoes: None,
            groups: vec![],
        };
        crate::transaction::history::write_record(&root, &record).unwrap();
        let err = plan_undo(&root, 1).unwrap_err();
        assert!(
            format!("{err:#}").contains("protected core package `glibc`"),
            "{err:#}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn undo_refuses_when_dependency_was_promoted_to_explicit_install() {
        let base = tmpdir("reason-changed");
        let root = base.join("root");
        let digest = "a".repeat(64);

        // The recorded transaction installed the package explicitly.
        let after = entry("demo", "1.0", &digest);
        crate::adapters::db::Db::new(&root)
            .add(&after, &[], &Default::default())
            .unwrap();

        let record = crate::transaction::history::TransactionRecord {
            schema: SCHEMA_VERSION,
            id: 1,
            command: "install".into(),
            status: "completed".into(),
            started_at: 1,
            finished_at: Some(2),
            duration_seconds: Some(1),
            initiated_by: "uid:0".into(),
            requested_packages: vec!["demo".into()],
            repository_ids: vec![],
            package_changes: vec![PackageChange {
                name: "demo".into(),
                action: "install".into(),
                status: "committed".into(),
                before: None,
                after: Some(PackageState::from_entry(&after)),
                source: "local-build".into(),
                failure: None,
                hook: None,
            }],
            undone_by: None,
            undoes: None,
            groups: vec![],
        };
        crate::transaction::history::write_record(&root, &record).unwrap();

        // A later operation changes only the reason, not version or bytes.
        let mut promoted = entry("demo", "1.0", &digest);
        promoted.reason = "dependency".into();
        Db::new(&root)
            .add(&promoted, &[], &Default::default())
            .unwrap();

        let error = plan_undo(&root, 1).unwrap_err();
        assert!(
            format!("{error:#}").contains("conflict"),
            "reason-only changes must block stale undo: {error:#}"
        );
        let current = Db::new(&root).entry("demo").unwrap().unwrap();
        assert_eq!(current.reason, "dependency");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn partial_undo_can_resume_without_replaying_committed_steps() {
        let base = tmpdir("resume-partial");
        let root = base.join("root");
        let zlib = entry("zlib", "1.0", &"a".repeat(64));
        let mut curl = entry("curl", "1.0", &"b".repeat(64));
        curl.run = vec!["zlib".to_string()];
        let db = Db::new(&root);
        db.add(&zlib, &[], &Default::default()).unwrap();
        db.add(&curl, &[], &Default::default()).unwrap();
        let original = crate::transaction::history::TransactionRecord {
            schema: SCHEMA_VERSION,
            id: 1,
            command: "install".into(),
            status: "completed".into(),
            started_at: 1,
            finished_at: Some(2),
            duration_seconds: Some(1),
            initiated_by: "uid:0".into(),
            requested_packages: vec!["curl".into()],
            repository_ids: vec![],
            package_changes: vec![
                PackageChange {
                    name: "zlib".into(),
                    action: "install".into(),
                    status: "committed".into(),
                    before: None,
                    after: Some(PackageState::from_entry(&zlib)),
                    source: "local-build".into(),
                    failure: None,
                    hook: None,
                },
                PackageChange {
                    name: "curl".into(),
                    action: "install".into(),
                    status: "committed".into(),
                    before: None,
                    after: Some(PackageState::from_entry(&curl)),
                    source: "local-build".into(),
                    failure: None,
                    hook: None,
                },
            ],
            undone_by: None,
            undoes: None,
            groups: vec![],
        };
        crate::transaction::history::write_record(&root, &original).unwrap();

        // Simulate a first undo that removed curl and then failed before zlib.
        crate::adapters::db::Db::new(&root)
            .remove_record("curl")
            .unwrap();
        crate::transaction::history::write_record(
            &root,
            &crate::transaction::history::TransactionRecord {
                schema: SCHEMA_VERSION,
                id: 2,
                command: "history-undo".into(),
                status: "partial".into(),
                started_at: 3,
                finished_at: Some(4),
                duration_seconds: Some(1),
                initiated_by: "uid:0".into(),
                requested_packages: vec![],
                repository_ids: vec![],
                package_changes: vec![PackageChange {
                    name: "curl".into(),
                    action: "remove".into(),
                    status: "committed".into(),
                    before: Some(PackageState::from_entry(&curl)),
                    after: None,
                    source: "history-undo".into(),
                    failure: None,
                    hook: None,
                }],
                undone_by: None,
                undoes: Some(1),
                groups: vec![],
            },
        )
        .unwrap();

        let plan = plan_undo(&root, 1).unwrap();
        assert_eq!(plan.steps.len(), 1);
        assert_eq!(plan.steps[0].package, "zlib");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn undo_of_install_removes_the_package() {
        let base = tmpdir("rm");
        let root = base.join("root");
        let v1 = make_pkg(&base, "demo", "1.0", b"one");
        crate::install::install_archive(
            &v1,
            &root,
            false,
            true,
            None,
            crate::adapters::db::InstallReason::Explicit,
        )
        .unwrap();
        let digest = crate::fetch::sha256_of_file(&v1).unwrap();
        let db = Db::new(&root);
        let installed = db.entry("demo").unwrap().unwrap();

        // synthesize the transaction record for that install
        let mut op =
            begin_operation(&root, OperationCommand::Install, &["demo".to_string()], &[]).unwrap();
        {
            let mut rec = op.recorder();
            let step = rec
                .step_intent("demo", StepAction::Install, None, Some(&installed), &digest)
                .unwrap();
            rec.step_result(
                step,
                "demo",
                StepAction::Install,
                StepStatus::Committed,
                None,
                Some(&installed),
                "local-build",
                None,
                None,
            )
            .unwrap();
        }
        op.finish(None).unwrap();
        let tx = crate::transaction::history::list_records(&root)
            .unwrap()
            .last()
            .unwrap()
            .id;

        let plan = plan_undo(&root, tx).unwrap();
        assert_eq!(plan.steps.len(), 1);
        assert!(matches!(plan.steps[0].action, UndoAction::Remove));

        let mut op = begin_operation(&root, OperationCommand::HistoryUndo, &[], &[]).unwrap();
        op.link_undo(tx).unwrap();
        let undo_id = op.tx().unwrap();
        {
            let mut rec = op.recorder();
            apply_undo(&root, &plan, &mut rec, false).unwrap();
        }
        op.finish(None).unwrap();
        crate::transaction::history::mark_undone_by(&root, tx, undo_id).unwrap();

        assert!(
            Db::new(&root).entry("demo").unwrap().is_none(),
            "package removed"
        );
        let original = crate::transaction::history::load_record(&root, tx).unwrap();
        assert_eq!(original.undone_by, Some(tx + 1));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn undo_of_removed_dependency_preserves_original_install_reason() {
        let base = tmpdir("removed-dependency-reason");
        let root = base.join("root");
        let archive = make_pkg(&base, "demo", "1.0", b"dependency package");
        crate::install::install_archive(
            &archive,
            &root,
            false,
            true,
            None,
            crate::adapters::db::InstallReason::Dependency,
        )
        .unwrap();
        let before = Db::new(&root).entry("demo").unwrap().unwrap();
        assert_eq!(before.reason, "dependency");
        crate::install::remove_package_with("demo", &root, false).unwrap();

        let original = crate::transaction::history::TransactionRecord {
            schema: SCHEMA_VERSION,
            id: 1,
            command: "remove".into(),
            status: "completed".into(),
            started_at: 1,
            finished_at: Some(2),
            duration_seconds: Some(1),
            initiated_by: "uid:0".into(),
            requested_packages: vec!["demo".into()],
            repository_ids: vec![],
            package_changes: vec![PackageChange {
                name: "demo".into(),
                action: "remove".into(),
                status: "committed".into(),
                before: Some(PackageState::from_entry(&before)),
                after: None,
                source: "remove".into(),
                failure: None,
                hook: None,
            }],
            undone_by: None,
            undoes: None,
            groups: vec![],
        };
        crate::transaction::history::write_record(&root, &original).unwrap();

        let plan = plan_undo(&root, 1).unwrap();
        assert!(matches!(plan.steps[0].action, UndoAction::Reinstall { .. }));
        let mut op = begin_operation(&root, OperationCommand::HistoryUndo, &[], &[]).unwrap();
        {
            let mut recorder = op.recorder();
            apply_undo(&root, &plan, &mut recorder, false).unwrap();
        }
        op.finish(None).unwrap();
        let restored = Db::new(&root).entry("demo").unwrap().unwrap();
        assert_eq!(restored.reason, "dependency");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn undo_of_upgrade_restores_previous_artifact() {
        let base = tmpdir("upg");
        let root = base.join("root");
        let v1 = make_pkg(&base, "demo", "1.0", b"one");
        let v2 = make_pkg(&base, "demo", "2.0", b"two");
        crate::install::install_archive(
            &v1,
            &root,
            false,
            true,
            None,
            crate::adapters::db::InstallReason::Explicit,
        )
        .unwrap();
        let before = Db::new(&root).entry("demo").unwrap().unwrap();
        crate::install::install_archive(
            &v2,
            &root,
            false,
            true,
            None,
            crate::adapters::db::InstallReason::Explicit,
        )
        .unwrap();
        let after = Db::new(&root).entry("demo").unwrap().unwrap();

        let mut op = begin_operation(&root, OperationCommand::Upgrade, &[], &[]).unwrap();
        {
            let mut rec = op.recorder();
            let step = rec
                .step_intent(
                    "demo",
                    StepAction::Upgrade,
                    Some(&before),
                    Some(&after),
                    &after.artifact_sha256,
                )
                .unwrap();
            rec.step_result(
                step,
                "demo",
                StepAction::Upgrade,
                StepStatus::Committed,
                Some(&before),
                Some(&after),
                "local-build",
                None,
                None,
            )
            .unwrap();
        }
        op.finish(None).unwrap();
        let tx = crate::transaction::history::list_records(&root)
            .unwrap()
            .last()
            .unwrap()
            .id;

        let plan = plan_undo(&root, tx).unwrap();
        match &plan.steps[0].action {
            UndoAction::RestorePrevious { digest } => assert_eq!(*digest, before.artifact_sha256),
            other => panic!("expected RestorePrevious, got {other:?}"),
        }
        let mut op = begin_operation(&root, OperationCommand::HistoryUndo, &[], &[]).unwrap();
        let mut rec = op.recorder();
        apply_undo(&root, &plan, &mut rec, false).unwrap();
        op.finish(None).unwrap();
        assert_eq!(
            Db::new(&root).entry("demo").unwrap().unwrap().version,
            "1.0"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn superseded_package_refuses_undo() {
        let base = tmpdir("superseded");
        let root = base.join("root");
        let v1 = make_pkg(&base, "demo", "1.0", b"one");
        let v2 = make_pkg(&base, "demo", "2.0", b"two");
        let v3 = make_pkg(&base, "demo", "3.0", b"three");
        crate::install::install_archive(
            &v1,
            &root,
            false,
            true,
            None,
            crate::adapters::db::InstallReason::Explicit,
        )
        .unwrap();
        let b1 = Db::new(&root).entry("demo").unwrap().unwrap();
        crate::install::install_archive(
            &v2,
            &root,
            false,
            true,
            None,
            crate::adapters::db::InstallReason::Explicit,
        )
        .unwrap();
        let b2 = Db::new(&root).entry("demo").unwrap().unwrap();

        // transaction 1: upgrade 1.0 -> 2.0
        let mut op = begin_operation(&root, OperationCommand::Upgrade, &[], &[]).unwrap();
        {
            let mut rec = op.recorder();
            let step = rec
                .step_intent(
                    "demo",
                    StepAction::Upgrade,
                    Some(&b1),
                    Some(&b2),
                    &b2.artifact_sha256,
                )
                .unwrap();
            rec.step_result(
                step,
                "demo",
                StepAction::Upgrade,
                StepStatus::Committed,
                Some(&b1),
                Some(&b2),
                "local-build",
                None,
                None,
            )
            .unwrap();
        }
        op.finish(None).unwrap();
        let tx1 = crate::transaction::history::list_records(&root)
            .unwrap()
            .last()
            .unwrap()
            .id;

        // a LATER transaction upgrades 2.0 -> 3.0
        crate::install::install_archive(
            &v3,
            &root,
            false,
            true,
            None,
            crate::adapters::db::InstallReason::Explicit,
        )
        .unwrap();
        let b3 = Db::new(&root).entry("demo").unwrap().unwrap();
        let mut op = begin_operation(&root, OperationCommand::Upgrade, &[], &[]).unwrap();
        {
            let mut rec = op.recorder();
            let step = rec
                .step_intent(
                    "demo",
                    StepAction::Upgrade,
                    Some(&b2),
                    Some(&b3),
                    &b3.artifact_sha256,
                )
                .unwrap();
            rec.step_result(
                step,
                "demo",
                StepAction::Upgrade,
                StepStatus::Committed,
                Some(&b2),
                Some(&b3),
                "local-build",
                None,
                None,
            )
            .unwrap();
        }
        op.finish(None).unwrap();

        // undoing tx1 must refuse: demo no longer matches its after-state
        let err = plan_undo(&root, tx1).unwrap_err();
        assert!(format!("{err:#}").contains("conflict"), "{err:#}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn missing_object_refuses_undo_preflight() {
        let base = tmpdir("missing-obj");
        let root = base.join("root");
        let v1 = make_pkg(&base, "demo", "1.0", b"one");
        let v2 = make_pkg(&base, "demo", "2.0", b"two");
        crate::install::install_archive(
            &v1,
            &root,
            false,
            true,
            None,
            crate::adapters::db::InstallReason::Explicit,
        )
        .unwrap();
        let b1 = Db::new(&root).entry("demo").unwrap().unwrap();
        crate::install::install_archive(
            &v2,
            &root,
            false,
            true,
            None,
            crate::adapters::db::InstallReason::Explicit,
        )
        .unwrap();
        let b2 = Db::new(&root).entry("demo").unwrap().unwrap();
        // destroy the old object so restoration is impossible
        let obj = crate::adapters::artifact::object_path(&root, &b1.artifact_sha256).unwrap();
        std::fs::remove_file(&obj).unwrap();

        let mut op = begin_operation(&root, OperationCommand::Upgrade, &[], &[]).unwrap();
        {
            let mut rec = op.recorder();
            let step = rec
                .step_intent(
                    "demo",
                    StepAction::Upgrade,
                    Some(&b1),
                    Some(&b2),
                    &b2.artifact_sha256,
                )
                .unwrap();
            rec.step_result(
                step,
                "demo",
                StepAction::Upgrade,
                StepStatus::Committed,
                Some(&b1),
                Some(&b2),
                "local-build",
                None,
                None,
            )
            .unwrap();
        }
        op.finish(None).unwrap();
        let tx = crate::transaction::history::list_records(&root)
            .unwrap()
            .last()
            .unwrap()
            .id;

        let err = plan_undo(&root, tx).unwrap_err();
        assert!(
            format!("{err:#}").contains("missing or fails verification"),
            "{err:#}"
        );
        // nothing changed
        assert_eq!(
            Db::new(&root).entry("demo").unwrap().unwrap().version,
            "2.0"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn already_undone_and_empty_refuse() {
        let base = tmpdir("meta");
        let root = base.join("root");
        // a failed transaction cannot be undone at all
        let op =
            begin_operation(&root, OperationCommand::Install, &["x".to_string()], &[]).unwrap();
        op.finish(Some(&anyhow::anyhow!("nope"))).unwrap();
        let err = plan_undo(&root, 1).unwrap_err();
        assert!(
            format!("{err:#}").contains("only completed or partial"),
            "{err:#}"
        );

        // a completed transaction with zero package changes has nothing to compensate
        let op =
            begin_operation(&root, OperationCommand::Install, &["x".to_string()], &[]).unwrap();
        op.finish(None).unwrap();
        let err = plan_undo(&root, 2).unwrap_err();
        assert!(
            format!("{err:#}").contains("no committed package changes"),
            "{err:#}"
        );

        // nonexistent id
        assert!(plan_undo(&root, 99).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn legacy_record_without_digest_refuses() {
        let base = tmpdir("undo-legacy");
        let root = base.join("root");
        let record = TransactionRecord {
            schema: SCHEMA_VERSION,
            id: 1,
            command: "upgrade".into(),
            status: "completed".into(),
            started_at: 1,
            finished_at: Some(2),
            duration_seconds: Some(1),
            initiated_by: "uid:0".into(),
            requested_packages: vec![],
            repository_ids: vec![],
            package_changes: vec![PackageChange {
                name: "demo".into(),
                action: "upgrade".into(),
                status: "committed".into(),
                before: Some(PackageState {
                    version: Some("1.0".into()),
                    rel: Some(1),
                    arch: String::new(),
                    reason: "explicit".to_string(),
                    artifact_sha256: String::new(),
                }),
                after: Some(PackageState {
                    version: Some("2.0".into()),
                    rel: Some(1),
                    arch: String::new(),
                    reason: "explicit".to_string(),
                    artifact_sha256: String::new(),
                }),
                source: String::new(),
                failure: None,
                hook: None,
            }],
            undone_by: None,
            undoes: None,
            groups: vec![],
        };
        crate::transaction::history::write_record(&root, &record).unwrap();
        Db::new(&root)
            .add(&entry("demo", "2.0", ""), &[], &Default::default())
            .unwrap();
        let err = plan_undo(&root, 1).unwrap_err();
        assert!(format!("{err:#}").contains("nawa rollback"), "{err:#}");
        let _ = std::fs::remove_dir_all(&base);
    }
}
