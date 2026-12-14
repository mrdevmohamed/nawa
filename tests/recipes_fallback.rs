//! Read-only commands on a fresh system with no synced recipe tree.
//!
//! The configured tree (`/usr/share/nawa/recipes`) is populated only by
//! privileged `nawa sync` and ships in no package or ISO, so `search`,
//! `info` and dry-run plans used to fail with "recipe not found" for
//! packages the repository plainly has (store E2E, fresh GNOME ISO).
//! They now fetch the signed `[recipes]` bundle from the configured
//! repository into the system or per-user cache and read from there.
//! Privileged applies and source builds never use that cache, and root
//! never reads the per-user one.
//!
//! Like `tests/user_cache.rs`, the binary under test runs unprivileged:
//! directly for a normal test runner, dropped to `nobody` via setpriv
//! when the runner is root.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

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

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("nawa-recipes-fallback-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(d.join("root")).unwrap();
    // note: d/system-recipes is deliberately never created — the fresh
    // system state before any `nawa sync`
    d
}

/// Publish a local repository whose signed-index `[recipes]` bundle
/// holds one recipe (`make`, under the `tools` category) at `rev`.
fn publish(d: &Path, rev: &str, version: &str) {
    let tree = d.join("tree-src");
    let dir = tree.join("tools/make");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("recipe.toml"),
        format!(
            "[package]\nname = \"make\"\nversion = \"{version}\"\nrel = 1\n\
             summary = \"build tool\"\nlicense = [\"GPL\"]\n\
             [build]\ninstall = \"true\"\n"
        ),
    )
    .unwrap();
    let repo = d.join("repo");
    fs::create_dir_all(&repo).unwrap();
    // sign the index and seed the trust store, like a Faseela image:
    // an unsigned index is refused even with no trust store configured
    let keys = d.join("keys");
    if !keys.join("nawa.sec").exists() {
        let o = Command::new(nawa_bin())
            .args(["keygen", "--out", keys.to_str().unwrap()])
            .env("NAWA_SYSCONFDIR", d.join("no-sysconf"))
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "keygen failed: {}",
            String::from_utf8_lossy(&o.stderr)
        );
    }
    let trust_dir = d.join("root/etc/nawa/trusted-keys");
    fs::create_dir_all(&trust_dir).unwrap();
    fs::copy(keys.join("nawa.pub"), trust_dir.join("nawa.pub")).unwrap();
    let o = Command::new(nawa_bin())
        .args([
            "repo-create",
            repo.to_str().unwrap(),
            "--out",
            "index.toml",
            "--recipes",
            tree.to_str().unwrap(),
            "--recipes-rev",
            rev,
            "--sign",
            "--key",
            keys.join("nawa.sec").to_str().unwrap(),
        ])
        .env("NAWA_SYSCONFDIR", d.join("no-sysconf"))
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "repo-create failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
}

/// Block the system cache at any euid: a regular file where the cache
/// directory tree would be created (the fresh-system root-owned
/// `/var/cache/nawa`, made deterministic).
fn block_system_cache(d: &Path) {
    fs::create_dir_all(d.join("root/var")).unwrap();
    fs::write(d.join("root/var/cache"), b"not a directory").unwrap();
}

fn base_args(d: &Path) -> Vec<String> {
    vec![
        "--recipes".into(),
        d.join("system-recipes").display().to_string(),
        "--builddir".into(),
        d.join("build").display().to_string(),
        "--profiles".into(),
        d.join("profiles").display().to_string(),
        "--root".into(),
        d.join("root").display().to_string(),
    ]
}

fn base_envs(d: &Path) -> Vec<String> {
    vec![
        format!("NAWA_SYSCONFDIR={}", d.join("no-sysconf").display()),
        format!("NAWA_REPO={}", d.join("repo").display()),
        format!("XDG_CACHE_HOME={}", d.join("usercache").display()),
        format!("HOME={}", d.join("home").display()),
        "NO_COLOR=1".to_string(),
        "PATH=/usr/bin:/bin:/usr/sbin:/sbin".to_string(),
    ]
}

/// Run nawa unprivileged against the scratch tree.
fn nawa(d: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let mut envs = base_envs(d);
    for (k, v) in extra_env {
        envs.push(format!("{k}={v}"));
    }
    let mut full = base_args(d);
    full.extend(args.iter().map(|a| a.to_string()));

    if is_root() {
        let _ = fs::create_dir_all(d.join("home"));
        let bin = d.join("nawa-bin");
        if fs::hard_link(nawa_bin(), &bin).is_err() && !bin.exists() {
            fs::copy(nawa_bin(), &bin).unwrap();
        }
        let _ = fs::set_permissions(&bin, fs::Permissions::from_mode(0o755));
        chown_all(d, 65534, 65534);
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
        let mut cmd = Command::new(nawa_bin());
        cmd.env_remove("NAWA_CONFIG")
            .env_remove("NAWA_INSTALL_MODE")
            .env_remove("NAWA_OFFLINE")
            .env_remove("http_proxy")
            .env_remove("https_proxy")
            .env_remove("HTTP_PROXY")
            .env_remove("HTTPS_PROXY")
            .env_remove("all_proxy")
            .env_remove("ALL_PROXY")
            .current_dir(d)
            .args(&full);
        for e in &envs {
            let (k, v) = e.split_once('=').unwrap();
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    }
}

/// Run nawa as the test runner itself (the root case).
fn nawa_as_runner(d: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(nawa_bin());
    cmd.env_remove("NAWA_CONFIG")
        .env_remove("NAWA_INSTALL_MODE")
        .env_remove("NAWA_OFFLINE")
        .current_dir(d)
        .args(base_args(d))
        .args(args);
    for e in base_envs(d) {
        let (k, v) = e.split_once('=').unwrap();
        cmd.env(k, v);
    }
    cmd.output().unwrap()
}

fn chown_all(dir: &Path, uid: u32, gid: u32) {
    use std::os::unix::fs::chown;
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o755));
    let _ = chown(dir, Some(uid), Some(gid));
    for e in walkdir::WalkDir::new(dir).into_iter().flatten() {
        let _ = chown(e.path(), Some(uid), Some(gid));
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).to_string()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).to_string()
}

fn ok_doc(o: &Output) -> serde_json::Value {
    assert!(o.status.success(), "failed:\n{}\n{}", stdout(o), stderr(o));
    serde_json::from_str(&stdout(o))
        .unwrap_or_else(|e| panic!("stdout is not one JSON document ({e}):\n{}", stdout(o)))
}

/// Extracted recipe trees under the per-user cache, if any.
fn user_recipe_trees(d: &Path) -> Vec<PathBuf> {
    let root = d.join("usercache/nawa/recipes");
    let mut trees = Vec::new();
    for key in walkdir::WalkDir::new(&root).max_depth(1).into_iter().flatten() {
        if key.depth() == 1 {
            for rev in walkdir::WalkDir::new(key.path())
                .max_depth(1)
                .into_iter()
                .flatten()
            {
                if rev.depth() == 1 && rev.file_type().is_dir() {
                    trees.push(rev.path().to_path_buf());
                }
            }
        }
    }
    trees
}

#[test]
fn search_and_info_fetch_the_bundle_into_the_user_cache() {
    let d = scratch("search-info");
    publish(&d, "aaa111", "4.4");
    block_system_cache(&d);

    let o = nawa(&d, &["search", "make", "--json"], &[]);
    let v = ok_doc(&o);
    assert_eq!(v["command"], "search");
    assert_eq!(v["results"][0]["name"], "make");
    assert_eq!(v["results"][0]["version"], "4.4");
    assert_eq!(v["results"][0]["category"], "tools");
    assert!(
        stderr(&o).contains("per-user recipes cache"),
        "fallback should be announced on stderr: {}",
        stderr(&o)
    );

    let v = ok_doc(&nawa(&d, &["info", "make", "--json"], &[]));
    assert_eq!(v["package"]["name"], "make");
    assert_eq!(v["package"]["version"], "4.4");
    assert!(
        v["package"]["recipe_path"]
            .as_str()
            .unwrap()
            .contains("usercache"),
        "recipe must come from the per-user cache: {v}"
    );

    // outdated (recipes source) is a read too
    let v = ok_doc(&nawa(&d, &["outdated", "--json"], &[]));
    assert_eq!(v["source"], "recipes");

    // the configured tree was not written: that is sync's privileged job
    assert!(!d.join("system-recipes").exists());
    let trees = user_recipe_trees(&d);
    assert_eq!(trees.len(), 1, "one extracted tree: {trees:?}");
    assert!(
        trees[0]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("aaa111-"),
        "cache dir is keyed by bundle rev+sha: {trees:?}"
    );
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn new_bundle_revision_replaces_the_cached_tree() {
    let d = scratch("rev-replace");
    publish(&d, "aaa111", "4.4");
    block_system_cache(&d);
    let v = ok_doc(&nawa(&d, &["info", "make", "--json"], &[]));
    assert_eq!(v["package"]["version"], "4.4");

    publish(&d, "bbb222", "4.5");
    let v = ok_doc(&nawa(&d, &["info", "make", "--json"], &[]));
    assert_eq!(v["package"]["version"], "4.5");
    let trees = user_recipe_trees(&d);
    assert_eq!(trees.len(), 1, "old revision pruned: {trees:?}");
    assert!(trees[0]
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("bbb222-"));
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn dry_run_plan_reads_the_cache_but_apply_and_build_do_not() {
    let d = scratch("plan-apply");
    publish(&d, "aaa111", "4.4");
    block_system_cache(&d);

    // dry-run plan: a read, served by the fetched bundle
    let v = ok_doc(&nawa(&d, &["install", "--dry-run", "--json", "make"], &[]));
    assert_eq!(v["command"], "plan");
    assert_eq!(v["dry_run"], true);
    assert_eq!(v["packages"][0]["name"], "make");
    assert_eq!(v["packages"][0]["source"], "build");

    // applying a source build must not trust the per-user cache: it
    // fails honestly, naming `nawa sync`, and installs nothing
    let o = nawa(&d, &["install", "--build", "--yes", "make"], &[]);
    assert!(!o.status.success(), "apply must fail: {}", stderr(&o));
    assert!(stderr(&o).contains("nawa sync"), "{}", stderr(&o));
    assert!(!d.join("root/usr/share/make").exists());

    // `nawa build` likewise
    let o = nawa(&d, &["build", "make"], &[]);
    assert!(!o.status.success(), "build must fail: {}", stderr(&o));
    assert!(stderr(&o).contains("nawa sync"), "{}", stderr(&o));
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn tampered_bundle_is_rejected() {
    let d = scratch("tamper");
    publish(&d, "aaa111", "4.4");
    block_system_cache(&d);
    let bundle = d.join("repo/recipes-aaa111.recipes.tar.zst");
    let mut bytes = fs::read(&bundle).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    fs::write(&bundle, bytes).unwrap();

    let o = nawa(&d, &["search", "make", "--json"], &[]);
    assert!(!o.status.success(), "tampered bundle must fail");
    assert!(stderr(&o).contains("sha256"), "{}", stderr(&o));
    assert!(
        user_recipe_trees(&d).is_empty(),
        "a tampered bundle must not publish a tree"
    );
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn offline_with_cache_works_and_without_cache_is_honest() {
    let d = scratch("offline");
    publish(&d, "aaa111", "4.4");
    block_system_cache(&d);

    // cold cache + offline + remote repository: honest error naming
    // offline and sync, never a bare "recipe not found"
    let o = nawa(
        &d,
        &["search", "make", "--json"],
        &[
            ("NAWA_OFFLINE", "1"),
            ("NAWA_REPO", "https://invalid.example/repo"),
        ],
    );
    assert!(!o.status.success());
    let err = stderr(&o);
    assert!(err.contains("offline"), "{err}");
    assert!(err.contains("nawa sync"), "{err}");
    assert!(!err.contains("recipe not found"), "{err}");

    // warm the cache online, then remove the repository entirely:
    // offline search is served by the verified cached tree
    let v = ok_doc(&nawa(&d, &["search", "make", "--json"], &[]));
    assert_eq!(v["results"][0]["name"], "make");
    fs::remove_dir_all(d.join("repo")).unwrap();
    let v = ok_doc(&nawa(
        &d,
        &["search", "make", "--json"],
        &[("NAWA_OFFLINE", "1")],
    ));
    assert_eq!(v["results"][0]["name"], "make");
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn root_never_reads_the_user_recipes_cache() {
    if !is_root() {
        println!("SKIP: test runner is not root");
        return;
    }
    let d = scratch("root");
    publish(&d, "aaa111", "4.4");
    block_system_cache(&d);

    // populate the per-user cache unprivileged
    let v = ok_doc(&nawa(&d, &["search", "make", "--json"], &[]));
    assert_eq!(v["results"][0]["name"], "make");
    assert_eq!(user_recipe_trees(&d).len(), 1);

    // root, same user cache visible, system cache blocked: root must
    // not consume the user-writable tree
    let o = nawa_as_runner(&d, &["search", "make", "--json"]);
    assert!(
        !o.status.success(),
        "root must not read the user cache:\n{}\n{}",
        stdout(&o),
        stderr(&o)
    );
    assert!(stderr(&o).contains("nawa sync"), "{}", stderr(&o));
    let _ = fs::remove_dir_all(&d);
}
