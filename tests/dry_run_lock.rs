//! Dry-run plans against a root-owned package database.
//!
//! The store prepares every install as an unprivileged
//! `nawa install --dry-run --json <name>`; on a real system
//! `/var/lib/nawa/lock` is root-owned, and the plan used to fail with
//! "cannot open the package database lock … Permission denied" because
//! install/update/group-install opened a transaction under the
//! *exclusive* lock before showing the plan. Dry-run plans are reads:
//! shared lock (opened read-only), no transaction, no journal.
//! Applying still needs the exclusive lock and still fails
//! unprivileged.
//!
//! The binary under test always runs unprivileged: directly when the
//! test runner is a normal user (the lock file is made read-only), or
//! dropped to `nobody` via setpriv when the runner is root (the
//! database tree stays root-owned, like a real system).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

fn nawa_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_nawa"))
}

fn is_root() -> bool {
    extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: trivial value read; libc's geteuid has no failure mode.
    unsafe { geteuid() == 0 }
}

fn recipe(d: &Path, name: &str, version: &str, run: &[&str]) {
    let r = d.join("recipes").join(name);
    fs::create_dir_all(&r).unwrap();
    let deps = run
        .iter()
        .map(|x| format!("{x:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    fs::write(
        r.join("recipe.toml"),
        format!(
            "[package]\nname = \"{name}\"\nversion = \"{version}\"\nrel = 1\n\
             arch = [\"x86_64\"]\n[depends]\nbuild = []\nrun = [{deps}]\n\
             [build]\ninstall = \"mkdir -p %{{pkgdir}}/usr/share && \
             echo {name} > %{{pkgdir}}/usr/share/{name}\"\n"
        ),
    )
    .unwrap();
}

/// Scratch tree with recipes and a root-owned-style database: libfoo 1
/// installed (recipe says 2, so update has a plan), lock file present
/// and not writable by the unprivileged runner.
fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("nawa-dryrunlock-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(d.join("home")).unwrap();
    recipe(&d, "libfoo", "2", &[]);
    recipe(&d, "app", "1", &["libfoo"]);
    let local = d.join("root/var/lib/nawa/local/libfoo");
    fs::create_dir_all(&local).unwrap();
    fs::write(
        local.join("desc"),
        "name = \"libfoo\"\nversion = \"1\"\nrel = 1\narch = \"x86_64\"\n\
         reason = \"explicit\"\nrun = []\ninstall_date = 1700000000\nsize = 10\n",
    )
    .unwrap();
    fs::write(local.join("files"), "usr/share/libfoo\n").unwrap();
    fs::write(d.join("root/var/lib/nawa/lock"), "1\n").unwrap();
    d
}

/// Make the database tree unwritable by the unprivileged runner while
/// keeping it readable/traversable, like `/var/lib/nawa` on a real
/// system. Call after any root-side setup.
fn seal_database(d: &Path) {
    let db = d.join("root/var/lib/nawa");
    for e in walkdir::WalkDir::new(&db).into_iter().flatten() {
        let mode = if e.file_type().is_dir() { 0o755 } else { 0o644 };
        let _ = fs::set_permissions(e.path(), fs::Permissions::from_mode(mode));
        if is_root() {
            use std::os::unix::fs::chown;
            let _ = chown(e.path(), Some(0), Some(0));
        }
    }
    if !is_root() {
        // same euid: read-only lock file in a read-only directory is
        // the deterministic equivalent of root-owned
        let _ = fs::set_permissions(db.join("lock"), fs::Permissions::from_mode(0o444));
        let _ = fs::set_permissions(&db, fs::Permissions::from_mode(0o555));
    }
}

fn cleanup(d: &Path) {
    let db = d.join("root/var/lib/nawa");
    let _ = fs::set_permissions(&db, fs::Permissions::from_mode(0o755));
    let _ = fs::remove_dir_all(d);
}

/// Run nawa unprivileged against the scratch tree.
fn nawa(d: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let mut envs: Vec<String> = vec![
        format!("NAWA_SYSCONFDIR={}", d.join("no-sysconf").display()),
        format!("XDG_CACHE_HOME={}", d.join("usercache").display()),
        format!("HOME={}", d.join("home").display()),
        "NAWA_INSTALL_MODE=build".to_string(),
        "NO_COLOR=1".to_string(),
        "PATH=/usr/bin:/bin:/usr/sbin:/sbin".to_string(),
    ];
    envs.extend(extra_env.iter().map(|(k, v)| format!("{k}={v}")));
    let mut full: Vec<String> = vec![
        "--recipes".into(),
        d.join("recipes").display().to_string(),
        "--builddir".into(),
        d.join("build").display().to_string(),
        "--profiles".into(),
        d.join("profiles").display().to_string(),
        "--root".into(),
        d.join("root").display().to_string(),
    ];
    full.extend(args.iter().map(|a| a.to_string()));

    if is_root() {
        // Drop to nobody; the scratch tree must be owned by it except
        // the database tree, which stays root-owned. The test binary
        // may live under a home directory nobody cannot traverse, so
        // run a copy from inside the scratch tree.
        let bin = d.join("nawa-bin");
        if !bin.exists() {
            if fs::hard_link(nawa_bin(), &bin).is_err() {
                fs::copy(nawa_bin(), &bin).unwrap();
            }
            let _ = fs::set_permissions(&bin, fs::Permissions::from_mode(0o755));
        }
        chown_except_database(d, 65534, 65534);
        seal_database(d);
        Command::new("setpriv")
            .args(["--reuid", "65534", "--regid", "65534", "--clear-groups"])
            .arg("/usr/bin/env")
            .arg("-i")
            .args(&envs)
            .arg(&bin)
            .args(&full)
            .current_dir(d)
            .output()
            .unwrap()
    } else {
        seal_database(d);
        let mut cmd = Command::new(nawa_bin());
        cmd.env_clear().current_dir(d).args(&full);
        for e in &envs {
            let (k, v) = e.split_once('=').unwrap();
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    }
}

fn chown_except_database(d: &Path, uid: u32, gid: u32) {
    use std::os::unix::fs::chown;
    let db = d.join("root/var/lib/nawa");
    for e in walkdir::WalkDir::new(d).into_iter().flatten() {
        if e.path().starts_with(&db) {
            continue;
        }
        let _ = chown(e.path(), Some(uid), Some(gid));
    }
    // the path down to the database must be traversable by nobody
    for p in [d.join("root"), d.join("root/var"), d.join("root/var/lib")] {
        let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o755));
    }
}

fn ok(o: &Output, what: &str) -> String {
    assert!(
        o.status.success(),
        "{what} failed:\n{}\n{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).to_string()
}

#[test]
fn dry_run_plans_work_unprivileged_against_a_root_owned_database() {
    let d = scratch("plans");

    // the store's install plan: the exact reported failure
    let out = ok(
        &nawa(&d, &["install", "--dry-run", "--json", "app"], &[]),
        "install --dry-run",
    );
    assert!(out.contains("\"dry_run\":true"), "{out}");
    assert!(out.contains("\"app\""), "{out}");

    let out = ok(
        &nawa(&d, &["update", "--dry-run", "--json"], &[]),
        "update --dry-run",
    );
    assert!(out.contains("\"dry_run\":true"), "{out}");
    assert!(out.contains("\"libfoo\""), "{out}");

    let out = ok(
        &nawa(&d, &["remove", "--dry-run", "--json", "libfoo"], &[]),
        "remove --dry-run",
    );
    assert!(out.contains("\"dry_run\":true"), "{out}");

    ok(
        &nawa(&d, &["autoremove", "--dry-run"], &[]),
        "autoremove --dry-run",
    );
    ok(&nawa(&d, &["history"], &[]), "history");
    ok(&nawa(&d, &["group", "list"], &[]), "group list");

    // nothing was written: no transaction journal, libfoo still at 1
    assert!(
        !d.join("root/var/lib/nawa/history").exists(),
        "a dry run must not open a transaction"
    );
    let desc = fs::read_to_string(d.join("root/var/lib/nawa/local/libfoo/desc")).unwrap();
    assert!(desc.contains("version = \"1\""), "{desc}");
    cleanup(&d);
}

#[test]
fn applying_still_requires_the_exclusive_lock() {
    let d = scratch("apply");
    for args in [
        vec!["install", "--yes", "app"],
        vec!["update", "--yes"],
        vec!["remove", "--yes", "libfoo"],
        vec!["autoremove", "--yes"],
    ] {
        let o = nawa(&d, &args, &[]);
        assert!(
            !o.status.success(),
            "{args:?} must fail unprivileged against a root-owned database"
        );
        let err = String::from_utf8_lossy(&o.stderr).to_string();
        assert!(
            err.contains("Permission denied") || err.contains("permission"),
            "{args:?} should fail on permissions, got: {err}"
        );
    }
    cleanup(&d);
}

/// Hold the exclusive lock from another process (a privileged apply in
/// progress). The shell opens the lock read-only — flock still grants
/// the exclusive lock — then execs sleep so killing the child releases
/// it (same pattern as tests/lock.rs).
fn hold_exclusive(d: &Path, secs: u32) -> Child {
    let c = Command::new("sh")
        .args([
            "-c",
            "exec 9<\"$1\"; flock 9 || exit 1; exec sleep \"$2\"",
            "sh",
            d.join("root/var/lib/nawa/lock").to_str().unwrap(),
            &secs.to_string(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(400));
    c
}

#[test]
fn dry_run_plan_waits_for_a_concurrent_apply_instead_of_reading_torn_state() {
    if Command::new("flock")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| !s.success())
        .unwrap_or(true)
    {
        eprintln!("skipped: flock(1) not available");
        return;
    }
    let d = scratch("concurrent");
    seal_database(&d);
    let mut holder = hold_exclusive(&d, 8);

    // while the apply holds the exclusive lock, the plan's shared lock
    // waits (and times out here) instead of reading a half-applied db
    let t = Instant::now();
    let o = nawa(
        &d,
        &["install", "--dry-run", "--json", "app"],
        &[("NAWA_LOCK_TIMEOUT", "1")],
    );
    assert!(!o.status.success(), "plan must wait for the writer");
    let err = String::from_utf8_lossy(&o.stderr).to_string();
    assert!(err.contains("timed out"), "{err}");
    assert!(t.elapsed() < Duration::from_secs(6), "gave up too late");

    // once the apply finishes, the same plan succeeds unprivileged
    let _ = holder.kill();
    let _ = holder.wait();
    let out = ok(
        &nawa(&d, &["install", "--dry-run", "--json", "app"], &[]),
        "install --dry-run after apply",
    );
    assert!(out.contains("\"dry_run\":true"), "{out}");
    cleanup(&d);
}
