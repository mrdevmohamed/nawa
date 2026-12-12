//! Concurrent read commands refreshing the same repository cache.
//!
//! The Faseela Store spawns `group list --available --json` and
//! `outdated --from repo --json` in parallel at startup; both refresh
//! `index.toml` (+ signature) into the same cache directory. The refresh
//! used fixed `index.toml.part` / `index.toml.sig.part` transfer names,
//! so one process could rename or remove the other's part file
//! mid-transfer and the loser failed with a bare
//! `No such file or directory (os error 2)` — on a fresh GNOME ISO the
//! store showed "Couldn't load groups" while the same command run alone
//! over serial returned all 14 groups. Transfer names are now unique
//! per process (`fetch::unique_part_path`, as downloads already were).

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

fn nawa_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_nawa"))
}

/// Serve `dir` on loopback with a small delay per request, widening the
/// refresh race window the way a real network fetch does.
fn serve_dir(dir: PathBuf) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || loop {
        let Ok((mut sock, _)) = listener.accept() else {
            break;
        };
        let dir = dir.clone();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                match sock.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(150));
            let req = String::from_utf8_lossy(&buf).to_string();
            let path = req
                .split_whitespace()
                .nth(1)
                .unwrap_or("")
                .trim_start_matches('/');
            let (status, body) = match fs::read(dir.join(path)) {
                Ok(b) => ("HTTP/1.1 200 OK", b),
                Err(_) => ("HTTP/1.1 404 Not Found", b"absent\n".to_vec()),
            };
            let resp = format!(
                "{status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            let _ = sock.write_all(&resp);
            let _ = sock.write_all(&body);
        });
    });
    format!("http://127.0.0.1:{port}")
}

fn run_ok(bin: &Path, args: &[&str], envs: &[(&str, &Path)]) {
    let mut cmd = Command::new(bin);
    cmd.args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let o = cmd.output().unwrap();
    assert!(
        o.status.success(),
        "{args:?} failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
}

#[test]
fn concurrent_group_list_and_outdated_both_refresh_the_cache() {
    let d = std::env::temp_dir().join(format!("nawa-concurrent-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    let repo = d.join("repo");
    let root = d.join("root");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(root.join("etc/nawa/trusted-keys")).unwrap();
    fs::create_dir_all(d.join("recipes")).unwrap();
    fs::create_dir_all(d.join("home")).unwrap();

    let bin = nawa_bin();
    let sysconf = d.join("no-sysconf");
    run_ok(
        &bin,
        &["keygen", "--out", d.join("key").to_str().unwrap()],
        &[("NAWA_SYSCONFDIR", &sysconf)],
    );
    let sec = d.join("key/nawa.sec");
    let pubkey = d.join("key/nawa.pub");
    fs::copy(&pubkey, root.join("etc/nawa/trusted-keys/test.pub")).unwrap();

    let groups = d.join("groups.toml");
    fs::write(
        &groups,
        "[[group]]\nschema = 1\nid = \"dev\"\nname = \"Development\"\nmandatory = [\"git\"]\n",
    )
    .unwrap();
    run_ok(
        &bin,
        &[
            "repo-create",
            repo.to_str().unwrap(),
            "--groups",
            groups.to_str().unwrap(),
            "--sign",
            "--key",
            sec.to_str().unwrap(),
            "--index-version",
            "2",
        ],
        &[("NAWA_SYSCONFDIR", &sysconf)],
    );
    fs::copy(&groups, repo.join("groups.toml")).unwrap();

    let url = serve_dir(repo);
    let config = d.join("nawa.toml");
    fs::write(
        &config,
        format!(
            "repo = \"{url}\"\nrecipes = \"{}\"\n",
            d.join("recipes").display()
        ),
    )
    .unwrap();

    let spawn = |args: &[&str]| {
        let mut cmd = Command::new(&bin);
        cmd.arg("--root").arg(&root).args(args);
        cmd.env("NAWA_SYSCONFDIR", &sysconf)
            .env("NAWA_CONFIG", &config)
            .env("HOME", d.join("home"))
            .env("XDG_CACHE_HOME", d.join("xdgcache"));
        // a proxy must never intercept the loopback repository
        for k in [
            "http_proxy",
            "https_proxy",
            "all_proxy",
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
        ] {
            cmd.env_remove(k);
        }
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        cmd.spawn().unwrap()
    };

    // The store's startup pair, repeatedly: every run must succeed.
    for i in 0..12 {
        let a = spawn(&["group", "list", "--available", "--json"]);
        let b = spawn(&["outdated", "--from", "repo", "--json"]);
        for (name, child) in [("group list", a), ("outdated", b)] {
            let o = child.wait_with_output().unwrap();
            assert!(
                o.status.success(),
                "iteration {i}: {name} failed: stdout={} stderr={}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            );
        }
    }
    let _ = fs::remove_dir_all(&d);
}
