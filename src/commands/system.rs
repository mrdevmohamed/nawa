//! `nawa system` inspection presentation (design §5, §7 and §8):
//! read-only host/profile inspection and init-system explanation.
//! Application use cases own detection and profile loading; this module
//! renders their typed results and never infers missing system facts.
//!
//! System status, profile display and explanation are read-only.

use anyhow::{anyhow, Result};
use std::path::Path;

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

fn describe_provider_policy(policy: &crate::domain::system::profile::ProviderPolicy) -> String {
    let required = policy.required.join(", ");
    let preferred = policy.preferred.join(", ");
    let forbidden = policy.forbidden.join(", ");
    format!("required=[{required}], preferred=[{preferred}], forbidden=[{forbidden}]")
}

fn render_system_status(observed: &detect::ObservedSystem) -> Vec<String> {
    let mut lines = vec![
        "System status".to_string(),
        format!("  Target root: {}", observed.root.display()),
    ];
    let (context, evidence) = match &observed.context {
        detect::Context::LiveHost { evidence } => ("live host", evidence.as_slice()),
        detect::Context::Container { evidence } => ("container", evidence.as_slice()),
        detect::Context::Chroot { evidence } => ("chroot", evidence.as_slice()),
        detect::Context::OfflineRoot { .. } => ("offline target root", &[][..]),
        detect::Context::Unknown { .. } => ("unknown environment", &[][..]),
    };
    lines.push(format!("  Execution context: {context}"));
    if let detect::Context::Unknown { reason } = &observed.context {
        lines.push(format!("    reason: {reason}"));
    }
    for item in evidence {
        lines.push(format!("    evidence: {} = {}", item.source, item.value));
    }
    match &observed.runtime {
        detect::RuntimeInit::Observed {
            kind,
            confidence,
            evidence,
        } => {
            lines.push(format!(
                "  Runtime PID 1:     {} ({confidence:?} evidence)",
                kind.capability_identity()
            ));
            for item in evidence {
                lines.push(format!("    evidence: {} = {}", item.source, item.value));
            }
        }
        detect::RuntimeInit::Unknown { reason } => {
            lines.push(format!("  Runtime PID 1:     unknown ({reason})"))
        }
    }
    if observed.installed.candidates.is_empty() {
        lines.push(
            "  Installed init:    no candidate identified (absence is not proof of absence)"
                .to_string(),
        );
    } else {
        lines.push("  Installed init candidates:".to_string());
        for candidate in &observed.installed.candidates {
            lines.push(format!(
                "    - {}: {} ({})",
                candidate.kind.capability_identity(),
                candidate.path.display(),
                candidate.evidence
            ));
        }
    }
    match &observed.desired {
        detect::DesiredInit::Declared { identity, source } => lines.push(format!(
            "  Desired init:      {identity} (required; from {source})"
        )),
        detect::DesiredInit::NotDeclared => {
            lines.push("  Desired init:      no required init provider is selected".to_string())
        }
        detect::DesiredInit::Invalid { reason } => lines.push(format!(
            "  Desired init:      invalid profile (fails closed): {reason}"
        )),
    }
    if let Some(policy) = observed
        .effective_profile
        .as_ref()
        .and_then(|profile| profile.provider_policy("init-system"))
    {
        let source = observed
            .policy_sources
            .get("init-system")
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "source unavailable".to_string());
        lines.push(format!(
            "  Init-system policy: {} (from {source})",
            describe_provider_policy(policy)
        ));
    }
    lines
}

fn render_system_profile(effective: &system_profile::EffectiveProfile) -> Vec<String> {
    let Some(profile) = &effective.profile else {
        return vec![
            "System profile".to_string(),
            "  No distribution default or administrator override is declared.".to_string(),
            "  No target init provider will be inferred.".to_string(),
        ];
    };
    let mut lines = vec![
        "Effective system profile".to_string(),
        format!("  Schema:        {}", profile.schema),
        format!(
            "  Distribution:  {}",
            profile.distribution.as_deref().unwrap_or("not declared")
        ),
        format!(
            "  Profile:       {}",
            profile.profile.as_deref().unwrap_or("not declared")
        ),
        format!(
            "  Architecture:  {}",
            profile.architecture.as_deref().unwrap_or("not declared")
        ),
    ];
    if profile.providers.is_empty() {
        lines.push("  Required providers: none declared".to_string());
    } else {
        lines.push("  Required providers:".to_string());
        for (role, identity) in &profile.providers {
            let source = effective
                .role_sources
                .get(role)
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "source unavailable".to_string());
            lines.push(format!("    {role} = {identity} (from {source})"));
        }
    }
    if profile.policies.is_empty() {
        lines.push("  Provider policies:  none declared".to_string());
    } else {
        lines.push("  Provider policies:".to_string());
        for (role, policy) in &profile.policies {
            let source = effective
                .policy_sources
                .get(role)
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "source unavailable".to_string());
            lines.push(format!(
                "    {role}: {} (from {source})",
                describe_provider_policy(policy)
            ));
        }
    }
    lines
}

fn render_system_explanation(observed: &detect::ObservedSystem) -> Vec<String> {
    let mut lines = vec![
        "Capability: init-system".to_string(),
        "  Role: exclusive system init provider; supported init-system identities are runit and systemd.".to_string(),
        "  Runtime: derived only from attributable PID 1 evidence (/proc/1/exe and /proc/1/comm); unknown or contradictory evidence is never guessed.".to_string(),
        "  Installed: target-root symlinks and package-state evidence are candidates, not proof of the running PID 1.".to_string(),
        "  Desired: required providers select a target; preferred providers are advisory and forbidden providers never select a replacement by themselves.".to_string(),
        "  Precedence: an administrator policy table replaces the complete distribution policy for that capability domain; an empty table clears it.".to_string(),
        "  Package metadata: recipe capabilities are carried into .PKGINFO and authenticated signed repository index v4; legacy v1-v3 metadata remains unknown, not empty.".to_string(),
        "  Selection: install/update planning explains the provider declared by the target profile and verified candidate metadata; it does not switch the running init.".to_string(),
        "  Boundary: Nawa does not query or manage service state, start services, or reboot the machine.".to_string(),
    ];
    lines.extend(render_system_status(observed).into_iter().skip(1));
    lines
}
