// trace:STORY-4486 | ai:codex
use super::*;
use crate::gate::seat_authority::{current_grant, test_support::mint_grant_for, GRANT_ENV};
use crate::test_env::AmbientGuard;

#[test]
fn direct_interactive_grant_defaults_role_before_posture() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let home = root.join("home");
    let extra = [("AIDA_HOME", home.to_str())];
    let mut env = AmbientGuard::hermetic_and(root, None, &extra);
    let seats = &["implementer", "reviewer"];
    let id = mint_grant_for(root, &current_user_id(None), "advisor", seats);
    env.set_key(GRANT_ENV, id);
    let direct = current_grant(root).unwrap();
    let mut child = direct.clone();
    child.parent_grant_id = Some("parent".into());
    let mut inline = direct.clone();
    inline.origin = Some("inline".into());
    let expired = crate::gate::seat_authority::grant_check_at(root, direct.expires_at).into_valid();
    assert!(expired.is_none());
    let advisor = Some(&direct);
    let typed = Some("reviewer");
    for (label, typed, spec, tty, grant, expected) in [
        ("typed", typed, false, true, advisor, typed),
        ("spec", None, true, true, advisor, None),
        ("pipe", None, false, false, advisor, None),
        ("direct", None, false, true, advisor, Some("advisor")),
        ("child", None, false, true, Some(&child), None),
        ("origin", None, false, true, Some(&inline), None),
        ("absent", None, false, true, None, None),
        ("expired", None, false, true, expired.as_ref(), None),
    ] {
        let actual = role::agent_new_role(typed, spec, tty, grant);
        assert_eq!(actual.as_deref(), expected, "{label}");
    }

    let config = home.join(".aida");
    std::fs::create_dir_all(&config).unwrap();
    let settings = "[agents.roles.advisor]\ncontained = false\n";
    std::fs::write(config.join("agents.toml"), settings).unwrap();
    #[rustfmt::skip]
    let parse = |args: &[&str]| {
        let mut argv = vec!["aida", "agent", "new", "codex"];
        argv.extend_from_slice(args);
        let cli = crate::TEST_CLI.try_parse_from(argv).unwrap();
        match cli.command.registered::<AgentArgs>().inner {
            AgentCommand::New { command: Some(AgentNewCommand::Codex { mut common, spec_positional }), .. } => {
                common.cwd = Some(root.into());
                (common, spec_positional)
            }
            _ => unreachable!(),
        }
    };
    let (mut options, _) = parse(&[]);
    let entered = agent_new_role_and_posture(&options, "codex", false, true).unwrap();
    options.role = Some("advisor".into());
    let typed = agent_new_role_and_posture(&options, "codex", false, true).unwrap();
    assert_eq!(typed, (options.role, true));
    assert_eq!(entered, typed);

    for (scope, expected) in [("TASK-12", "implementer"), ("PR-12", "reviewer")] {
        for args in [vec!["--bg", "--spec", scope], vec!["--bg", scope]] {
            let (opts, positional) = parse(&args);
            let spec = opts.spec.as_ref().or(positional.as_ref());
            let (role, _) =
                agent_new_role_and_posture(&opts, "codex", spec.is_some(), true).unwrap();
            assert_eq!(role, None, "{args:?}");
            assert_eq!(agent_new_scope_role(spec.unwrap()), expected);
            #[rustfmt::skip]
            let request = agent_codex_background::CodexBgRequest {
                role, spec: spec.cloned(), force: false, cwd: None, bypass_sandbox: false,
                context: AgentContextOptions::new(true, false), noexec: false, show_prompt: false, verbose: false,
                prompt: AgentPromptOptions::new(None, false),
                resume: AgentResumeOptions::new(false, None, false, true),
                flag_options: AgentDefaultFlagOptions::new(true, Vec::new(), None),
                name: None, description: None, no_mail_wake: false, branch: None, base: None,
            };
            agent_codex_background::validate_request(&request).unwrap();
        }
    }
}

/// A restore at an operator terminal takes only the typed role, never the
/// grant's: the row has its own. trace:STORY-HOME-1158 | ai:claude
#[test]
#[rustfmt::skip]
fn story_1158_a_restore_takes_no_role_from_the_grant() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let home = root.join("home");
    let extra = [("AIDA_HOME", home.to_str())];
    let mut env = AmbientGuard::hermetic_and(root, None, &extra);
    env.set_key(GRANT_ENV, mint_grant_for(root, &current_user_id(None), "operator", &["advisor"]));
    for vendor in ["claude", "codex"] {
        for (args, want) in [("--resume latest", None), ("--resume adv-1", None), ("", Some("operator")), ("--resume adv-1 --role advisor", Some("advisor"))] {
            let argv = format!("aida agent new {vendor} --rotate {args}");
            let cli = crate::TEST_CLI.try_parse_from(argv.split_whitespace()).unwrap();
            let mut options = match cli.command.registered::<AgentArgs>().inner {
                AgentCommand::New { command: Some(AgentNewCommand::Claude { common } | AgentNewCommand::Codex { common, .. }), .. } => common,
                _ => unreachable!(),
            };
            options.cwd = Some(root.into());
            let (role, _) = agent_new_role_and_posture(&options, vendor, false, true).unwrap();
            assert_eq!(role.as_deref(), want, "{argv}");
        }
    }
}

/// A restore without `--role` has the posture of its row's role, as if typed.
/// trace:STORY-HOME-1158 | ai:claude
#[test]
#[rustfmt::skip]
fn story_1158_a_restore_takes_the_posture_of_its_rows_role() {
    use crate::agent_restore_proof::tests::{store, talking};
    let temp = tempfile::tempdir().unwrap();
    let (root, home) = (temp.path(), temp.path().join("home"));
    let _env = AmbientGuard::hermetic_and(root, None, &[("AIDA_HOME", home.to_str())]);
    [home.join(".aida"), root.join(".aida")].map(|dir| std::fs::create_dir_all(dir).unwrap());
    std::fs::write(root.join(".aida/config.toml"), "").unwrap();
    std::fs::write(home.join(".aida/agents.toml"), "[agents.roles.advisor]\ncontained = false\n").unwrap();
    store(root, &[talking("r1", 11, "adv-1", "advisor", 0)], &[]);
    let posture = |args: &str| {
        let cli = crate::TEST_CLI.try_parse_from(format!("aida agent new claude --rotate {args}").split_whitespace()).unwrap();
        let AgentCommand::New { command: Some(AgentNewCommand::Claude { mut common }), .. } = cli.command.registered::<AgentArgs>().inner else { unreachable!() };
        common.cwd = Some(root.into());
        agent_new_role_and_posture(&common, "claude", false, false).unwrap()
    };
    assert_eq!(posture("--resume latest"), (Some("advisor".into()), true));
    assert_eq!(posture("--resume adv-1"), posture("--resume adv-1 --role advisor"));
}
