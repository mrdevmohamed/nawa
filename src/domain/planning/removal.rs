//! Removal planning (design §8): which installed dependency packages are
//! orphans, and the order a removal set must be applied in. Pure decisions
//! over normalized inputs (§8.1 installed records); `plan.rs` adapts
//! database records and recipes and delegates.

use crate::domain::package::relations::Requirement;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// The only packages protected from removal: the package manager itself
/// and the C library every dynamically linked program needs. Removing
/// either leaves the system unusable and unrecoverable through nawa.
///
/// This is deliberately independent of installed dependency metadata: old or
/// incomplete package records must not make these packages look removable.
/// Upgrading/reinstalling them stays allowed — only removal is refused.
pub(crate) const PROTECTED_PACKAGES: [&str; 2] = ["nawa", "glibc"];

pub(crate) fn is_protected_package(name: &str) -> bool {
    PROTECTED_PACKAGES.contains(&name)
}

/// Installed run-dependency closure of the protected packages, mapped to
/// the protected package that (transitively) requires each entry. The
/// protected packages themselves are not included. Removing anything in
/// this map would break a protected package just as surely as removing
/// the protected package itself, so it is refused the same way.
pub(crate) fn protected_dependency_closure(
    installed: &[InstalledPkg],
) -> BTreeMap<String, String> {
    let installed_names: HashSet<&str> = installed.iter().map(|e| e.name.as_str()).collect();
    let by_name: HashMap<&str, &InstalledPkg> =
        installed.iter().map(|e| (e.name.as_str(), e)).collect();
    let mut closure: BTreeMap<String, String> = BTreeMap::new();
    for root in PROTECTED_PACKAGES {
        let Some(root_pkg) = by_name.get(root) else {
            continue;
        };
        let mut stack: Vec<String> = root_pkg
            .run
            .iter()
            .filter_map(|d| Requirement::parse(d).ok().map(|r| r.name))
            .filter(|d| installed_names.contains(d.as_str()))
            .collect();
        while let Some(n) = stack.pop() {
            if is_protected_package(&n) || closure.contains_key(&n) {
                continue;
            }
            closure.insert(n.clone(), root.to_string());
            if let Some(e) = by_name.get(n.as_str()) {
                stack.extend(
                    e.run
                        .iter()
                        .filter_map(|d| Requirement::parse(d).ok().map(|r| r.name))
                        .filter(|d| installed_names.contains(d.as_str())),
                );
            }
        }
    }
    closure
}

/// Why removing `targets` must be refused, if it must: a target is a
/// protected package, or an installed protected package still requires
/// it (directly or transitively). `--force` never overrides this.
pub(crate) fn removal_refusal(targets: &[String], installed: &[InstalledPkg]) -> Option<String> {
    for name in targets {
        if is_protected_package(name) {
            return Some(format!(
                "cannot remove protected core package `{name}`; it is required for a usable Faseela system"
            ));
        }
    }
    let closure = protected_dependency_closure(installed);
    for name in targets {
        if let Some(root) = closure.get(name) {
            return Some(format!(
                "cannot remove `{name}`; protected core package `{root}` requires it"
            ));
        }
    }
    None
}

/// One installed package as the removal planner sees it.
#[derive(Debug, Clone)]
pub(crate) struct InstalledPkg {
    pub(crate) name: String,
    /// installed as a dependency (db reason `dependency`) — the only kind
    /// `autoremove` may remove
    pub(crate) is_dependency: bool,
    /// the run dependencies recorded in the database
    pub(crate) run: Vec<String>,
}

/// Dependency packages nothing needs any more: the names, in the order the
/// installed records were given.
///
/// A package is *kept* when it was not installed as a dependency, or is
/// reachable from a kept package through its recorded run dependencies.
/// Unless `build_deps` is set, the **build** dependencies named by the
/// candidate of a kept package are kept too — in a source distribution the
/// compiler and the -dev libraries are what the next rebuild needs.
///
/// `known_deps` maps a package name to its candidate's full dependency
/// list (build + run, declaration order). Only dependencies that are
/// themselves installed are walked.
pub(crate) fn orphans(
    installed: &[InstalledPkg],
    known_deps: &BTreeMap<String, Vec<String>>,
    build_deps: bool,
) -> Vec<String> {
    let installed_names: HashSet<&str> = installed.iter().map(|e| e.name.as_str()).collect();
    if installed
        .iter()
        .any(|e| e.run.iter().any(|r| Requirement::parse(r).is_err()))
    {
        // Unknown/corrupt dependency edges cannot prove any package orphaned.
        return Vec::new();
    }
    let by_name: HashMap<&str, &InstalledPkg> =
        installed.iter().map(|e| (e.name.as_str(), e)).collect();
    let mut keep: BTreeSet<String> = BTreeSet::new();
    // Protected packages are roots whatever their recorded reason: their
    // whole dependency closure stays, even if nothing else needs it.
    let mut stack: Vec<String> = installed
        .iter()
        .filter(|e| !e.is_dependency || is_protected_package(&e.name))
        .map(|e| e.name.clone())
        .collect();
    while let Some(n) = stack.pop() {
        if !keep.insert(n.clone()) {
            continue;
        }
        if let Some(e) = by_name.get(n.as_str()) {
            stack.extend(
                e.run
                    .iter()
                    .filter_map(|d| Requirement::parse(d).ok().map(|r| r.name))
                    .filter(|d| installed_names.contains(d.as_str())),
            );
        }
        if !build_deps {
            if let Some(deps) = known_deps.get(n.as_str()) {
                stack.extend(
                    deps.iter()
                        .filter_map(|d| Requirement::parse(d).ok().map(|r| r.name))
                        .filter(|d| installed_names.contains(d.as_str())),
                );
            }
        }
    }
    installed
        .iter()
        .filter(|e| e.is_dependency && !keep.contains(&e.name) && !is_protected_package(&e.name))
        .map(|e| e.name.clone())
        .collect()
}

/// Order `names` so that a package is removed before the packages that
/// depend on it (dependents first) — `remove` refuses to break a live
/// dependency. Anything that cannot be ordered (a cycle) goes last.
///
/// `run_edges` maps each name to its recorded run dependencies *within the
/// removal set*: a package is removable when no remaining package still
/// needs it.
pub(crate) fn removal_order(
    names: &[String],
    run_edges: &HashMap<String, Vec<String>>,
) -> Vec<String> {
    let mut left: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
    let mut out: Vec<String> = Vec::new();
    while !left.is_empty() {
        // removable now: no remaining package still needs it
        let pick: Vec<&str> = left
            .iter()
            .copied()
            .filter(|n| {
                !left.iter().any(|o| {
                    o != n
                        && run_edges.get(*o).is_some_and(|d| {
                            d.iter()
                                .any(|dep| crate::domain::package::relations::depends_on(dep, n))
                        })
                })
            })
            .collect();
        if pick.is_empty() {
            out.extend(left.iter().map(|s| s.to_string()));
            break;
        }
        for p in &pick {
            out.push(p.to_string());
        }
        left.retain(|n| !pick.contains(n));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkg(name: &str, is_dependency: bool, run: &[&str]) -> InstalledPkg {
        InstalledPkg {
            name: name.to_string(),
            is_dependency,
            run: run.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn installed(list: Vec<InstalledPkg>) -> Vec<InstalledPkg> {
        list
    }

    fn deps(list: Vec<(&str, Vec<&str>)>) -> BTreeMap<String, Vec<String>> {
        list.into_iter()
            .map(|(n, d)| {
                (
                    n.to_string(),
                    d.into_iter().map(|s| s.to_string()).collect(),
                )
            })
            .collect()
    }

    fn order(names: &[&str], edges: Vec<(&str, Vec<&str>)>) -> Vec<String> {
        let edges: HashMap<String, Vec<String>> = edges
            .into_iter()
            .map(|(n, d)| {
                (
                    n.to_string(),
                    d.into_iter().map(|s| s.to_string()).collect(),
                )
            })
            .collect();
        let names: Vec<String> = names.iter().map(|s| s.to_string()).collect();
        removal_order(&names, &edges)
    }

    #[test]
    fn orphans_keep_run_deps_and_candidate_deps_of_kept() {
        let have = installed(vec![
            pkg("app", false, &["libx"]),
            pkg("libx", true, &[]),
            pkg("gcc", true, &[]),
            pkg("stale", true, &[]),
        ]);
        let known = deps(vec![("app", vec!["gcc", "libx"])]);
        assert_eq!(
            orphans(&have, &known, false),
            ["stale"],
            "build deps of kept packages stay"
        );
        assert_eq!(
            orphans(&have, &known, true),
            ["gcc", "stale"],
            "--build-deps frees them"
        );
    }

    #[test]
    fn autoremove_never_selects_protected_core_packages() {
        let have = installed(vec![
            pkg("nawa", true, &[]),
            pkg("glibc", true, &[]),
            pkg("stale", true, &[]),
        ]);
        assert_eq!(
            orphans(&have, &BTreeMap::new(), false),
            ["stale"],
            "core packages stay protected even when their dependency records are empty"
        );
    }

    #[test]
    fn autoremove_keeps_protected_dependency_closure() {
        // nawa/glibc recorded as dependencies with deps of their own:
        // neither they nor anything they require may be orphaned
        let have = installed(vec![
            pkg("nawa", true, &["libnawa"]),
            pkg("libnawa", true, &["libbase"]),
            pkg("libbase", true, &[]),
            pkg("glibc", true, &["linux-api-headers"]),
            pkg("linux-api-headers", true, &[]),
            pkg("stale", true, &[]),
        ]);
        assert_eq!(orphans(&have, &BTreeMap::new(), true), ["stale"]);
    }

    #[test]
    fn removal_refusal_covers_protected_and_their_dependencies() {
        let have = installed(vec![
            pkg("nawa", false, &["libnawa"]),
            pkg("libnawa", true, &["libbase"]),
            pkg("libbase", true, &[]),
            pkg("glibc", false, &[]),
            pkg("app", false, &["libbase"]),
        ]);
        let refuse = |targets: &[&str]| {
            removal_refusal(
                &targets.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                &have,
            )
        };
        assert!(refuse(&["nawa"]).unwrap().contains("protected"));
        assert!(refuse(&["glibc"]).unwrap().contains("protected"));
        // direct and transitive dependencies of a protected package
        assert!(refuse(&["libnawa"]).unwrap().contains("`nawa` requires"));
        assert!(refuse(&["libbase"]).unwrap().contains("`nawa` requires"));
        // a protected target anywhere in the set refuses the whole set
        assert!(refuse(&["app", "glibc"]).is_some());
        // ordinary packages stay removable
        assert_eq!(refuse(&["app"]), None);
    }

    #[test]
    fn orphan_reachability_is_transitive_through_recorded_run_deps() {
        let have = installed(vec![
            pkg("app", false, &["mid"]),
            pkg("mid", true, &["lib"]),
            pkg("lib", true, &[]),
            pkg("stale", true, &[]),
        ]);
        assert_eq!(orphans(&have, &BTreeMap::new(), false), ["stale"]);
    }

    #[test]
    fn orphans_walk_only_installed_candidate_deps() {
        // a kept package's candidate names a dep that is not installed:
        // there is no record to keep, so the walk skips it
        let have = installed(vec![pkg("app", false, &[]), pkg("stale", true, &[])]);
        let known = deps(vec![("app", vec!["ghost"])]);
        assert_eq!(
            orphans(&have, &known, false),
            ["stale"],
            "ghost is not installed, keeps nothing"
        );
    }

    #[test]
    fn installed_candidate_deps_are_kept_even_without_recorded_run_deps() {
        // reachability also follows the candidate's dependency list, not
        // just the recorded run deps
        let have = installed(vec![pkg("app", false, &[]), pkg("stale", true, &[])]);
        let known = deps(vec![("app", vec!["stale"])]);
        assert_eq!(orphans(&have, &known, false), Vec::<String>::new());
    }

    #[test]
    fn non_dependency_reasons_are_roots_even_without_run_deps() {
        let have = installed(vec![
            pkg("dev-tool", false, &[]),
            pkg("shared-lib", true, &[]),
            pkg("stale", true, &[]),
        ]);
        let known = deps(vec![("dev-tool", vec!["shared-lib"])]);
        assert_eq!(orphans(&have, &known, false), ["stale"]);
    }

    #[test]
    fn removal_order_puts_dependents_first() {
        let o = order(
            &["lib", "mid", "top"],
            vec![("mid", vec!["lib"]), ("top", vec!["mid"])],
        );
        assert_eq!(o, ["top", "mid", "lib"]);
    }

    #[test]
    fn a_cycle_goes_last_unordered() {
        let o = order(&["a", "b", "x"], vec![("a", vec!["b"]), ("b", vec!["a"])]);
        // x is removable first; the a/b cycle is appended as-is
        assert_eq!(o, ["x", "a", "b"]);
    }

    #[test]
    fn names_outside_the_edges_are_removable_immediately() {
        // no edges: every package is removable in the first round, in
        // input order
        let o = order(&["lib", "free"], vec![]);
        assert_eq!(o, ["lib", "free"]);
    }

    #[test]
    fn corrupt_run_dep_fails_closed_and_versioned_dep_keeps() {
        // an unparseable recorded edge means nothing can be proven
        // orphaned: autoremove must select nothing
        let have = installed(vec![
            pkg("app", false, &["lib>>1-1"]),
            pkg("stale", true, &[]),
        ]);
        assert_eq!(orphans(&have, &BTreeMap::new(), false), Vec::<String>::new());
        // a versioned requirement still keeps its package by name
        let have = installed(vec![
            pkg("app", false, &["lib>=1-1"]),
            pkg("lib", true, &[]),
            pkg("stale", true, &[]),
        ]);
        assert_eq!(orphans(&have, &BTreeMap::new(), false), ["stale"]);
    }

    #[test]
    fn dependency_cycle_without_a_root_is_orphaned() {
        // a and b need only each other and nothing explicit reaches them
        let have = installed(vec![
            pkg("app", false, &[]),
            pkg("a", true, &["b"]),
            pkg("b", true, &["a"]),
        ]);
        assert_eq!(orphans(&have, &BTreeMap::new(), false), ["a", "b"]);
        assert!(orphans(&[], &BTreeMap::new(), false).is_empty());
    }

    #[test]
    fn removal_order_versioned_self_and_outside_edges() {
        // versioned edges order like plain ones
        let o = order(&["lib", "app"], vec![("app", vec!["lib>=1-1"])]);
        assert_eq!(o, ["app", "lib"]);
        // a package depending on itself does not deadlock its own removal
        assert_eq!(order(&["a"], vec![("a", vec!["a"])]), ["a"]);
        // edges to packages outside the removal set are ignored
        assert_eq!(order(&["a", "b"], vec![("a", vec!["ghost"])]), ["a", "b"]);
        assert!(order(&[], vec![]).is_empty());
    }

    #[test]
    fn protected_packages_are_exact_name_matches() {
        assert!(is_protected_package("nawa"));
        assert!(is_protected_package("glibc"));
        // names that merely contain or extend a protected name are
        // ordinary packages, not the protected package itself
        for name in [
            "nawa-foo",
            "glibc2",
            "libglibc",
            "x-nawa",
            "nawa2",
            "glibc-dev",
            "na",
            "glib",
        ] {
            assert!(!is_protected_package(name), "{name} must not be protected");
        }
    }

    #[test]
    fn protected_package_match_is_case_and_whitespace_sensitive() {
        // package names are exact identifiers: no case folding, no
        // trimming, so lookalikes never inherit protection (and a real
        // protected package is only ever recorded under its exact name)
        for name in [
            "Nawa",
            "NAWA",
            "Glibc",
            "GLIBC",
            " nawa",
            "nawa ",
            "\tglibc",
            "glibc\n",
            "",
            " ",
            "\t\n",
        ] {
            assert!(!is_protected_package(name), "{name:?} must not be protected");
        }
    }

    #[test]
    fn autoremove_selects_similarly_named_unprotected_packages() {
        // protection is by exact name only: similarly named dependency
        // packages are still orphans when nothing needs them
        let have = installed(vec![
            pkg("nawa", true, &[]),
            pkg("glibc", true, &[]),
            pkg("nawa-foo", true, &[]),
            pkg("glibc2", true, &[]),
            pkg("libglibc", true, &[]),
        ]);
        assert_eq!(
            orphans(&have, &BTreeMap::new(), false),
            ["nawa-foo", "glibc2", "libglibc"]
        );
    }

    #[test]
    fn protected_closure_edge_cases() {
        // versioned requirements still enter the closure by name, and a
        // protected package required by the other protected package is
        // not itself a closure entry
        let have = installed(vec![
            pkg("nawa", false, &["glibc", "libnawa>=2-1"]),
            pkg("glibc", false, &["linux-api-headers"]),
            pkg("libnawa", true, &["libbase"]),
            pkg("libbase", true, &[]),
            pkg("linux-api-headers", true, &[]),
            pkg("app", false, &["libapp"]),
            pkg("libapp", true, &[]),
        ]);
        let closure = protected_dependency_closure(&have);
        assert_eq!(closure.get("libnawa").map(String::as_str), Some("nawa"));
        assert_eq!(closure.get("libbase").map(String::as_str), Some("nawa"));
        assert_eq!(
            closure.get("linux-api-headers").map(String::as_str),
            Some("glibc")
        );
        assert!(!closure.contains_key("nawa"));
        assert!(!closure.contains_key("glibc"));
        // a dependency of an ordinary package is not protected by association
        assert!(!closure.contains_key("libapp"));
        assert_eq!(closure.len(), 3);
    }

    #[test]
    fn protected_closure_skips_uninstalled_and_unparseable_edges() {
        // a protected package that is not installed protects nothing,
        // and requirements naming absent packages add no entries
        let have = installed(vec![
            pkg("glibc", false, &["ghost", "lib>>1-1"]),
            pkg("libcore", true, &[]),
        ]);
        assert!(protected_dependency_closure(&have).is_empty());
        assert!(protected_dependency_closure(&[]).is_empty());
        // so libcore stays removable while no protected package needs it
        assert_eq!(removal_refusal(&["libcore".to_string()], &have), None);
    }

    #[test]
    fn protected_closure_terminates_on_cycles_and_shared_deps() {
        // a dependency cycle under a protected package must not loop,
        // and a dep shared by both protected packages is attributed to
        // the first root that reaches it (nawa before glibc)
        let have = installed(vec![
            pkg("nawa", false, &["liba", "shared"]),
            pkg("glibc", false, &["shared"]),
            pkg("liba", true, &["libb"]),
            pkg("libb", true, &["liba", "nawa"]),
            pkg("shared", true, &[]),
        ]);
        let closure = protected_dependency_closure(&have);
        assert_eq!(closure.get("liba").map(String::as_str), Some("nawa"));
        assert_eq!(closure.get("libb").map(String::as_str), Some("nawa"));
        assert_eq!(closure.get("shared").map(String::as_str), Some("nawa"));
        assert_eq!(closure.len(), 3);
    }

    #[test]
    fn removal_refusal_edge_cases() {
        let have = installed(vec![
            pkg("nawa", false, &["libnawa"]),
            pkg("libnawa", true, &[]),
            pkg("app", false, &[]),
        ]);
        let refuse = |targets: &[&str]| {
            removal_refusal(
                &targets.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                &have,
            )
        };
        // empty and ordinary-only target sets are allowed
        assert_eq!(refuse(&[]), None);
        assert_eq!(refuse(&["app", "app"]), None);
        // an unknown name is not this function's problem
        assert_eq!(refuse(&["ghost"]), None);
        // similarly named packages inherit no protection
        assert_eq!(refuse(&["nawa-foo", "glibc2"]), None);
        // a protected target is refused even when it is not installed:
        // the name alone is enough, metadata must not matter
        assert!(removal_refusal(&["glibc".to_string()], &[]).is_some());
        // a protected target anywhere wins over an ordinary one, and a
        // protected dependency refuses the whole set too
        assert!(refuse(&["app", "libnawa"]).is_some());
        assert!(refuse(&["libnawa", "app"]).is_some());
    }
}
