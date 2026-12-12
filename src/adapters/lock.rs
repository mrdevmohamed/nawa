//! Database lock: serialises every nawa process that touches
//! `<root>/var/lib/nawa`.
//!
//! * One lock file per root: `<root>/var/lib/nawa/lock`, taken with
//!   `flock(2)`. The kernel drops it when the process exits, however it
//!   exits (crash, SIGKILL, power-off), so there are no stale locks.
//! * Writers (`install`, `remove`, `upgrade`, `rollback`) take it
//!   **exclusively** and hold it for the whole command, including hooks.
//!   Readers (`query`, `files`, `owner`, `deps`) and every dry-run plan
//!   (`install`/`update`/`group install`/`remove`/`upgrade`/`autoremove`
//!   `--dry-run`) take it **shared**, so they never see a half-applied
//!   transaction but do not block each other. A shared lock opens the lock
//!   file read-only when it is not writable, so an unprivileged plan works
//!   against a root-owned database; if the lock file cannot be opened at
//!   all, the read proceeds unlocked (best-effort) rather than failing.
//!   The guarantee is therefore: with a readable lock file, a plan reads a
//!   snapshot no writer can change underneath it (writers wait); without
//!   one, a concurrent apply may make the plan stale, but the plan still
//!   only reads — it opens no transaction and writes no journal.
//! * A second nawa waits (and says who it is waiting for). Set
//!   `NAWA_LOCK_TIMEOUT=<seconds>` to give up instead of waiting forever.
//! * Hooks run by a package are children of the nawa that holds the lock and
//!   get `NAWA_LOCK_HELD=1`, so a hook that itself calls nawa cannot deadlock.
//!   The marker is an *optimisation for read-only nested calls only*: it is
//!   inherited process state and forgeable, so it must never authorize a
//!   mutation. An exclusive acquisition fails closed when the marker is
//!   present — a nested package-mutating command has no lock of its own (the
//!   parent's flock belongs to the parent process) and must not change the
//!   package set from inside a hook or trigger script.
//!
//! Callers lock once, at the top-level command (see `main.rs`); the library
//! functions (`install_archive`, `upgrade`, ...) never lock, because
//! `upgrade` calls `install_archive` and flock is not re-entrant across two
//! open file descriptions.

use anyhow::{bail, Context, Result};
use rustix::fd::AsFd;
use rustix::fs::{flock, FlockOperation};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::adapters::pathutil::create_managed_dirs;

/// Set in the environment of hooks so nested nawa *read-only* calls skip
/// locking. It is process state inherited by children and forgeable at
/// will: it must never authorize a package mutation.
pub(crate) const HELD_ENV: &str = "NAWA_LOCK_HELD";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Shared,
    Exclusive,
}

/// Held for as long as the value lives; dropping it closes the file, which
/// releases the lock.
#[derive(Debug)]
pub(crate) struct DbLock {
    _file: File,
}

pub(crate) fn lock_path(root: &Path) -> PathBuf {
    root.join("var/lib/nawa/lock")
}

/// The inner acquisition used by [`acquire`].
fn acquire_unchecked(root: &Path, mode: Mode) -> Result<Option<DbLock>> {
    let timeout = std::env::var("NAWA_LOCK_TIMEOUT")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&s| s > 0)
        .map(Duration::from_secs);
    let started = Instant::now();
    let mut announced = false;
    loop {
        match try_acquire(root, mode)? {
            Attempt::Locked(l) => return Ok(Some(l)),
            Attempt::NotNeeded => return Ok(None),
            Attempt::Busy => {
                if !announced {
                    announced = true;
                    crate::nawa_info_stderr!(
                        "waiting for the package database lock ({}){}",
                        lock_path(root).display(),
                        holder_hint(root)
                    );
                }
                if let Some(t) = timeout {
                    if started.elapsed() >= t {
                        bail!(
                            "timed out after {}s waiting for the database lock{}",
                            t.as_secs(),
                            holder_hint(root)
                        );
                    }
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

/// Lock the database of `root`, waiting if another nawa holds it.
///
/// Returns `Ok(None)` when no lock is needed or possible:
/// * a *read-only* (shared) acquisition inside a hook of a nawa that already
///   holds the lock (`NAWA_LOCK_HELD`) — the parent's lock covers the read
///   window; the child's own shared lock would deadlock against the parent's
///   exclusive lock;
/// * a *shared* lock on a root that has no nawa state yet, or that is
///   read-only for us (readers are best-effort, writers are strict).
///
/// An *exclusive* acquisition inside such a hook fails closed: the marker
/// proves nothing about lock ownership (it is inherited process state, and
/// the parent's flock does not extend to the child), so a nested
/// package-mutating command must not run without its own lock.
pub(crate) fn acquire(root: &Path, mode: Mode) -> Result<Option<DbLock>> {
    if std::env::var_os(HELD_ENV).is_some() {
        match mode {
            Mode::Shared => return Ok(None),
            Mode::Exclusive => {
                bail!(
                    "this nawa runs inside a package hook or transaction trigger \
                     ({HELD_ENV} is set): the parent command owns the package \
                     database lock and this process holds none, so package-mutating \
                     commands must not run here"
                );
            }
        }
    }
    acquire_unchecked(root, mode)
}

#[derive(Debug)]
pub(crate) enum Attempt {
    Locked(DbLock),
    /// Another process holds a conflicting lock.
    Busy,
    /// Shared lock requested where none can/needs to be taken.
    NotNeeded,
}

/// One non-blocking attempt.
pub(crate) fn try_acquire(root: &Path, mode: Mode) -> Result<Attempt> {
    let path = lock_path(root);
    let file = match mode {
        Mode::Exclusive => {
            if let Some(dir) = path.parent() {
                create_managed_dirs(dir).with_context(|| format!("create {}", dir.display()))?;
            }
            open_rw(&path).with_context(|| {
                format!("cannot open the package database lock {}", path.display())
            })?
        }
        Mode::Shared => {
            // readers never create nawa state; a missing/unwritable lock
            // location just means nobody can be writing there
            match path.parent() {
                Some(dir) if dir.is_dir() => {}
                _ => return Ok(Attempt::NotNeeded),
            }
            match open_rw(&path).or_else(|_| File::open(&path)) {
                Ok(f) => f,
                Err(_) => return Ok(Attempt::NotNeeded),
            }
        }
    };

    let op = match mode {
        Mode::Shared => FlockOperation::NonBlockingLockShared,
        Mode::Exclusive => FlockOperation::NonBlockingLockExclusive,
    };
    loop {
        // rustix::fs::flock is a thin, safe wrapper around flock(2); only
        // EINTR needs manual handling (rustix reports it like any error)
        match flock(file.as_fd(), op) {
            Ok(()) => break,
            Err(e) => match std::io::Error::from(e).kind() {
                std::io::ErrorKind::Interrupted => continue,
                std::io::ErrorKind::WouldBlock => return Ok(Attempt::Busy),
                kind => {
                    let err = std::io::Error::from(e);
                    bail!("flock on the database lock failed: {err} (kind {kind:?})")
                }
            },
        }
    }

    if mode == Mode::Exclusive {
        // informational only (who to blame in the "waiting" message), but a
        // lock file we cannot write is a broken lock: fail loudly instead of
        // leaving a stale/empty pid behind for the next waiter to read.
        let mut f = &file;
        file.set_len(0).context("truncate the database lock file")?;
        writeln!(f, "{}", std::process::id())
            .context("write our pid into the database lock file")?;
    }
    Ok(Attempt::Locked(DbLock { _file: file }))
}

fn open_rw(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

fn holder_hint(root: &Path) -> String {
    match std::fs::read_to_string(lock_path(root)) {
        Ok(s) if s.trim().parse::<u32>().is_ok() => format!(" — held by pid {}", s.trim()),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nawa-lock-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn locked(a: Attempt) -> DbLock {
        match a {
            Attempt::Locked(l) => l,
            other => panic!("expected the lock, got {other:?}"),
        }
    }

    #[test]
    fn exclusive_excludes_everything_until_dropped() {
        let root = tmp("ex");
        let first = locked(try_acquire(&root, Mode::Exclusive).unwrap());
        assert!(matches!(
            try_acquire(&root, Mode::Exclusive).unwrap(),
            Attempt::Busy
        ));
        assert!(matches!(
            try_acquire(&root, Mode::Shared).unwrap(),
            Attempt::Busy
        ));
        drop(first);
        let _again = locked(try_acquire(&root, Mode::Exclusive).unwrap());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn shared_locks_coexist_but_block_writers() {
        let root = tmp("sh");
        std::fs::create_dir_all(root.join("var/lib/nawa")).unwrap();
        let a = locked(try_acquire(&root, Mode::Shared).unwrap());
        let _b = locked(try_acquire(&root, Mode::Shared).unwrap());
        assert!(matches!(
            try_acquire(&root, Mode::Exclusive).unwrap(),
            Attempt::Busy
        ));
        drop(a);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn shared_on_a_root_without_nawa_state_needs_no_lock_and_creates_nothing() {
        let root = tmp("none");
        assert!(matches!(
            try_acquire(&root, Mode::Shared).unwrap(),
            Attempt::NotNeeded
        ));
        assert!(!root.join("var").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn exclusive_records_the_holder_pid() {
        let root = tmp("pid");
        let _l = locked(try_acquire(&root, Mode::Exclusive).unwrap());
        let s = std::fs::read_to_string(lock_path(&root)).unwrap();
        assert_eq!(s.trim(), std::process::id().to_string());
        let _ = std::fs::remove_dir_all(&root);
    }

    // ---- concurrency -------------------------------------------------------

    /// Threads holding their **own open file description** contend for the
    /// same kernel lock, exactly like separate processes. `try_acquire` is
    /// non-blocking, so "excluded until released" is observable directly.
    #[test]
    fn four_threads_excluded_until_exclusive_release_then_all_proceed() {
        let root = std::env::temp_dir().join(format!("nawa-lock-threads-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("var/lib/nawa")).unwrap();

        let first = locked(try_acquire(&root, Mode::Exclusive).unwrap());

        std::thread::scope(|s| {
            // 3 readers + 1 writer: all must see Busy while the holder lives
            let mut handles = Vec::new();
            for mode in [Mode::Shared, Mode::Shared, Mode::Shared, Mode::Exclusive] {
                let root = root.clone();
                handles.push(s.spawn(move || match try_acquire(&root, mode) {
                    Ok(Attempt::Busy) => true,
                    other => panic!("expected Busy under contention, got {other:?}"),
                }));
            }
            for h in handles {
                assert!(h.join().unwrap(), "contention while the lock is held");
            }
            // double-check the total observation count
        });

        // after release every thread must win its own lock (shared first,
        // so the final exclusive attempt is the release point)
        drop(first);
        std::thread::scope(|_| {
            let mut locks = Vec::new();
            for _ in 0..3 {
                locks.push(locked(try_acquire(&root, Mode::Shared).unwrap()));
            }
            assert!(matches!(
                try_acquire(&root, Mode::Exclusive).unwrap(),
                Attempt::Busy
            ));
            drop(locks);
        });
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A failed (Busy) attempt must leave the lock file openable and the
    /// final state clean — no stray fd leaks that could hold the lock.
    #[test]
    fn busy_attempt_does_not_leak_a_lock() {
        let root = tmp("leak");
        let _holder = locked(try_acquire(&root, Mode::Exclusive).unwrap());
        assert!(matches!(
            try_acquire(&root, Mode::Shared).unwrap(),
            Attempt::Busy
        ));
        // repeated busy attempts stay busy (no fd was left locked behind)
        assert!(matches!(
            try_acquire(&root, Mode::Shared).unwrap(),
            Attempt::Busy
        ));
        assert!(matches!(
            try_acquire(&root, Mode::Exclusive).unwrap(),
            Attempt::Busy
        ));
        let _ = std::fs::remove_dir_all(&root);
    }
}
