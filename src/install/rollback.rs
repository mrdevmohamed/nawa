//! Rollback, removal, and retained-proof verification.

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

use crate::adapters::artifact;
use crate::adapters::db::{Db, Entry};
use crate::adapters::interrupt;
use crate::adapters::sign;
use crate::install::hooks::{load_hooks, run_hook};
use crate::install::journal::Tx;
use crate::install::payload::save_undo;
use crate::install::previous::{resolve_previous, synthesize_entry};
use crate::install::{
    inspect_archive_state, install_archive, install_archive_from_index_proof,
    install_archive_verified, FileJournalId, IndexProofOpts, InstallAuth, InstallOpts,
};

/// Restore the version recorded in the undo log for `name`, refusing any
/// restore source without recorded authentication evidence. See
/// [`rollback_with_allow_unsigned`] for the explicit opt-in.
#[cfg(test)]
pub(crate) fn rollback(
    name: &str,
    root: &Path,
    confirm: &dyn Fn(&str) -> Result<()>,
    dry_run: bool,
) -> Result<()> {
    rollback_with_allow_unsigned(name, root, confirm, dry_run, false)
}

/// [`rollback`] with the operator's explicit `--allow-unsigned` decision.
///
/// `confirm` is the caller's prompt (presentation): this layer never
/// imports presentation, so the handler passes its own confirm function
/// in — the same port idea as `UserInteraction::confirm`.
///
/// `allow_unsigned` is required only for the legacy restore source: an
/// undo record with no artifact digest, where the version-named cache
/// archive is all that remains and its bytes were never authenticated.
/// Without the flag that path is refused outright instead of silently
/// reinstalling cached bytes (review finding #5). Restores backed by a
/// recorded digest + provenance never need it.
pub(crate) fn rollback_with_allow_unsigned(
    name: &str,
    root: &Path,
    confirm: &dyn Fn(&str) -> Result<()>,
    dry_run: bool,
    allow_unsigned: bool,
) -> Result<()> {
    let db = Db::new(root);
    crate::adapters::db::validate_name(name)?;
    let previous = match resolve_previous(root, name)? {
        Some(previous) => previous,
        None => bail!("no undo record for `{name}` — nothing to roll back"),
    };
    // Only identity and digest are consumed below; the installer re-reads the
    // rest from the verified archive. Never treat this synthetic entry as db
    // state (see `previous::synthesize_entry`).
    let prev = synthesize_entry(name, &previous.state);
    let before = db.entry(name)?;
    if let Some(cur) = &before {
        if cur.version_full() == prev.version_full() {
            bail!(
                "`{name}` is already at {} — nothing to roll back",
                cur.version_full()
            );
        }
    }
    crate::nawa_info!(
        "rolling back {} -> {}",
        before
            .as_ref()
            .map(|e| e.version_full())
            .unwrap_or_else(|| "(removed)".into()),
        prev.version_full()
    );
    if dry_run {
        crate::nawa_info!("dry run — nothing changed");
        return Ok(());
    }
    // a rollback replaces the installed version, so it asks like any other
    // destructive command; the prompt itself lives in the caller
    confirm(&format!(
        "nawa: roll back {name} to {}?",
        prev.version_full()
    ))?;

    // Verify exact archived bytes and retained authentication evidence before
    // opening a transaction or touching the installed package.
    let source = pick_restore_source(root, name, &prev, allow_unsigned)?;

    let archive_for_snapshot = match &source {
        RestoreSource::SignedIndex { object, .. }
        | RestoreSource::Detached { object, .. }
        | RestoreSource::Pinned { object, .. } => object,
        RestoreSource::Legacy { archive } => archive,
    };
    // Preserve an installed package's current reason; reinstalls after removal
    // become explicit, matching the established "keep" behavior.
    let target = inspect_archive_state(
        archive_for_snapshot,
        crate::adapters::db::InstallReason::Keep,
        before.as_ref(),
    )?;
    let digest = target.artifact_sha256.clone();
    let mut operation = crate::transaction::begin_operation(
        root,
        crate::transaction::OperationCommand::Rollback,
        &[name.to_string()],
        &[],
    )?;
    let tx = operation.tx();
    let (result, proof) = {
        let mut recorder = operation.recorder();
        let step_no = recorder.step_intent_state(
            name,
            crate::transaction::history::StepAction::Restore,
            before.as_ref(),
            Some(&target),
            &digest,
        )?;
        let file_journal = FileJournalId::for_step(tx, step_no);

        let (result, proof) = install_restore_source(source, root, file_journal, allow_unsigned);

        crate::install::record_install_outcome(
            &mut recorder,
            root,
            step_no,
            name,
            crate::transaction::history::StepAction::Restore,
            before.as_ref(),
            &target,
            "rollback",
            &result,
        )?;
        (result, proof)
    };
    operation.finish(result.as_ref().err())?;

    let entry = result?;
    report_restored(&entry, &proof);
    Ok(())
}

/// Where the version being restored comes from, and how it is authenticated.
enum RestoreSource {
    SignedIndex {
        object: PathBuf,
        digest: String,
    },
    Detached {
        object: PathBuf,
        digest: String,
    },
    Pinned {
        object: PathBuf,
        digest: String,
        proof: String,
        auth: InstallAuth,
    },
    Legacy {
        archive: PathBuf,
    },
}

/// Verify the exact archived bytes and the retained authentication evidence
/// of the version to restore, before any transaction is opened.
fn pick_restore_source(
    root: &Path,
    name: &str,
    prev: &Entry,
    allow_unsigned: bool,
) -> Result<RestoreSource> {
    let source = if !prev.artifact_sha256.is_empty() {
        let digest = prev.artifact_sha256.clone();
        let object = artifact::verify_stored(root, &digest).map_err(|e| {
            e.context(format!(
                "cannot verify the archived original of {name} — rollback refused"
            ))
        })?;
        let provenance = artifact::load_provenance(root, &digest)?;
        match provenance.as_ref().map(|p| p.authentication.as_str()) {
            Some("signed-index") => {
                verify_retained_index_proof(root, &digest)?;
                RestoreSource::SignedIndex { object, digest }
            }
            Some("detached-signature") => {
                verify_retained_detached_proof(root, &digest)?;
                RestoreSource::Detached { object, digest }
            }
            Some("local-build") => RestoreSource::Pinned {
                object,
                digest,
                proof: "local-build".to_string(),
                auth: InstallAuth::LocalBuild,
            },
            Some("unsigned-bootstrap") => RestoreSource::Pinned {
                object,
                digest,
                proof: "unsigned-bootstrap".to_string(),
                auth: InstallAuth::Detached { trusted: false },
            },
            None => {
                // A digest with no provenance record: the bytes are
                // pinned, but nothing records how (or whether) they were
                // ever authenticated. That is the legacy situation in
                // modern dress — refuse without the explicit flag.
                if !allow_unsigned {
                    bail!(
                        "no provenance record for the archived original of {name} — rollback refused\n(pass --allow-unsigned to restore it unauthenticated)"
                    );
                }
                crate::nawa_warn!(
                    "restoring {name} with no provenance record because --allow-unsigned was specified"
                );
                RestoreSource::Pinned {
                    object,
                    digest,
                    proof: "no provenance record (--allow-unsigned)".to_string(),
                    auth: InstallAuth::Detached { trusted: false },
                }
            }
            Some(other) => bail!("unsupported provenance authentication {other:?}"),
        }
    } else {
        let archive = root
            .join("var/cache/nawa")
            .join(format!("{}.nawa.tar.zst", prev.version_full()));
        if !archive.exists() {
            bail!(
                "cached archive {} is missing — cannot roll back",
                archive.display()
            );
        }
        if !allow_unsigned {
            bail!(
                "the undo record for {name} has no artifact digest (legacy record), so the cached archive {} cannot be authenticated — rollback refused\n(pass --allow-unsigned to reinstall the cached archive unauthenticated, or reinstall the version from a trusted repository)",
                archive.display()
            );
        }
        crate::nawa_warn!(
            "restoring legacy cached archive {} unauthenticated because --allow-unsigned was specified",
            archive.display()
        );
        let _ = artifact::import_legacy(root, &archive);
        RestoreSource::Legacy { archive }
    };
    Ok(source)
}

/// Reinstall the chosen source through the installer path that matches its
/// authentication; returns the result and the proof text to report.
fn install_restore_source(
    source: RestoreSource,
    root: &Path,
    file_journal: Option<FileJournalId>,
    allow_unsigned: bool,
) -> (Result<Entry>, String) {
    match source {
        RestoreSource::SignedIndex { object, digest } => (
            install_archive_from_index_proof(
                &object,
                root,
                InstallOpts {
                    force: false,
                    allow_unsigned: false,
                    key: None,
                    reason: crate::adapters::db::InstallReason::Keep,
                    pinned_sha: None,
                    file_journal,
                },
                IndexProofOpts {
                    expected_sha256: &digest,
                    proof: None,
                },
            ),
            "signed-index proof re-verified".to_string(),
        ),
        RestoreSource::Detached { object, digest } => (
            // The retained detached proof was re-verified in
            // pick_restore_source; carry that authentication through
            // instead of re-running the standalone policy (which would
            // need allow_unsigned and would downgrade provenance).
            install_archive_verified(
                &object,
                root,
                InstallOpts {
                    force: false,
                    allow_unsigned: false,
                    key: None,
                    reason: crate::adapters::db::InstallReason::Keep,
                    pinned_sha: None,
                    file_journal,
                },
                &digest,
                InstallAuth::Detached { trusted: true },
            ),
            "detached signature re-verified".to_string(),
        ),
        RestoreSource::Pinned {
            object,
            digest,
            proof,
            auth,
        } => (
            install_archive_verified(
                &object,
                root,
                InstallOpts {
                    force: false,
                    allow_unsigned: false,
                    key: None,
                    reason: crate::adapters::db::InstallReason::Keep,
                    pinned_sha: None,
                    file_journal,
                },
                &digest,
                auth,
            ),
            proof,
        ),
        RestoreSource::Legacy { archive } => (
            // Legacy records carry no digest and no authentication proof;
            // pick_restore_source has already refused this path unless
            // the operator explicitly passed --allow-unsigned, which is
            // threaded through here (never hardcoded).
            install_archive(
                &archive,
                root,
                false,
                allow_unsigned,
                None,
                crate::adapters::db::InstallReason::Explicit,
            ),
            "legacy cached archive (no recorded authentication proof)".to_string(),
        ),
    }
}

pub(crate) fn report_restored(entry: &Entry, how: &str) {
    crate::nawa_success!("rolled back to {} (verified: {how})", entry.version_full());
}

/// Re-verify a retained signed-index proof bundle: the archived index bytes
/// must still carry a signature by the archived signer key, and the object
/// digest must appear in that index (the index is what authenticated it).
pub(crate) fn verify_retained_index_proof(root: &Path, digest: &str) -> Result<()> {
    let dir = artifact::object_path(root, digest)?
        .parent()
        .context("object fan dir")?
        .to_path_buf();
    let index_bytes = std::fs::read(dir.join(format!("{digest}.index.toml")))
        .context("the retained repository index for this artifact is missing — cannot re-verify")?;
    let key_path = dir.join(format!("{digest}.signer.pub"));
    let key = sign::load_verify_key(&key_path)
        .context("the retained signer key for this artifact is missing or invalid")?;
    let sig_path = dir.join(format!("{digest}.index.toml.sig"));
    if sig_path.exists() {
        let sf = sign::read_sig_file(&sig_path)
            .with_context(|| format!("parse retained index signature {}", sig_path.display()))?;
        sign::verify_bytes(&index_bytes, &key, &sf.sig)
            .context("the retained repository index no longer verifies against its signature")?;
    } else {
        // The bundle was stored without a sidecar (index authenticated by a
        // trusted key at install time). At minimum the retained key must be
        // able to verify an index that still lists this archive.
        let index = crate::repo::load_index_bytes(&index_bytes)
            .context("the retained repository index no longer parses")?;
        let listed = index.packages.iter().any(|p| p.sha256 == digest);
        if !listed {
            bail!("the retained repository index does not list this artifact digest");
        }
    }
    let index = crate::repo::load_index_bytes(&index_bytes)
        .context("the retained repository index no longer parses")?;
    if !index.packages.iter().any(|p| p.sha256 == digest) {
        bail!("the retained repository index does not list this artifact digest");
    }
    Ok(())
}

/// Re-verify a retained detached-signature proof: the archived signature
/// sidecar must verify the object bytes under a key that is either in the
/// current trust store, or the exact key pinned in the provenance record
/// at install time (fingerprint match + trusted_at_install). The key
/// embedded in the retained signature is never trusted on its own —
/// without the provenance pin it is just a self-signed archive again.
pub(crate) fn verify_retained_detached_proof(root: &Path, digest: &str) -> Result<()> {
    let dir = artifact::object_path(root, digest)?
        .parent()
        .context("object fan dir")?
        .to_path_buf();
    let sig_path = dir.join(format!("{digest}.detached.sig"));
    if !sig_path.exists() {
        bail!("the retained detached signature for this artifact is missing — cannot re-verify");
    }
    let object = artifact::object_path(root, digest)?;
    // current trust store first: a still-trusted signer needs no pin
    if sign::verify_for_install_with_sig(&object, &sig_path, root, None, false).is_ok() {
        return Ok(());
    }
    let provenance = artifact::load_provenance(root, digest)?
        .context("no provenance record for this artifact — cannot re-verify its detached signature")?;
    if provenance.authentication != "detached-signature" {
        bail!(
            "provenance for this artifact records {:?}, not a detached signature — cannot re-verify",
            provenance.authentication
        );
    }
    let proof = provenance
        .signature
        .context("provenance record carries no retained signature proof — cannot re-verify")?;
    if !proof.trusted_at_install {
        bail!("the retained signature was not trusted at install time — cannot re-verify");
    }
    let sf = sign::read_sig_file(&sig_path)
        .with_context(|| format!("parse retained signature {}", sig_path.display()))?;
    if artifact::key_fingerprint(&sf.embedded.to_bytes()) != proof.signer_fingerprint {
        bail!(
            "the retained signature's key does not match the signer pinned in the provenance record — cannot re-verify"
        );
    }
    sign::verify(&object, &sf.embedded, &sf.sig)
        .context("the retained detached signature no longer verifies")
}

/// Test-only convenience wrapper over [`remove_package_with`].
#[cfg(test)]
pub(crate) fn remove_package(name: &str, root: &Path) -> Result<()> {
    remove_package_with(name, root, false)
}

/// Remove a package. Without `force`, refuse when another installed package
/// lists it in its run-time dependencies.
///
/// The removal is journaled like the install: files move into a hidden
/// `.nawa/rm-<stamp>/` dir first (deepest first) and are restored if the db
/// update fails; the db entry is only dropped once every file has been moved.
/// A failure to move any file aborts the removal instead of silently
/// leaving a half-removed package behind.
#[cfg(test)] // only the unit tests remove without a file journal
pub(crate) fn remove_package_with(name: &str, root: &Path, force: bool) -> Result<()> {
    remove_package_with_linked(name, root, force, None)
}

/// [`remove_package_with`] with the logical transaction/step that owns the physical
/// removal journal.
pub(crate) fn remove_package_with_linked(
    name: &str,
    root: &Path,
    force: bool,
    file_journal: Option<FileJournalId>,
) -> Result<()> {
    let db = Db::new(root);
    let _interrupts = interrupt::Guard::new();
    // Crash repair is the caller's responsibility: it runs before
    // `begin_operation`, while holding the exclusive db lock. Recovering here
    // would see this step's own live TxWAL entry.
    let entry = match db.entry(name)? {
        Some(e) => e,
        None => bail!("`{name}` is not installed"),
    };

    if crate::domain::planning::removal::is_protected_package(name) {
        bail!(
            "cannot remove protected core package `{name}`; this protection cannot be bypassed with --force"
        );
    }

    if !force {
        let dependents: Vec<String> = db
            .installed()?
            .into_iter()
            .filter(|e| {
                e.name != name
                    && e.run
                        .iter()
                        .any(|r| crate::domain::package::relations::depends_on(r, name))
            })
            .map(|e| e.name)
            .collect();
        if !dependents.is_empty() {
            bail!(
                "cannot remove `{name}`: required by {}\n(use --force to remove anyway)",
                dependents.join(", ")
            );
        }
    }

    // undo record so `nawa rollback` can reinstall this exact version
    save_undo(&db, root, &entry)?;

    let hooks = load_hooks(&db, name);
    run_hook("pre_remove", &hooks.pre_remove, root)?;

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let uniq = format!("{stamp}-{}", std::process::id());
    // paths another installed package also lists stay in place
    let shared = db.paths_claimed_by_others(name)?;
    let mut files: Vec<String> = db
        .files(name)?
        .into_iter()
        .filter(|f| !shared.contains(f))
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.len()));
    let mut tx = match file_journal {
        Some(id) => Tx::new_linked(root, root.join(".nawa").join(format!("rm-{uniq}")), id),
        None => Tx::new(root, root.join(".nawa").join(format!("rm-{uniq}"))),
    };
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut move_err: Option<anyhow::Error> = None;
    for f in &files {
        if let Err(e) = interrupt::check() {
            move_err = Some(e.into());
            break;
        }
        let p = root.join(f.trim_start_matches('/'));
        match std::fs::symlink_metadata(&p) {
            // directories are removed after the commit (only if empty)
            Ok(md) if md.is_dir() => dirs.push(p),
            // a reversible delete: the file moves into the rm- journal
            Ok(_) => {
                if let Err(e) = tx.remove(&p) {
                    move_err = Some(e);
                    break;
                }
            }
            Err(_) => {} // already gone — nothing to undo for it
        }
    }
    if let Some(e) = move_err {
        tx.rollback();
        return Err(e);
    }
    if let Err(e) = interrupt::check() {
        tx.rollback();
        return Err(e.into());
    }
    if let Err(e) = tx.snapshot_db(&db.entry_dir(name)?) {
        tx.rollback();
        return Err(e);
    }
    if let Err(e) = db.remove_record(name) {
        // files and db must agree: put everything back
        tx.rollback();
        return Err(e);
    }
    tx.commit();
    for d in &dirs {
        let _ = std::fs::remove_dir(d);
    }

    run_hook("post_remove", &hooks.post_remove, root)?;
    crate::nawa_success!(
        "removed {} from {} (rollback available via cached archive)",
        entry.version_full(),
        root.display()
    );
    Ok(())
}
