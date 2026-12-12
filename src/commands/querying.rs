//! read-only query commands: search, info, why, deps, query, files, owner.

use crate::adapters::db;
use crate::adapters::humanize::format_size;
use crate::application::context::{Ctx, ReadOpts};
use crate::application::features::package::query;
use crate::application::features::package::revdep;
use crate::deps;
use crate::presentation::color::Palette;
use crate::presentation::color::Stream;
use crate::presentation::humanize::format_date;
use crate::presentation::json;
use crate::recipe;
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;

/// The store category of a recipe: its parent directory in the recipes
/// tree (`recipes/<category>/<name>/recipe.toml`). `None` for a recipe
/// sitting directly under the tree root (no category directory).
fn category_of(recipes_root: &Path, recipe_dir: &Path) -> Option<String> {
    let parent = recipe_dir.parent()?;
    if parent == recipes_root {
        return None;
    }
    parent.file_name().map(|n| n.to_string_lossy().to_string())
}

/// One recipe as a JSON object (the `search` result / `info` package
/// shape): identity and metadata from the recipe, plus installed state.
fn recipe_json(
    recipes_root: &Path,
    name: &str,
    rec: &recipe::Recipe,
    installed: Option<&db::Entry>,
) -> Value {
    json!({
        "name": name,
        "version": rec.package.version,
        "rel": rec.package.rel,
        "arch": rec.arch(),
        "summary": rec.package.summary,
        "license": rec.package.license,
        "category": category_of(recipes_root, &rec.dir),
        "installed": installed.is_some(),
        "installed_version": installed.map(|e| format!("{}-{}", e.version, e.rel)),
    })
}

pub(crate) fn cmd_search(ctx: &Ctx, term: &str, glob: bool, json_out: bool) -> Result<()> {
    // read-only: on a fresh system (no synced tree yet) this fetches
    // the signed recipes bundle into the cache instead of searching
    // an empty tree
    let tree = ctx.recipes_for_read(&ReadOpts::fetch())?;
    let all = ctx.load_all_read(&ReadOpts::fetch())?;
    let db = db::Db::new(&ctx.root);
    let entries = db.installed()?;
    let installed: HashMap<&str, &db::Entry> =
        entries.iter().map(|e| (e.name.as_str(), e)).collect();
    let hits = query::search_matches(&all, term, glob);

    if json_out {
        let mut doc = json::document("search");
        doc.insert("term".to_string(), json!(term));
        doc.insert(
            "results".to_string(),
            Value::Array(
                hits.iter()
                    .map(|(name, rec)| {
                        recipe_json(&tree, name, rec, installed.get(*name).copied())
                    })
                    .collect(),
            ),
        );
        json::print_document(&Value::Object(doc));
        if hits.is_empty() {
            // same contract as the human form: no match exits 1, but the
            // (empty) document above is still the whole stdout answer
            std::process::exit(1);
        }
        return Ok(());
    }

    let pal = Palette::auto(Stream::Stdout);
    for (name, rec) in &hits {
        let nl = name.to_lowercase();
        let mark = if installed.contains_key(*name) {
            pal.ok("*")
        } else {
            " ".to_string()
        };
        println!(
            "{mark} {} {}  {}",
            pal.name(&format!(
                "{:<24}",
                crate::presentation::table::truncate(&nl, 24)
            )),
            pal.ver(&format!(
                "{:<12}",
                format!("{}-{}", rec.package.version, rec.package.rel)
            )),
            pal.dim(&rec.package.summary),
        );
    }
    if hits.is_empty() {
        crate::nawa_note_stderr!("no recipes match {term:?} in {}", tree.display());
        std::process::exit(1);
    }
    Ok(())
}

pub(crate) fn cmd_info(ctx: &Ctx, name: &str, json_out: bool) -> Result<()> {
    let tree = ctx.recipes_for_read(&ReadOpts::fetch())?;
    let (rec, recipe_path) = recipe::locate(&tree, name)?;
    let db = db::Db::new(&ctx.root);
    let entry = db.entry(name)?;

    if json_out {
        let mut package = recipe_json(&tree, name, &rec, entry.as_ref());
        let obj = package.as_object_mut().expect("recipe_json is an object");
        obj.insert(
            "recipe_path".to_string(),
            json!(recipe_path.display().to_string()),
        );
        obj.insert(
            "source".to_string(),
            if rec.package.source.is_empty() {
                Value::Null
            } else {
                json!(rec.package.source)
            },
        );
        obj.insert(
            "source_sha256_pinned".to_string(),
            json!(!rec.package.sha256.is_empty()),
        );
        obj.insert(
            "depends".to_string(),
            json!({
                "build": rec.build_deps(),
                "run": rec.depends.run,
                "check": rec.depends.check,
            }),
        );
        obj.insert(
            "sandbox".to_string(),
            json!({ "network": rec.sandbox.network, "sysfs": rec.sandbox.sysfs }),
        );
        obj.insert(
            "installed_detail".to_string(),
            match &entry {
                Some(e) => json!({
                    "version": e.version,
                    "rel": e.rel,
                    "arch": e.arch,
                    "reason": e.reason,
                    "install_date": e.install_date,
                    "size": json::size_or_null(e.size),
                    "files": db.files(name)?.len(),
                    "run_deps": e.run,
                }),
                None => Value::Null,
            },
        );
        let mut doc = json::document("info");
        doc.insert("package".to_string(), package);
        json::print_document(&Value::Object(doc));
        return Ok(());
    }

    let pal = Palette::auto(Stream::Stdout);

    let row = |label: &str, value: String| {
        println!("{:<10} {}", pal.header(&format!("{label}:")), value);
    };

    row("name", pal.name(name));
    row("recipe", recipe_path.display().to_string());
    row(
        "version",
        pal.ver(&format!("{}-{}", rec.package.version, rec.package.rel)),
    );
    row("arch", rec.arch());
    if !rec.package.summary.is_empty() {
        row("summary", rec.package.summary.clone());
    }
    if !rec.package.license.is_empty() {
        row("license", rec.package.license.join(", "));
    }
    let src = if rec.package.source.is_empty() {
        "(meta package — no source)".to_string()
    } else if let Some(p) = rec.package.source.strip_prefix("local:") {
        format!("local:{p}")
    } else if rec.package.sha256.is_empty() {
        pal.warn(&format!(
            "{} (source sha256 NOT pinned)",
            rec.package.source
        ))
    } else {
        format!("{} (sha256 pinned)", rec.package.source)
    };
    row("source", src);

    let dep = |list: &[String]| {
        if list.is_empty() {
            "-".to_string()
        } else {
            list.join(", ")
        }
    };
    println!(
        "{:<10} {} build: {}  run: {}  check: {}",
        pal.header("depends:"),
        pal.dim("·"),
        pal.dim(&dep(&rec.build_deps())),
        pal.dim(&dep(&rec.depends.run)),
        pal.dim(&dep(&rec.depends.check)),
    );
    row(
        "sandbox",
        format!(
            "network={} sysfs={}",
            if rec.sandbox.network { "on" } else { "off" },
            if rec.sandbox.sysfs { "on" } else { "off" },
        ),
    );

    match entry {
        Some(e) => {
            let mut detail = format!(
                "{} ({}, installed {})",
                pal.ok(&e.version_full()),
                e.reason,
                format_date(e.install_date),
            );
            if e.size > 0 {
                detail.push_str(&format!(", {}", format_size(e.size)));
            }
            let nfiles = db.files(name)?.len();
            if nfiles > 0 {
                detail.push_str(&format!(", {nfiles} files"));
            }
            row("installed", detail);
        }
        None => row("installed", pal.dim("not installed")),
    }
    Ok(())
}

pub(crate) fn cmd_why(ctx: &Ctx, name: &str, tree: bool) -> Result<()> {
    let pal = Palette::auto(Stream::Stdout);
    let data = query::why(&ctx.root, name)?;
    let entry = data.entry;
    let dependents = data.dependents;

    match &entry {
        Some(e) => {
            let reason = if e.reason == "explicit" {
                pal.ok(&e.reason)
            } else {
                pal.dim(&e.reason)
            };
            println!(
                "{} — {} ({})",
                pal.name(name),
                pal.ver(&e.version_full()),
                reason
            );
        }
        None => println!("{} — {}", pal.name(name), pal.dim("not installed")),
    }

    if dependents.is_empty() {
        println!("  nothing installed depends on it");
    } else {
        println!(
            "  required by {}:",
            crate::presentation::humanize::plural(dependents.len(), "installed package")
        );
        for d in &dependents {
            println!("    {}", pal.name(d));
        }
    }

    if tree {
        let recipes_tree = ctx.recipes_for_read(&ReadOpts::fetch())?;
        let all = ctx.load_all_read(&ReadOpts::fetch())?;
        let rdeps = query::recipe_dependents(name, &all);
        if rdeps.is_empty() {
            println!("  no recipe in {} depends on it", recipes_tree.display());
        } else {
            println!(
                "  required by {} recipe(s) in {}:",
                rdeps.len(),
                recipes_tree.display()
            );
            for (n, kinds) in &rdeps {
                println!("    {} ({})", pal.name(n), pal.dim(&kinds.join(", ")));
            }
        }
    }

    if entry.is_none() && dependents.is_empty() {
        bail!("`{name}` is not installed and nothing depends on it");
    }
    Ok(())
}

pub(crate) fn cmd_deps(ctx: &Ctx, name: &str) -> Result<()> {
    let db = db::Db::new(&ctx.root);
    // installed `version-rel` per name: a member installed at an older
    // version than its recipe still needs installing (see
    // `deps::retain_needing_install`) — the seed rootfs predates the
    // published repository, and a name-only "installed" check drops it.
    let installed: HashMap<String, String> = db
        .installed()?
        .into_iter()
        .map(|e| (e.name, format!("{}-{}", e.version, e.rel)))
        .collect();
    let known = ctx.load_all_read(&ReadOpts::fetch())?;
    let Some(target) = known.get(name) else {
        if installed.contains_key(name) {
            return Ok(());
        }
        bail!(
            "unknown package: `{name}`{}",
            crate::suggest::hint(name, &known.keys().cloned().collect::<Vec<_>>())
        );
    };

    // Report the same members that buildroot() will assemble: base-devel,
    // build dependencies, and each member's transitive runtime dependencies.
    // Keep dependency-first order so callers that import the archives one
    // by one never install a package before its run requirements.
    let mut names = crate::build::closure::buildroot_order(target, &known, false)?;
    names = deps::retain_needing_install(names, &installed, &known);
    if !names.iter().any(|dependency| dependency == name) {
        names.push(name.to_string());
    }

    let pal = Palette::auto(Stream::Stdout);
    for (i, package_name) in names.iter().enumerate() {
        let recipe = known.get(package_name).ok_or_else(|| {
            anyhow::anyhow!("build dependency recipe disappeared: {package_name}")
        })?;
        let bdeps = recipe.build_deps();
        println!(
            "{:>3}. {} (build deps: {})",
            i + 1,
            pal.ver(&recipe.id()),
            pal.dim(&if bdeps.is_empty() {
                "-".into()
            } else {
                bdeps.join(", ")
            })
        );
    }
    Ok(())
}

pub(crate) fn cmd_deps_all(ctx: &Ctx, include_installed: bool) -> Result<()> {
    let tree = ctx.recipes_for_read(&ReadOpts::fetch())?;
    let all = ctx.load_all_read(&ReadOpts::fetch())?;
    if all.is_empty() {
        bail!("no recipes found under {}", tree.display());
    }
    let db = db::Db::new(&ctx.root);
    // default: skip what the db already records (a resumed stage2 rebuilds
    // only what is missing). --include-installed ignores the db entirely so
    // a stage3 world rebuild actually rebuilds everything — the resolver
    // treats "installed" as "done", which would otherwise empty the order.
    let installed: HashSet<String> = if include_installed {
        HashSet::new()
    } else {
        db.installed()?.into_iter().map(|e| e.name).collect()
    };
    let targets: Vec<String> = all.keys().cloned().collect();
    let order = deps::resolve(&targets, &installed, &all)?;
    for r in order {
        println!("{}", r.package.name);
    }
    Ok(())
}

pub(crate) fn cmd_query(
    ctx: &Ctx,
    pattern: Option<&str>,
    explicit: bool,
    deps: bool,
    json_out: bool,
) -> Result<()> {
    let db = db::Db::new(&ctx.root);
    let mut pkgs = db.installed()?;
    if explicit {
        pkgs.retain(|p| p.reason != "dependency");
    } else if deps {
        pkgs.retain(|p| p.reason == "dependency");
    }
    let needle = pattern.map(|p| p.to_lowercase());
    if let Some(n) = &needle {
        pkgs.retain(|p| p.name.to_lowercase().contains(n));
    }

    if json_out {
        pkgs.sort_by(|a, b| a.name.cmp(&b.name));
        let mut doc = json::document("query");
        doc.insert(
            "packages".to_string(),
            Value::Array(pkgs.iter().map(installed_json).collect()),
        );
        json::print_document(&Value::Object(doc));
        if pkgs.is_empty() && pattern.is_some() {
            // no-match pattern exits 1, as in the human form; an empty
            // database with no pattern is a successful empty answer
            std::process::exit(1);
        }
        return Ok(());
    }

    let pal = Palette::auto(Stream::Stdout);
    if pkgs.is_empty() {
        if pattern.is_some() {
            crate::nawa_info_stderr!(
                "no installed package matches {:?}",
                pattern.unwrap_or_default()
            );
            std::process::exit(1);
        }
        crate::nawa_info!("no packages installed in {}", ctx.root.display());
        return Ok(());
    }
    // the header is always printed; Palette degrades to plain text when
    // colors are off, so there is no separate piped-output path
    println!(
        "{} {} {} {}",
        pal.header(&format!("{:<24}", "PACKAGE")),
        pal.header(&format!("{:<12}", "VERSION")),
        pal.header(&format!("{:<6}", "REL")),
        pal.header("REASON"),
    );
    for p in pkgs {
        let reason = if p.reason == "explicit" {
            pal.ok(&p.reason)
        } else {
            pal.dim(&p.reason)
        };
        println!(
            "{} {} {} {}",
            pal.name(&format!(
                "{:<24}",
                crate::presentation::table::truncate(&p.name, 24)
            )),
            pal.ver(&format!("{:<12}", p.version)),
            pal.dim(&format!("rel-{:<3}", p.rel)),
            reason,
        );
    }
    Ok(())
}

/// One installed package as a JSON object (the `query` shape).
fn installed_json(e: &db::Entry) -> Value {
    json!({
        "name": e.name,
        "version": e.version,
        "rel": e.rel,
        "arch": e.arch,
        "reason": e.reason,
        "install_date": e.install_date,
        "size": json::size_or_null(e.size),
        "run_deps": e.run,
    })
}

pub(crate) fn cmd_files(ctx: &Ctx, name: &str) -> Result<()> {
    let db = db::Db::new(&ctx.root);
    if db.entry(name)?.is_none() {
        bail!("`{name}` is not installed");
    }
    for f in db.files(name)? {
        println!("{f}");
    }
    Ok(())
}

pub(crate) fn cmd_owner(ctx: &Ctx, file: &str) -> Result<()> {
    let db = db::Db::new(&ctx.root);
    let owners = db.file_owners()?;
    match owners.get(file) {
        Some(owner) => println!("{file} is owned by {owner}"),
        None => bail!("no installed package owns {file}"),
    }
    Ok(())
}

/// `nawa revdep`: broken shared-library links among installed packages (and,
/// with `--unowned`, among files no package owns). Exits non-zero when
/// anything is broken, so scripts can gate on it; `--json` prints one JSON
/// document instead of the text report.
#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_revdep(
    ctx: &Ctx,
    names: &[String],
    lib_dirs: &[String],
    ignore: &[String],
    no_symlinks: bool,
    unowned: bool,
    scan_dirs: &[String],
    json: bool,
    no_suggest: bool,
) -> Result<()> {
    let db = db::Db::new(&ctx.root);
    for n in names {
        if db.entry(n)?.is_none() {
            bail!("`{n}` is not installed");
        }
    }
    let opts = revdep::Options {
        lib_dirs,
        ignore,
        symlinks: !no_symlinks,
        unowned,
        scan_dirs,
    };
    let rep = revdep::scan(&ctx.root, &db, names, &opts)?;

    // which package provides what is missing? (archives built here, then recipe names)
    let missing = rep.missing_libs();
    let sug = if no_suggest || missing.is_empty() {
        revdep::Suggestions::new()
    } else {
        // suggestions are best-effort: use an already-cached tree,
        // never fetch one just to name a provider
        let recipes: Vec<String> = ctx
            .load_all_read(&ReadOpts::cached_only())
            .map(|m| m.into_keys().collect())
            .unwrap_or_default();
        let installed: std::collections::HashSet<String> =
            db.installed()?.into_iter().map(|e| e.name).collect();
        revdep::suggest(&missing, &ctx.builddir.join("out"), &recipes, &installed)
    };

    let unowned_note = if rep.unowned.is_clean() {
        ""
    } else {
        " and unowned files"
    };
    if json {
        println!("{}", rep.to_json(&sug));
        if rep.is_clean() {
            return Ok(());
        }
        bail!(
            "broken links found in {}{unowned_note}",
            crate::presentation::humanize::plural(rep.packages.len(), "package")
        );
    }

    let pal = Palette::auto(Stream::Stdout);
    for (pkg, pr) in &rep.packages {
        println!("{}", pal.name(pkg));
        print!("{}", fmt_revdep_pkg(&pal, pr, &sug));
    }
    if !rep.unowned.is_clean() {
        println!("{}", pal.name("(not owned by any package)"));
        print!("{}", fmt_revdep_pkg(&pal, &rep.unowned, &sug));
    }
    if rep.unparseable > 0 {
        crate::nawa_warn!(
            "{} could not be parsed",
            crate::presentation::humanize::plural(rep.unparseable, "ELF file")
        );
    }
    let extra = if rep.unowned_checked {
        format!(
            " + {}",
            crate::presentation::humanize::plural(rep.unowned_files, "unowned file")
        )
    } else {
        String::new()
    };
    println!(
        "{}",
        pal.dim(&format!(
            "scanned {} in {}{extra}",
            crate::presentation::humanize::plural(rep.elf_files, "ELF file"),
            crate::presentation::humanize::plural(rep.scanned_packages, "package")
        ))
    );
    if rep.is_clean() {
        println!("{}", pal.ok("all links OK"));
        return Ok(());
    }
    if !rep.packages.is_empty() {
        let broken: Vec<&str> = rep.packages.keys().map(|s| s.as_str()).collect();
        println!("packages to rebuild: {}", broken.join(" "));
    }
    bail!(
        "broken links found in {}{unowned_note}",
        crate::presentation::humanize::plural(rep.packages.len(), "package")
    )
}

/// The text report of one package (or of the unowned files).
fn fmt_revdep_pkg(pal: &Palette, pr: &revdep::PkgReport, sug: &revdep::Suggestions) -> String {
    use std::fmt::Write as _;
    let mut s = String::new();
    for f in &pr.files {
        let _ = writeln!(s, "  {}", f.path);
        for m in &f.missing {
            let note = if m.wrong_arch {
                " (wrong architecture)"
            } else {
                ""
            };
            let _ = writeln!(s, "      {} {}{note}", pal.err("missing:"), m.name);
            for p in sug.get(&m.name).into_iter().flatten() {
                let _ = writeln!(s, "        {} {}", pal.dim("->"), fmt_provider(p));
            }
        }
        if let Some(i) = &f.interp {
            let _ = writeln!(s, "      {} {i}", pal.err("missing interpreter:"));
        }
    }
    for l in &pr.dead_links {
        let _ = writeln!(s, "  {l}  {}", pal.warn("(broken symlink)"));
    }
    s
}

fn fmt_provider(p: &revdep::Provider) -> String {
    let how = match p.source {
        revdep::Source::Archive => "ships it",
        revdep::Source::Recipe => "name match",
    };
    if p.installed {
        format!(
            "{} ({how}) is installed but lacks the file — reinstall or rebuild it",
            p.package
        )
    } else {
        format!(
            "{} ({how}) is not installed — nawa install {}",
            p.package, p.package
        )
    }
}

/// After install / update / remove: re-check what the change can have broken
/// (the packages themselves and everything that depends on them). Returns a
/// one-line note for the caller's summary when something is broken, or `None`
/// when clean — a successful command ends on its summary, not on a warning.
/// The per-package detail prints only at `--verbose`. Never fails the
/// command; `NAWA_NO_REVDEP=1` turns it off.
pub(crate) fn revdep_note(ctx: &Ctx, changed: &[String]) -> Option<String> {
    if std::env::var("NAWA_NO_REVDEP").is_ok_and(|v| !v.is_empty() && v != "0") {
        return None;
    }
    let db = db::Db::new(&ctx.root);
    let opts = revdep::Options {
        lib_dirs: &[],
        ignore: &[],
        symlinks: true,
        unowned: false,
        scan_dirs: &[],
    };
    let checked = revdep::affected(&db, changed).and_then(|names| {
        if names.is_empty() {
            Ok(revdep::Report::default())
        } else {
            revdep::scan(&ctx.root, &db, &names, &opts)
        }
    });
    let rep = match checked {
        Ok(r) => r,
        Err(e) => {
            crate::nawa_warn_chain!(e.context("revdep check failed"));
            return None;
        }
    };
    if rep.is_clean() {
        return None;
    }
    let pkgs: Vec<&str> = rep.packages.keys().map(|s| s.as_str()).collect();
    let note = format!(
        " — {} have broken shared-library links, see `nawa revdep {}`",
        crate::presentation::humanize::plural(pkgs.len(), "package"),
        pkgs.join(" ")
    );
    if crate::presentation::output::is_verbose() {
        let pal = Palette::auto(Stream::Stderr);
        let none = revdep::Suggestions::new();
        crate::nawa_warn!("this change left broken shared-library links:");
        for (pkg, pr) in &rep.packages {
            eprintln!("{}", pal.name(pkg));
            eprint!("{}", fmt_revdep_pkg(&pal, pr, &none));
        }
        crate::nawa_info_stderr!(
            "details and fixes: nawa revdep {}   (silence: NAWA_NO_REVDEP=1)",
            pkgs.join(" ")
        );
    }
    Some(note)
}

/// Every known package name: the recipes tree plus the local db. One bare
/// name per line — the completion scripts call this dynamically.
pub(crate) fn cmd_complete_pkgs(ctx: &Ctx) -> Result<()> {
    // completion must stay instant and local: cached tree only
    let mut names: BTreeSet<String> = ctx
        .load_all_read(&ReadOpts::cached_only())?
        .into_keys()
        .collect();
    for e in db::Db::new(&ctx.root).installed()? {
        names.insert(e.name);
    }
    for n in names {
        println!("{n}");
    }
    Ok(())
}

// ---- presentation helpers (unit-tested below) ------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, version: &str) -> db::Entry {
        db::Entry {
            name: name.to_string(),
            version: version.to_string(),
            rel: 2,
            arch: "x86_64".to_string(),
            reason: "explicit".to_string(),
            run: vec!["glibc".to_string()],
            install_date: 1_700_000_000,
            size: 4096,
            artifact_sha256: String::new(),
        }
    }

    #[test]
    fn installed_json_shape_is_stable() {
        let v = installed_json(&entry("curl", "8.9"));
        assert_eq!(v["name"], "curl");
        assert_eq!(v["version"], "8.9");
        assert_eq!(v["rel"], 2);
        assert_eq!(v["reason"], "explicit");
        assert_eq!(v["size"], 4096);
        assert_eq!(v["run_deps"], json!(["glibc"]));
    }

    #[test]
    fn category_comes_from_the_tree_layout() {
        let root = Path::new("/usr/share/nawa/recipes");
        assert_eq!(
            category_of(root, &root.join("gnome/nautilus")).as_deref(),
            Some("gnome")
        );
        // a recipe directly under the root has no category
        assert_eq!(category_of(root, &root.join("nautilus")), None);
    }
}
