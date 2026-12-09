//! `nawa system` inspection (design §5, §7 and §8):
//! read-only host/profile inspection and init-system explanation.
//! Application use cases own detection and profile loading; the
//! rendering lives in `system_render` and this module only wires
//! detection to output. It never infers missing system facts.
//!
//! System status, profile display and explanation are read-only.

use anyhow::{anyhow, Result};
use std::path::Path;

use super::system_render::{
    render_system_explanation, render_system_profile, render_system_status,
};
use crate::application::context::Ctx;
use crate::application::features::system::detect;
use crate::application::features::system::profile as system_profile;
use crate::cli::{SystemCmd, SystemProfileCmd};

/// `nawa system [status|profile|explain]`
pub(crate) fn cmd_system(ctx: &Ctx, action: SystemCmd) -> Result<()> {
    match action {
        SystemCmd::Status => print_system_status(&ctx.root),
        SystemCmd::Profile {
            action: SystemProfileCmd::Show,
        } => print_system_profile(&ctx.root),
        SystemCmd::Explain { topic } => print_system_explanation(&ctx.root, &topic),
    }
}

fn print_system_status(root: &Path) -> Result<()> {
    let observed = detect::observe(root, Path::new("/proc"));
    for line in render_system_status(&observed) {
        println!("{line}");
    }
    Ok(())
}

fn print_system_profile(root: &Path) -> Result<()> {
    let effective = system_profile::load_effective(root)?;
    for line in render_system_profile(&effective) {
        println!("{line}");
    }
    Ok(())
}

fn print_system_explanation(root: &Path, topic: &str) -> Result<()> {
    if topic != "init-system" {
        return Err(anyhow!(
            "unsupported system topic {topic:?}; the supported topic is `init-system`"
        ));
    }
    let observed = detect::observe(root, Path::new("/proc"));
    for line in render_system_explanation(&observed) {
        println!("{line}");
    }
    Ok(())
}
