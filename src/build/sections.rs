//! Build sections.

use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use super::buildenv::{Isolation, SECRET_ENV_VARS};
use super::sandbox::SandboxCfg;
use super::{BuildOpts, CheckMode, FAIL_TAIL_LINES};
use crate::recipe::{ExpandCtx, Recipe};

/// Walk two archives in lockstep and list members whose content hashes
/// differ (name, hash A, hash B).
pub(crate) fn diff_archives(a: &Path, b: &Path) -> Result<Vec<String>> {
    use sha2::Digest;
    let index = |p: &Path| -> Result<BTreeMap<String, String>> {
        let f = std::fs::File::open(p)?;
        let dec = zstd::Decoder::new(f)?;
        let mut ar = tar::Archive::new(dec);
        let mut out = BTreeMap::new();
        for entry in ar.entries()? {
            let mut entry = entry?;
            let name = entry.path()?.to_string_lossy().into_owned();
            let mut buf = Vec::new();
            std::io::Read::read_to_end(&mut entry, &mut buf)?;
            out.insert(name, hex::encode(sha2::Sha256::digest(&buf)));
        }
        Ok(out)
    };
    let (ia, ib) = (index(a)?, index(b)?);
    let mut diffs = Vec::new();
    for name in ia
        .keys()
        .chain(ib.keys())
        .collect::<std::collections::BTreeSet<_>>()
    {
        let ha = ia.get(name).map(|s| s.as_str()).unwrap_or("<absent>");
        let hb = ib.get(name).map(|s| s.as_str()).unwrap_or("<absent>");
        if ha != hb {
            diffs.push(format!("{name}: {ha} != {hb}"));
        }
    }
    Ok(diffs)
}

/// The soname → owner index for `sandbox`-level lint: the installed db.
pub(crate) fn installed_sonames(root: &Path) -> Result<BTreeMap<String, String>> {
    let db = crate::adapters::db::Db::new(root);
    let mut out = BTreeMap::new();
    for entry in db.installed()? {
        for f in db.files(&entry.name)? {
            let rel = f.trim_start_matches('/');
            if let Some(soname) = crate::build::closure::soname_of(rel) {
                out.entry(soname).or_insert_with(|| entry.name.clone());
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Section execution
// ---------------------------------------------------------------------------

/// Shared execution context for one recipe's build sections: everything a
/// section needs that does not vary from section to section. Callers build
/// it once (struct literal) and run sections through it, so adding a new
/// section kind — or a new piece of shared context — never widens a
/// function signature.
pub(crate) struct SectionRunner<'a> {
    pub(crate) rec: &'a Recipe,
    pub(crate) opts: &'a BuildOpts,
    pub(crate) ctx: &'a ExpandCtx,
    pub(crate) srcdir: &'a Path,
    pub(crate) work: &'a Path,
    pub(crate) env_vars: &'a [(String, String)],
    pub(crate) env_prefix: &'a str,
    pub(crate) sandbox_cfg: Option<&'a SandboxCfg>,
}

impl SectionRunner<'_> {
    /// Run one build section under `bash -e` — directly at `none`/`env`,
    /// inside the sandbox at `sandbox`/`closure` — streaming its combined
    /// stdout+stderr to the console as it is produced and to
    /// `<work>/build-<label>.log`. On failure the last lines are quoted.
    pub(crate) fn run_one(&self, label: &str, script: &str) -> Result<()> {
        let started = std::time::Instant::now();
        let expanded = self.rec.expand(script, self.ctx);
        crate::nawa_verbose!(
            "[{}] running {} (isolation: {})",
            self.rec.id(),
            label,
            self.opts.isolation.as_str()
        );

        let log_path = self.work.join(format!("build-{label}.log"));
        let mut log = std::fs::File::create(&log_path)
            .with_context(|| format!("create {}", log_path.display()))?;

        // `exec 2>&1` merges stderr into the single stdout pipe, so the output
        // keeps its real ordering and one reader is enough.
        let wrapped = format!("exec 2>&1\n{}{expanded}", self.env_prefix);

        let mut child = if let Some(cfg) = self.sandbox_cfg {
            let mut spec = cfg.base.clone();
            spec.script = wrapped;
            std::fs::write(&cfg.spec_path, toml::to_string_pretty(&spec)?)
                .with_context(|| format!("write {}", cfg.spec_path.display()))?;
            let exe = std::env::current_exe().context("locate the nawa binary")?;
            let (child, sock) = crate::sandbox::spawn_init(&exe, &cfg.spec_path)
                .context("spawn nawa sandbox-init")?;
            // install the ranged uid map when we are root, then release the child
            crate::sandbox::parent_sync(&child, sock);
            child
        } else {
            let mut cmd = Command::new("bash");
            cmd.args(["-e", "-c", &wrapped]).current_dir(self.srcdir);
            // At `env` and above the section receives *only* the whitelist
            // in `env_vars` (buildenv.rs) — never nawa's own environment. At
            // `none` the environment is inherited by design, but the
            // signing-key variables are stripped at every level: recipe
            // code must not learn where (or what) the signing key is.
            if self.opts.isolation >= Isolation::Env {
                cmd.env_clear();
            }
            cmd.envs(self.env_vars.iter().map(|(k, v)| (k.as_str(), v.as_str())))
                .env("NAWA_JOBS", self.ctx.jobs.to_string())
                .env("NAWA_PKGDIR", &self.ctx.pkgdir)
                .env("NAWA_SRCDIR", &self.ctx.srcdir)
                // §4.3: the new-schema names are injected exactly like
                // NAWA_SRCDIR; a legacy recipe's ctx has no srcroot, so the
                // name never enters a legacy build
                .envs(
                    self.ctx.srcroot
                        .iter()
                        .map(|r| ("NAWA_SRCROOT", r.to_string_lossy().into_owned())),
                )
                // §5.3: same for the assets snapshot
                .envs(
                    self.ctx.assetsdir
                        .iter()
                        .map(|a| ("NAWA_ASSETSDIR", a.to_string_lossy().into_owned())),
                )
                .stdin(Stdio::null())
                .stdout(Stdio::piped());
            for secret in SECRET_ENV_VARS {
                cmd.env_remove(secret);
            }
            cmd.spawn().context("failed to spawn bash")?
        };

        let mut reader = BufReader::new(child.stdout.take().context("no stdout pipe")?);
        let mut tail: std::collections::VecDeque<String> =
            std::collections::VecDeque::with_capacity(FAIL_TAIL_LINES + 1);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            // read_until: tolerant of non-UTF-8 bytes and of very long lines
            if reader.read_until(b'\n', &mut buf)? == 0 {
                break;
            }
            log.write_all(&buf).context("write build section log")?;
            // The full compiler output lives in the log; the console shows one
            // line per section (below) unless --verbose streams it live.
            if crate::nawa_is_verbose!() {
                let mut out = std::io::stdout().lock();
                // A closed stdout (e.g. piped to `head`) must not fail the build.
                let _ = out.write_all(&buf);
                let _ = out.flush();
            }
            if tail.len() == FAIL_TAIL_LINES {
                tail.pop_front();
            }
            tail.push_back(String::from_utf8_lossy(&buf).trim_end().to_string());
        }
        let status = child.wait().context("waiting for the build section")?;

        if !status.success() {
            bail!(
                "{} failed with status {} — log: {}\n--- last output ---\n{}",
                label,
                status,
                log_path.display(),
                tail.into_iter().collect::<Vec<_>>().join("\n")
            );
        }
        crate::nawa_info!(
            "[{}] {} … ok ({})",
            self.rec.id(),
            label,
            crate::adapters::humanize::format_duration(started.elapsed().as_secs())
        );
        Ok(())
    }

    /// Run the recipe's build sections in order (`prepare`, `configure`,
    /// `compile`, `check`, `install`); `check` follows `--check` /
    /// `--check-nonfatal`.
    pub(crate) fn run_all(&self) -> Result<()> {
        for (label, script) in [
            ("prepare", &self.rec.build.prepare),
            ("configure", &self.rec.build.configure),
            ("compile", &self.rec.build.compile),
            ("check", &self.rec.build.check),
            ("install", &self.rec.build.install),
        ] {
            if script.trim().is_empty() {
                continue;
            }
            if label == "check" {
                match self.opts.check {
                    CheckMode::Off => continue,
                    CheckMode::Fatal => {}
                    CheckMode::Warn => {
                        if let Err(e) = self.run_one(label, script) {
                            crate::nawa_warn_chain!(
                                e.context(format!(
                                    "check failed for {} (continuing)",
                                    self.rec.id()
                                ))
                            );
                        }
                        continue;
                    }
                }
            }
            self.run_one(label, script)?;
        }
        Ok(())
    }
}
