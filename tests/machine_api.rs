//! The machine API (`--json`): one JSON document on stdout, progress on
//! stderr, JSON error documents, selectable `upgrade NAME...`,
//! multi-package `remove` with `--dry-run`, and `outdated --from repo`.
//! Schema contract: docs/machine-api.md.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn nawa_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_nawa"))
}

/// A meta recipe under recipes/<category>/<name> installing
/// /usr/share/<name> containing "<name>-<version>".
fn recipe(dir: &Path, category: &str, name: &str, version: &str, summary: &str, run: &[&str]) {
    let q = run
        .iter()
        .map(|d| format!("{d:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    let r = dir.join("recipes").join(category).join(name);
    fs::create_dir_all(&r).unwrap();
    fs::write(
        r.join("recipe.toml"),
        format!(
            "[package]\nname = \"{name}\"\nversion = \"{version}\"\nrel = 1\narch = [\"x86_64\"]\n\
             summary = \"{summary}\"\nlicense = [\"MIT\"]\n\
             [depends]\nrun = [{q}]\n\
             [build]\ninstall = \"mkdir -p %{{pkgdir}}/usr/share && echo {name}-{version} > %{{pkgdir}}/usr/share/{name}\"\n"
        ),
    )
    .unwrap();
}

/// A repository archive installing /usr/share/<name> containing `body`.
fn archive(out: &Path, name: &str, ver: &str, body: &str) {
    let pkginfo =
        format!("pkgname = {name}\npkgver = {ver}\npkgrel = 1\narch = any\nrundeps = \nsize = 1\n");
    let f = fs::File::create(out).unwrap();
    let enc = zstd::stream::write::Encoder::new(f, 3).unwrap();
    let mut tar = tar::Builder::new(enc);
    let mut hdr = tar::Header::new_gnu();
    hdr.set_size(pkginfo.len() as u64);
    hdr.set_mode(0o644);
    hdr.set_cksum();
    tar.append_data(&mut hdr, ".PKGINFO", pkginfo.as_bytes())
        .unwrap();
    let mut h2 = tar::Header::new_gnu();
    h2.set_size(body.len() as u64);
    h2.set_mode(0o644);
    h2.set_cksum();
    tar.append_data(
        &mut h2,
        format!("payload/usr/share/{name}"),
        body.as_bytes(),
    )
    .unwrap();
    tar.into_inner().unwrap().finish().unwrap();
}

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("nawa-machineapi-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(d.join("root")).unwrap();
    d
}

fn nawa(dir: &Path, args: &[&str]) -> Output {
    Command::new(nawa_bin())
        .env_remove("NAWA_CONFIG")
        .env_remove("NAWA_REPO")
        .env("NAWA_SYSCONFDIR", dir.join("no-sysconf"))
        .env("NAWA_INSTALL_MODE", "build")
        .env("NO_COLOR", "1")
        .current_dir(dir)
        .args(["--recipes", dir.join("recipes").to_str().unwrap()])
        .args(["--builddir", dir.join("build").to_str().unwrap()])
        .args(["--profiles", dir.join("profiles").to_str().unwrap()])
        .args(["--root", dir.join("root").to_str().unwrap()])
        .args(args)
        .output()
        .unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).to_string()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).to_string()
}

/// Parse stdout as the one JSON document; fails the test (with both
/// streams shown) when stdout is not exactly one document.
fn doc(o: &Output) -> serde_json::Value {
    serde_json::from_str(&stdout(o)).unwrap_or_else(|e| {
        panic!(
            "stdout is not one JSON document ({e}):\nstdout:\n{}\nstderr:\n{}",
            stdout(o),
            stderr(o)
        )
    })
}

fn ok_doc(o: &Output) -> serde_json::Value {
    assert!(o.status.success(), "failed:\n{}\n{}", stdout(o), stderr(o));
    doc(o)
}

#[test]
fn search_info_query_json_documents() {
    let d = scratch("query");
    recipe(&d, "tools", "zipper", "1.0", "makes zip archives", &[]);
    recipe(
        &d,
        "tools",
        "unzipper",
        "2.0",
        "opens zip archives",
        &["zipper"],
    );

    // search: both match by summary, category and installed state present
    let v = ok_doc(&nawa(&d, &["search", "zip", "--json"]));
    assert_eq!(v["schema"], 1);
    assert_eq!(v["command"], "search");
    let results = v["results"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["name"], "unzipper");
    assert_eq!(results[0]["category"], "tools");
    assert_eq!(results[0]["installed"], false);
    assert_eq!(results[0]["installed_version"], serde_json::Value::Null);

    // no match: empty document, exit 1
    let o = nawa(&d, &["search", "nothing-matches", "--json"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(doc(&o)["results"].as_array().unwrap().len(), 0);

    // install, then info + query see it
    let o = nawa(&d, &["install", "--yes", "unzipper"]);
    assert!(
        o.status.success(),
        "install:\n{}\n{}",
        stdout(&o),
        stderr(&o)
    );

    let v = ok_doc(&nawa(&d, &["info", "unzipper", "--json"]));
    assert_eq!(v["package"]["name"], "unzipper");
    assert_eq!(v["package"]["installed"], true);
    assert_eq!(v["package"]["depends"]["run"][0], "zipper");
    assert_eq!(v["package"]["installed_detail"]["reason"], "explicit");

    let v = ok_doc(&nawa(&d, &["query", "--json"]));
    let pkgs = v["packages"].as_array().unwrap();
    assert_eq!(pkgs.len(), 2);
    assert_eq!(pkgs[0]["name"], "unzipper"); // sorted by name
    assert_eq!(pkgs[1]["name"], "zipper");
    assert_eq!(pkgs[1]["reason"], "dependency");

    let v = ok_doc(&nawa(&d, &["query", "--explicit", "--json"]));
    assert_eq!(v["packages"].as_array().unwrap().len(), 1);

    // unknown package: JSON error document on stderr, nothing on stdout
    let o = nawa(&d, &["info", "no-such-package", "--json"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stdout(&o).trim().is_empty(), "stdout: {}", stdout(&o));
    let e: serde_json::Value = serde_json::from_str(stderr(&o).trim()).unwrap();
    assert_eq!(e["schema"], 1);
    assert!(e["error"]["message"]
        .as_str()
        .unwrap()
        .contains("no-such-package"));
}

#[test]
fn install_plan_and_remove_json() {
    let d = scratch("plan");
    recipe(&d, "libs", "libfoo", "1.0", "a library", &[]);
    recipe(&d, "apps", "app", "1.0", "an app", &["libfoo"]);

    // dry-run plan: dependencies first, source tagged, nothing installed
    let v = ok_doc(&nawa(&d, &["install", "--dry-run", "--json", "app"]));
    assert_eq!(v["command"], "plan");
    assert_eq!(v["dry_run"], true);
    let pkgs = v["packages"].as_array().unwrap();
    assert_eq!(pkgs.len(), 2);
    assert_eq!(pkgs[0]["name"], "libfoo");
    assert_eq!(pkgs[1]["name"], "app");
    assert_eq!(pkgs[1]["source"], "build");
    assert!(!d.join("root/usr/share/app").exists());

    let o = nawa(&d, &["install", "--yes", "app"]);
    assert!(
        o.status.success(),
        "install:\n{}\n{}",
        stdout(&o),
        stderr(&o)
    );

    // removing libfoo alone is refused up front (app depends on it)
    let o = nawa(&d, &["remove", "--yes", "--json", "libfoo"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(d.join("root/usr/share/libfoo").exists());

    // dry-run multi-remove: plan document, dependents first, nothing removed
    let v = ok_doc(&nawa(
        &d,
        &["remove", "--dry-run", "--json", "libfoo", "app"],
    ));
    assert_eq!(v["command"], "remove");
    assert_eq!(v["dry_run"], true);
    let pkgs = v["packages"].as_array().unwrap();
    assert_eq!(pkgs[0]["name"], "app");
    assert_eq!(pkgs[1]["name"], "libfoo");
    assert!(d.join("root/usr/share/app").exists());

    // real multi-remove in one invocation
    let o = nawa(&d, &["remove", "--yes", "libfoo", "app"]);
    assert!(
        o.status.success(),
        "remove:\n{}\n{}",
        stdout(&o),
        stderr(&o)
    );
    assert!(!d.join("root/usr/share/app").exists());
    assert!(!d.join("root/usr/share/libfoo").exists());
}

#[test]
fn outdated_and_selectable_upgrade_json() {
    let d = scratch("upgrade");
    recipe(&d, "apps", "one", "1.0", "first", &[]);
    recipe(&d, "apps", "two", "1.0", "second", &[]);
    let o = nawa(&d, &["install", "--yes", "one", "two"]);
    assert!(
        o.status.success(),
        "install:\n{}\n{}",
        stdout(&o),
        stderr(&o)
    );

    // repository with newer versions of both
    let repo = d.join("repo");
    fs::create_dir_all(&repo).unwrap();
    archive(
        &repo.join("one-2.0-1.nawa.tar.zst"),
        "one",
        "2.0",
        "one-2.0\n",
    );
    archive(
        &repo.join("two-2.0-1.nawa.tar.zst"),
        "two",
        "2.0",
        "two-2.0\n",
    );
    let o = nawa(
        &d,
        &["repo-create", repo.to_str().unwrap(), "--out", "index.toml"],
    );
    assert!(
        o.status.success(),
        "repo-create:\n{}\n{}",
        stdout(&o),
        stderr(&o)
    );
    let repo_arg = repo.to_str().unwrap().to_string();

    // repoquery sees the repository truth
    let o = Command::new(nawa_bin())
        .env_remove("NAWA_CONFIG")
        .env("NAWA_SYSCONFDIR", d.join("no-sysconf"))
        .env("NAWA_REPO", &repo_arg)
        .current_dir(&d)
        .args(["--root", d.join("root").to_str().unwrap()])
        .args(["repoquery", "one", "--json"])
        .output()
        .unwrap();
    let v = ok_doc(&o);
    assert_eq!(v["results"][0]["name"], "one");
    assert_eq!(v["results"][0]["version"], "2.0");

    // outdated --from repo lists both; recipes still say 1.0
    let o = Command::new(nawa_bin())
        .env_remove("NAWA_CONFIG")
        .env("NAWA_SYSCONFDIR", d.join("no-sysconf"))
        .env("NAWA_REPO", &repo_arg)
        .current_dir(&d)
        .args(["--recipes", d.join("recipes").to_str().unwrap()])
        .args(["--root", d.join("root").to_str().unwrap()])
        .args(["outdated", "--from", "repo", "--json", "--allow-unsigned"])
        .output()
        .unwrap();
    let v = ok_doc(&o);
    assert_eq!(v["source"], "repo");
    assert_eq!(v["updates"].as_array().unwrap().len(), 2);

    let v = ok_doc(&nawa(&d, &["outdated", "--json"]));
    assert_eq!(v["source"], "recipes");
    assert_eq!(v["updates"].as_array().unwrap().len(), 0);

    // selectable upgrade: dry-run plan names only "one"
    let o = nawa(
        &d,
        &[
            "upgrade",
            "--repo",
            &repo_arg,
            "--dry-run",
            "--json",
            "--allow-unsigned",
            "one",
        ],
    );
    let v = ok_doc(&o);
    assert_eq!(v["command"], "upgrade");
    let pkgs = v["packages"].as_array().unwrap();
    assert_eq!(pkgs.len(), 1);
    assert_eq!(pkgs[0]["name"], "one");
    assert_eq!(pkgs[0]["action"], "upgrade");
    assert_eq!(pkgs[0]["installed"]["version"], "1.0");
    assert_eq!(pkgs[0]["available"]["version"], "2.0");
    assert_eq!(v["blocked"], false);

    // apply only "one"; "two" stays at 1.0
    let o = nawa(
        &d,
        &["upgrade", "--repo", &repo_arg, "--yes", "--allow-unsigned", "one"],
    );
    assert!(
        o.status.success(),
        "upgrade:\n{}\n{}",
        stdout(&o),
        stderr(&o)
    );
    assert_eq!(
        fs::read_to_string(d.join("root/usr/share/one"))
            .unwrap()
            .trim(),
        "one-2.0"
    );
    assert_eq!(
        fs::read_to_string(d.join("root/usr/share/two"))
            .unwrap()
            .trim(),
        "two-1.0"
    );

    // naming a package that is not installed is an error
    let o = nawa(
        &d,
        &[
            "upgrade",
            "--repo",
            &repo_arg,
            "--dry-run",
            "--allow-unsigned",
            "ghost",
        ],
    );
    assert_eq!(o.status.code(), Some(1));
}

#[test]
fn protected_packages_cannot_be_removed() {
    let d = scratch("protected");
    recipe(&d, "libs", "libcore", "1.0", "core library", &[]);
    recipe(&d, "base", "glibc", "2.40", "C library", &["libcore"]);
    recipe(&d, "base", "nawa", "1.0", "package manager", &[]);
    recipe(&d, "apps", "app", "1.0", "an app", &[]);

    let o = nawa(&d, &["install", "--yes", "glibc", "nawa", "app"]);
    assert!(
        o.status.success(),
        "install:\n{}\n{}",
        stdout(&o),
        stderr(&o)
    );

    // nawa and glibc refuse removal through the machine API (the store
    // path), even with --force, as a JSON error document
    for name in ["nawa", "glibc"] {
        let o = nawa(&d, &["remove", "--yes", "--force", "--json", name]);
        assert_eq!(o.status.code(), Some(1), "remove {name}");
        assert!(stdout(&o).trim().is_empty(), "stdout: {}", stdout(&o));
        let e: serde_json::Value = serde_json::from_str(stderr(&o).trim()).unwrap();
        assert_eq!(e["schema"], 1);
        assert!(
            e["error"]["message"]
                .as_str()
                .unwrap()
                .contains("protected core package"),
            "remove {name}: {}",
            stderr(&o)
        );
        assert!(d.join(format!("root/usr/share/{name}")).exists());
    }

    // a dependency a protected package requires is refused too
    let o = nawa(&d, &["remove", "--yes", "--force", "libcore"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        stderr(&o).contains("`glibc` requires it"),
        "{}",
        stderr(&o)
    );
    assert!(d.join("root/usr/share/libcore").exists());

    // ordinary removal still works
    let o = nawa(&d, &["remove", "--yes", "app"]);
    assert!(
        o.status.success(),
        "remove app:\n{}\n{}",
        stdout(&o),
        stderr(&o)
    );
    assert!(!d.join("root/usr/share/app").exists());
}
