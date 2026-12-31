//! Vendor-facing rendering and effectful launch adapters over the core registry.
// trace:STORY-2539 | ai:codex
pub(crate) mod agy_rotation; // trace:STORY-HOME-1054 | ai:claude
pub(crate) mod profile;
pub(crate) mod review_runner;
pub(crate) mod terminal_quote;
pub(crate) mod usage_limit; // trace:STORY-3134 | ai:claude
pub(crate) mod vendor_question; // trace:STORY-3801 | ai:codex

use crate::agent_launch::{AgentNewCommand, AgentNewOptions};
use aida_core::vendors::{Background, SkillSyntax, VendorProfile};

// trace:BUG-2638 | ai:codex
pub(crate) fn recognizes_agent_type(agent_type: &str) -> bool {
    aida_core::vendors::LaunchVendor::parse(agent_type).is_ok()
}

// trace:STORY-2748 | ai:codex
pub(crate) fn heartbeat_vendor_name(
    raw: &str,
) -> Result<String, aida_core::vendors::UnknownVendor> {
    aida_core::vendors::LaunchVendor::parse(raw).map(|vendor| vendor.as_str().to_owned())
}

impl AgentNewCommand {
    pub(crate) fn options(&self) -> &AgentNewOptions {
        match self {
            Self::Claude { common }
            | Self::Codex { common, .. }
            | Self::Antigravity { common, .. } => common,
        }
    }

    // trace:STORY-HOME-1158 | ai:claude
    pub(crate) fn launch_vendor(&self) -> aida_core::vendors::LaunchVendor {
        use aida_core::vendors::LaunchVendor;
        match self {
            Self::Claude { .. } => LaunchVendor::Claude,
            Self::Codex { .. } => LaunchVendor::Codex,
            Self::Antigravity { .. } => LaunchVendor::Agy,
        }
    }
}

// trace:BUG-2838 | ai:codex
pub(crate) fn validate_agent_new_options(command: &AgentNewCommand) -> anyhow::Result<()> {
    use aida_core::vendors::{profile, LaunchVendor};
    let vendor = command.launch_vendor();
    let options = command.options();
    let name = vendor.as_str();
    // trace:STORY-B6B1278890774EF993D2EBC327862470-985 | ai:codex
    if let Some(level) = options.effort.as_deref() {
        if let AgentNewCommand::Antigravity { uncontained, .. } = command {
            anyhow::ensure!(
                !uncontained,
                "--effort cannot be combined with --uncontained"
            );
        }
        let vendor = review_runner::review_vendor(name)?;
        anyhow::ensure!(
            vendor.efforts.contains(&level),
            "unknown effort {level:?} for {name}; valid levels: {}",
            vendor.efforts.join(", ")
        );
        let extra = &options.extra_flags;
        // trace:STORY-3801 | ai:codex
        let flags_end = extra
            .iter()
            .position(|arg| arg == "--")
            .unwrap_or(extra.len());
        let extra = &extra[..flags_end];
        anyhow::ensure!(
            !(0..extra.len()).any(|i| vendor.effort_arg_count(&extra[i..]) > 0),
            "--effort conflicts with an effort setting in --extra-flag; give only one"
        );
    }
    let is_claude = vendor == LaunchVendor::Claude;
    let is_codex = vendor == LaunchVendor::Codex;
    let is_agy = vendor == LaunchVendor::Agy;
    for (unsupported, flag) in [
        (
            !is_claude && options.permission_mode.is_some(),
            "--permission-mode",
        ),
        (is_agy && options.model.is_some(), "--model"),
    ] {
        if unsupported {
            eprintln!("warning: {name} ignores {flag}");
        }
    }

    let refusals: Vec<_> = [
        (
            profile(vendor).background == Background::Unsupported && options.bg,
            "--bg (background launch is unsupported)",
        ),
        (
            !is_claude && options.sandbox,
            "--sandbox (Claude containment option)",
        ),
        (
            is_claude && options.bypass_sandbox,
            "--bypass-sandbox (requires Codex or Antigravity)",
        ),
        // trace:STORY-4551 | ai:claude
        (
            is_agy && options.rotate,
            "--rotate (its context limit can not be read yet, and a later session would need \
             a person's consent to start without containment)",
        ),
        (
            !is_codex && options.no_mail_wake,
            "--no-mail-wake (requires Codex)",
        ),
        (
            !is_codex && options.branch.is_some(),
            "--branch (requires a detached Codex lane)",
        ),
        (
            !is_codex && options.base.is_some(),
            "--base (requires a detached Codex lane)",
        ),
    ]
    .into_iter()
    .filter_map(|(unsupported, reason)| unsupported.then_some(reason))
    .collect();
    anyhow::ensure!(
        refusals.is_empty(),
        "{name} does not support {}",
        refusals.join(", ")
    );
    Ok(())
}

/// Whether sessions of this vendor run only outside AIDA's containment, so
/// that the product seat is the only seat they may hold.
// trace:STORY-4551 | ai:claude
pub(crate) fn product_seat_only(profile: &VendorProfile) -> bool {
    profile.sandbox == aida_core::vendors::SandboxSupport::OuterOnlyPendingConformance
}

/// [`product_seat_only`] for a registry row's or a launch's vendor name.
// trace:STORY-4551 | ai:claude
pub(crate) fn product_seat_only_named(agent_type: &str) -> bool {
    aida_core::vendors::LaunchVendor::parse(agent_type)
        .is_ok_and(|vendor| product_seat_only(aida_core::vendors::profile(vendor)))
}

/// Whether the role picker leaves `role` out for this vendor.
// trace:STORY-4551 | ai:claude
pub(crate) fn picker_hides_role(agent_type: &str, role: &str) -> bool {
    product_seat_only_named(agent_type) && is_advisor(role)
}

fn is_advisor(role: &str) -> bool {
    crate::canonical_role_name(role.trim()).eq_ignore_ascii_case("advisor")
}

/// Refuse what an uncontained vendor may not start as: the advisor, with or
/// without a seat, and any seat but `product` held by the `product` role.
/// Checked before the containment question and before a grant is asked for.
// trace:STORY-4551 | ai:claude
pub(crate) fn refuse_seat_role(
    profile: &VendorProfile,
    role: Option<&str>,
    seat: Option<&str>,
) -> anyhow::Result<()> {
    if !product_seat_only(profile) {
        return Ok(());
    }
    anyhow::ensure!(
        !role.is_some_and(is_advisor),
        "an Antigravity session can not be the advisor: it runs without AIDA's containment, \
         and the advisor approves landings."
    );
    let Some(seat) = seat else {
        return Ok(());
    };
    let seat = crate::seat_rotation::sanitize_seat(seat)?;
    let role = role.map(|role| crate::canonical_role_name(role.trim()));
    anyhow::ensure!(
        seat == "product" && role.as_deref() == Some("product"),
        "an Antigravity session can hold the product seat only: start it with `--role product \
         --seat product`."
    );
    Ok(())
}

fn with_args(head: String, args: &str) -> String {
    match args.trim() {
        "" => head,
        args => format!("{head} {args}"),
    }
}

pub(crate) fn skill_ref(
    profile: &VendorProfile,
    skill: &str,
    args: &str,
    portable: bool,
) -> String {
    let skill = skill.trim_start_matches('/');
    match profile.skill_syntax {
        SkillSyntax::Slash => with_args(format!("/{skill}"), args),
        SkillSyntax::PortableMention if portable => with_args(format!("${skill}"), args),
        _ => {
            let render = format!("aida skill render {skill}");
            match args.trim() {
                "" => render,
                args => format!("{render}  # then follow it for {args}"),
            }
        }
    }
}

pub(crate) fn agent_new_cmd(profile: &VendorProfile, flags: &str, background: bool) -> String {
    let mut cmd = with_args(format!("aida agent new {}", profile.launch_name), flags);
    if background && profile.background == Background::DaemonHandoff {
        cmd.push_str(" --bg");
    }
    cmd
}

pub(crate) fn launch_with_skill(
    profile: &VendorProfile,
    skill: &str,
    args: &str,
    portable: bool,
) -> String {
    match profile.skill_syntax {
        SkillSyntax::Slash | SkillSyntax::PortableMention => format!(
            "{} '{}'",
            profile.executable,
            skill_ref(profile, skill, args, portable)
        ),
        SkillSyntax::Render => agent_new_cmd(profile, &format!("--spec {}", args.trim()), false),
    }
}

// trace:BUG-2625 | ai:codex
pub(crate) fn claude_profile() -> &'static VendorProfile {
    aida_core::vendors::profile(aida_core::vendors::LaunchVendor::Claude)
}

pub(crate) fn codex_profile() -> &'static VendorProfile {
    aida_core::vendors::profile(aida_core::vendors::LaunchVendor::Codex)
}

// trace:TASK-3219 | ai:codex
pub(crate) fn supervised_background_name() -> &'static str {
    claude_profile().launch_name
}
pub(crate) fn supervised_background_hint(attempt: &str) -> String {
    format!("AIDA background attempt {attempt}\n  logs: aida agent logs {attempt}\n  attach: aida agent attach {attempt}\n  claude attach is unavailable for AIDA-supervised sessions.")
}
pub(crate) fn background_attach_refusal() -> &'static str {
    "claude attach is unavailable under the AIDA wrapper; use aida agent attach <attempt> or aida agent logs <attempt>"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::HeadlessVendor;
    use aida_core::vendors::{
        profile, LaunchVendor, MailWake, PromptTransport, Resume, SandboxSupport, PROFILES,
    };

    /// Snapshot the compatibility boundary, including prompt-as-data and the
    /// distinction between advertised capability and applied launch admission.
    // trace:STORY-2539 | ai:codex
    #[test]
    fn story_2539_registry_and_consumers_preserve_vendor_contracts() {
        let cases = [
            (
                HeadlessVendor::Claude,
                LaunchVendor::Claude,
                "claude",
                "claude",
                "claude",
                ".claude/settings.json",
                ".claude/hooks",
                MailWake::PerTurnHooks,
                Resume::RecordedSessionWithFork,
                Background::DaemonHandoff,
                SkillSyntax::Slash,
                SandboxSupport::LegacyAndShared,
            ),
            (
                HeadlessVendor::Codex,
                LaunchVendor::Codex,
                "codex",
                "codex",
                "codex",
                ".codex/hooks.json",
                ".codex/hooks",
                MailWake::ExactThreadQueue,
                Resume::RecordedThread,
                Background::HostDetached,
                SkillSyntax::PortableMention,
                SandboxSupport::ExplicitNativeAndShared,
            ),
            (
                HeadlessVendor::Agy,
                LaunchVendor::Agy,
                "agy",
                "antigravity",
                "agy",
                ".agents/hooks.json",
                ".agents/hooks",
                MailWake::Unsupported,
                Resume::Unsupported,
                Background::Unsupported,
                SkillSyntax::Render,
                SandboxSupport::OuterOnlyPendingConformance,
            ),
        ];
        assert_eq!(PROFILES.len(), cases.len());
        for (
            legacy,
            key,
            session,
            launch,
            program,
            wiring,
            handlers,
            wake,
            resume,
            bg,
            syntax,
            sandbox,
        ) in cases
        {
            let p = profile(key);
            assert!(std::ptr::eq(legacy.profile(), p));
            assert_eq!(legacy.program(), program);
            assert_eq!(legacy.as_str(), session);
            assert_eq!(key.as_str(), launch);
            assert_eq!(p.hooks.wiring, wiring);
            assert_eq!(p.hooks.handlers, handlers);
            assert_eq!(p.mail_wake, wake);
            assert_eq!(p.resume, resume);
            assert_eq!(p.background, bg);
            assert_eq!(p.skill_syntax, syntax);
            assert_eq!(p.sandbox, sandbox);
            assert_eq!(
                crate::session::vendor_can_resume(legacy),
                resume != Resume::Unsupported
            );
            for alias in p.aliases {
                let raw = format!(" {} ", alias.to_uppercase());
                assert_eq!(LaunchVendor::parse(&raw), Ok(key));
                assert_eq!(HeadlessVendor::parse(&raw), Some(legacy));
            }
            for prompt in [
                "--settings",
                "--sandbox=none",
                "a 'quote' $dollar\nnew line",
                "",
            ] {
                let argv = p.interactive_prompt_args(prompt);
                assert_eq!(argv.last().unwrap(), prompt);
                match p.interactive_prompt {
                    PromptTransport::Positional => assert_eq!(argv, [prompt]),
                    PromptTransport::Flag(flag) => assert_eq!(argv, [flag, prompt]),
                }
            }
        }
        // Headless argv and settings remain profile-owned data composition.
        // Golden vectors preserve option ordering and flag-shaped prompt data.
        for prompt in ["--settings", "'quoted' $value\nnext", ""] {
            let args = profile(LaunchVendor::Codex)
                .headless_args(prompt, "sid", Some("model"), Some("high"), None)
                .unwrap();
            assert_eq!(
                args,
                [
                    "exec",
                    "--json",
                    "--dangerously-bypass-approvals-and-sandbox",
                    "--model",
                    "model",
                    "-c",
                    "model_reasoning_effort=high",
                    prompt
                ]
            );
            let native = profile(LaunchVendor::Codex)
                .headless_args(
                    prompt,
                    "sid",
                    None,
                    None,
                    Some(vec!["--sandbox".into(), "workspace-write".into()]),
                )
                .unwrap();
            assert_eq!(
                native,
                ["--sandbox", "workspace-write", "exec", "--json", prompt]
            );
            let agy = profile(LaunchVendor::Agy)
                .headless_args(prompt, "ignored", Some("ignored"), Some("high"), None)
                .unwrap();
            assert_eq!(
                agy,
                [
                    "--dangerously-skip-permissions",
                    "--output-format",
                    "stream-json",
                    "--effort",
                    "high",
                    "-p",
                    prompt
                ]
            );
            for contained in [false, true] {
                let flags = contained.then(|| vec!["--setting-sources".into(), "project".into(),
                    "--settings".into(), r#"{"sandbox":{"enabled":true},"env":{"KEEP":"yes"},"permissions":{"deny":["existing"]}}"#.into()]);
                let args = profile(LaunchVendor::Claude)
                    .headless_args(prompt, "sid", Some("model"), Some("high"), flags)
                    .unwrap();
                crate::session::assert_headless_posture(&args, contained, "profile");
                let at = args.iter().position(|a| a == "--settings").unwrap();
                let settings: serde_json::Value = serde_json::from_str(&args[at + 1]).unwrap();
                if contained {
                    assert_eq!(settings["env"]["KEEP"], "yes");
                    assert!(settings["permissions"]["deny"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|r| r == "existing"));
                }
                let mut expected: Vec<String> = [
                    "-p",
                    "--permission-mode",
                    if contained {
                        "dontAsk"
                    } else {
                        "bypassPermissions"
                    },
                ]
                .into_iter()
                .map(str::to_string)
                .collect();
                if contained {
                    expected.extend(["--setting-sources".into(), "project".into()]);
                }
                expected.extend(
                    [
                        "--settings",
                        &settings.to_string(),
                        "--disallowed-tools",
                        "AskUserQuestion",
                        "Monitor",
                        "--output-format",
                        "stream-json",
                        "--verbose",
                        "--session-id",
                        "sid",
                        "--model",
                        "model",
                        "--effort",
                        "high",
                        prompt,
                    ]
                    .into_iter()
                    .map(str::to_string),
                );
                assert_eq!(args, expected);
            }
        }
        assert!(profile(LaunchVendor::Claude)
            .headless_args(
                "p",
                "sid",
                None,
                None,
                Some(vec!["--settings".into(), "invalid JSON".into()])
            )
            .is_err());
        for refused in ["", "bash", "gemini", "opencode", "claude-code"] {
            assert!(LaunchVendor::parse(refused).is_err());
            assert!(HeadlessVendor::parse(refused).is_none());
        }
        // No mutation of persisted spellings or historical mailbox identities.
        assert_eq!(
            HeadlessVendor::parse("antigravity").unwrap().as_str(),
            "agy"
        );
        assert_eq!(LaunchVendor::parse("agy").unwrap().as_str(), "antigravity");
        use crate::mail_wake::WakeAdapter;
        for name in ["antigravity", "gemini"] {
            assert_eq!(WakeAdapter::for_vendor(name), WakeAdapter::Unsupported);
        }
        assert_eq!(WakeAdapter::for_vendor("codex"), WakeAdapter::Codex);
        // Mailbox normalization is deliberately broader/different than launch
        // parsing: raw `agy` retains its historical per-turn fallback.
        for name in ["claude", "agy", "historical-reader"] {
            assert_eq!(WakeAdapter::for_vendor(name), WakeAdapter::NotApplicable);
        }
        assert_eq!(
            crate::vendor_hints::skill_ref(HeadlessVendor::Claude, "aida-pr", "X"),
            "/aida-pr X"
        );
        assert_eq!(
            crate::vendor_hints::skill_ref(HeadlessVendor::Codex, "aida-pr", "X"),
            "$aida-pr X"
        );
        assert_eq!(
            crate::vendor_hints::skill_ref(HeadlessVendor::Codex, "aida-burndown", "X"),
            "aida skill render aida-burndown  # then follow it for X"
        );
        assert_eq!(
            agent_new_cmd(profile(LaunchVendor::Claude), "--spec X", true),
            "aida agent new claude --spec X --bg"
        );
        assert_eq!(
            agent_new_cmd(profile(LaunchVendor::Codex), "--spec X", true),
            "aida agent new codex --spec X"
        );
        assert_eq!(
            launch_with_skill(profile(LaunchVendor::Agy), "aida-pr", "X", true),
            "aida agent new antigravity --spec X"
        );
        assert!(crate::launch::agy::AGY.require_conformance().is_err());
        use aida_core::scaffolding::codex_hooks;
        assert_eq!(
            codex_hooks::HOOKS_JSON_REL,
            profile(LaunchVendor::Codex).hooks.wiring
        );
        assert_eq!(
            codex_hooks::HOOKS_DIR_REL,
            profile(LaunchVendor::Codex).hooks.handlers
        );
        assert_eq!(
            codex_hooks::AGY_HOOKS_JSON_REL,
            profile(LaunchVendor::Agy).hooks.wiring
        );
        assert_eq!(
            codex_hooks::AGY_HOOKS_DIR_REL,
            profile(LaunchVendor::Agy).hooks.handlers
        );
    }
}

pub(crate) mod headless;

pub(crate) mod init_allowlists; // trace:STORY-2838 | ai:claude

// trace:BUG-2486 | ai:codex
pub(crate) mod codex_auth_hints;
pub(crate) mod codex_hook_hints;

// trace:BUG-2484 | ai:codex
pub(crate) fn installed_codex_binary_diagnostic() -> Option<String> {
    let path = crate::which_binary(aida_core::vendors::LaunchVendor::Codex.as_str())?;
    Some(codex_binary_diagnostic(&path))
}
// trace:BUG-2484 | ai:codex
pub(crate) fn codex_binary_diagnostic(path: &std::path::Path) -> String {
    use crate::launch::contained::codex_auth;
    match codex_auth::resolve_native_program(path) {
        Ok(program) => {
            let pin = match codex_auth::require_program(&program, codex_auth::PROGRAM_SHA256) {
                Ok(()) => "ChatGPT SHA-256 pin matches".to_string(),
                Err(error) => format!("ChatGPT pin unavailable: {error:#}"),
            };
            format!("Codex resolved binary: {} ({pin})", program.display())
        }
        Err(error) => format!(
            "Codex binary resolution refused for {}: {error:#}",
            path.display()
        ),
    }
}

// trace:STORY-2642 | ai:codex
pub(crate) mod host_diagnostics;

/// Render a runnable unattended review pickup, including its launch vendor.
// trace:BUG-2514 | ai:codex
pub(crate) fn review_pickup_cmd(
    profile: Option<&VendorProfile>,
    noun: &str,
    number: u64,
) -> String {
    let profile = profile
        .unwrap_or_else(|| aida_core::vendors::profile(aida_core::vendors::LaunchVendor::Claude));
    format!(
        "aida queue work {noun}-{number} --role reviewer --vendor {} --no-human --strict",
        profile.session_name
    )
}

// trace:BUG-2513 | ai:codex
pub(crate) mod native_setup {
    pub const KEY: &str = "codex";
    // trace:BUG-3053 | ai:codex
    pub const PROMPT: &str = "  Opt Codex into its native sandbox? This is weaker than AIDA containment (native sandbox, not AIDA-contained). Write and commit [contained.vendors] codex = \"native\"? If you say no, AIDA leaves this setting unset and refuses to start Codex in this project's contained sessions and lanes, but you can decide later with `aida init --agent codex`. [y/N]: ";
    pub const WRITTEN: &str = "Codex native sandbox opt-in written. Codex uses its native sandbox, not AIDA containment, once .aida/config.toml is committed on the trusted default branch.";
    pub const FIX: &str = "aida init --agent codex (interactive opt-in for missing policy), or edit .aida/config.toml to set and commit [contained.vendors] codex = \"native\" on the trusted default branch and publish it if the project has a remote";
    // Diagnostic only. The caller has already observed a missing trusted policy.
    pub fn unpublished_hint(root: &std::path::Path, branch: &str) -> Option<String> {
        use crate::trusted_config::{read_config_at_sha, rev_parse_commit};
        rev_parse_commit(root, &format!("refs/remotes/origin/{branch}"))?;
        let local = rev_parse_commit(root, &format!("refs/heads/{branch}"))?;
        let body = read_config_at_sha(root, &local)?;
        let policy =
            crate::agent_config::contained_vendor_in_trusted_body(Some(&body), KEY).ok()?;
        let branch = crate::cast_recording::shell_quote(branch);
        (policy.as_deref() == Some("native")).then(|| format!(
            "policy committed locally but not pushed: run `git push origin {branch}` (or your remote), or land the commit through your protected-branch workflow"
        ))
    }
    pub const OTHER_FIX: &str = "use a supported vendor: aida agent new claude";
}

// Antigravity's `[contained.vendors]` keys (either spelling, never both) and the
// value recording the operator's standing choice to start it uncontained.
// trace:STORY-HOME-1053 | ai:claude
pub(crate) mod agy_policy {
    pub const KEYS: [&str; 2] = ["agy", "antigravity"];
    pub const UNCONTAINED: &str = "none";
}

/// Preserve historical diagnostic spelling without granting unsupported resume.
// trace:STORY-2539 | ai:codex
pub(crate) fn resume_command(agent: &str, id: &str) -> (String, Vec<String>) {
    let vendor = aida_core::vendors::LaunchVendor::parse(agent)
        .unwrap_or(aida_core::vendors::LaunchVendor::Claude);
    let p = aida_core::vendors::profile(vendor);
    (
        p.launch_name.into(),
        p.resume_args(id, false)
            .unwrap_or_else(|| vec!["resume".into(), id.into()]),
    )
}

// trace:STORY-2539 STORY-2255 | ai:codex
pub(crate) fn fork_thread_args(mut args: Vec<String>, thread: &str) -> anyhow::Result<Vec<String>> {
    let thread = thread.trim();
    anyhow::ensure!(!thread.is_empty(), "cannot fork an empty codex thread id");
    let exec = args
        .iter()
        .position(|a| a == "exec")
        .ok_or_else(|| anyhow::anyhow!("codex argv has no `exec` subcommand to fork"))?;
    anyhow::ensure!(
        args.len() > exec + 1,
        "codex argv has no prompt after `exec`"
    );
    let operation = aida_core::vendors::profile(aida_core::vendors::LaunchVendor::Codex)
        .resume_args(thread, true)
        .expect("recorded-thread fork syntax");
    args.insert(exec + 1, operation[0].clone());
    let prompt_at = args.len() - 1;
    args.insert(prompt_at, thread.to_string());
    Ok(args)
}
