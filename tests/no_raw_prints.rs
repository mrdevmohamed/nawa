//! Lint: user-facing output must go through the `nawa_*` macros
//! (`src/presentation/output.rs`), not raw `println!`/`eprintln!`.
//!
//! The only exceptions are the deliberate renderers listed in
//! `ALLOWLIST` — table/list output, machine-readable output (the
//! completions script, sandbox probe PASS/FAIL/ERROR markers) and the
//! download progress line. A new raw print anywhere else fails this
//! test; either route it through a macro or justify adding its file
//! to the allowlist in the PR.

use std::fs;
use std::path::{Path, PathBuf};

/// Files where raw prints are deliberate rendering, not bypasses.
const ALLOWLIST: &[&str] = &[
    "src/commands/configuring.rs",  // `nawa config` key/value listing
    "src/commands/dispatch.rs",     // prints the completions script to stdout
    "src/commands/groups.rs",       // group tables
    "src/commands/history.rs",      // transaction tables
    "src/commands/installing.rs",   // render_plan + the ui stderr_line adapter
    "src/commands/plugins.rs",      // plugin tables
    "src/commands/querying.rs",     // query tables + verbose revdep detail
    "src/commands/repositories.rs", // repository tables + repoquery detail
    "src/commands/sandbox.rs",      // PASS/FAIL/ERROR probe markers
    "src/commands/system.rs",       // rendered system lines
    "src/fetch/http.rs",            // download progress (eprint!/\r)
    "src/presentation/json.rs",     // the one --json document on stdout
    "src/undo.rs",                  // undo listing rows
    "src/upgrade/mod.rs",           // print_plan rows + assessment lines
];

const FORBIDDEN: &[&str] = &["println!", "eprintln!", "print!", "eprint!", "dbg!"];

fn collect_rs(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read src dir") {
        let entry = entry.expect("read dir entry");
        let path = entry.path();
        if path.is_dir() {
            collect_rs(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn no_raw_prints_outside_deliberate_renderers() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let src = manifest.join("src");
    let mut files = Vec::new();
    collect_rs(&src, &mut files);
    files.sort();

    let mut violations: Vec<String> = Vec::new();
    for file in &files {
        let rel = file
            .strip_prefix(&manifest)
            .expect("file under manifest dir")
            .to_string_lossy()
            .replace('\\', "/");
        if ALLOWLIST.contains(&rel.as_str()) {
            continue;
        }
        let text = fs::read_to_string(file).expect("read source file");
        // test modules are conventionally the last item in the file; a
        // raw print there is test scaffolding, not user-facing output
        let mut in_tests = false;
        for (i, line) in text.lines().enumerate() {
            if !in_tests && line.contains("mod tests") && line.contains('{') {
                in_tests = true;
            }
            if in_tests {
                continue;
            }
            if FORBIDDEN.iter().any(|m| line.contains(m)) {
                violations.push(format!("{rel}:{}: {}", i + 1, line.trim()));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "raw print macros outside the presentation layer / deliberate renderers:\n{}",
        violations.join("\n")
    );
}
