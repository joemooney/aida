//! BUG-2171 / BUG-2170: Contained parent escape via burndown run, autopilot intake,
//! and questions clarify builders (BUG-2171), and PURPOSE scrub + child grant revocation (BUG-2170).
//!
//! Monotonic containment ruling (BUG-2151): a contained parent's env
//! (`AIDA_CONTAINED`, parsed strictly) ALWAYS wins and no flag overrides it.
//! Under a contained parent:
//! - `--permission-mode` must be refused for burndown run and autopilot intake.
//! - The launch posture defaults to `dontAsk` for burndown run and autopilot intake.
//! - Containment flags (`claude_contained_flags(crate::seat_clone::launcher_main().as_deref(), ).unwrap()`) are added to argv.
//! - Interactive questions clarify adds containment flags to argv.
//! - `AIDA_CONTAINED=1` is exported to child commands.
//! - BUG-050: every headless lane (contained or not) carries the headless
//!   posture: one `--settings` turning background tasks off and denying
//!   `Monitor`, and `--disallowed-tools AskUserQuestion Monitor`.
//! - `AIDA_SESSION_PURPOSE` is scrubbed from all child commands (BUG-2170).
//! - Child grants are revoked on exit and on spawn failure (BUG-2170).
// trace:BUG-2171 trace:BUG-2170 | ai:antigravity

use crate::autopilot_intake::build_autopilot_intake_command;
use crate::burndown_run::{build_burndown_quiet_command, build_burndown_verbose_command};
use crate::questions::build_questions_clarify_command;
use crate::session::resolve_headless_claude_posture;
use crate::test_env::EnvVarsGuard;

/// These builders take the caller's resolved vendor (BUG-2389); the
/// containment contracts pinned here are Claude's.
const CLAUDE: crate::session::HeadlessVendor = crate::session::HeadlessVendor::Claude;

fn args_of(cmd: &std::process::Command) -> Vec<String> {
    cmd.get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
}

// Absence proves scrubbing only on a cleared command. Inheriting fixture or
// wrapper commands must retain an explicit removal decision.
// trace:STORY-2326 | ai:codex
fn env_of(cmd: &mut std::process::Command, key: &str) -> Option<Option<String>> {
    let cleared = crate::vendors::profile::environment_is_cleared(cmd);
    let value = cmd
        .get_envs()
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()));
    if value.is_none() {
        assert!(
            cleared,
            "{key} must be explicitly removed from an inheriting command"
        );
    }
    value
}

#[test]
fn contained_parent_burndown_run_refuses_permission_mode() {
    let _env = EnvVarsGuard::apply(&[("AIDA_CONTAINED", Some("1"))]);

    for mode in ["bypassPermissions", "acceptEdits", "dontAsk", "auto"] {
        let err = resolve_headless_claude_posture(Some(mode), true)
            .expect_err("contained parent must refuse --permission-mode for burndown run");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("[contained] this session is contained (AIDA_CONTAINED)"),
            "{mode}: {msg}"
        );
        assert!(
            msg.contains(&format!("refusing `--permission-mode {mode}`")),
            "{mode}: {msg}"
        );
    }
}

#[test]
fn contained_parent_burndown_run_resolves_to_dont_ask() {
    let _env = EnvVarsGuard::apply(&[("AIDA_CONTAINED", Some("1"))]);

    let mode = resolve_headless_claude_posture(None, true)
        .expect("contained parent without --permission-mode succeeds");
    assert_eq!(mode, "dontAsk");
}

#[test]
fn uncontained_burndown_run_preserves_mode_or_defaults_to_bypass() {
    let explicit = resolve_headless_claude_posture(Some("acceptEdits"), false).unwrap();
    assert_eq!(explicit, "acceptEdits");

    let default_mode = resolve_headless_claude_posture(None, false).unwrap();
    assert_eq!(default_mode, "bypassPermissions");
}

#[test]
fn contained_parent_autopilot_intake_refuses_permission_mode() {
    let _env = EnvVarsGuard::apply(&[("AIDA_CONTAINED", Some("1"))]);

    for mode in ["bypassPermissions", "acceptEdits", "dontAsk", "auto"] {
        let err = resolve_headless_claude_posture(Some(mode), true)
            .expect_err("contained parent must refuse --permission-mode for autopilot intake");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("[contained] this session is contained (AIDA_CONTAINED)"),
            "{mode}: {msg}"
        );
        assert!(
            msg.contains(&format!("refusing `--permission-mode {mode}`")),
            "{mode}: {msg}"
        );
    }
}

#[test]
fn contained_parent_autopilot_intake_resolves_to_dont_ask() {
    let _env = EnvVarsGuard::apply(&[("AIDA_CONTAINED", Some("1"))]);

    let mode = resolve_headless_claude_posture(None, true)
        .expect("contained parent without --permission-mode succeeds");
    assert_eq!(mode, "dontAsk");
}

#[test]
fn uncontained_autopilot_intake_preserves_mode_or_defaults_to_bypass() {
    let explicit = resolve_headless_claude_posture(Some("acceptEdits"), false).unwrap();
    assert_eq!(explicit, "acceptEdits");

    let default_mode = resolve_headless_claude_posture(None, false).unwrap();
    assert_eq!(default_mode, "bypassPermissions");
}

#[test]
fn burndown_quiet_builder_argv_and_env_contained_vs_uncontained() {
    // Pin the vendor and project: these builders now resolve real launch config.
    // trace:BUG-2389 | ai:codex
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join(".git")).unwrap();
    let _ambient = crate::test_env::AmbientGuard::hermetic_and(
        root.path(),
        None,
        &[
            ("AIDA_HEADLESS_VENDOR", Some("claude")),
            ("AIDA_AGENT_CMD", None),
            ("AIDA_OS_WRAP", Some("0")),
            ("AIDA_CONTAINED", None),
        ],
    );
    // Contained
    let mut cmd = build_burndown_quiet_command(
        CLAUDE,
        "prompt-quiet",
        "dontAsk",
        "",
        "CEILING_KEY",
        "10",
        true,
    )
    .unwrap();
    assert_eq!(
        env_of(&mut cmd, "AIDA_CONTAINED"),
        Some(Some("1".to_string())),
        "contained quiet burndown must set AIDA_CONTAINED=1"
    );
    assert_eq!(
        env_of(&mut cmd, "AIDA_SESSION_PURPOSE"),
        None,
        "contained quiet burndown must strip AIDA_SESSION_PURPOSE"
    );
    assert_eq!(
        env_of(&mut cmd, "AIDA_BURNDOWN_LOCK_HELD"),
        Some(Some("1".to_string()))
    );
    assert_eq!(
        env_of(&mut cmd, "CEILING_KEY"),
        Some(Some("10".to_string()))
    );
    let args = args_of(&cmd);
    assert!(args.contains(&"--permission-mode".to_string()));
    assert!(args.contains(&"dontAsk".to_string()));
    // trace:BUG-B6B1278890774EF993D2EBC327862470-050 | ai:claude
    crate::session::assert_headless_posture(&args, true, "contained quiet burndown");

    // Uncontained
    let mut cmd_uncontained = build_burndown_quiet_command(
        CLAUDE,
        "prompt-quiet",
        "bypassPermissions",
        "",
        "CEILING_KEY",
        "10",
        false,
    )
    .unwrap();
    assert_eq!(
        env_of(&mut cmd_uncontained, "AIDA_CONTAINED"),
        None,
        "uncontained quiet burndown must strip AIDA_CONTAINED"
    );
    assert_eq!(
        env_of(&mut cmd_uncontained, "AIDA_SESSION_PURPOSE"),
        None,
        "uncontained quiet burndown must strip AIDA_SESSION_PURPOSE"
    );
    let args_uncontained = args_of(&cmd_uncontained);
    assert!(args_uncontained.contains(&"--permission-mode".to_string()));
    assert!(args_uncontained.contains(&"bypassPermissions".to_string()));
    // BUG-050: an uncontained lane is still headless: its one `--settings`
    // turns background tasks off and denies Monitor, with no sandbox.
    crate::session::assert_headless_posture(&args_uncontained, false, "uncontained quiet burndown");
}

#[test]
fn burndown_verbose_builder_argv_and_env_contained_vs_uncontained() {
    // Pin the vendor and project: these builders now resolve real launch config.
    // trace:BUG-2389 | ai:codex
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join(".git")).unwrap();
    let _ambient = crate::test_env::AmbientGuard::hermetic_and(
        root.path(),
        None,
        &[
            ("AIDA_HEADLESS_VENDOR", Some("claude")),
            ("AIDA_AGENT_CMD", None),
            ("AIDA_OS_WRAP", Some("0")),
            ("AIDA_CONTAINED", None),
        ],
    );
    // Contained
    let mut cmd = build_burndown_verbose_command(
        CLAUDE,
        "prompt-verbose",
        "dontAsk",
        "child-grant-1",
        "CEILING_KEY",
        "10",
        true,
    )
    .unwrap();
    assert_eq!(
        env_of(&mut cmd, "AIDA_CONTAINED"),
        Some(Some("1".to_string())),
        "contained verbose burndown must set AIDA_CONTAINED=1"
    );
    assert_eq!(
        env_of(&mut cmd, "AIDA_SESSION_PURPOSE"),
        None,
        "contained verbose burndown must strip AIDA_SESSION_PURPOSE"
    );
    assert_eq!(
        env_of(&mut cmd, "AIDA_SESSION_ROLE"),
        Some(Some("implementer".to_string()))
    );
    assert_eq!(
        env_of(&mut cmd, crate::gate::seat_authority::GRANT_ENV),
        Some(Some("child-grant-1".to_string()))
    );
    let args = args_of(&cmd);
    assert!(args.contains(&"--permission-mode".to_string()));
    assert!(args.contains(&"dontAsk".to_string()));
    assert!(args.contains(&"--output-format".to_string()));
    assert!(args.contains(&"stream-json".to_string()));
    assert!(args.contains(&"--verbose".to_string()));
    assert!(args.contains(&"--include-partial-messages".to_string()));
    crate::session::assert_headless_posture(&args, true, "contained verbose burndown");
    assert_eq!(args.last().unwrap(), "prompt-verbose");

    // Uncontained
    let mut cmd_uncontained = build_burndown_verbose_command(
        CLAUDE,
        "prompt-verbose",
        "bypassPermissions",
        "child-grant-1",
        "CEILING_KEY",
        "10",
        false,
    )
    .unwrap();
    assert_eq!(
        env_of(&mut cmd_uncontained, "AIDA_CONTAINED"),
        None,
        "uncontained verbose burndown must strip AIDA_CONTAINED"
    );
    assert_eq!(
        env_of(&mut cmd_uncontained, "AIDA_SESSION_PURPOSE"),
        None,
        "uncontained verbose burndown must strip AIDA_SESSION_PURPOSE"
    );
    let args_uncontained = args_of(&cmd_uncontained);
    assert!(args_uncontained.contains(&"--permission-mode".to_string()));
    assert!(args_uncontained.contains(&"bypassPermissions".to_string()));
    crate::session::assert_headless_posture(
        &args_uncontained,
        false,
        "uncontained verbose burndown",
    );
    assert_eq!(args_uncontained.last().unwrap(), "prompt-verbose");
}

#[test]
fn autopilot_intake_builder_argv_and_env_contained_vs_uncontained() {
    // Pin the vendor and project: these builders now resolve real launch config.
    // trace:BUG-2389 | ai:codex
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join(".git")).unwrap();
    let _ambient = crate::test_env::AmbientGuard::hermetic_and(
        root.path(),
        None,
        &[
            ("AIDA_HEADLESS_VENDOR", Some("claude")),
            ("AIDA_AGENT_CMD", None),
            ("AIDA_OS_WRAP", Some("0")),
            ("AIDA_CONTAINED", None),
        ],
    );
    let cfg = crate::intake::IntakeConfig::default();

    // Contained
    let mut cmd = build_autopilot_intake_command(
        CLAUDE,
        "prompt-intake",
        "dontAsk",
        "child-intake-grant",
        true,
        &["SPEC-1".to_string()],
        &[],
        &cfg,
        "drain",
        crate::backlog::RiskLevel::Low,
        Some(5),
        true,
    )
    .unwrap();
    assert_eq!(
        env_of(&mut cmd, "AIDA_CONTAINED"),
        Some(Some("1".to_string())),
        "contained autopilot intake must set AIDA_CONTAINED=1"
    );
    assert_eq!(
        env_of(&mut cmd, "AIDA_SESSION_PURPOSE"),
        None,
        "contained autopilot intake must strip AIDA_SESSION_PURPOSE"
    );
    assert_eq!(
        env_of(&mut cmd, "AIDA_SESSION_ROLE"),
        Some(Some("advisor".to_string()))
    );
    assert_eq!(
        env_of(&mut cmd, crate::gate::seat_authority::GRANT_ENV),
        Some(Some("child-intake-grant".to_string()))
    );
    let args = args_of(&cmd);
    assert!(args.contains(&"--permission-mode".to_string()));
    assert!(args.contains(&"dontAsk".to_string()));
    crate::session::assert_headless_posture(&args, true, "contained autopilot intake");

    // Uncontained
    let mut cmd_uncontained = build_autopilot_intake_command(
        CLAUDE,
        "prompt-intake",
        "bypassPermissions",
        "child-intake-grant",
        true,
        &["SPEC-1".to_string()],
        &[],
        &cfg,
        "drain",
        crate::backlog::RiskLevel::Low,
        Some(5),
        false,
    )
    .unwrap();
    assert_eq!(
        env_of(&mut cmd_uncontained, "AIDA_CONTAINED"),
        None,
        "uncontained autopilot intake must strip AIDA_CONTAINED"
    );
    assert_eq!(
        env_of(&mut cmd_uncontained, "AIDA_SESSION_PURPOSE"),
        None,
        "uncontained autopilot intake must strip AIDA_SESSION_PURPOSE"
    );
    let args_uncontained = args_of(&cmd_uncontained);
    assert!(args_uncontained.contains(&"--permission-mode".to_string()));
    assert!(args_uncontained.contains(&"bypassPermissions".to_string()));
    crate::session::assert_headless_posture(
        &args_uncontained,
        false,
        "uncontained autopilot intake",
    );
}

#[test]
fn questions_clarify_builder_argv_and_env_contained_vs_uncontained() {
    // Pin the vendor and project: these builders now resolve real launch config.
    // trace:BUG-2389 | ai:codex
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join(".git")).unwrap();
    let _ambient = crate::test_env::AmbientGuard::hermetic_and(
        root.path(),
        None,
        &[
            ("AIDA_HEADLESS_VENDOR", Some("claude")),
            ("AIDA_AGENT_CMD", None),
            ("AIDA_OS_WRAP", Some("0")),
            ("AIDA_CONTAINED", None),
        ],
    );
    // Contained
    let mut cmd =
        build_questions_clarify_command(CLAUDE, "prompt-clarify", "child-clarify-grant", true)
            .unwrap();
    assert_eq!(
        env_of(&mut cmd, "AIDA_CONTAINED"),
        Some(Some("1".to_string())),
        "contained questions clarify must set AIDA_CONTAINED=1"
    );
    assert_eq!(
        env_of(&mut cmd, "AIDA_SESSION_PURPOSE"),
        None,
        "contained questions clarify must strip AIDA_SESSION_PURPOSE"
    );
    assert_eq!(
        env_of(&mut cmd, "AIDA_SESSION_ROLE"),
        Some(Some("advisor".to_string()))
    );
    assert_eq!(
        env_of(&mut cmd, crate::gate::seat_authority::GRANT_ENV),
        Some(Some("child-clarify-grant".to_string()))
    );
    let args = args_of(&cmd);
    assert!(
        args.contains(&"--settings".to_string()),
        "contained questions clarify must include --settings: {args:?}"
    );
    assert_eq!(args.last().unwrap(), "prompt-clarify");

    // Uncontained
    let mut cmd_uncontained =
        build_questions_clarify_command(CLAUDE, "prompt-clarify", "child-clarify-grant", false)
            .unwrap();
    assert_eq!(
        env_of(&mut cmd_uncontained, "AIDA_CONTAINED"),
        None,
        "uncontained questions clarify must strip AIDA_CONTAINED"
    );
    assert_eq!(
        env_of(&mut cmd_uncontained, "AIDA_SESSION_PURPOSE"),
        None,
        "uncontained questions clarify must strip AIDA_SESSION_PURPOSE"
    );
    let args_uncontained = args_of(&cmd_uncontained);
    assert!(
        !args_uncontained.contains(&"--settings".to_string()),
        "uncontained questions clarify must not include --settings: {args_uncontained:?}"
    );
    assert_eq!(args_uncontained.last().unwrap(), "prompt-clarify");
}

#[test]
fn child_grant_revocation_helper() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    // Grants live in AIDA's home, which other tests switch. The guard holds
    // them off. trace:BUG-2171 | ai:claude
    let _env = EnvVarsGuard::apply(&[("AIDA_HOME", root.to_str())]);
    let id = crate::gate::seat_authority::test_support::mint_grant_for(
        root,
        "test-subject",
        "advisor",
        &["implementer"],
    );

    // Revocation via session helper revokes the grant
    crate::session::revoke_headless_child_grant(&id);

    // Second revoke should return false because it's already revoked
    let second = crate::gate::seat_authority::revoke_by_id(&id).unwrap();
    assert!(!second, "grant must already be revoked");
}
