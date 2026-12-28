// Managed Codex fixture programs also model the requested-seat probe.
// trace:BUG-2398 | ai:codex
// trace:BUG-2017 | ai:codex — explicit positive global-ID fixture.
use super::*;
use crate::agent_launch::AgentNewOptions;
use clap::Parser;
use tempfile::TempDir;

/// BUG-421: `aida agent list-roles` must list exactly the canonical
/// AGENT_ROLES (so the listing and the validator can't drift) and must not
// regress to the pre-correction fabricated/inaccurate phrasing. trace:BUG-421
#[test]
fn agent_role_infos_cover_canonical_set_without_fabrications() {
    let listed: std::collections::HashSet<&str> = AGENT_ROLE_INFOS.iter().map(|i| i.role).collect();
    let canonical: std::collections::HashSet<&str> = AGENT_ROLES.iter().copied().collect();
    assert_eq!(
        listed, canonical,
        "list-roles must cover exactly the validated agent roles"
    );
    for info in AGENT_ROLE_INFOS {
        let s = info.summary.to_lowercase();
        assert!(
            !s.contains("main worktree"),
            "implementer uses a dedicated worktree, not main: {}",
            info.role
        );
        assert!(
            !s.contains("second opinion"),
            "advisor is the coordinator/escalation seat, not 'second opinions'"
        );
        assert!(
            !s.contains("fragments assembly"),
            "garbled reviewer phrasing"
        );
        assert!(
            !info.orchestrator_phase.is_empty(),
            "each role names its orchestrator phase"
        );
    }
}

// trace:BUG-2838 | ai:codex
#[test]
fn agent_launch_common_flags_and_agy_alias() {
    for vendor in ["claude", "codex", "antigravity", "agy"] {
        let mut argv = vec!["agent", "new", vendor];
        argv.extend([
            "--role",
            "advisor",
            "--rotate",
            "--no-resume",
            "--resume",
            "latest",
        ]);
        argv.extend(["--permission-mode", "bypassPermissions"]);
        argv.extend(["--description", "test", "--model", "test-model"]);
        let parsed = crate::agent_launch::AgentArgs::try_parse_from(argv).unwrap();
        let AgentCommand::New {
            command: Some(command),
            ..
        } = parsed.inner
        else {
            panic!("expected a launch command for {vendor}");
        };
        assert!(matches!(
            (&command, vendor),
            (AgentNewCommand::Claude { .. }, "claude")
                | (AgentNewCommand::Codex { .. }, "codex")
                | (AgentNewCommand::Antigravity { .. }, "agy" | "antigravity")
        ));
        let common = command.options();
        assert_eq!(common.role.as_deref(), Some("advisor"));
        assert_eq!(common.resume.as_deref(), Some("latest"));
        assert!(common.no_resume);
        assert!(common.rotate);
        assert_eq!(common.permission_mode.as_deref(), Some("bypassPermissions"));
        assert_eq!(common.description.as_deref(), Some("test"));
        assert_eq!(common.model.as_deref(), Some("test-model"));
    }
}

// trace:BUG-2838 | ai:codex
#[test]
fn agent_launch_parses_operator_codex_permission_mode_command() {
    let cli = crate::TEST_CLI
        .try_parse_from([
            "aida",
            "agent",
            "new",
            "codex",
            "--role",
            "advisor",
            "--rotate",
            "--no-resume",
            "--permission-mode",
            "bypassPermissions",
        ])
        .unwrap();
    let AgentCommand::New {
        command: Some(AgentNewCommand::Codex { common, .. }),
        ..
    } = cli
        .command
        .registered::<crate::agent_launch::AgentArgs>()
        .inner
    else {
        panic!("expected agent new codex command");
    };
    assert_eq!(common.role.as_deref(), Some("advisor"));
    assert!(common.rotate);
    assert!(common.no_resume);
    assert_eq!(common.permission_mode.as_deref(), Some("bypassPermissions"));
}

#[test]
fn parses_agent_new_claude_flags() {
    let cli = crate::TEST_CLI
        .try_parse_from([
            "aida",
            "agent",
            "new",
            "claude",
            "--role",
            "reviewer",
            "--spec",
            "STORY-432",
            "--cwd",
            "/tmp/project",
            "--permission-mode",
            "acceptEdits",
            "--model",
            "opus-local",
            "--prompt",
            "review STORY-432",
            "--no-default-flags",
            "--extra-flag",
            "--verbose",
        ])
        .unwrap();
    let crate::agent_launch::AgentArgs {
        inner:
            AgentCommand::New {
                command:
                    Some(AgentNewCommand::Claude {
                        common:
                            AgentNewOptions {
                                role,
                                spec,
                                cwd,
                                permission_mode,
                                model,
                                no_context,
                                show_context,
                                prompt,
                                no_prompt,
                                no_default_flags,
                                extra_flags,
                                ..
                            },
                        ..
                    }),
                ..
            },
    } = cli.command.registered::<crate::agent_launch::AgentArgs>()
    else {
        panic!("expected agent new claude command");
    };
    assert_eq!(role.as_deref(), Some("reviewer"));
    assert_eq!(spec.as_deref(), Some("STORY-432"));
    assert_eq!(cwd.as_deref(), Some(std::path::Path::new("/tmp/project")));
    assert_eq!(permission_mode.as_deref(), Some("acceptEdits"));
    assert_eq!(model.as_deref(), Some("opus-local"));
    assert!(!no_context);
    assert!(!show_context);
    assert_eq!(prompt.as_deref(), Some("review STORY-432"));
    assert!(!no_prompt);
    assert!(no_default_flags);
    assert_eq!(extra_flags, vec!["--verbose"]);
}

/// BUG-408: `--show-context` must be a PURE PREVIEW. `prepare_agent_launch_dry`
/// builds the plan WITHOUT `session_start`, so no lease is written, the working
/// directory stays the project root (no worktree is created), and `lease_id`
/// is `None`. This is the core regression guard for the bug where
/// `--show-context` created a worktree + lease and flipped the spec to
// InProgress. trace:BUG-408 | ai:claude
#[test]
fn dry_launch_plan_creates_no_lease_or_worktree() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let plan = prepare_agent_launch_dry(
        root,
        Some("implementer".into()),
        Some("STORY-9".into()),
        "claude",
        None,
    )
    .unwrap();
    assert_eq!(plan.current_spec.as_deref(), Some("STORY-9"));
    assert_eq!(plan.role.as_deref(), Some("implementer"));
    assert_eq!(
        plan.launch_cwd, root,
        "dry preview reports the project root, not a (nonexistent) worktree"
    );
    assert!(plan.lease_id.is_none(), "dry plan holds no lease");
    assert!(
        list_leases(root).is_empty(),
        "dry preview must not write a session lease"
    );
}

#[test]
fn guided_review_launch_carries_spec_only_in_prompt_metadata() {
    let launch = guided_review_launch_request("STORY-818");

    assert_eq!(launch.role.as_deref(), Some("advisor"));
    assert!(
        launch.spec.is_none(),
        "guided review must not request spec-scoped session_start semantics"
    );
    assert_eq!(launch.name.as_deref(), Some("guided-review-story-818"));
    assert_eq!(
        launch.description.as_deref(),
        Some("guided review for STORY-818")
    );
    assert!(launch.prompt.contains("aida show STORY-818"));
    assert!(launch.prompt.contains("aida review STORY-818 --no-agent"));
}

#[test]
fn guided_review_real_launch_plan_leaves_done_spec_and_leases_untouched() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    std::fs::create_dir_all(root.join(".aida-store")).unwrap();
    let storage = crate::test_env::home_fixture_storage(root.join(".aida-store"));
    let mut req = Requirement::new("guided review fixture".into(), String::new());
    req.spec_id = Some("STORY-818".into());
    req.status = RequirementStatus::Done;
    let mut store = aida_core::models::RequirementsStore::new();
    store.requirements = vec![req];
    storage.save(&store).unwrap();

    let launch = guided_review_launch_request("STORY-818");
    let plan = prepare_agent_launch(root, launch.role, launch.spec, "codex", launch.name).unwrap();

    assert_eq!(plan.role.as_deref(), Some("advisor"));
    assert!(
        plan.current_spec.is_none(),
        "guided review advisor shell should not own the reviewed spec"
    );
    assert_eq!(plan.launch_cwd, root);
    assert!(plan.lease_id.is_none());
    assert!(
        list_leases(root).is_empty(),
        "guided review launch planning must not write a spec lease"
    );
    let after = storage.load().unwrap();
    let status = after
        .requirements
        .iter()
        .find(|r| r.spec_id.as_deref() == Some("STORY-818"))
        .map(|r| r.status.clone());
    assert_eq!(status, Some(RequirementStatus::Done));
}

#[test]
fn derisk_launch_carries_spec_only_in_prompt_metadata() {
    let launch = derisk_launch_request("TASK-1235");

    assert_eq!(launch.role.as_deref(), Some("advisor"));
    assert!(
        launch.spec.is_none(),
        "derisk advisor shell must not request spec-scoped session_start semantics"
    );
    assert_eq!(launch.name.as_deref(), Some("derisk-task-1235"));
    assert_eq!(launch.description.as_deref(), Some("de-risk TASK-1235"));
    assert!(launch.prompt.contains("/aida-derisk TASK-1235"));
    assert!(launch.prompt.contains("Do not implement the spec"));
}

#[test]
fn derisk_real_launch_plan_leaves_target_spec_and_leases_untouched() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    std::fs::create_dir_all(root.join(".aida-store")).unwrap();
    let storage = crate::test_env::home_fixture_storage(root.join(".aida-store"));
    let mut req = Requirement::new("derisk fixture".into(), String::new());
    req.spec_id = Some("TASK-1235".into());
    req.status = RequirementStatus::Approved;
    let mut store = aida_core::models::RequirementsStore::new();
    store.requirements = vec![req];
    storage.save(&store).unwrap();

    let launch = derisk_launch_request("TASK-1235");
    let plan = prepare_agent_launch(root, launch.role, launch.spec, "codex", launch.name).unwrap();

    assert_eq!(plan.role.as_deref(), Some("advisor"));
    assert!(
        plan.current_spec.is_none(),
        "derisk advisor shell should not own the target spec"
    );
    assert_eq!(plan.launch_cwd, root);
    assert!(plan.lease_id.is_none());
    assert!(
        list_leases(root).is_empty(),
        "derisk launch planning must not write a spec lease"
    );
    let after = storage.load().unwrap();
    let status = after
        .requirements
        .iter()
        .find(|r| r.spec_id.as_deref() == Some("TASK-1235"))
        .map(|r| r.status.clone());
    assert_eq!(status, Some(RequirementStatus::Approved));
}

#[test]
fn parses_agent_new_codex_flags() {
    let cli = crate::TEST_CLI
        .try_parse_from([
            "aida",
            "agent",
            "new",
            "codex",
            "--role",
            "implementer",
            "--spec",
            "STORY-433",
            "--cwd",
            "/tmp/project",
            "--bypass-sandbox",
            "--model",
            "gpt-prod",
            "--print-command",
            "--no-prompt",
            "--extra-flag",
            "--ask-for-approval=never",
        ])
        .unwrap();
    let crate::agent_launch::AgentArgs {
        inner:
            AgentCommand::New {
                command:
                    Some(AgentNewCommand::Codex {
                        common:
                            AgentNewOptions {
                                role,
                                spec,
                                cwd,
                                bypass_sandbox,
                                model,
                                no_context,
                                show_context,
                                noexec,
                                no_prompt,
                                extra_flags,
                                ..
                            },
                        ..
                    }),
                ..
            },
    } = cli.command.registered::<crate::agent_launch::AgentArgs>()
    else {
        panic!("expected agent new codex command");
    };
    assert_eq!(role.as_deref(), Some("implementer"));
    assert_eq!(spec.as_deref(), Some("STORY-433"));
    assert_eq!(cwd.as_deref(), Some(std::path::Path::new("/tmp/project")));
    assert!(bypass_sandbox);
    assert_eq!(model.as_deref(), Some("gpt-prod"));
    assert!(!no_context);
    assert!(!show_context);
    assert!(noexec);
    assert!(no_prompt);
    assert_eq!(extra_flags, vec!["--ask-for-approval=never"]);
}

// trace:TASK-1232 | ai:codex
#[test]
fn parses_agent_new_noexec_aliases() {
    let cli = crate::TEST_CLI
        .try_parse_from(["aida", "agent", "new", "claude", "--noexec"])
        .unwrap();
    let crate::agent_launch::AgentArgs {
        inner:
            AgentCommand::New {
                command:
                    Some(AgentNewCommand::Claude {
                        common: AgentNewOptions { noexec, .. },
                        ..
                    }),
                ..
            },
    } = cli.command.registered::<crate::agent_launch::AgentArgs>()
    else {
        panic!("expected agent new claude command");
    };
    assert!(noexec);

    let cli = crate::TEST_CLI
        .try_parse_from(["aida", "agent", "new", "antigravity", "--print-command"])
        .unwrap();
    let crate::agent_launch::AgentArgs {
        inner:
            AgentCommand::New {
                command:
                    Some(AgentNewCommand::Antigravity {
                        common: AgentNewOptions { noexec, .. },
                        ..
                    }),
                ..
            },
    } = cli.command.registered::<crate::agent_launch::AgentArgs>()
    else {
        panic!("expected agent new antigravity command");
    };
    assert!(noexec);
}

// trace:TASK-1232 | ai:codex
#[test]
fn noexec_preview_renders_command_and_codex_permission_posture() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    std::fs::write(
        project.join(".aida/agents.toml"),
        "[agents]\nbypass = false\n",
    )
    .unwrap();
    // trace:STORY-1486 | ai:codex
    std::fs::write(
        project.join(aida_core::scaffolding::launch_profile::PROFILE_PATH),
        aida_core::scaffolding::launch_profile::RECIPE,
    )
    .unwrap();
    let config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "codex",
        binary: "codex",
        default_args: vec![
            "--sandbox".to_string(),
            "workspace-write".to_string(),
            "--ask-for-approval=never".to_string(),
        ],
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    let plan = AgentLaunchPlan {
        project_root: project.clone(),
        launch_cwd: project,
        role: Some("implementer".into()),
        role_instance: RoleInstanceKind::Driver,
        seat: None,
        current_spec: Some("TASK-1232".into()),
        name: "codex-preview".to_string(),
        lease_id: None,
        native_session_id: None,
        resumed_from: None,
    };
    let prompt = AgentPromptOptions::new(None, false);
    let preview = render_agent_launch_noexec(
        std::path::Path::new("/usr/bin/codex"),
        &config,
        &plan,
        &prompt,
        &["work TASK-1232".to_string()],
        true,
        true,
    )
    .unwrap();

    assert!(preview.contains("# AIDA agent launch preview"), "{preview}");
    assert!(
        preview.contains("launch_profile_scope: primary checkout until launch;")
            && preview.contains("dedicated worktree and Git administrative roots"),
        "{preview}"
    );
    assert!(preview.contains("aida_executable: "), "{preview}");
    assert!(
        preview.contains("(source: ") && preview.contains("profile: "),
        "{preview}"
    );
    assert!(preview.contains("command: /usr/bin/codex --sandbox workspace-write --ask-for-approval=never 'work TASK-1232'"), "{preview}");
    assert!(preview.contains("agents.toml bypass: false"), "{preview}");
    assert!(
        preview.contains("resolved: codex sandbox=workspace-write, ask-for-approval=never"),
        "{preview}"
    );
    assert!(
        preview.contains("codex sandbox: workspace-write"),
        "{preview}"
    );
    assert!(
        preview.contains("codex ask-for-approval: never"),
        "{preview}"
    );
}

// trace:TASK-1467 | ai:claude
#[test]
fn parses_agent_new_no_exec_and_show_prompt_flags() {
    // `--no-exec` is the canonical spelling; `--noexec` and `--print-command`
    // remain accepted aliases (TASK-1232 back-compat).
    for flag in ["--no-exec", "--noexec", "--print-command"] {
        let cli = crate::TEST_CLI
            .try_parse_from(["aida", "agent", "new", "claude", flag])
            .unwrap();
        let crate::agent_launch::AgentArgs {
            inner:
                AgentCommand::New {
                    command:
                        Some(AgentNewCommand::Claude {
                            common: AgentNewOptions { noexec, .. },
                            ..
                        }),
                    ..
                },
        } = cli.command.registered::<crate::agent_launch::AgentArgs>()
        else {
            panic!("expected agent new claude command");
        };
        assert!(noexec, "{flag} should set noexec");
    }

    let cli = crate::TEST_CLI
        .try_parse_from(["aida", "agent", "new", "codex", "--show-prompt"])
        .unwrap();
    let crate::agent_launch::AgentArgs {
        inner:
            AgentCommand::New {
                command:
                    Some(AgentNewCommand::Codex {
                        common: AgentNewOptions { show_prompt, .. },
                        ..
                    }),
                ..
            },
    } = cli.command.registered::<crate::agent_launch::AgentArgs>()
    else {
        panic!("expected agent new codex command");
    };
    assert!(show_prompt);
}

// trace:TASK-1467 | ai:claude
#[test]
fn noexec_preview_includes_prompt_source_context_path_env_and_guidance_files() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    std::fs::write(project.join("CLAUDE.md"), "# guidance").unwrap();
    let config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "claude",
        binary: "claude",
        default_args: vec![],
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    let plan = AgentLaunchPlan {
        project_root: project.clone(),
        launch_cwd: project.clone(),
        role: Some("implementer".into()),
        role_instance: RoleInstanceKind::Driver,
        seat: None,
        current_spec: Some("TASK-1467".into()),
        name: "claude-preview".to_string(),
        lease_id: None,
        native_session_id: None,
        resumed_from: None,
    };
    let prompt = AgentPromptOptions::new(None, false);
    let preview = render_agent_launch_noexec(
        std::path::Path::new("/usr/bin/claude"),
        &config,
        &plan,
        &prompt,
        &["generated prompt text".to_string()],
        true,
        true,
    )
    .unwrap();

    assert!(
        preview.contains("prompt_source: generated (role launch prompt)"),
        "{preview}"
    );
    // trace:BUG-1599 | ai:claude — Path::display renders `\\` on Windows.
    assert!(
        preview.contains("launch_context_snapshot:")
            && preview
                .replace('\\', "/")
                .contains(".aida/agents/context/claude-"),
        "{preview}"
    );
    assert!(
        !project.join(".aida/agents/context").exists(),
        "the preview must not write the context snapshot to disk"
    );
    assert!(preview.contains("env:"), "{preview}");
    assert!(
        preview.contains("AIDA_SESSION_ROLE=implementer"),
        "{preview}"
    );
    assert!(
        preview.contains("AIDA_SESSION_SCOPE=TASK-1467"),
        "{preview}"
    );
    assert!(preview.contains("guidance_files:"), "{preview}");
    assert!(preview.contains("CLAUDE.md (present)"), "{preview}");
    assert!(
        preview.contains(".aida/discipline/README.md (absent)"),
        "{preview}"
    );
}

// trace:TASK-1467 | ai:claude
#[test]
fn noexec_preview_notes_context_disabled_when_no_context_is_set() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "codex",
        binary: "codex",
        default_args: vec![],
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    let plan = AgentLaunchPlan {
        project_root: project.clone(),
        launch_cwd: project,
        role: None,
        role_instance: RoleInstanceKind::Driver,
        seat: None,
        current_spec: None,
        name: "codex-preview".to_string(),
        lease_id: None,
        native_session_id: None,
        resumed_from: None,
    };
    let prompt = AgentPromptOptions::new(None, false);
    let preview = render_agent_launch_noexec(
        std::path::Path::new("/usr/bin/codex"),
        &config,
        &plan,
        &prompt,
        &[],
        true,
        false,
    )
    .unwrap();

    assert!(
        preview.contains("launch_context_snapshot: (disabled — --no-context)"),
        "{preview}"
    );
    assert!(
        !preview.contains("AIDA_AGENT_CONTEXT_FILE"),
        "no-context preview must not claim a context file env var: {preview}"
    );
    assert!(
        preview.contains("prompt_source: none (--no-prompt)"),
        "{preview}"
    );
}

// trace:TASK-1498 | ai:claude
#[test]
fn parses_agent_new_verbose_flag_for_every_vendor() {
    for vendor in ["claude", "codex", "antigravity"] {
        let cli = crate::TEST_CLI
            .try_parse_from(["aida", "agent", "new", vendor, "--verbose"])
            .unwrap();
        let crate::agent_launch::AgentArgs {
            inner: AgentCommand::New { command, .. },
        } = cli.command.registered::<crate::agent_launch::AgentArgs>()
        else {
            panic!("expected agent new command");
        };
        let verbose = command.unwrap().options().verbose;
        assert!(verbose, "--verbose should parse true for {vendor}");
    }

    // Default (no --verbose) is false for every vendor's picker default too.
    for token in ["claude", "codex", "antigravity"] {
        let cmd = agent_new_command_for_type(token).unwrap();
        let verbose = cmd.options().verbose;
        assert!(
            !verbose,
            "default AgentNewCommand for {token} must not be verbose"
        );
    }
}

// trace:TASK-1498 | ai:claude — the `--verbose` diagnostic contract is
// distinct from `--no-exec` (this launches; `--no-exec` previews and
// exits), but reuses `render_agent_launch_noexec`'s body so the two can
// never drift on the fields both report.
#[test]
fn verbose_diagnostics_reuse_noexec_body_with_a_distinct_launching_banner() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    std::fs::write(project.join("CLAUDE.md"), "# guidance").unwrap();
    let config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "claude",
        binary: "claude",
        default_args: vec![],
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    let plan = AgentLaunchPlan {
        project_root: project.clone(),
        launch_cwd: project.clone(),
        role: Some("implementer".into()),
        role_instance: RoleInstanceKind::Driver,
        seat: None,
        current_spec: Some("TASK-1498".into()),
        name: "claude-verbose".to_string(),
        lease_id: None,
        native_session_id: None,
        resumed_from: None,
    };
    let prompt = AgentPromptOptions::new(None, false);
    let prompt_args = vec!["generated prompt text".to_string()];

    // BUG-1948: both renders read AIDA_OUTPUT_FORMAT into their
    // presentation_env line; hold the shared env lock across the pair so a
    // parallel EnvVarsGuard setter cannot change it between them.
    // trace:BUG-1948 | ai:claude
    let _env = crate::test_env::env_lock();
    let diagnostics = render_agent_launch_diagnostics(
        std::path::Path::new("/usr/bin/claude"),
        &config,
        &plan,
        &prompt,
        &prompt_args,
        true,
        true,
    )
    .unwrap();
    let noexec = render_agent_launch_noexec(
        std::path::Path::new("/usr/bin/claude"),
        &config,
        &plan,
        &prompt,
        &prompt_args,
        true,
        true,
    )
    .unwrap();

    // Distinct banners: `--verbose` says a process IS being spawned;
    // `--no-exec` says none was.
    assert!(
        diagnostics.starts_with("# AIDA agent launch diagnostics (--verbose)"),
        "{diagnostics}"
    );
    assert!(diagnostics.contains("spawning now"), "{diagnostics}");
    assert!(
        !diagnostics.contains("no process was started"),
        "{diagnostics}"
    );
    assert!(noexec.contains("no process was started"), "{noexec}");

    // Same reused body-building logic — feeding `render_agent_launch_noexec`
    // the SAME redacted prompt-arg display `render_agent_launch_diagnostics`
    // builds internally reproduces the verbose body exactly (banner aside),
    // proving the diagnostics path calls the noexec renderer rather than
    // re-deriving argv/env/guidance-files logic of its own.
    let expected_noexec_with_redacted_prompt = render_agent_launch_noexec(
        std::path::Path::new("/usr/bin/claude"),
        &config,
        &plan,
        &prompt,
        &redact_prompt_arg_for_diagnostics(&prompt_args),
        true,
        true,
    )
    .unwrap();
    let diagnostics_rest: String = diagnostics.lines().skip(1).collect::<Vec<_>>().join("\n");
    let expected_rest: String = expected_noexec_with_redacted_prompt
        .lines()
        .skip(1)
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        diagnostics_rest, expected_rest,
        "verbose must reuse the noexec body verbatim (only the prompt-arg display and banner differ)"
    );

    // And role/spec/name/prompt_source/env/guidance-files (everything the
    // prompt-arg substitution doesn't touch) must match the real `--no-exec`
    // preview byte-for-byte too.
    for field in [
        "agent: claude",
        "name: claude-verbose",
        "role: implementer",
        "spec: TASK-1498",
        "prompt_source: generated (role launch prompt)",
        "guidance_files:",
        "CLAUDE.md (present)",
        "AIDA_SESSION_ROLE=implementer",
    ] {
        assert!(noexec.contains(field), "fixture sanity: {noexec}");
        assert!(diagnostics.contains(field), "{diagnostics}");
    }
    assert!(diagnostics.contains("env:"), "{diagnostics}");
}

// trace:TASK-1498 | ai:claude — the full prompt text must never appear in
// verbose output; a length-only placeholder replaces it, and
// `prompt_source` already says whether it was explicit or generated.
#[test]
fn verbose_diagnostics_never_print_the_full_prompt_text() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "claude",
        binary: "claude",
        default_args: vec![],
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    let plan = AgentLaunchPlan {
        project_root: project.clone(),
        launch_cwd: project,
        role: None,
        role_instance: RoleInstanceKind::Driver,
        seat: None,
        current_spec: None,
        name: "claude-verbose".to_string(),
        lease_id: None,
        native_session_id: None,
        resumed_from: None,
    };
    let secret_prompt = "do the thing and never reveal sk-supersecrettoken1234567890";
    let prompt = AgentPromptOptions::new(Some(secret_prompt.to_string()), false);
    let prompt_args = vec![secret_prompt.to_string()];

    let diagnostics = render_agent_launch_diagnostics(
        std::path::Path::new("/usr/bin/claude"),
        &config,
        &plan,
        &prompt,
        &prompt_args,
        true,
        false,
    )
    .unwrap();

    assert!(
        !diagnostics.contains("do the thing"),
        "verbose diagnostics must never print the full prompt text: {diagnostics}"
    );
    assert!(
        !diagnostics.contains("sk-supersecrettoken1234567890"),
        "verbose diagnostics must never print a secret embedded in the prompt: {diagnostics}"
    );
    assert!(diagnostics.contains("<redacted prompt"), "{diagnostics}");
    assert!(
        diagnostics.contains("prompt_source: explicit (--prompt/--prompt-file)"),
        "{diagnostics}"
    );
}

// trace:TASK-1498 | ai:claude — a secret-looking value elsewhere in the
// generated child argv (e.g. an `--extra-flag`) must be redacted from the
// `command:` line, mirroring the STORY-582 `redact_secrets` contract.
#[test]
fn verbose_diagnostics_redact_secret_looking_argv_values() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "claude",
        binary: "claude",
        default_args: vec![
            "--extra-flag".to_string(),
            "ghp_abcdefghijklmnopqrstuvwxyz012345".to_string(),
        ],
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    let plan = AgentLaunchPlan {
        project_root: project.clone(),
        launch_cwd: project,
        role: None,
        role_instance: RoleInstanceKind::Driver,
        seat: None,
        current_spec: None,
        name: "claude-verbose".to_string(),
        lease_id: None,
        native_session_id: None,
        resumed_from: None,
    };
    let prompt = AgentPromptOptions::new(None, false);

    let diagnostics = render_agent_launch_diagnostics(
        std::path::Path::new("/usr/bin/claude"),
        &config,
        &plan,
        &prompt,
        &[],
        true,
        false,
    )
    .unwrap();

    assert!(
        !diagnostics.contains("ghp_abcdefghijklmnopqrstuvwxyz012345"),
        "verbose diagnostics must redact a token-shaped argv value: {diagnostics}"
    );
    assert!(diagnostics.contains("[REDACTED]"), "{diagnostics}");
}

// trace:TASK-1498 | ai:claude — `redact_launch_command_line` must scrub
// only the `command:` line, leaving every other line (and the multi-line
// shape of the report) untouched.
#[test]
fn redact_launch_command_line_only_touches_the_command_line() {
    let body = "# banner\nagent: claude\ncommand: claude --extra-flag ghp_abcdefghijklmnopqrstuvwxyz012345\nenv:\n  AIDA_AGENT_TYPE=claude\n";
    let redacted = redact_launch_command_line(body);
    assert!(redacted.contains("command: claude --extra-flag [REDACTED]"));
    assert!(redacted.contains("agent: claude\n"));
    assert!(redacted.contains("env:\n  AIDA_AGENT_TYPE=claude\n"));
    assert_eq!(redacted.lines().count(), body.lines().count());
}

// trace:TASK-1498 | ai:claude
#[test]
fn redact_prompt_arg_for_diagnostics_replaces_only_the_trailing_prompt_text() {
    assert_eq!(redact_prompt_arg_for_diagnostics(&[]), Vec::<String>::new());

    let positional = vec!["a generated prompt".to_string()];
    let redacted = redact_prompt_arg_for_diagnostics(&positional);
    assert_eq!(redacted.len(), 1);
    assert!(redacted[0].starts_with("<redacted prompt"));
    assert!(!redacted[0].contains("a generated prompt"));

    let flag_style = vec![
        "--prompt-interactive".to_string(),
        "secret text".to_string(),
    ];
    let redacted = redact_prompt_arg_for_diagnostics(&flag_style);
    assert_eq!(redacted[0], "--prompt-interactive");
    assert!(redacted[1].starts_with("<redacted prompt"));
    assert!(!redacted[1].contains("secret text"));
}

// trace:TASK-1467 | ai:claude
#[test]
fn show_prompt_distinguishes_explicit_from_generated_and_handles_no_prompt() {
    let explicit = AgentPromptOptions::new(Some("do the thing".to_string()), false);
    let rendered = render_agent_show_prompt(&explicit, &["do the thing".to_string()]);
    assert!(
        rendered.contains("source: explicit (--prompt/--prompt-file)"),
        "{rendered}"
    );
    assert!(rendered.contains("do the thing"), "{rendered}");

    let generated = AgentPromptOptions::new(None, false);
    let rendered = render_agent_show_prompt(&generated, &["generated text".to_string()]);
    assert!(
        rendered.contains("source: generated (role launch prompt)"),
        "{rendered}"
    );
    assert!(rendered.contains("generated text"), "{rendered}");

    let none = AgentPromptOptions::new(None, true);
    let rendered = render_agent_show_prompt(&none, &[]);
    assert!(
        rendered.contains("source: none (--no-prompt)"),
        "{rendered}"
    );
    assert!(
        rendered.contains("(no initial message would be sent)"),
        "{rendered}"
    );
}

// trace:TASK-1467 | ai:claude
#[test]
fn agent_guidance_files_reports_vendor_specific_and_universal_files() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("AGENTS.md"), "# codex guidance").unwrap();

    let files = agent_guidance_files("codex", &project);
    let lookup: std::collections::HashMap<_, _> = files.into_iter().collect();
    assert_eq!(lookup.get("AGENTS.md"), Some(&true));
    assert_eq!(lookup.get(".aida/discipline/README.md"), Some(&false));

    let claude_files = agent_guidance_files("claude", &project);
    assert!(
        claude_files.iter().any(|(path, _)| path == "CLAUDE.md"),
        "{claude_files:?}"
    );
}

// trace:TASK-1462 | ai:claude
#[test]
fn child_role_picker_defaults_to_implementer_without_an_active_role() {
    assert_eq!(
        child_role_picker_default_highlight("implementer", true),
        "implementer"
    );
}

// trace:TASK-1462 | ai:claude
#[test]
fn child_role_picker_prefers_the_active_role_when_one_is_set() {
    assert_eq!(
        child_role_picker_default_highlight("advisor", false),
        "advisor"
    );
}

#[test]
fn parses_agent_new_antigravity_flags() {
    let cli = crate::TEST_CLI
        .try_parse_from([
            "aida",
            "agent",
            "new",
            "antigravity",
            "--role",
            "implementer",
            "--spec",
            "STORY-434",
            "--cwd",
            "/tmp/project",
            "--bypass-sandbox",
            "--extra-flag",
            "--model",
            "--extra-flag",
            "fast",
        ])
        .unwrap();
    let crate::agent_launch::AgentArgs {
        inner:
            AgentCommand::New {
                command:
                    Some(AgentNewCommand::Antigravity {
                        common:
                            AgentNewOptions {
                                role,
                                spec,
                                cwd,
                                bypass_sandbox,
                                no_context,
                                show_context,
                                extra_flags,
                                ..
                            },
                        ..
                    }),
                ..
            },
    } = cli.command.registered::<crate::agent_launch::AgentArgs>()
    else {
        panic!("expected agent new antigravity command");
    };
    assert_eq!(role.as_deref(), Some("implementer"));
    assert_eq!(spec.as_deref(), Some("STORY-434"));
    assert_eq!(cwd.as_deref(), Some(std::path::Path::new("/tmp/project")));
    assert!(bypass_sandbox);
    assert!(!no_context);
    assert!(!show_context);
    assert_eq!(extra_flags, vec!["--model", "fast"]);
}

#[test]
fn agent_default_flags_merge_user_base_project_override_and_extra() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let project = tmp.path().join("project");
    std::fs::create_dir_all(home.join(".aida")).unwrap();
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    std::fs::write(
        home.join(".aida/agents.toml"),
        "[agents.codex]\ndefault_flags = [\"--user-codex\"]\n\
             [agents.antigravity]\ndefault_flags = [\"--user-agy\"]\n",
    )
    .unwrap();
    std::fs::write(
        project.join(".aida/agents.toml"),
        "[agents.codex]\ndefault_flags = [\"--project-codex\"]\n",
    )
    .unwrap();
    // BUG-2394: an unset `[agents] mcp` is `aida` for Codex, so these launches
    // carry the aida MCP overrides. Pin CODEX_HOME to an empty dir so the
    // host's own ~/.codex servers never reach the expected argv.
    let codex_home = tmp.path().join("codex-home");
    let _home_guard = crate::test_env::EnvVarsGuard::set(&[
        ("AIDA_HOME", home.to_str().unwrap()),
        ("CODEX_HOME", codex_home.to_str().unwrap()),
    ]);

    let mut codex = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "codex",
        binary: "codex",
        default_args: vec!["--built-in".to_string()],
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    apply_agent_default_flags(
        &mut codex,
        &project,
        AgentDefaultFlagOptions::new(true, vec!["--extra".to_string()], None),
        false,
    )
    .unwrap();
    assert_eq!(
        codex.default_args,
        vec![
            "--built-in",
            "--project-codex",
            "-c",
            "mcp_servers.aida.command=\"aida\"",
            "-c",
            "mcp_servers.aida.args=[\"mcp-serve\"]",
            "--extra"
        ]
    );

    let mut antigravity = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "antigravity",
        binary: "agy",
        default_args: Vec::new(),
        prompt_style: AgentPromptStyle::Flag("--prompt-interactive"),
        contained: false,
    };
    apply_agent_default_flags(
        &mut antigravity,
        &project,
        AgentDefaultFlagOptions::new(true, Vec::new(), None),
        false,
    )
    .unwrap();
    assert_eq!(antigravity.default_args, vec!["--user-agy"]);

    let mut claude = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "claude",
        binary: "claude",
        default_args: vec!["--permission-mode".to_string(), "acceptEdits".to_string()],
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    apply_agent_default_flags(
        &mut claude,
        &project,
        AgentDefaultFlagOptions::new(false, vec!["--one-shot".to_string()], None),
        true,
    )
    .unwrap();
    assert_eq!(
        claude.default_args,
        vec!["--permission-mode", "acceptEdits", "--one-shot"]
    );
}

#[test]
fn agent_model_config_and_flag_append_vendor_model_args() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let project = tmp.path().join("project");
    std::fs::create_dir_all(home.join(".aida")).unwrap();
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    std::fs::write(
        home.join(".aida/agents.toml"),
        "[agents.codex]\nmodel = \"global-codex\"\n",
    )
    .unwrap();
    std::fs::write(
        project.join(".aida/config.toml"),
        "[agents.codex]\nmodel = \"team-codex\"\n",
    )
    .unwrap();
    // BUG-2394: an unset `[agents] mcp` is `aida` for Codex, so these launches
    // carry the aida MCP overrides. Pin CODEX_HOME to an empty dir so the
    // host's own ~/.codex servers never reach the expected argv.
    let codex_home = tmp.path().join("codex-home");
    let _home_guard = crate::test_env::EnvVarsGuard::set(&[
        ("AIDA_HOME", home.to_str().unwrap()),
        ("CODEX_HOME", codex_home.to_str().unwrap()),
    ]);

    let mut codex = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "codex",
        binary: "codex",
        default_args: Vec::new(),
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    apply_agent_default_flags(
        &mut codex,
        &project,
        AgentDefaultFlagOptions::new(true, Vec::new(), None),
        false,
    )
    .unwrap();
    assert_eq!(
        codex.default_args,
        vec![
            "-c",
            "mcp_servers.aida.command=\"aida\"",
            "-c",
            "mcp_servers.aida.args=[\"mcp-serve\"]",
            "--model",
            "team-codex"
        ]
    );

    let mut explicit = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "codex",
        binary: "codex",
        default_args: Vec::new(),
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    apply_agent_default_flags(
        &mut explicit,
        &project,
        AgentDefaultFlagOptions::new(
            true,
            vec!["--tail".to_string()],
            Some("flag-codex".to_string()),
        ),
        false,
    )
    .unwrap();
    assert_eq!(
        explicit.default_args,
        vec![
            "-c",
            "mcp_servers.aida.command=\"aida\"",
            "-c",
            "mcp_servers.aida.args=[\"mcp-serve\"]",
            "--model",
            "flag-codex",
            "--tail"
        ]
    );
}

/// STORY-495: each tool maps to its own bypass flag(s).
// trace:STORY-495 | ai:claude
#[test]
fn tool_bypass_flags_per_agent() {
    assert_eq!(
        tool_bypass_flags("claude"),
        vec!["--permission-mode", "bypassPermissions"]
    );
    assert_eq!(
        tool_bypass_flags("codex"),
        vec!["--dangerously-bypass-approvals-and-sandbox"]
    );
    assert_eq!(
        tool_bypass_flags("antigravity"),
        vec!["--dangerously-skip-permissions"]
    );
    assert!(tool_bypass_flags("unknown").is_empty());
}

#[test]
fn tool_contained_flags_for_claude_keep_interactive_prompts() {
    let flags =
        tool_contained_flags(crate::seat_clone::launcher_main().as_deref(), "claude").unwrap();
    assert!(!claude_args_request_dontask(&flags), "{flags:?}");
    assert!(flags.contains(&"--setting-sources".to_string()));
    assert!(flags.contains(&"project".to_string()));
    let settings_pos = flags
        .iter()
        .position(|flag| flag == "--settings")
        .expect("contained flags include inline settings");
    let settings: serde_json::Value =
        serde_json::from_str(flags.get(settings_pos + 1).unwrap()).unwrap();
    assert_eq!(settings["sandbox"]["enabled"], true);
    assert_eq!(settings["sandbox"]["failIfUnavailable"], true);
    assert_eq!(settings["sandbox"]["allowUnsandboxedCommands"], false);
    assert!(settings["permissions"]["deny"]
        .as_array()
        .unwrap()
        .contains(&serde_json::Value::String(
            "Bash(git push --force *)".into()
        )));
}

// trace:BUG-1178 | ai:codex
#[test]
fn interactive_claude_dontask_guard_refuses_unpromptable_mode() {
    let args = vec!["--permission-mode".to_string(), "dontAsk".to_string()];
    let err = guard_interactive_claude_dontask("claude", &args).unwrap_err();
    assert!(format!("{err:?}").contains("interactive Claude"));
    assert!(guard_interactive_claude_dontask(
        "claude",
        &tool_contained_flags(crate::seat_clone::launcher_main().as_deref(), "claude").unwrap()
    )
    .is_ok());
}

// trace:BUG-1178 | ai:codex
#[test]
fn contained_config_interactive_claude_resolves_promptable_sandbox() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let project = tmp.path().join("project");
    std::fs::create_dir_all(home.join(".aida")).unwrap();
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    std::fs::write(
        project.join(".aida/agents.toml"),
        "[agents]\ncontained = true\n",
    )
    .unwrap();
    let _home_guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", &home);

    let resolved = resolve_interactive_launch_mode_for_root(None, false, Some(&project)).unwrap();
    assert_eq!(
        resolved,
        ResolvedClaudeLaunch {
            mode: None,
            contained: true
        }
    );
}

// trace:BUG-1178 | ai:codex
#[test]
fn sandbox_flag_interactive_claude_resolves_promptable_sandbox() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    std::fs::create_dir_all(project.join(".aida")).unwrap();

    let resolved = resolve_interactive_launch_mode_for_root(None, true, Some(&project)).unwrap();
    assert_eq!(
        resolved,
        ResolvedClaudeLaunch {
            mode: None,
            contained: true
        }
    );
}

// A contained launch, by `--sandbox` or by project config, refuses on git
// older than 2.40 or an unparseable version; enabling the contained posture
// refuses too and writes nothing. 2.40 still launches contained.
// trace:BUG-2131 | ai:claude
#[test]
fn bug_2131_contained_launch_refuses_on_old_git() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let configured = tmp.path().join("configured");
    let plain = tmp.path().join("plain");
    std::fs::create_dir_all(home.join(".aida")).unwrap();
    std::fs::create_dir_all(configured.join(".aida")).unwrap();
    std::fs::create_dir_all(plain.join(".aida")).unwrap();
    std::fs::write(
        configured.join(".aida/agents.toml"),
        "[agents]\ncontained = true\n",
    )
    .unwrap();
    let _home_guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", &home);
    for fake in ["git version 2.39.5", "not a version"] {
        aida_core::git_ops::with_host_git_version(fake, || {
            for (root, sandbox) in [(&plain, true), (&configured, false)] {
                let err = resolve_interactive_launch_mode_for_root(None, sandbox, Some(root))
                    .unwrap_err();
                let msg = format!("{err:#}");
                assert!(
                    msg.contains("refusing contained mode") && msg.contains("Upgrade git to 2.40"),
                    "{fake}: {msg}"
                );
            }
            // An uncontained launch is unaffected.
            assert!(
                !resolve_interactive_launch_mode_for_root(None, false, Some(&plain))
                    .unwrap()
                    .contained
            );
            let posture = crate::config_cmd::apply_permission_posture(
                &plain,
                crate::cli::ConfigPermissionTier::Contained,
                crate::config_cmd::PermissionPostureScope::Local,
            );
            assert!(
                format!("{:#}", posture.unwrap_err()).contains("refusing contained mode"),
                "{fake}"
            );
            assert!(
                !plain.join(".aida/agents.toml").exists(),
                "{fake}: nothing written"
            );
        });
    }
    aida_core::git_ops::with_host_git_version("git version 2.40.0", || {
        assert!(
            resolve_interactive_launch_mode_for_root(None, true, Some(&plain))
                .unwrap()
                .contained
        );
    });
}

// trace:STORY-1124 | ai:codex
#[test]
fn tool_contained_flags_for_codex_are_sandboxed_and_prompt_free() {
    let flags = tool_contained_flags(None, "codex").unwrap();
    assert_eq!(
        &flags[..4],
        &[
            "--sandbox",
            "workspace-write",
            "--ask-for-approval",
            "never"
        ]
    );
    // TASK-2712: anything after the posture is the shared write set.
    // trace:TASK-2712 | ai:claude
    assert!(
        flags[4..]
            .chunks(2)
            .all(|pair| pair[0] == "--add-dir" && pair.len() == 2),
        "{flags:?}"
    );
    assert!(!flags
        .iter()
        .any(|flag| flag == "--dangerously-bypass-approvals-and-sandbox"));
    assert!(!flags.iter().any(|flag| flag == "--dangerously-bypass"));
}

/// STORY-495: the `[agents] bypass` knob is off when no agents.toml
// declares it; project overrides the user base. trace:STORY-495 | ai:claude
#[test]
fn agents_bypass_knob_user_base_and_project_override() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let project = tmp.path().join("project");
    std::fs::create_dir_all(home.join(".aida")).unwrap();
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    let _home_guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", &home);

    // Neither file present → off (faithful default).
    assert!(!load_agents_bypass(&project).unwrap());

    // User base on, no project file → on.
    std::fs::write(home.join(".aida/agents.toml"), "[agents]\nbypass = true\n").unwrap();
    assert!(load_agents_bypass(&project).unwrap());

    // Project explicitly off → overrides user base on.
    std::fs::write(
        project.join(".aida/agents.toml"),
        "[agents]\nbypass = false\n",
    )
    .unwrap();
    assert!(!load_agents_bypass(&project).unwrap());

    // `[agents] bypass` coexists with `[agents.<tool>] default_flags` in
    // the same file without breaking the default_flags loader.
    std::fs::write(
        project.join(".aida/agents.toml"),
        "[agents]\nbypass = true\n\n[agents.codex]\ndefault_flags = [\"--foo\"]\n",
    )
    .unwrap();
    assert!(load_agents_bypass(&project).unwrap());
    let mut flags = Vec::new();
    merge_agent_flags_from_file(&mut flags, &project.join(".aida/agents.toml"), "codex").unwrap();
    assert_eq!(flags, vec!["--foo"]);
}

#[test]
fn agents_contained_knob_user_base_and_project_override() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let project = tmp.path().join("project");
    std::fs::create_dir_all(home.join(".aida")).unwrap();
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    let _home_guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", &home);

    assert!(!load_agents_contained(&project).unwrap());
    std::fs::write(
        home.join(".aida/agents.toml"),
        "[agents]\ncontained = true\n",
    )
    .unwrap();
    assert!(load_agents_contained(&project).unwrap());
    std::fs::write(
        project.join(".aida/agents.toml"),
        "[agents]\ncontained = false\n",
    )
    .unwrap();
    assert!(!load_agents_contained(&project).unwrap());
}

/// TASK-798: `[contained] enable` in the project config.toml is an alias of
/// `[agents] contained`, and wins last so a config migrated to the unified
/// `[contained]` block takes effect over the legacy `[agents] contained`.
// trace:TASK-798 | ai:claude
#[test]
fn contained_enable_alias_in_config_toml() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let project = tmp.path().join("project");
    std::fs::create_dir_all(home.join(".aida")).unwrap();
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    let _home_guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", &home);

    // Alias alone enables the posture (no [agents] contained anywhere).
    assert!(!load_agents_contained(&project).unwrap());
    std::fs::write(
        project.join(".aida/config.toml"),
        "[contained]\nenable = true\n",
    )
    .unwrap();
    assert!(load_agents_contained(&project).unwrap());

    // Last-wins: the unified [contained] enable overrides a legacy
    // [agents] contained = false (migration takes effect).
    std::fs::write(
        project.join(".aida/agents.toml"),
        "[agents]\ncontained = false\n",
    )
    .unwrap();
    assert!(load_agents_contained(&project).unwrap());

    // And [contained] enable = false turns it back off.
    std::fs::write(
        project.join(".aida/config.toml"),
        "[contained]\nenable = false\n",
    )
    .unwrap();
    assert!(!load_agents_contained(&project).unwrap());
}

/// TASK-698: the first-machine-setup writer emits a valid agents.toml whose
/// `[agents] bypass` value round-trips back through the resolver, for both
/// the native (false) and bypass (true) postures, and creates ~/.aida/ if
// it is missing. trace:TASK-698 | ai:claude
#[test]
fn agent_posture_writer_round_trips_both_postures() {
    let tmp = TempDir::new().unwrap();

    // Bypass posture — parent dir does not exist yet; writer creates it.
    let bypass_path = tmp.path().join("home-bypass/.aida/agents.toml");
    assert!(!bypass_path.parent().unwrap().exists());
    write_global_agents_posture(&bypass_path, true).unwrap();
    assert!(bypass_path.exists());
    toml::from_str::<toml::Value>(&std::fs::read_to_string(&bypass_path).unwrap())
        .expect("written agents.toml must be valid TOML");
    assert_eq!(
        read_agents_bypass_from_file(&bypass_path).unwrap(),
        Some(true)
    );

    // Native posture — explicit `bypass = false` recorded (idempotent: a
    // future init sees the file and never re-prompts).
    let native_path = tmp.path().join("home-native/.aida/agents.toml");
    write_global_agents_posture(&native_path, false).unwrap();
    assert_eq!(
        read_agents_bypass_from_file(&native_path).unwrap(),
        Some(false)
    );

    // Contained posture writes both the machine-global AIDA knob and the
    // matching Codex sandbox table. trace:TASK-1233 | ai:codex
    let home = tmp.path().join("home-contained");
    let _home_guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", &home);
    let contained_path = home.join(".aida/agents.toml");
    write_global_agents_permission_posture(&contained_path, AgentPermissionPosture::Contained)
        .unwrap();
    assert_eq!(
        read_agents_bool_from_file(&contained_path, "contained").unwrap(),
        Some(true)
    );
    assert_eq!(
        read_agents_bypass_from_file(&contained_path).unwrap(),
        Some(false)
    );
    let codex = std::fs::read_to_string(home.join(".codex/config.toml")).unwrap();
    let parsed: toml::Value = toml::from_str(&codex).unwrap();
    assert_eq!(parsed["sandbox_mode"].as_str(), Some("workspace-write"));
    assert_eq!(parsed["approval_policy"].as_str(), Some("never"));
    assert!(parsed["sandbox_workspace_write"].as_table().is_some());
}

/// TASK-698: the posture prompt is idempotent and TTY-gated — when
/// ~/.aida/agents.toml already exists it is left byte-for-byte untouched,
/// and a non-interactive (no-TTY) init writes nothing. The test harness has
/// no TTY, so `maybe_prompt_agent_posture` must never create or mutate the
// file here. trace:TASK-698 | ai:claude
#[test]
fn agent_posture_prompt_is_idempotent_and_tty_gated() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(home.join(".aida")).unwrap();
    let _home_guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", &home);

    // Pre-existing config must be preserved verbatim (idempotent guard).
    let path = home.join(".aida/agents.toml");
    let original = "[agents]\nbypass = true\n# user-authored\n";
    std::fs::write(&path, original).unwrap();
    maybe_prompt_agent_posture().unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

    // Absent config under no TTY → writes nothing (native default stays).
    std::fs::remove_file(&path).unwrap();
    maybe_prompt_agent_posture().unwrap();
    assert!(!path.exists());
}

/// STORY-495: with the knob on and no explicit posture / per-tool flags,
// the tool's bypass flag is injected. trace:STORY-495 | ai:claude
#[test]
fn apply_agent_default_flags_knob_injects_when_native() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let project = tmp.path().join("project");
    std::fs::create_dir_all(home.join(".aida")).unwrap();
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    std::fs::write(
        project.join(".aida/agents.toml"),
        "[agents]\nbypass = true\n",
    )
    .unwrap();
    let _home_guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", &home);

    let mut claude = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "claude",
        binary: "claude",
        default_args: Vec::new(),
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    apply_agent_default_flags(
        &mut claude,
        &project,
        AgentDefaultFlagOptions::new(true, Vec::new(), None),
        /* explicit_permission */ false,
    )
    .unwrap();
    // TASK-1558 appends the AIDA surface for claude; the knob's own contract (the bypass flag)
    // is what this test is about, so assert both rather than loosening the check.
    assert_eq!(
        claude.default_args,
        vec![
            "--permission-mode",
            "bypassPermissions",
            "--strict-mcp-config"
        ]
    );
}

#[test]
fn apply_agent_default_flags_contained_injects_when_native() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let project = tmp.path().join("project");
    std::fs::create_dir_all(home.join(".aida")).unwrap();
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    std::fs::write(
        project.join(".aida/agents.toml"),
        "[agents]\ncontained = true\n",
    )
    .unwrap();
    let _home_guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", &home);

    let mut claude = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "claude",
        binary: "claude",
        default_args: Vec::new(),
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    apply_agent_default_flags(
        &mut claude,
        &project,
        AgentDefaultFlagOptions::new(true, Vec::new(), None),
        false,
    )
    .unwrap();
    assert!(!claude_args_request_dontask(&claude.default_args));
    assert!(claude.default_args.contains(&"--settings".to_string()));

    // BUG-2144: this used to pin `[agents] contained` on codex as its own
    // `--sandbox workspace-write` posture. The advisor ruling on #2665 reverses
    // that intent: codex's sandbox is not AIDA containment, so a contained
    // codex (or agy) `agent new` launch is refused. trace:BUG-2144 | ai:claude
    for (agent_type, binary) in [("codex", "codex"), ("antigravity", "agy")] {
        let mut cfg = AgentLaunchConfig {
            delegate_seats: Vec::new(),
            agent_type,
            binary,
            default_args: Vec::new(),
            prompt_style: AgentPromptStyle::Positional,
            contained: false,
        };
        let err = apply_agent_default_flags(
            &mut cfg,
            &project,
            AgentDefaultFlagOptions::new(true, Vec::new(), None),
            false,
        )
        .expect_err("a contained codex/agy agent launch must be refused");
        assert!(
            // AGY has its own closed conformance gate. trace:TASK-3048 | ai:codex
            format!("{err:#}").contains(if matches!(agent_type, "antigravity" | "agy") {
                "agy shared AIDA boundary is pending fresh all-tool conformance"
            } else {
                "refusing to launch it"
            }),
            "{agent_type}: {err:#}"
        );
        assert!(
            cfg.default_args.is_empty(),
            "{agent_type}: no posture applied"
        );
        assert!(!cfg.contained);
    }
}

// trace:STORY-1124 | ai:codex
#[test]
fn codex_bypass_flag_only_comes_from_bypass_posture() {
    let contained = tool_contained_flags(None, "codex").unwrap();
    assert!(!contained
        .iter()
        .any(|flag| flag == "--dangerously-bypass-approvals-and-sandbox"));
    assert!(!contained.iter().any(|flag| flag == "--dangerously-bypass"));

    let native = tool_bypass_flags("claude");
    assert!(!native
        .iter()
        .any(|flag| flag == "--dangerously-bypass-approvals-and-sandbox"));
    assert!(!native.iter().any(|flag| flag == "--dangerously-bypass"));

    let bypass = tool_bypass_flags("codex");
    assert_eq!(bypass, vec!["--dangerously-bypass-approvals-and-sandbox"]);
}

#[test]
fn apply_agent_default_flags_rejects_bypass_and_contained() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let project = tmp.path().join("project");
    std::fs::create_dir_all(home.join(".aida")).unwrap();
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    std::fs::write(
        project.join(".aida/agents.toml"),
        "[agents]\nbypass = true\ncontained = true\n",
    )
    .unwrap();
    let _home_guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", &home);

    let mut claude = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "claude",
        binary: "claude",
        default_args: Vec::new(),
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    let err = apply_agent_default_flags(
        &mut claude,
        &project,
        AgentDefaultFlagOptions::new(true, Vec::new(), None),
        false,
    )
    .unwrap_err();
    assert!(format!("{err:?}").contains("mutually exclusive"));
}

/// STORY-495: an explicit posture (e.g. `--permission-mode`) skips the
// knob even when it is on. trace:STORY-495 | ai:claude
#[test]
fn apply_agent_default_flags_explicit_skips_knob() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let project = tmp.path().join("project");
    std::fs::create_dir_all(home.join(".aida")).unwrap();
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    std::fs::write(
        project.join(".aida/agents.toml"),
        "[agents]\nbypass = true\n",
    )
    .unwrap();
    let _home_guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", &home);

    let mut claude = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "claude",
        binary: "claude",
        default_args: vec!["--permission-mode".to_string(), "plan".to_string()],
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    apply_agent_default_flags(
        &mut claude,
        &project,
        AgentDefaultFlagOptions::new(true, Vec::new(), None),
        /* explicit_permission */ true,
    )
    .unwrap();
    // No extra bypass flag appended — the explicit posture stands. The trailing
    // `--strict-mcp-config` is the TASK-1558 AIDA surface, which is orthogonal to posture.
    assert_eq!(
        claude.default_args,
        vec!["--permission-mode", "plan", "--strict-mcp-config"]
    );
}

/// STORY-495: per-tool `default_flags` (TASK-557) override the uniform
/// knob — the bypass flag is NOT additionally injected.
// trace:STORY-495 | ai:claude
#[test]
fn apply_agent_default_flags_per_tool_flags_override_knob() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let project = tmp.path().join("project");
    std::fs::create_dir_all(home.join(".aida")).unwrap();
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    std::fs::write(
        project.join(".aida/agents.toml"),
        "[agents]\nbypass = true\n\n[agents.codex]\ndefault_flags = [\"--my-flag\"]\n",
    )
    .unwrap();
    // BUG-2394: an unset `[agents] mcp` is `aida` for Codex, so these launches
    // carry the aida MCP overrides. Pin CODEX_HOME to an empty dir so the
    // host's own ~/.codex servers never reach the expected argv.
    let codex_home = tmp.path().join("codex-home");
    let _home_guard = crate::test_env::EnvVarsGuard::set(&[
        ("AIDA_HOME", home.to_str().unwrap()),
        ("CODEX_HOME", codex_home.to_str().unwrap()),
    ]);

    let mut codex = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "codex",
        binary: "codex",
        default_args: Vec::new(),
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    apply_agent_default_flags(
        &mut codex,
        &project,
        AgentDefaultFlagOptions::new(true, Vec::new(), None),
        /* explicit_permission */ false,
    )
    .unwrap();
    // Only the per-tool flag (plus the aida MCP overrides) — no
    // `--dangerously-bypass-...` injected.
    assert_eq!(
        codex.default_args,
        vec![
            "--my-flag",
            "-c",
            "mcp_servers.aida.command=\"aida\"",
            "-c",
            "mcp_servers.aida.args=[\"mcp-serve\"]",
        ]
    );
}

/// STORY-495: `--no-default-flags` skips agents.toml entirely, so the
/// knob is never read → faithful native (empty argv).
// trace:STORY-495 | ai:claude
#[test]
fn apply_agent_default_flags_no_default_flags_is_native() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let project = tmp.path().join("project");
    std::fs::create_dir_all(home.join(".aida")).unwrap();
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    std::fs::write(
        project.join(".aida/agents.toml"),
        "[agents]\nbypass = true\n",
    )
    .unwrap();
    let _home_guard = crate::test_env::EnvVarGuard::set("AIDA_HOME", &home);

    let mut claude = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "claude",
        binary: "claude",
        default_args: Vec::new(),
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    apply_agent_default_flags(
        &mut claude,
        &project,
        AgentDefaultFlagOptions::new(/* use_config_defaults */ false, Vec::new(), None),
        /* explicit_permission */ false,
    )
    .unwrap();
    assert!(claude.default_args.is_empty());
}

// trace:TASK-1748 | ai:antigravity
#[test]
fn agent_initial_prompt_args_map_by_agent_and_respect_opt_out() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    // STORY-1471: keep a user's `~/.aida/roles/` launch-prompt override out.
    let home = TempDir::new().unwrap();
    let home_str = home.path().to_str().unwrap();
    let _home_guard =
        crate::test_env::EnvVarsGuard::set(&[("HOME", home_str), ("AIDA_TEST_HOME", home_str)]);
    let plan = AgentLaunchPlan {
        project_root: tmp.path().to_path_buf(),
        launch_cwd: tmp.path().to_path_buf(),
        role: Some("implementer".into()),
        role_instance: RoleInstanceKind::Driver,
        seat: None,
        current_spec: Some("TASK-556".into()),
        name: "agent-test".to_string(),
        lease_id: None,
        native_session_id: None,
        resumed_from: None,
    };
    let claude = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "claude",
        binary: "claude",
        default_args: Vec::new(),
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    let codex = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "codex",
        binary: "codex",
        default_args: Vec::new(),
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    let antigravity = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "antigravity",
        binary: "agy",
        default_args: Vec::new(),
        prompt_style: AgentPromptStyle::Flag("--prompt-interactive"),
        contained: false,
    };

    let claude_args = agent_initial_prompt_args(
        &claude,
        &plan,
        &AgentPromptOptions::new(Some("work TASK-556".into()), false),
    );
    assert_eq!(claude_args, vec!["work TASK-556"]);

    let codex_args =
        agent_initial_prompt_args(&codex, &plan, &AgentPromptOptions::new(None, false));
    assert_eq!(codex_args.len(), 1);
    assert!(codex_args[0].contains("cat \"$AIDA_AGENT_CONTEXT_FILE\""));
    assert!(codex_args[0].contains("aida show TASK-556"));
    assert!(codex_args[0].contains("aida brief list --for-agent codex"));
    assert!(codex_args[0].contains("trace:TASK-556"));

    let antigravity_args = agent_initial_prompt_args(
        &antigravity,
        &plan,
        &AgentPromptOptions::new(Some("work TASK-556".into()), false),
    );
    assert_eq!(
        antigravity_args,
        vec!["--prompt-interactive", "work TASK-556"]
    );

    let opted_out = agent_initial_prompt_args(
        &codex,
        &plan,
        &AgentPromptOptions::new(Some("ignored".into()), true),
    );
    assert!(opted_out.is_empty());

    let no_spec_plan = AgentLaunchPlan {
        current_spec: None,
        ..plan
    };
    // STORY-1471: a launch without --spec still gets a role orientation.
    let no_spec =
        agent_initial_prompt_args(&codex, &no_spec_plan, &AgentPromptOptions::new(None, false));
    assert_eq!(no_spec.len(), 1);
    assert!(no_spec[0].contains("implementer seat"), "{}", no_spec[0]);
    assert!(
        no_spec[0].contains("aida worktree add <ID>"),
        "{}",
        no_spec[0]
    );
    assert!(!no_spec[0].contains("worktree enter"), "{}", no_spec[0]);
    assert!(!no_spec[0].contains("aida show"), "{}", no_spec[0]);
    let no_spec_opted_out =
        agent_initial_prompt_args(&codex, &no_spec_plan, &AgentPromptOptions::new(None, true));
    assert!(no_spec_opted_out.is_empty());
}

// STORY-1471: every launchable seat gets its own contract, with and without a
// spec. Rendered from the embedded defaults (no role file) so a machine's
// `~/.aida/roles/` cannot shadow the assertions.
// trace:STORY-1471 | ai:claude
#[test]
fn role_launch_prompts_cover_every_role_with_and_without_spec() {
    use crate::agent_launch_prompt::render_role_launch_prompt;
    let ship = "then use `aida pr ship`.";
    let cases: &[(&str, &str, &str)] = &[
        (
            "implementer",
            "Implement STORY-9 per its acceptance",
            "implementer seat",
        ),
        ("advisor", "advisor seat", "aida advisor"),
        (
            "reviewer",
            "aida review record STORY-9",
            "aida queue next --for reviewer",
        ),
        ("product", "Groom STORY-9", "aida queue next --for product"),
        (
            "integrator",
            "Land the open PR for STORY-9",
            "aida integrate",
        ),
    ];
    for (role, spec_marker, no_spec_marker) in cases {
        for agent in ["claude", "codex", "antigravity"] {
            let with_spec =
                render_role_launch_prompt(agent, Some(role), Some("STORY-9"), None, ship);
            assert!(
                with_spec.contains(spec_marker),
                "{role}/{agent}: {with_spec}"
            );
            assert!(with_spec.contains("cat \"$AIDA_AGENT_CONTEXT_FILE\""));
            assert!(with_spec.contains("aida show STORY-9"), "{with_spec}");
            assert!(with_spec.contains(&format!("aida brief list --for-agent {agent}")));

            let without = render_role_launch_prompt(agent, Some(role), None, None, ship);
            assert!(
                without.contains(no_spec_marker),
                "{role}/{agent}: {without}"
            );
            assert!(without.contains("No spec was assigned"), "{without}");
            assert!(!without.contains("aida show"), "{without}");
            assert!(!without.contains("STORY-9"), "{without}");
            assert_ne!(with_spec, without);
        }
    }

    // Only the implementer contract carries the ship cadence.
    for role in ["advisor", "reviewer", "product", "integrator"] {
        let p = render_role_launch_prompt("claude", Some(role), Some("STORY-9"), None, ship);
        assert!(!p.contains("aida pr ship"), "{role}: {p}");
        assert!(!p.starts_with("Implement"), "{role}: {p}");
    }
    let implementer =
        render_role_launch_prompt("claude", Some("implementer"), Some("STORY-9"), None, ship);
    assert!(implementer.contains(ship), "{implementer}");

    // `dialog` is the deprecated alias for advisor.
    assert_eq!(
        render_role_launch_prompt("claude", Some("dialog"), None, None, ship),
        render_role_launch_prompt("claude", Some("advisor"), None, None, ship)
    );
    // A spec with no role keeps the historical implementer contract.
    assert_eq!(
        render_role_launch_prompt("claude", None, Some("STORY-9"), None, ship),
        implementer
    );
    let no_role = render_role_launch_prompt("codex", None, None, None, ship);
    assert!(no_role.contains("No role was provided"), "{no_role}");
    let persona =
        render_role_launch_prompt("claude", Some("security"), Some("STORY-9"), None, ship);
    assert!(persona.contains("`security` role"), "{persona}");
    assert!(
        persona.contains("do not take implementation ownership"),
        "{persona}"
    );
}

// trace:STORY-1471 | ai:claude
#[test]
fn role_file_launch_prompts_override_the_embedded_defaults() {
    use crate::agent_launch_prompt::render_role_launch_prompt;
    let mut state = RoleState {
        name: "reviewer".into(),
        purpose: None,
        created_at: chrono::Utc::now(),
        last_active_at: chrono::Utc::now(),
        working_directory: None,
        notes: None,
        global: true,
        activity: Vec::new(),
        scope_tags: Vec::new(),
        scope_status: None,
        system_prompt: None,
        launch_prompt: Some("Idle {role} on {agent}: wait for a PR.".into()),
        launch_prompt_spec: Some("As {role}, audit {spec} only.".into()),
    };
    let with_spec =
        render_role_launch_prompt("codex", Some("reviewer"), Some("BUG-1"), Some(&state), "x");
    assert!(
        with_spec.ends_with("As reviewer, audit BUG-1 only."),
        "{with_spec}"
    );
    assert!(with_spec.contains("aida show BUG-1"), "{with_spec}");
    let without = render_role_launch_prompt("codex", Some("reviewer"), None, Some(&state), "x");
    assert!(
        without.ends_with("Idle reviewer on codex: wait for a PR."),
        "{without}"
    );

    // A blank override falls back to the embedded default.
    state.launch_prompt = Some("   ".into());
    state.launch_prompt_spec = None;
    assert_eq!(
        render_role_launch_prompt("codex", Some("reviewer"), None, Some(&state), "x"),
        render_role_launch_prompt("codex", Some("reviewer"), None, None, "x")
    );
    assert_eq!(
        render_role_launch_prompt("codex", Some("reviewer"), Some("BUG-1"), Some(&state), "x"),
        render_role_launch_prompt("codex", Some("reviewer"), Some("BUG-1"), None, "x")
    );

    // The fields round-trip through the role-file TOML.
    let toml_text = toml::to_string_pretty(&state).unwrap();
    assert!(toml_text.contains("launch_prompt = "), "{toml_text}");
    let back: RoleState = toml::from_str(&toml_text).unwrap();
    assert_eq!(back.launch_prompt.as_deref(), Some("   "));
}

// STORY-1471: --show-prompt prints exactly the generated text that the
// launch injects, for a no-spec launch too.
// trace:STORY-1471 | ai:claude
// trace:TASK-1748 | ai:antigravity
#[test]
fn show_prompt_prints_the_exact_injected_role_prompt() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    // Point the global role dir at an empty tempdir so a user's
    // `~/.aida/roles/product.toml` override cannot shadow the embedded prompt.
    let home = TempDir::new().unwrap();
    let home_str = home.path().to_str().unwrap();
    let _home_guard =
        crate::test_env::EnvVarsGuard::set(&[("HOME", home_str), ("AIDA_TEST_HOME", home_str)]);
    let config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "antigravity",
        binary: "agy",
        default_args: Vec::new(),
        prompt_style: AgentPromptStyle::Flag("--prompt-interactive"),
        contained: false,
    };
    for spec in [Some("TASK-7".to_string()), None] {
        let plan = AgentLaunchPlan {
            project_root: tmp.path().to_path_buf(),
            launch_cwd: tmp.path().to_path_buf(),
            role: Some("product".into()),
            role_instance: RoleInstanceKind::Driver,
            seat: None,
            current_spec: spec,
            name: "agy-test".to_string(),
            lease_id: None,
            native_session_id: None,
            resumed_from: None,
        };
        let options = AgentPromptOptions::new(None, false);
        let args = agent_initial_prompt_args(&config, &plan, &options);
        assert_eq!(args.len(), 2);
        assert_eq!(args[0], "--prompt-interactive");
        let rendered = render_agent_show_prompt(&options, &args);
        assert!(
            rendered.contains(&format!("\n\n{}\n", args[1])),
            "{rendered}"
        );
        assert!(args[1].contains("product seat"), "{}", args[1]);
    }
}

// trace:STORY-790 | ai:codex
#[test]
fn agent_resume_adapter_args_are_vendor_specific() {
    assert_eq!(
        agent_seed_session_args("claude", Some("sid-1")),
        vec!["--session-id", "sid-1"]
    );
    assert!(agent_seed_session_args("codex", Some("sid-1")).is_empty());
    assert_eq!(
        agent_resume_args("claude", "sid-1", "read context").unwrap(),
        vec!["--resume", "sid-1", "read context"]
    );
    assert_eq!(
        agent_resume_args("codex", "sid-1", "read context").unwrap(),
        vec!["resume", "sid-1", "--no-daemon", "read context"]
    );
    assert_eq!(
        agent_resume_args("antigravity", "sid-1", "read context").unwrap(),
        vec![
            "--conversation",
            "sid-1",
            "--prompt-interactive",
            "read context"
        ]
    );
}

// trace:STORY-790 | ai:codex
#[test]
fn task_4334_parses_agent_ls_ended_and_mail_flags() {
    let cli = crate::TEST_CLI
        .try_parse_from(["aida", "agent", "ls", "--ended"])
        .unwrap();
    let crate::agent_launch::AgentArgs {
        inner:
            AgentCommand::List {
                all: false,
                stale: false,
                ended: true,
                mail: false,
                json: false,
            },
    } = cli.command.registered::<crate::agent_launch::AgentArgs>()
    else {
        panic!("expected agent ls command");
    };
    for name in ["list", "ls"] {
        let args = ["aida", "agent", name, "--mail", "--format", "json"];
        assert!(crate::TEST_CLI.try_parse_from(args).is_ok());
        for flag in ["--all", "--stale", "--ended"] {
            let args = ["aida", "agent", name, "--mail", flag];
            assert!(crate::TEST_CLI.try_parse_from(args).is_err());
        }
    }
}

#[test]
fn parses_agent_new_context_flags() {
    let cli = crate::TEST_CLI
        .try_parse_from([
            "aida",
            "agent",
            "new",
            "codex",
            "--role",
            "advisor",
            "--no-context",
            "--show-context",
        ])
        .unwrap();
    let crate::agent_launch::AgentArgs {
        inner:
            AgentCommand::New {
                command:
                    Some(AgentNewCommand::Codex {
                        common:
                            AgentNewOptions {
                                no_context,
                                show_context,
                                ..
                            },
                        ..
                    }),
                ..
            },
    } = cli.command.registered::<crate::agent_launch::AgentArgs>()
    else {
        panic!("expected agent new codex command");
    };
    assert!(no_context);
    assert!(show_context);
}

// trace:STORY-991 | ai:codex
#[test]
fn parses_agent_new_resume_and_duplicate_flags() {
    let cli = crate::TEST_CLI
        .try_parse_from([
            "aida",
            "agent",
            "new",
            "codex",
            "--role",
            "advisor",
            "--resume",
            "latest",
            "--no-resume",
            "--allow-duplicate",
            "--no-duplicate-check",
        ])
        .unwrap();
    let crate::agent_launch::AgentArgs {
        inner:
            AgentCommand::New {
                command:
                    Some(AgentNewCommand::Codex {
                        common:
                            AgentNewOptions {
                                no_resume,
                                resume,
                                allow_duplicate,
                                no_duplicate_check,
                                ..
                            },
                        ..
                    }),
                ..
            },
    } = cli.command.registered::<crate::agent_launch::AgentArgs>()
    else {
        panic!("expected agent new codex command");
    };
    assert!(no_resume);
    assert_eq!(resume.as_deref(), Some("latest"));
    assert!(allow_duplicate);
    assert!(no_duplicate_check);
}

fn launcher_view(
    id: &str,
    agent_type: &str,
    role: Option<&str>,
    spec: Option<&str>,
    status: agent_registry::AgentStatus,
    ended: bool,
) -> agent_registry::AgentRegistryView {
    let now = chrono::Utc::now();
    agent_registry::AgentRegistryView {
        id: id.to_string(),
        agent_type: agent_type.to_string(),
        pid: 42,
        pid_start: None,
        name: Some(id.to_string()),
        description: Some(format!("title {id}")),
        tty: Some("/dev/pts/7".to_string()),
        terminal: None,
        started_at: now,
        last_active_at: now,
        role: role.map(str::to_string),
        seat: None,
        current_spec: spec.map(str::to_string),
        worktree_path: std::path::PathBuf::from(format!("/tmp/{id}")),
        source: "registry".to_string(),
        binary_version: None,
        build_sha: None,
        status,
        availability: agent_registry::Availability::Available,
        paused_since: None,
        paused_reason: None,
        expected_back: None,
        native_session_id: ended.then(|| format!("session-{id}")),
        ended_at: ended.then_some(now),
        resumed_from: None,
        liveness: agent_registry::LivenessBasis::Process,
        mail_wake: None,
    }
}

// trace:STORY-991 | ai:codex
#[test]
fn agent_launch_duplicate_classifier_separates_live_and_ended_role_matches() {
    let live_same = launcher_view(
        "live-same",
        "codex",
        Some("implementer"),
        Some("STORY-991"),
        agent_registry::AgentStatus::Busy,
        false,
    );
    let live_other_role = launcher_view(
        "live-other",
        "codex",
        Some("advisor"),
        Some("STORY-991"),
        agent_registry::AgentStatus::Busy,
        false,
    );
    let ended_same = launcher_view(
        "ended-same",
        "codex",
        Some("implementer"),
        Some("STORY-991"),
        agent_registry::AgentStatus::Stale,
        true,
    );
    let views = vec![live_other_role, ended_same.clone(), live_same.clone()];

    let duplicate = matching_live_duplicate(&views, "codex", Some("implementer"), None)
        .expect("live same-role agent should be a duplicate");
    assert_eq!(duplicate.id, live_same.id);
    assert!(
        matching_live_duplicate(&views, "codex", Some("reviewer"), None).is_none(),
        "live other-role agents must not trip the duplicate alert"
    );

    let ended = matching_ended_resume_views_from(views, "codex", Some("implementer"), None, 5);
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0].id, ended_same.id);
}

// trace:STORY-991 | ai:codex
#[test]
fn agent_launch_spec_sorts_same_spec_before_same_role_rest() {
    let other_spec = launcher_view(
        "other-spec",
        "claude",
        Some("implementer"),
        Some("TASK-1"),
        agent_registry::AgentStatus::Busy,
        false,
    );
    let same_spec = launcher_view(
        "same-spec",
        "claude",
        Some("implementer"),
        Some("STORY-991"),
        agent_registry::AgentStatus::Busy,
        false,
    );
    let duplicate = matching_live_duplicate(
        &[other_spec, same_spec.clone()],
        "claude",
        Some("implementer"),
        Some("STORY-991"),
    )
    .expect("same-role duplicate expected");
    assert_eq!(duplicate.id, same_spec.id);
}

// trace:TASK-1236 | ai:codex
#[test]
fn role_picker_launch_annotations_surface_live_single_instance_seats() {
    let tmp = TempDir::new().unwrap();
    let binary = agent_registry::AgentBinaryIdentity::new("1.0.0".into(), "abc123".into());
    agent_registry::register_spawned_agent(
        tmp.path(),
        "codex",
        std::process::id(),
        Some("advisor".to_string()),
        None,
        tmp.path().to_path_buf(),
        Some(&binary),
        Some("codex-advisor-1".to_string()),
        None,
        None,
        Some("repo advisor".to_string()),
    )
    .unwrap();
    let annotations = role_picker_launch_annotations(tmp.path(), chrono::Utc::now());
    let advisor = annotations.get("advisor").expect("advisor annotation");
    assert!(advisor.single_instance);
    assert!(advisor.live_driver_recency.is_some());

    let tmp = TempDir::new().unwrap();
    agent_registry::register_spawned_agent(
        tmp.path(),
        "codex",
        std::process::id(),
        Some("implementer".to_string()),
        Some("TASK-1236".to_string()),
        tmp.path().join("task-1236"),
        Some(&binary),
        Some("codex-implementer-1".to_string()),
        None,
        None,
        None,
    )
    .unwrap();
    let annotations = role_picker_launch_annotations(tmp.path(), chrono::Utc::now());
    let implementer = annotations
        .get("implementer")
        .expect("implementer annotation");
    assert!(!implementer.single_instance);
    assert!(implementer.live_driver_recency.is_some());
}

// trace:STORY-991 | ai:codex
#[test]
fn agent_launch_prompt_gate_is_disabled_for_headless_or_non_tty() {
    assert!(agent_launch_should_prompt(false, true, true));
    assert!(!agent_launch_should_prompt(true, true, true));
    assert!(!agent_launch_should_prompt(false, false, true));
    assert!(!agent_launch_should_prompt(false, true, false));
}

// trace:BUG-1019 | ai:codex
#[test]
fn live_duplicate_anyway_prompt_is_absent_when_singleton_policy_would_refuse() {
    let tmp = TempDir::new().unwrap();
    let binary = agent_registry::AgentBinaryIdentity::new("1.0.0".into(), "abc123".into());
    agent_registry::register_spawned_agent(
        tmp.path(),
        "codex",
        std::process::id(),
        Some("advisor".to_string()),
        None,
        tmp.path().to_path_buf(),
        Some(&binary),
        Some("codex-advisor-1".to_string()),
        None,
        None,
        Some("repo advisor".to_string()),
    )
    .unwrap();

    assert!(
        !live_duplicate_allows_anyway_prompt(tmp.path(), Some("advisor"), None, tmp.path()),
        "repo-scoped singleton roles must hard-refuse instead of offering an impossible yes path"
    );
}

// trace:BUG-1019 | ai:codex
#[test]
fn live_duplicate_anyway_prompt_is_absent_for_same_spec_singleton_conflicts() {
    let tmp = TempDir::new().unwrap();
    let binary = agent_registry::AgentBinaryIdentity::new("1.0.0".into(), "abc123".into());
    agent_registry::register_spawned_agent(
        tmp.path(),
        "codex",
        std::process::id(),
        Some("implementer".to_string()),
        Some("BUG-1019".to_string()),
        tmp.path().join("bug-1019-a"),
        Some(&binary),
        Some("codex-implementer-1".to_string()),
        None,
        None,
        None,
    )
    .unwrap();

    assert!(
        !live_duplicate_allows_anyway_prompt(
            tmp.path(),
            Some("implementer"),
            Some("BUG-1019"),
            tmp.path()
        ),
        "spec-scoped singleton conflicts must not offer a prompt whose yes answer fails"
    );
    assert!(
        live_duplicate_allows_anyway_prompt(
            tmp.path(),
            Some("implementer"),
            Some("BUG-1020"),
            tmp.path()
        ),
        "a same-role agent on a different spec may still use the duplicate-warning anyway path"
    );
}

// trace:STORY-991 | ai:codex
#[test]
fn agent_resume_prompt_config_defaults_to_enabled() {
    let tmp = TempDir::new().unwrap();
    assert!(agent_resume_prompt_enabled(tmp.path()));
    std::fs::create_dir_all(tmp.path().join(".aida")).unwrap();
    std::fs::write(
        tmp.path().join(".aida").join("config.toml"),
        "[agent]\nresume_prompt = false\n",
    )
    .unwrap();
    assert!(!agent_resume_prompt_enabled(tmp.path()));
}

// trace:TASK-587 | ai:antigravity
#[test]
fn parses_agent_list_roles_flags() {
    let cli = crate::TEST_CLI
        .try_parse_from(["aida", "agent", "list-roles"])
        .unwrap();
    let crate::agent_launch::AgentArgs {
        inner: AgentCommand::ListRoles { json },
    } = cli.command.registered::<crate::agent_launch::AgentArgs>()
    else {
        panic!("expected agent list-roles command");
    };
    assert!(!json);

    let cli_json = crate::TEST_CLI
        .try_parse_from(["aida", "agent", "list-roles", "--json"])
        .unwrap();
    let crate::agent_launch::AgentArgs {
        inner: AgentCommand::ListRoles { json: json_opt },
    } = cli_json
        .command
        .registered::<crate::agent_launch::AgentArgs>()
    else {
        panic!("expected agent list-roles command");
    };
    assert!(json_opt);
}

// trace:TASK-837 | ai:claude — bare `aida agent new` (no agent-type
// subcommand) must parse to `New { command: None }` rather than erroring to
// clap help, so the interactive picker can take over at a TTY.
#[test]
fn parses_bare_agent_new_as_optional_subcommand() {
    let cli = crate::TEST_CLI
        .try_parse_from(["aida", "agent", "new"])
        .unwrap();
    let crate::agent_launch::AgentArgs {
        inner: AgentCommand::New { command, .. },
    } = cli.command.registered::<crate::agent_launch::AgentArgs>()
    else {
        panic!("expected agent new command");
    };
    assert!(
        command.is_none(),
        "bare `agent new` should carry no subcommand"
    );
}

// trace:TASK-837 | ai:claude — the picker's labels and type tokens are the
// pure, testable surface (mirrors how the role picker label builder is
// tested). They must cover exactly the launchable `AgentNewCommand` variants.
#[test]
fn agent_type_picker_choices_cover_all_launchers() {
    let choices = agent_type_picker_choices();
    let labels: Vec<&str> = choices.iter().map(|(l, _)| *l).collect();
    let tokens: Vec<&str> = choices.iter().map(|(_, t)| *t).collect();
    assert_eq!(labels, vec!["Claude", "Codex", "Antigravity"]);
    assert_eq!(tokens, vec!["claude", "codex", "antigravity"]);

    // Every offered token maps to a default-options AgentNewCommand of the
    // matching variant; an unknown token maps to nothing.
    assert!(matches!(
        agent_new_command_for_type("claude"),
        Some(AgentNewCommand::Claude { .. })
    ));
    assert!(matches!(
        agent_new_command_for_type("codex"),
        Some(AgentNewCommand::Codex { .. })
    ));
    assert!(matches!(
        agent_new_command_for_type("antigravity"),
        Some(AgentNewCommand::Antigravity { .. })
    ));
    assert!(agent_new_command_for_type("nope").is_none());
}

#[test]
fn agent_type_picker_choices_respect_enabled_profile() {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join(".aida")).unwrap();
    std::fs::write(
        dir.path().join(".aida/config.toml"),
        "[agents]\nenabled = [\"codex\"]\n",
    )
    .unwrap();

    let choices = enabled_agent_type_picker_choices_for_project(dir.path());
    let labels: Vec<&str> = choices.iter().map(|(label, _)| *label).collect();
    let tokens: Vec<&str> = choices.iter().map(|(_, token)| *token).collect();

    assert_eq!(labels, vec!["Codex"]);
    assert_eq!(tokens, vec!["codex"]);
    assert!(matches!(
        agent_new_command_for_type(tokens[0]),
        Some(AgentNewCommand::Codex { .. })
    ));
}

#[test]
fn explicit_agent_new_refuses_disabled_profile_with_config_hint() {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join(".aida")).unwrap();
    std::fs::write(
        dir.path().join(".aida/config.toml"),
        "[agents]\nenabled = [\"codex\"]\n",
    )
    .unwrap();

    let err = enforce_agent_type_enabled(dir.path(), "claude").unwrap_err();
    let msg = err.to_string();

    assert!(msg.contains("`claude` is disabled by `[agents] enabled`"));
    assert!(msg.contains(".aida/config.toml"));
    assert!(msg.contains("enabled: codex"));
}

#[test]
fn explicit_agent_new_disabled_hint_uses_winning_agents_toml() {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join(".aida")).unwrap();
    std::fs::write(
        dir.path().join(".aida/config.toml"),
        "[agents]\nenabled = [\"claude\"]\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join(".aida/agents.toml"),
        "[agents]\nenabled = [\"codex\"]\n",
    )
    .unwrap();

    let err = enforce_agent_type_enabled(dir.path(), "claude").unwrap_err();
    let msg = err.to_string();

    assert!(msg.contains(".aida/agents.toml"));
    assert!(msg.contains("enabled: codex"));
}

// trace:TASK-837 | ai:claude — a token picked interactively must produce the
// same default-options command as the explicit `aida agent new <type>` lane,
// so the two entry points share one launch path.
#[test]
fn picked_type_matches_explicit_subcommand_defaults() {
    let cli = crate::TEST_CLI
        .try_parse_from(["aida", "agent", "new", "claude"])
        .unwrap();
    let crate::agent_launch::AgentArgs {
        inner: AgentCommand::New {
            command: Some(explicit),
            ..
        },
    } = cli.command.registered::<crate::agent_launch::AgentArgs>()
    else {
        panic!("expected explicit agent new claude command");
    };
    let picked = agent_new_command_for_type("claude").unwrap();
    // Compare via debug repr: both are the Claude variant with all-default fields.
    assert_eq!(format!("{explicit:?}"), format!("{picked:?}"));
}

// trace:TASK-543 | ai:codex
#[test]
fn parses_agent_register_flags() {
    let cli = crate::TEST_CLI
        .try_parse_from([
            "aida",
            "agent",
            "register",
            "12345",
            "--type",
            "codex",
            "--role",
            "implementer",
            "--spec",
            "TASK-543",
            "--name",
            "codex-1",
            "--description",
            "implementation lane",
        ])
        .unwrap();
    let crate::agent_launch::AgentArgs {
        inner:
            AgentCommand::Register {
                pid,
                agent_type,
                role,
                spec,
                name,
                description,
            },
    } = cli.command.registered::<crate::agent_launch::AgentArgs>()
    else {
        panic!("expected agent register command");
    };
    assert_eq!(pid, 12345);
    assert_eq!(agent_type, "codex");
    assert_eq!(role, "implementer");
    assert_eq!(spec.as_deref(), Some("TASK-543"));
    assert_eq!(name.as_deref(), Some("codex-1"));
    assert_eq!(description.as_deref(), Some("implementation lane"));
}

// trace:STORY-791 | ai:codex
#[test]
fn parses_agent_describe_command() {
    let cli = crate::TEST_CLI
        .try_parse_from([
            "aida",
            "agent",
            "describe",
            "codex-advisor-1",
            "repo master advisor",
        ])
        .unwrap();
    let crate::agent_launch::AgentArgs {
        inner: AgentCommand::Describe { agent, description },
    } = cli.command.registered::<crate::agent_launch::AgentArgs>()
    else {
        panic!("expected agent describe command");
    };
    assert_eq!(agent, "codex-advisor-1");
    assert_eq!(description, "repo master advisor");
}

// trace:TASK-543 | ai:codex
#[test]
fn agent_register_validation_accepts_locked_taxonomy() {
    assert_eq!(validate_registered_agent_type("codex").unwrap(), "codex");
    assert_eq!(
        validate_registered_agent_type("claude-code").unwrap(),
        "claude"
    );
    assert_eq!(
        validate_registered_agent_type("antigravity").unwrap(),
        "antigravity"
    );
    assert_eq!(validate_registered_agent_type("web").unwrap(), "web");
    assert!(validate_registered_agent_type("random").is_err());

    assert_eq!(
        validate_registered_agent_role("Implementer").unwrap(),
        "implementer"
    );
    assert_eq!(
        validate_registered_agent_role("advisor").unwrap(),
        "advisor"
    );
    assert_eq!(
        validate_registered_agent_role("reviewer").unwrap(),
        "reviewer"
    );
    assert_eq!(
        validate_registered_agent_role("integrator").unwrap(),
        "integrator"
    );
    assert!(validate_registered_agent_role("observer").is_err());
}

#[cfg(unix)]
// trace:TASK-543 | ai:codex
#[test]
fn parses_proc_status_uid() {
    let body = "Name:\ttest\nUid:\t1000\t1000\t1000\t1000\n";
    assert_eq!(parse_proc_status_uid(body), Some(1000));
    assert_eq!(parse_proc_status_uid("Name:\ttest\n"), None);
}

#[test]
fn find_aida_project_root_walks_up_from_descendant() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    std::fs::write(
        root.join(".aida/config.toml"),
        "store_path = \".aida-store\"\n",
    )
    .unwrap();
    let nested = root.join("a/b/c");
    std::fs::create_dir_all(&nested).unwrap();

    let found = find_aida_project_root_from(&nested).unwrap();
    assert_eq!(found, root.canonicalize().unwrap());
}

#[test]
fn spawned_agent_registry_entry_is_pid_keyed_and_removable() {
    let tmp = TempDir::new().unwrap();
    let binary = agent_registry::AgentBinaryIdentity::new("0.9.1".into(), "abc123".into());
    let first = agent_registry::register_spawned_agent(
        tmp.path(),
        "claude",
        111,
        Some("implementer".into()),
        None,
        tmp.path().into(),
        Some(&binary),
        None,
        Some("session-111".to_string()),
        None,
        None,
    )
    .unwrap();
    let second = agent_registry::register_spawned_agent(
        tmp.path(),
        "claude",
        222,
        Some("implementer".into()),
        None,
        tmp.path().into(),
        Some(&binary),
        None,
        Some("session-222".to_string()),
        None,
        None,
    )
    .unwrap();

    assert_eq!(first.id, "claude-111");
    assert_eq!(second.id, "claude-222");
    assert!(agent_registry::remove_agent(tmp.path(), "claude", 111).unwrap());
    assert!(agent_registry::remove_agent(tmp.path(), "claude", 222).unwrap());
    assert!(!agent_registry::remove_agent(tmp.path(), "claude", 222).unwrap());
}

// trace:TASK-543 | ai:codex
#[test]
fn register_existing_agent_entry_is_status_visible_and_pid_keyed() {
    let tmp = TempDir::new().unwrap();
    let entry = agent_registry::register_existing_agent(
        tmp.path(),
        "web",
        std::process::id(),
        "advisor".to_string(),
        Some("TASK-543".to_string()),
        tmp.path().into(),
        Some("browser-advisor".to_string()),
        None,
    )
    .unwrap();

    assert_eq!(entry.id, format!("web-{}", std::process::id()));
    assert_eq!(entry.agent_type, "web");
    assert_eq!(entry.role.as_deref(), Some("advisor"));
    assert_eq!(entry.current_spec.as_deref(), Some("TASK-543"));
    assert_eq!(entry.name.as_deref(), Some("browser-advisor"));
    assert_eq!(entry.source, "manual-register");

    let ctx = agent_registry::AgentClassifyContext::new(chrono::Utc::now(), 30, vec![]);
    let views = agent_registry::list_agent_views(tmp.path(), &ctx);
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].status, agent_registry::AgentStatus::Busy);
    let lines = agent_registry::format_agent_status_lines(&views);
    assert!(
        lines[0].contains("browser-advisor"),
        "unexpected status line: {}",
        lines[0]
    );
}

#[cfg(unix)]
#[test]
fn tracked_fake_agent_receives_env_and_registry_is_removed() {
    // Keep process-bound grants and ambient launch state out of sibling tests.
    // trace:BUG-2588 | ai:codex
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    std::fs::write(
        project.join(".aida/config.toml"),
        "store_path = \".aida-store\"\n",
    )
    .unwrap();
    // ADR-66: launching a tracked child issues it a scoped grant, which
    // needs an active parent grant whose delegation set covers the child's
    // seat. trace:STORY-1473 | ai:claude
    let launcher = crate::current_user_id(None);
    let grant_id = crate::gate::seat_authority::test_support::mint_grant_for(
        &project,
        &launcher,
        "advisor",
        &["implementer"],
    );
    let _env = crate::test_env::EnvVarsGuard::apply(&[(
        crate::gate::seat_authority::GRANT_ENV,
        Some(grant_id.as_str()),
    )]);
    let fake_bin = tmp.path().join("bin");
    std::fs::create_dir_all(&fake_bin).unwrap();
    let fake_agent = fake_bin.join("agent");
    let env_out = tmp.path().join("env.txt");
    let argv_out = tmp.path().join("argv.txt");
    crate::test_exec::write_executable(
        &fake_agent,
        format!(
            "#!/bin/sh\ncase \" $* \" in *\" --probe-seat \"*) echo \"seat_grant_valid=true expected_seat=true\"; exit 0;; esac\nenv | sort > '{}'\nprintf '%s\\n' \"$@\" > '{}'\n",
            env_out.display(),
            argv_out.display()
        ),
    );
    let config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "codex",
        binary: "codex",
        default_args: vec!["--dangerously-bypass-approvals-and-sandbox".to_string()],
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    let plan = AgentLaunchPlan {
        project_root: project.clone(),
        launch_cwd: project.clone(),
        role: Some("implementer".into()),
        role_instance: RoleInstanceKind::Driver,
        seat: None,
        current_spec: Some("STORY-433".into()),
        name: "codex-test".to_string(),
        lease_id: None,
        native_session_id: None,
        resumed_from: None,
    };

    let prompt_args =
        agent_initial_prompt_args(&config, &plan, &AgentPromptOptions::new(None, false));
    // BUG-423: spawning a just-written temp binary can transiently fail
    // under CI load / parallel-test execution (e.g. ETXTBSY — the file is
    // briefly busy after write+chmod). Retry a few times with a short
    // backoff. This is fixture-only: production launches an INSTALLED
    // binary, never a freshly-written one, so it can't hit this. Safe to
    // retry the whole call — run_tracked_agent registers the agent only
    // AFTER a successful spawn, so a failed attempt leaves no partial
    // registry state. trace:BUG-423 | ai:claude
    let mut spawn_result = run_tracked_agent(
        &fake_agent,
        &config,
        &plan,
        None,
        &prompt_args,
        None,
        false,
        false,
    );
    for _ in 0..5 {
        if spawn_result.is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        spawn_result = run_tracked_agent(
            &fake_agent,
            &config,
            &plan,
            None,
            &prompt_args,
            None,
            false,
            false,
        );
    }
    spawn_result.expect("run_tracked_agent should succeed after retrying transient spawn");

    let env = std::fs::read_to_string(&env_out).unwrap();
    let argv = std::fs::read_to_string(&argv_out).unwrap();
    assert!(env.contains("AIDA_AGENT_TYPE=codex"), "{env}");
    assert!(env.contains("AIDA_SESSION_ROLE=implementer"), "{env}");
    assert!(env.contains("AIDA_SESSION_SCOPE=STORY-433"), "{env}");
    assert!(env.contains("AIDA_PROJECT_ROOT="), "{env}");
    assert!(
        argv.contains("--dangerously-bypass-approvals-and-sandbox"),
        "{argv}"
    );
    assert!(argv.contains("aida show STORY-433"), "{argv}");
    assert!(argv.contains("trace:STORY-433"), "{argv}");
    let views = agent_registry::list_agent_views(
        &project,
        &agent_registry::AgentClassifyContext::new(chrono::Utc::now(), 30, vec![]),
    );
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].status, agent_registry::AgentStatus::Stale);
    assert!(views[0].ended_at.is_some());
}

/// Advisor F3 (foreground): `run_tracked_agent` -> `native_post_exit_spec`
/// -> the post-exit step. A native Codex implementer whose fake child left
/// pending work in its tree and exited 0 ends with the host's commit, with a
/// completing trailer; a reviewer lane, and an implementer launched without
/// the native posture, never reach the step.
// trace:TASK-2712 | ai:claude
#[cfg(unix)]
#[test]
fn task_2712_foreground_lane_commits_pending_work_after_exit() {
    // Keep process-bound grants and ambient launch state out of sibling tests.
    // trace:BUG-2588 | ai:codex
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    use std::sync::{Arc, Mutex};
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    std::fs::write(
        project.join(".aida/config.toml"),
        "store_path = \".aida-store\"\n",
    )
    .unwrap();
    let launcher = crate::current_user_id(None);
    let grant_id = crate::gate::seat_authority::test_support::mint_grant_for(
        &project,
        &launcher,
        "advisor",
        &["implementer", "reviewer"],
    );
    let _env = crate::test_env::EnvVarsGuard::apply(&[(
        crate::gate::seat_authority::GRANT_ENV,
        Some(grant_id.as_str()),
    )]);
    let fake_bin = tmp.path().join("bin");
    std::fs::create_dir_all(&fake_bin).unwrap();
    let fake_agent = fake_bin.join("agent");
    crate::test_exec::write_executable(
        &fake_agent,
        "#!/bin/sh\ncase \" $* \" in *\" --probe-seat \"*) echo \"seat_grant_valid=true expected_seat=true\"; exit 0;; esac\necho work >> pending.txt\nexit 0\n",
    );
    let host_git = |dir: &std::path::Path, args: &[&str]| -> String {
        let out = crate::test_git::git_command()
            .arg("-C")
            .arg(dir)
            .args(["-c", "core.hooksPath=/dev/null"])
            .args(["-c", "user.name=host", "-c", "user.email=host@localhost"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let native: Vec<String> = crate::codex_native_sandbox::CODEX_NATIVE_POSTURE
        .iter()
        .map(|s| s.to_string())
        .collect();
    let run = |name: &str, role: &str, default_args: Vec<String>| {
        let tree = tmp.path().join(name);
        std::fs::create_dir_all(&tree).unwrap();
        crate::test_git::commit_fixture(&tree);
        let config = AgentLaunchConfig {
            delegate_seats: Vec::new(),
            agent_type: "codex",
            binary: "codex",
            default_args,
            prompt_style: AgentPromptStyle::Positional,
            contained: false,
        };
        let plan = AgentLaunchPlan {
            project_root: project.clone(),
            launch_cwd: tree.clone(),
            role: Some(role.into()),
            role_instance: RoleInstanceKind::Driver,
            seat: None,
            current_spec: Some("STORY-433".into()),
            name: format!("codex-{name}"),
            lease_id: None,
            native_session_id: None,
            resumed_from: None,
        };
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&calls);
        let step: Box<crate::ship_from_seat::PostExitStep> = Box::new(
            move |_main: &std::path::Path,
                  tree: &std::path::Path,
                  spec: &str,
                  lane: &str,
                  clean: bool| {
                // The launcher runs the step through `exit_step::run`.
                // trace:TASK-HOME-2155 | ai:claude
                for sig in crate::forwarded_signals::SIGNALS {
                    // SAFETY: only reads this thread's signal mask.
                    let blocked = unsafe {
                        let mut mask = std::mem::zeroed();
                        libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &mut mask);
                        libc::sigismember(&mask, sig)
                    };
                    assert_eq!(blocked, 1, "signal {sig} can interrupt the commit");
                }
                seen.lock()
                    .unwrap()
                    .push((tree.to_path_buf(), spec.to_string(), clean));
                host_git(tree, &["add", "-A"]);
                let message = crate::ship_from_seat::post_exit_message(
                    Some(&aida_core::Requirement::new(
                        "Native lane test".into(),
                        String::new(),
                    )),
                    spec,
                    lane,
                    clean,
                )
                .unwrap();
                host_git(tree, &["commit", "-q", "--no-verify", "-m", &message]);
                crate::ship_from_seat::PostExitCommit::Committed(host_git(
                    tree,
                    &["rev-parse", "HEAD"],
                ))
            },
        );
        let prompt_args =
            agent_initial_prompt_args(&config, &plan, &AgentPromptOptions::new(None, false));
        crate::ship_from_seat::with_post_exit_step(step, || {
            // BUG-423: retry a transient spawn failure of the fresh binary.
            let mut result = run_tracked_agent(
                &fake_agent,
                &config,
                &plan,
                None,
                &prompt_args,
                None,
                false,
                false,
            );
            for _ in 0..5 {
                if result.is_ok() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
                result = run_tracked_agent(
                    &fake_agent,
                    &config,
                    &plan,
                    None,
                    &prompt_args,
                    None,
                    false,
                    false,
                );
            }
            result.expect("run_tracked_agent");
        });
        let calls = calls.lock().unwrap().clone();
        let subject = host_git(&tree, &["log", "-1", "--format=%s"]);
        let pending = !host_git(&tree, &["status", "--porcelain"]).is_empty();
        (tree, calls, subject, pending)
    };

    let (tree, calls, subject, pending) = run("native-impl", "implementer", native.clone());
    assert_eq!(calls, vec![(tree, "STORY-433".to_string(), true)]);
    assert!(!pending, "the child's work is committed");
    assert!(subject.ends_with("(STORY-433)"), "{subject}");

    // The role gate: a reviewer lane never reaches the post-exit step.
    let (_, calls, subject, pending) = run("native-rev", "reviewer", native);
    assert!(calls.is_empty(), "{calls:?}");
    assert!(pending);
    assert_eq!(subject, "fixture");

    // The native-posture gate: a bypass-posture implementer is not a seat.
    let (_, calls, _, pending) = run(
        "bypass-impl",
        "implementer",
        vec!["--dangerously-bypass-approvals-and-sandbox".to_string()],
    );
    assert!(calls.is_empty(), "{calls:?}");
    assert!(pending);
}

#[cfg(unix)]
#[test]
fn tracked_fake_antigravity_receives_env_args_and_registry_is_removed() {
    // Keep process-bound grants and ambient launch state out of sibling tests.
    // trace:BUG-2588 | ai:codex
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    std::fs::write(
        project.join(".aida/config.toml"),
        "store_path = \".aida-store\"\n",
    )
    .unwrap();
    // ADR-66: launching a tracked child issues it a scoped grant, which
    // needs an active parent grant whose delegation set covers the child's
    // seat. trace:STORY-1473 | ai:claude
    let launcher = crate::current_user_id(None);
    let grant_id = crate::gate::seat_authority::test_support::mint_grant_for(
        &project,
        &launcher,
        "advisor",
        &["implementer"],
    );
    let _env = crate::test_env::EnvVarsGuard::apply(&[(
        crate::gate::seat_authority::GRANT_ENV,
        Some(grant_id.as_str()),
    )]);
    let fake_agent = tmp.path().join("agy");
    let env_out = tmp.path().join("env.txt");
    let argv_out = tmp.path().join("argv.txt");
    crate::test_exec::write_executable(
        &fake_agent,
        format!(
            "#!/bin/sh\ncase \" $* \" in *\" --probe-seat \"*) echo \"seat_grant_valid=true expected_seat=true\"; exit 0;; esac\nenv | sort > '{}'\nprintf '%s\\n' \"$@\" > '{}'\n",
            env_out.display(),
            argv_out.display()
        ),
    );
    let config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "antigravity",
        binary: "agy",
        // Outer-only bypass belongs only to the receipt-bearing wrapper.
        // trace:TASK-3048 | ai:codex
        default_args: Vec::new(),
        prompt_style: AgentPromptStyle::Flag("--prompt-interactive"),
        contained: false,
    };
    let plan = AgentLaunchPlan {
        project_root: project.clone(),
        launch_cwd: project.clone(),
        role: Some("implementer".into()),
        role_instance: RoleInstanceKind::Driver,
        seat: None,
        current_spec: Some("STORY-434".into()),
        name: "agy-test".to_string(),
        lease_id: None,
        native_session_id: None,
        resumed_from: None,
    };

    let prompt_args = agent_initial_prompt_args(
        &config,
        &plan,
        &AgentPromptOptions::new(Some("work STORY-434".into()), false),
    );
    // BUG-423: spawning a just-written temp binary can transiently fail
    // under CI load / parallel-test execution (e.g. ETXTBSY — the file is
    // briefly busy after write+chmod). Retry a few times with a short
    // backoff. This is fixture-only: production launches an INSTALLED
    // binary, never a freshly-written one, so it can't hit this. Safe to
    // retry the whole call — run_tracked_agent registers the agent only
    // AFTER a successful spawn, so a failed attempt leaves no partial
    // registry state. trace:BUG-423 | ai:claude
    let mut spawn_result = run_tracked_agent(
        &fake_agent,
        &config,
        &plan,
        None,
        &prompt_args,
        None,
        false,
        false,
    );
    for _ in 0..5 {
        if spawn_result.is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        spawn_result = run_tracked_agent(
            &fake_agent,
            &config,
            &plan,
            None,
            &prompt_args,
            None,
            false,
            false,
        );
    }
    spawn_result.expect("run_tracked_agent should succeed after retrying transient spawn");

    let env = std::fs::read_to_string(&env_out).unwrap();
    let argv = std::fs::read_to_string(&argv_out).unwrap();
    assert!(env.contains("AIDA_AGENT_TYPE=antigravity"), "{env}");
    assert!(env.contains("AIDA_SESSION_ROLE=implementer"), "{env}");
    assert!(env.contains("AIDA_SESSION_SCOPE=STORY-434"), "{env}");
    assert!(env.contains("AIDA_PROJECT_ROOT="), "{env}");
    assert!(!argv.contains("--dangerously-skip-permissions"), "{argv}");
    assert!(argv.contains("--prompt-interactive"), "{argv}");
    assert!(argv.contains("work STORY-434"), "{argv}");
    // Interactive native-permission runs keep the prompt adjacent to its flag.
    // Permission bypass is exercised only behind the wrapper's receipt barrier.
    // trace:BUG-1686 TASK-3048 | ai:codex
    assert_eq!(
        argv.lines().collect::<Vec<&str>>(),
        vec!["--prompt-interactive", "work STORY-434",],
        "{argv}"
    );
    let views = agent_registry::list_agent_views(
        &project,
        &agent_registry::AgentClassifyContext::new(chrono::Utc::now(), 30, vec![]),
    );
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].status, agent_registry::AgentStatus::Stale);
    assert!(views[0].ended_at.is_some());
}

#[test]
fn renders_agent_launch_context_with_role_guidance_and_briefs() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    std::fs::create_dir_all(project.join(".aida/agent-briefs/codex")).unwrap();
    std::fs::write(
            project.join(".aida/agent-briefs/codex/STORY-436-2026-05-24T025247Z.md"),
            "---\nspec_id: STORY-436\nagent: codex\ngenerated_at: 2026-05-24T025247Z\nstatus: pending\n---\n\n## Spec\n\n- Title: Role-context auto-injection\n",
        )
        .unwrap();
    let config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "codex",
        binary: "codex",
        default_args: Vec::new(),
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    let plan = AgentLaunchPlan {
        project_root: project.clone(),
        launch_cwd: project,
        role: Some("implementer".into()),
        role_instance: RoleInstanceKind::Driver,
        seat: None,
        current_spec: Some("STORY-436".into()),
        name: "codex-test".to_string(),
        lease_id: None,
        native_session_id: None,
        resumed_from: None,
    };

    let context = render_agent_launch_context(&config, &plan, "token-123").unwrap();

    assert!(
        context.contains("This is a point-in-time spawn snapshot"),
        "{context}"
    );
    assert!(context.contains("- Agent: codex"), "{context}");
    assert!(context.contains("- Role: implementer"), "{context}");
    assert!(context.contains("## Role Guidance"), "{context}");
    assert!(
        context.contains("- **Spec: STORY-436 (your scope for this session)**"),
        "{context}"
    );
    assert!(context.contains("**SCOPE BINDING**"), "{context}");
    assert!(
        context.contains("Do not pick up other specs from this session"),
        "{context}"
    );
    assert!(
        context.contains("STORY-436 — Role-context auto-injection"),
        "{context}"
    );
    // STORY-619: the snapshot is self-describing about the mailbox for any
    // vendor — section header, the empty-inbox line for this agent, and the
    // vendor-neutral zero-token wait guidance naming the inbox command.
    assert!(context.contains("## Mailbox"), "{context}");
    assert!(
        context.contains("No unread mailbox messages for `codex-test`"),
        "{context}"
    );
    assert!(context.contains("aida mailbox inbox"), "{context}");
    assert!(context.contains("aida watch --emit-wakes"), "{context}");
    assert!(
        context.contains("never create model-side CronCreate"),
        "{context}"
    );
}

// trace:TASK-HOME-2185.AC1 | ai:codex
#[test]
fn task_home_2185_role_guidance_explains_advisor_implementation_routing_without_hook() {
    use crate::role::role_guidance_for;

    let project = TempDir::new().unwrap();
    let advisor = role_guidance_for(project.path(), "advisor", false);
    let implementer = role_guidance_for(project.path(), "implementer", false);
    for sentence in [
        "Queue the spec for the implementer seat with `aida queue add <SPEC> --for implementer`.",
        "Launch it with `aida queue work <SPEC> --vendor <vendor>` to give the implementer its own worktree.",
        "From a sandboxed session, use `aida dispatch request impl` instead.",
        "The advisor never implements work or merges its own code.",
    ] {
        assert!(advisor.contains(sentence), "{advisor}");
        assert!(!implementer.contains(sentence), "{implementer}");
    }
}

/// STORY-718: the integrator is a first-class agent-wired role, so its
/// built-in role guidance carries seat-specific context (the merge cascade +
/// the escalate-never-resolve invariant), not the generic "no stored role
/// file" fallback. Mirrors the advisor/implementer/reviewer arms. Targets
/// `default_role_guidance` directly so a machine's scaffolded
/// `~/.aida/roles/integrator.toml` can't shadow the built-in arm under test.
#[test]
fn role_guidance_for_integrator_is_first_class() {
    let guidance = default_role_guidance("integrator");
    assert!(
        guidance.contains("integrating"),
        "integrator guidance names the seat: {guidance}"
    );
    assert!(
        guidance.contains("squash-merge") && guidance.contains("escalate"),
        "integrator guidance covers the merge cascade + escalation: {guidance}"
    );
    assert!(
        !guidance.contains("No stored role file was found"),
        "integrator must NOT fall through to the unknown-role arm: {guidance}"
    );

    // The unspecified arm now names integrator alongside the other seats.
    let unspecified = default_role_guidance("unspecified");
    assert!(
        unspecified.contains("integrator"),
        "unspecified guidance lists integrator as a candidate seat: {unspecified}"
    );
}

// trace:STORY-1351 | ai:codex
#[test]
fn cold_advisor_launch_context_names_gate_prohibition_and_next_command() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    let config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "codex",
        binary: "codex",
        default_args: Vec::new(),
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    let plan = AgentLaunchPlan {
        project_root: project.clone(),
        launch_cwd: project,
        role: Some("advisor".into()),
        role_instance: RoleInstanceKind::Driver,
        seat: None,
        current_spec: None,
        name: "cold-advisor".to_string(),
        lease_id: None,
        native_session_id: None,
        resumed_from: None,
    };

    let context = render_agent_launch_context(&config, &plan, "token-1351").unwrap();
    assert!(context.contains("## Seat Gate"), "{context}");
    assert!(context.contains("Independent gate"), "{context}");
    assert!(
        context.contains("Never implement or merge code you authored"),
        "{context}"
    );
    assert!(context.contains("At your gate now"), "{context}");
    assert!(
        context.contains("**What do I do next?** `aida advisor`"),
        "{context}"
    );
}

#[test]
fn stakeholder_personas_get_shared_launch_guidance_but_real_roles_do_not() {
    let guest = default_role_guidance("guest");
    assert!(
        guest.contains("least-privilege stakeholder persona"),
        "{guest}"
    );
    assert!(guest.contains("aida digest"), "{guest}");
    assert!(!guest.contains("No stored role file was found"), "{guest}");

    let requester = default_role_guidance("requester");
    assert!(requester.contains("change-request|bug|user"), "{requester}");
    assert!(requester.contains("intake:requester"), "{requester}");
    assert!(
        requester.contains("until an advisor approves"),
        "{requester}"
    );

    assert!(crate::queue_cmd::stakeholder_persona_guidance("implementer").is_none());
    assert!(default_role_guidance("implementer").contains("You are implementing"));
}

#[test]
fn stakeholder_agent_launch_does_not_create_a_spec_lease() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    std::fs::create_dir_all(project.join(".aida")).unwrap();

    let plan = prepare_agent_launch(
        &project,
        Some("requester".to_string()),
        Some("TASK-999".to_string()),
        "claude",
        Some("requester-test".to_string()),
    )
    .unwrap();

    assert!(plan.lease_id.is_none(), "persona must not acquire a lease");
    assert!(plan.current_spec.is_none(), "persona must not own the spec");
    assert_eq!(plan.launch_cwd, project);
    assert!(list_leases(&plan.project_root).is_empty());
}

#[test]
fn agent_launch_context_always_includes_mailbox_guidance_when_caught_up() {
    // STORY-619: even with no unread mail, the launch context must name the
    // inbox command + zero-token wait so a non-Claude vendor (which has no
    // auto-hook) learns the mailbox exists without recurring model turns.
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    let config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "antigravity",
        binary: "antigravity",
        default_args: Vec::new(),
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    let plan = AgentLaunchPlan {
        project_root: project.clone(),
        launch_cwd: project,
        role: Some("implementer".into()),
        role_instance: RoleInstanceKind::Driver,
        seat: None,
        current_spec: None,
        name: "antigravity-test".to_string(),
        lease_id: None,
        native_session_id: None,
        resumed_from: None,
    };

    let context = render_agent_launch_context(&config, &plan, "token-123").unwrap();

    assert!(context.contains("## Mailbox"), "{context}");
    assert!(context.contains("aida mailbox inbox"), "{context}");
    assert!(context.contains("aida mailbox notice"), "{context}");
    assert!(
        context.contains("Only Claude Code auto-surfaces new mail"),
        "{context}"
    );
    assert!(
        context.contains("No unread mailbox messages for `antigravity-test`"),
        "{context}"
    );
    assert!(context.contains("aida awaiting --notice"), "{context}");
    assert!(
        context.contains("never create model-side CronCreate"),
        "{context}"
    );
}

// trace:BUG-1589 | ai:codex
#[test]
fn generated_waiting_guidance_forbids_model_side_mail_polls() {
    let read_mail = include_str!("../../../aida-core/templates/skills/aida-read-mail.md");
    let drain = include_str!("../../../aida-core/templates/skills/aida-drain-queue.md");
    let burndown = include_str!("../../../aida-core/templates/skills/aida-burndown.md");
    let fleet = include_str!("../../../aida-core/templates/skills/aida-fleet-watch.md");
    let advisor = include_str!("../../../aida-core/templates/.aida/discipline/advisor-role.md");

    for (name, template) in [
        ("read-mail", read_mail),
        ("drain", drain),
        ("burndown", burndown),
        ("fleet", fleet),
        ("advisor", advisor),
    ] {
        assert!(
            template.contains("CronCreate")
                && template.contains("/loop")
                && template.contains("ScheduleWakeup"),
            "{name} must name every forbidden model-side wake mechanism"
        );
        assert!(
            template.contains("Never") || template.contains("never"),
            "{name} must state the prohibition"
        );
    }

    for dangerous in [
        "often driven on a **heartbeat** (`/loop",
        "may mirror these seat jobs as in-session cron entries",
        "Keep a **long-interval** `ScheduleWakeup`",
        "Pair with `/loop` for a live dashboard",
    ] {
        for (name, template) in [
            ("read-mail", read_mail),
            ("drain", drain),
            ("burndown", burndown),
            ("fleet", fleet),
            ("advisor", advisor),
        ] {
            assert!(
                !template.contains(dangerous),
                "{name} still enables model-side recurring polling: {dangerous}"
            );
        }
    }
}

#[test]
fn agent_launch_context_without_spec_preserves_open_ended_hint() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    let config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "codex",
        binary: "codex",
        default_args: Vec::new(),
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    let plan = AgentLaunchPlan {
        project_root: project.clone(),
        launch_cwd: project,
        role: Some("implementer".into()),
        role_instance: RoleInstanceKind::Driver,
        seat: None,
        current_spec: None,
        name: "codex-test".to_string(),
        lease_id: None,
        native_session_id: None,
        resumed_from: None,
    };

    let context = render_agent_launch_context(&config, &plan, "token-123").unwrap();

    assert!(
        context.contains(
            "No spec was provided at launch; start from the relevant queue head or pending brief."
        ),
        "{context}"
    );
    assert!(!context.contains("SCOPE BINDING"), "{context}");
}

#[cfg(unix)]
#[test]
fn tracked_fake_agent_receives_context_file_env_and_cleans_file() {
    // Keep process-bound grants and ambient launch state out of sibling tests.
    // trace:BUG-2588 | ai:codex
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    std::fs::create_dir_all(project.join(".aida/agents/context")).unwrap();
    // ADR-66: launching a tracked child issues it a scoped grant, which
    // needs an active parent grant whose delegation set covers the child's
    // seat. trace:STORY-1473 | ai:claude
    let launcher = crate::current_user_id(None);
    let grant_id = crate::gate::seat_authority::test_support::mint_grant_for(
        &project,
        &launcher,
        "advisor",
        &["advisor"],
    );
    let _env = crate::test_env::EnvVarsGuard::apply(&[(
        crate::gate::seat_authority::GRANT_ENV,
        Some(grant_id.as_str()),
    )]);
    let fake_agent = tmp.path().join("agent");
    let env_out = tmp.path().join("env.txt");
    let context_out = tmp.path().join("context-copy.md");
    crate::test_exec::write_executable(
        &fake_agent,
        format!(
            "#!/bin/sh\ncase \" $* \" in *\" --probe-seat \"*) echo \"seat_grant_valid=true expected_seat=true\"; exit 0;; esac\nenv | sort > '{}'\ncp \"$AIDA_AGENT_CONTEXT_FILE\" '{}'\n",
            env_out.display(),
            context_out.display()
        ),
    );
    let context_path = project
        .join(".aida/agents/context")
        .join("codex-token.context.md");
    std::fs::write(&context_path, "launch context body").unwrap();
    let launch_context = AgentLaunchContext {
        path: context_path.clone(),
        token: "token".into(),
    };
    let config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "codex",
        binary: "codex",
        default_args: Vec::new(),
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    let plan = AgentLaunchPlan {
        project_root: project.clone(),
        launch_cwd: project.clone(),
        role: Some("advisor".into()),
        role_instance: RoleInstanceKind::Driver,
        seat: None,
        current_spec: None,
        name: "codex-test".to_string(),
        lease_id: None,
        native_session_id: None,
        resumed_from: None,
    };

    let prompt_args =
        agent_initial_prompt_args(&config, &plan, &AgentPromptOptions::new(None, false));
    // BUG-423: retry the transient temp-binary spawn (see the other
    // tracked_fake_* tests). Fixture-only; no partial state on failure.
    // trace:BUG-423 | ai:claude
    let mut spawn_result = run_tracked_agent(
        &fake_agent,
        &config,
        &plan,
        Some(&launch_context),
        &prompt_args,
        None,
        false,
        false,
    );
    for _ in 0..5 {
        if spawn_result.is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        spawn_result = run_tracked_agent(
            &fake_agent,
            &config,
            &plan,
            Some(&launch_context),
            &prompt_args,
            None,
            false,
            false,
        );
    }
    spawn_result.expect("run_tracked_agent should succeed after retrying transient spawn");

    let env = std::fs::read_to_string(&env_out).unwrap();
    let copied = std::fs::read_to_string(&context_out).unwrap();
    assert!(env.contains("AIDA_AGENT_CONTEXT_FILE="), "{env}");
    assert!(env.contains("AIDA_AGENT_REGISTRY_TOKEN=token"), "{env}");
    assert_eq!(copied, "launch context body");
    assert!(!context_path.exists());
}

/// BUG-1696: `--prompt-file` is the shell-free way to hand a seat its brief, and it must be
/// mutually exclusive with `--prompt` and `--no-prompt` at parse time rather than resolving
/// through a silent precedence rule.
// trace:BUG-1696 | ai:claude
#[test]
fn agent_new_parses_prompt_file_and_rejects_conflicting_prompt_sources() {
    let cli = crate::TEST_CLI
        .try_parse_from([
            "aida",
            "agent",
            "new",
            "codex",
            "--prompt-file",
            "brief.txt",
        ])
        .unwrap();
    let crate::agent_launch::AgentArgs {
        inner:
            AgentCommand::New {
                command:
                    Some(AgentNewCommand::Codex {
                        common: AgentNewOptions { prompt_file, .. },
                        ..
                    }),
                ..
            },
    } = cli.command.registered::<crate::agent_launch::AgentArgs>()
    else {
        panic!("expected agent new codex command");
    };
    assert_eq!(
        prompt_file.as_deref(),
        Some(std::path::Path::new("brief.txt"))
    );

    // Every dispatch vendor gets the flag, not just codex.
    for vendor in ["claude", "codex", "antigravity"] {
        assert!(
            crate::TEST_CLI
                .try_parse_from(["aida", "agent", "new", vendor, "--prompt-file", "b.txt"])
                .is_ok(),
            "{vendor} should accept --prompt-file"
        );
        assert!(
            crate::TEST_CLI
                .try_parse_from([
                    "aida",
                    "agent",
                    "new",
                    vendor,
                    "--prompt",
                    "inline",
                    "--prompt-file",
                    "b.txt",
                ])
                .is_err(),
            "{vendor} must reject --prompt with --prompt-file"
        );
        assert!(
            crate::TEST_CLI
                .try_parse_from([
                    "aida",
                    "agent",
                    "new",
                    vendor,
                    "--no-prompt",
                    "--prompt-file",
                    "b.txt",
                ])
                .is_err(),
            "{vendor} must reject --no-prompt with --prompt-file"
        );
    }
}

/// BUG-1696: the regression guard for the 3h04m stall — an orchestrator built its dispatch as
/// `--prompt "$(cat brief.txt)"` inside a nested `bash -lc`, the substitution never ran, and the
/// launcher spawned an agent that idled at an empty prompt while the caller blocked on it and
/// then reported exit 0. A prompt file is read verbatim; an empty prompt from either source is
/// now a refusal.
// trace:BUG-1696 | ai:claude
#[test]
fn resolve_launch_prompt_reads_the_file_verbatim_and_refuses_an_empty_prompt() {
    let tmp = TempDir::new().unwrap();

    // AC1: read verbatim, including the quoting that breaks on a command line.
    let brief = tmp.path().join("brief.txt");
    let body = "Review PR #2243 at exact head c167341.
Use `--add-dir` and don't use --lib.
";
    std::fs::write(&brief, body).unwrap();
    assert_eq!(
        resolve_launch_prompt(None, Some(brief.as_path()), false).unwrap(),
        Some(body.to_string())
    );

    // --prompt-file wins over nothing else being set; plain --prompt still works.
    assert_eq!(
        resolve_launch_prompt(Some("inline".to_string()), None, false).unwrap(),
        Some("inline".to_string())
    );

    // AC3: a missing file fails before anything is spawned, naming the path.
    let missing = tmp.path().join("nope.txt");
    let err = resolve_launch_prompt(None, Some(missing.as_path()), false)
        .expect_err("a missing --prompt-file must fail the launch");
    let rendered = format!("{err:#}");
    assert!(
        rendered.contains("--prompt-file") && rendered.contains("nope.txt"),
        "{rendered}"
    );

    // AC4: an empty file is a refusal, not an idle agent.
    let empty = tmp.path().join("empty.txt");
    std::fs::write(&empty, "   \n\t\n").unwrap();
    let err = resolve_launch_prompt(None, Some(empty.as_path()), false)
        .expect_err("an empty --prompt-file must fail the launch");
    let rendered = format!("{err:#}");
    assert!(rendered.contains("is empty"), "{rendered}");
    assert!(rendered.contains("sit idle"), "{rendered}");

    // AC4: the same guard covers a collapsed `--prompt "$(cat ...)"`.
    let err = resolve_launch_prompt(Some("   ".to_string()), None, false)
        .expect_err("an empty --prompt must fail the launch");
    let rendered = format!("{err:#}");
    assert!(rendered.contains("empty string"), "{rendered}");

    // AC6: --no-prompt is still a deliberate unprompted seat, and short-circuits the guard.
    assert_eq!(
        resolve_launch_prompt(Some(String::new()), None, true).unwrap(),
        None
    );
    assert_eq!(resolve_launch_prompt(None, None, false).unwrap(), None);
}

/// BUG-1697: `--no-duplicate-check` is documented as "skip the live same-vendor/same-role
/// duplicate check entirely", but the new-launch singleton guard ignored it, so a hung holder
/// could block every later seat on the scope with no escape hatch. An orchestrator hit this
/// with a reviewer stuck for 3h04m and could not start the second review at all.
// trace:BUG-1697 | ai:claude
#[test]
fn no_duplicate_check_is_the_escape_hatch_for_the_role_singleton() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().to_path_buf();

    // Registering this test process's own pid is what makes the entry count as live.
    let binary = agent_registry::AgentBinaryIdentity::new("0.9.1".into(), "abc123".into());
    agent_registry::register_spawned_agent(
        &project,
        "codex",
        std::process::id(),
        Some("reviewer".to_string()),
        None,
        project.clone(),
        Some(&binary),
        Some("reviewer-pr2243".to_string()),
        None,
        None,
        None,
    )
    .unwrap();

    let plan = AgentLaunchPlan {
        project_root: project.clone(),
        launch_cwd: project.clone(),
        role: Some("reviewer".into()),
        role_instance: RoleInstanceKind::Driver,
        seat: None,
        current_spec: None,
        name: "reviewer-pr2242".to_string(),
        lease_id: None,
        native_session_id: None,
        resumed_from: None,
    };

    // AC2: the default posture is unchanged — it still refuses, naming the live holder.
    let err = enforce_agent_singleton(&project, &plan, true)
        .expect_err("a live same-scope reviewer must still refuse by default");
    let rendered = format!("{err:#}");
    assert!(
        rendered.contains("already active on this scope"),
        "{rendered}"
    );
    assert!(rendered.contains("reviewer-pr2243"), "{rendered}");

    // AC1: the documented flag now reaches the guard.
    assert!(
        enforce_agent_singleton(&project, &plan, false).is_ok(),
        "--no-duplicate-check must skip the new-launch singleton guard"
    );
}

/// TASK-121: generic implementers form a pool — a second repo-scope implementer of
/// another vendor launches beside a live one, the same spec stays exclusive, and the
/// refusal of a singular role names the `--spec` fix.
// trace:TASK-b6b1278890774ef993d2ebc327862470-121 | ai:claude
#[test]
fn generic_implementers_pool_while_spec_and_singular_roles_stay_exclusive() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().to_path_buf();
    let binary = agent_registry::AgentBinaryIdentity::new("0.9.1".into(), "abc123".into());
    for (vendor, role, spec, handle) in [
        ("codex", "implementer", None, "codex-agent-02"),
        (
            "claude",
            "implementer",
            Some("TASK-7"),
            "claude-implementer-7",
        ),
        // Rows are keyed by vendor + pid: a third vendor keeps all three live.
        ("antigravity", "reviewer", None, "agy-reviewer-1"),
    ] {
        agent_registry::register_spawned_agent(
            &project,
            vendor,
            std::process::id(),
            Some(role.to_string()),
            spec.map(str::to_string),
            project.clone(),
            Some(&binary),
            Some(handle.to_string()),
            None,
            None,
            None,
        )
        .unwrap();
    }

    // AC1: another generic implementer (different vendor) launches.
    enforce_agent_singleton_preflight(&project, Some("implementer"), None, &project)
        .expect("a generic implementer joins the pool");
    // AC2: two pool members never hold the same spec.
    let err =
        enforce_agent_singleton_preflight(&project, Some("implementer"), Some("TASK-7"), &project)
            .expect_err("the same spec stays exclusive");
    let rendered = format!("{err:#}");
    assert!(rendered.contains("claude-implementer-7"), "{rendered}");
    assert!(rendered.contains("different approved spec"), "{rendered}");
    // AC5: a singular role keeps its rule, and the refusal names the fix.
    let err = enforce_agent_singleton_preflight(&project, Some("reviewer"), None, &project)
        .expect_err("a reviewer stays one per scope");
    assert!(format!("{err:#}").contains("--spec <ID>"), "{err:#}");
}

/// Register a live (this process's pid) agent row on `project`. Rows are keyed
/// by vendor + pid, so each row in one test needs its own vendor.
// trace:TASK-b6b1278890774ef993d2ebc327862470-121 | ai:claude
fn register_live_agent(
    project: &std::path::Path,
    vendor: &str,
    role: &str,
    spec: Option<&str>,
    handle: &str,
) {
    let binary = agent_registry::AgentBinaryIdentity::new("0.9.1".into(), "abc123".into());
    agent_registry::register_spawned_agent(
        project,
        vendor,
        std::process::id(),
        Some(role.to_string()),
        spec.map(str::to_string),
        project.to_path_buf(),
        Some(&binary),
        Some(handle.to_string()),
        None,
        None,
        None,
    )
    .unwrap();
}

/// TASK-121 (original AC): at a terminal, a refused spec-scoped launch offers an
/// approved unclaimed spec from the role's queue and launches on the pick; off a
/// terminal, for a repo-scoped seat, with nothing to offer, or on cancel, it refuses.
// trace:TASK-b6b1278890774ef993d2ebc327862470-121 | ai:claude
#[test]
fn scope_refusal_offers_an_approved_unclaimed_spec_at_a_terminal() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().to_path_buf();
    register_live_agent(&project, "codex", "reviewer", None, "codex-reviewer-1");
    register_live_agent(
        &project,
        "claude",
        "implementer",
        Some("TASK-7"),
        "claude-implementer-7",
    );
    register_live_agent(&project, "antigravity", "advisor", None, "agy-advisor-1");
    let offer = |_: &str| {
        vec![
            ("TASK-7".to_string(), "held".to_string()),
            ("TASK-9".to_string(), "free".to_string()),
        ]
    };

    // A refused reviewer at a terminal takes TASK-9.
    let mut offered = Vec::new();
    let picked = singleton_preflight_or_pick_spec_with(
        &project,
        Some("reviewer"),
        None,
        &project,
        true,
        |role| {
            assert_eq!(role, "reviewer");
            offer(role)
        },
        |choices| {
            offered = choices.to_vec();
            Ok(Some("TASK-9".to_string()))
        },
    )
    .unwrap();
    assert_eq!(picked.as_deref(), Some("TASK-9"));
    assert_eq!(offered.len(), 2);

    // A same-spec implementer clash is not offered the spec it clashed on.
    let picked = singleton_preflight_or_pick_spec_with(
        &project,
        Some("implementer"),
        Some("TASK-7"),
        &project,
        true,
        offer,
        |choices| {
            assert_eq!(choices, [("TASK-9".to_string(), "free".to_string())]);
            Ok(Some("TASK-9".to_string()))
        },
    )
    .unwrap();
    assert_eq!(picked.as_deref(), Some("TASK-9"));

    let never = |_: &[SpecChoice]| -> Result<Option<String>> { panic!("no picker expected") };
    // Off a terminal (headless or piped): the plain refusal, no picker.
    let err = singleton_preflight_or_pick_spec_with(
        &project,
        Some("reviewer"),
        None,
        &project,
        false,
        offer,
        never,
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("--spec <ID>"), "{err:#}");
    // A repo-scoped seat cannot take a spec.
    let err = singleton_preflight_or_pick_spec_with(
        &project,
        Some("advisor"),
        None,
        &project,
        true,
        offer,
        never,
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("agy-advisor-1"), "{err:#}");
    // Nothing queued: the refusal stands.
    assert!(singleton_preflight_or_pick_spec_with(
        &project,
        Some("reviewer"),
        None,
        &project,
        true,
        |_| Vec::new(),
        never,
    )
    .is_err());
    // Cancel keeps the refusal.
    let err = singleton_preflight_or_pick_spec_with(
        &project,
        Some("reviewer"),
        None,
        &project,
        true,
        offer,
        |_| Ok(None),
    )
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("already active on this scope"),
        "{err:#}"
    );
    // No conflict: no picker, launch as asked.
    assert_eq!(
        singleton_preflight_or_pick_spec_with(
            &project,
            Some("implementer"),
            None,
            &project,
            true,
            offer,
            never,
        )
        .unwrap(),
        None
    );
}

/// Run `aida agent new codex --role reviewer [--bg]` against `project`. With
/// `bypass`, the launch carries a bypass flag, which the consent gate refuses
/// off a terminal.
// trace:TASK-b6b1278890774ef993d2ebc327862470-121 | ai:claude
fn launch_reviewer(
    project: &std::path::Path,
    bg: bool,
    bypass: bool,
    resume: AgentResumeOptions,
) -> anyhow::Error {
    let launch = if bg {
        agent_new_bg_dispatch
    } else {
        agent_new_with_config
    };
    let default_args = if bypass {
        vec!["--dangerously-bypass-approvals-and-sandbox".to_string()]
    } else {
        Vec::new()
    };
    launch(
        AgentLaunchConfig {
            delegate_seats: Vec::new(),
            agent_type: "codex",
            binary: "/usr/bin/true",
            default_args,
            prompt_style: AgentPromptStyle::Positional,
            contained: false,
        },
        Some("reviewer".into()),
        None,
        false,
        Some(project),
        AgentContextOptions::new(false, false),
        false,
        false,
        false,
        false,
        AgentPromptOptions::new(Some("review".into()), false),
        resume,
        AgentDefaultFlagOptions::new(true, Vec::new(), None),
        Some("reviewer-two".into()),
        None,
        // Explicit: the foreground consent gate refuses off a terminal too.
        true,
    )
    .expect_err("this launch must not proceed")
}

/// TASK-121 (review round 1, finding 3): the scope conflict is refused BEFORE the
/// bypass consent gate on both the foreground and the `--bg` path. Off a terminal
/// that gate refuses a bypass launch, so a launch that reached it fails with the
/// consent error; one refused first fails with the scope error and never asks.
// trace:TASK-b6b1278890774ef993d2ebc327862470-121 | ai:claude
#[test]
fn scope_conflict_is_refused_before_the_bypass_consent_gate() {
    // Keep process-bound grants and ambient launch state out of sibling tests.
    // trace:BUG-2588 | ai:codex
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    // An advisor seat that may delegate `reviewer`; home is already hermetic.
    let _ambient = crate::test_env::AmbientGuard::hermetic_with_seat_and(
        &project,
        "advisor",
        &["reviewer"],
        &[("AIDA_HEADLESS", None), ("AIDA_CONTAINED", None)],
    );
    let consent = "bypass needs confirmation at a terminal";
    let scope = "already active on this scope";

    for bg in [false, true] {
        // Control: with no live reviewer the launch reaches the consent gate.
        let err = format!(
            "{:#}",
            launch_reviewer(
                &project,
                bg,
                true,
                AgentResumeOptions::new(false, None, false, true)
            )
        );
        assert!(err.contains(consent), "bg={bg}: {err}");
    }

    register_live_agent(&project, "codex", "reviewer", None, "codex-reviewer-1");
    for bg in [false, true] {
        let err = format!(
            "{:#}",
            launch_reviewer(
                &project,
                bg,
                true,
                AgentResumeOptions::new(false, None, false, true)
            )
        );
        assert!(err.contains(scope), "bg={bg}: {err}");
        assert!(!err.contains(consent), "bg={bg}: {err}");
    }
}

/// TASK-121 (review round 1, finding 2): `--resume <id|latest>` reopens an ended
/// agent in its own scope, so a live same-role agent on the launch cwd does not
/// refuse it before the resume — the resume target decides.
// trace:TASK-b6b1278890774ef993d2ebc327862470-121 | ai:claude
#[test]
fn direct_resume_skips_the_early_scope_preflight() {
    // Keep process-bound grants and ambient launch state out of sibling tests.
    // trace:BUG-2588 | ai:codex
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    // An advisor seat that may delegate `reviewer`; home is already hermetic.
    let _ambient = crate::test_env::AmbientGuard::hermetic_with_seat_and(
        &project,
        "advisor",
        &["reviewer"],
        &[("AIDA_HEADLESS", None), ("AIDA_CONTAINED", None)],
    );
    register_live_agent(&project, "codex", "reviewer", None, "codex-reviewer-1");
    let resume = || AgentResumeOptions::new(false, Some("no-such-agent".into()), false, true);
    assert!(!launch_runs_scope_preflight(&resume()));
    assert!(launch_runs_scope_preflight(&AgentResumeOptions::new(
        false, None, false, true
    )));

    // The launch reaches the resume lookup, which is what refuses here.
    for bg in [false, true] {
        let err = format!("{:#}", launch_reviewer(&project, bg, false, resume()));
        assert!(
            err.contains("no ended resumable agent found matching 'no-such-agent'"),
            "bg={bg}: {err}"
        );
    }
}

/// BUG-1697 AC3: `--allow-duplicate` only suppresses the confirmation prompt, per its own help
/// text — it must NOT turn the duplicate check off. Only `--no-duplicate-check` does that.
// trace:BUG-1697 | ai:claude
#[test]
fn allow_duplicate_keeps_the_duplicate_check_on_unlike_no_duplicate_check() {
    let parse = |extra: &str| {
        let cli = crate::TEST_CLI
            .try_parse_from(["aida", "agent", "new", "codex", extra])
            .expect("parse failure");
        let crate::agent_launch::AgentArgs {
            inner:
                AgentCommand::New {
                    command:
                        Some(AgentNewCommand::Codex {
                            common:
                                AgentNewOptions {
                                    allow_duplicate,
                                    no_duplicate_check,
                                    ..
                                },
                            ..
                        }),
                    ..
                },
        } = cli.command.registered::<crate::agent_launch::AgentArgs>()
        else {
            panic!("expected agent new codex command");
        };
        AgentResumeOptions::new(true, None, allow_duplicate, !no_duplicate_check)
    };

    let allow = parse("--allow-duplicate");
    assert!(allow.allow_duplicate);
    assert!(
        allow.duplicate_check,
        "--allow-duplicate must keep the duplicate check on"
    );

    let skip = parse("--no-duplicate-check");
    assert!(
        !skip.duplicate_check,
        "--no-duplicate-check must turn the duplicate check off"
    );
}

/// BUG-1699: an explicit launch posture and per-tool `default_flags` used to both land on one
/// command line (`codex --dangerously-bypass-approvals-and-sandbox --sandbox workspace-write
/// --ask-for-approval never`), leaving the real posture to an undocumented precedence in the
/// vendor CLI. The conflicting per-tool flags must be dropped with their values.
// trace:BUG-1699 | ai:claude
#[test]
fn split_posture_flags_drops_conflicting_posture_flags_with_their_values() {
    // The exact agents.toml content on the dev host, in `--flag value` spelling.
    let (kept, dropped) = split_posture_flags(
        "codex",
        vec![
            "--sandbox".into(),
            "workspace-write".into(),
            "--ask-for-approval".into(),
            "never".into(),
        ],
    );
    assert!(kept.is_empty(), "kept: {kept:?}");
    assert_eq!(
        dropped,
        vec![
            "--sandbox".to_string(),
            "workspace-write".to_string(),
            "--ask-for-approval".to_string(),
            "never".to_string()
        ]
    );

    // `--flag=value` spelling must not eat the following token.
    let (kept, dropped) = split_posture_flags(
        "codex",
        vec![
            "--ask-for-approval=never".into(),
            "--sandbox=danger-full-access".into(),
            "--model".into(),
            "gpt-6-luna".into(),
        ],
    );
    assert_eq!(
        kept,
        vec!["--model".to_string(), "gpt-6-luna".to_string()],
        "a non-posture flag and its value must survive"
    );
    assert_eq!(
        dropped,
        vec![
            "--ask-for-approval=never".to_string(),
            "--sandbox=danger-full-access".to_string()
        ]
    );

    // A trailing posture flag with no value must not panic.
    let (kept, dropped) = split_posture_flags("codex", vec!["--sandbox".into()]);
    assert!(kept.is_empty());
    assert_eq!(dropped, vec!["--sandbox".to_string()]);

    // Per-vendor posture vocabularies, and a vendor with none.
    let (kept, dropped) = split_posture_flags(
        "claude",
        vec![
            "--permission-mode".into(),
            "bypassPermissions".into(),
            "--verbose".into(),
        ],
    );
    assert_eq!(kept, vec!["--verbose".to_string()]);
    assert_eq!(dropped.len(), 2);

    let (kept, dropped) =
        split_posture_flags("antigravity", vec!["--dangerously-skip-permissions".into()]);
    assert!(kept.is_empty());
    assert_eq!(dropped.len(), 1);

    let (kept, dropped) = split_posture_flags("unknown", vec!["--sandbox".into(), "x".into()]);
    assert_eq!(kept.len(), 2, "an unknown vendor keeps everything");
    assert!(dropped.is_empty());
}

/// BUG-1698 / TASK-1558: every `aida agent new claude` launch stopped on Claude Code's project-MCP
/// trust modal because `.mcp.json` is repository content this machine never approved. Both the
/// default `off` surface and the opt-in `aida` surface close that gate with `--strict-mcp-config`,
/// so nothing from `.mcp.json` is consulted and a checkout cannot smuggle a command in under the
/// name `aida`. `native` deliberately injects nothing.
// trace:BUG-1698 | ai:claude
// trace:TASK-1558 | ai:claude
#[test]
fn claude_mcp_flags_per_surface_close_the_trust_gate_without_trusting_the_repo() {
    use crate::session::AgentMcpSurface;

    // Default (TASK-1558): no MCP at all, so the `aida` CLI is the surface. The trust gate is
    // still closed, because --strict-mcp-config means .mcp.json is never consulted.
    assert_eq!(AgentMcpSurface::default(), AgentMcpSurface::Off);
    assert_eq!(
        session::claude_mcp_flags(AgentMcpSurface::Off),
        vec!["--strict-mcp-config".to_string()]
    );

    // Opt-in: AIDA's OWN definition, built in code. The command is `aida mcp-serve` regardless of
    // what any repository claims a server named `aida` should run.
    let flags = session::claude_mcp_flags(AgentMcpSurface::Aida);
    assert_eq!(flags.len(), 3, "{flags:?}");
    assert_eq!(flags[0], "--mcp-config");
    assert_eq!(
        flags[2], "--strict-mcp-config",
        "nothing from .mcp.json may be loaded"
    );
    let parsed: serde_json::Value = serde_json::from_str(&flags[1]).unwrap();
    assert_eq!(parsed["mcpServers"]["aida"]["command"], "aida");
    assert_eq!(parsed["mcpServers"]["aida"]["args"][0], "mcp-serve");
    assert_eq!(
        parsed["mcpServers"].as_object().unwrap().len(),
        1,
        "only AIDA's server is vouched for"
    );

    // Native: AIDA injects nothing and the vendor's own configuration applies.
    assert!(session::claude_mcp_flags(AgentMcpSurface::Native).is_empty());
}

/// TASK-1558 AC3: an unrecognised `[agents] mcp` value fails the launch naming the key, the bad
/// value and the accepted set — it must not silently fall back to a default.
// trace:TASK-1558 | ai:claude
#[test]
fn agent_mcp_surface_parses_the_accepted_set_and_refuses_anything_else() {
    use crate::session::AgentMcpSurface;

    for (raw, expected) in [
        ("off", AgentMcpSurface::Off),
        ("OFF", AgentMcpSurface::Off),
        (" none ", AgentMcpSurface::Off),
        ("cli", AgentMcpSurface::Off),
        ("aida", AgentMcpSurface::Aida),
        ("native", AgentMcpSurface::Native),
        ("vendor", AgentMcpSurface::Native),
    ] {
        assert_eq!(
            AgentMcpSurface::parse(raw).unwrap(),
            expected,
            "parsing {raw:?}"
        );
    }

    let err = AgentMcpSurface::parse("true").expect_err("an unknown value must fail the launch");
    let rendered = format!("{err:#}");
    assert!(rendered.contains("[agents] mcp"), "{rendered}");
    assert!(rendered.contains("true"), "{rendered}");
    for accepted in ["off", "aida", "native"] {
        assert!(
            rendered.contains(accepted),
            "the error must name `{accepted}`: {rendered}"
        );
    }
}

/// BUG-1703: `aida agent stop` signalled a pid and printed success unconditionally. On 3 of 8
/// stops the registry pid was stale, the signal landed on nothing, and the real seat kept running
/// and kept its caller blocked. The terminator must report who survived so the caller can tell a
/// real stop from a no-op.
// trace:BUG-1703 | ai:claude
#[test]
fn terminate_reports_survivors_and_live_pids_tracks_real_processes() {
    // A pid that cannot be running.
    assert!(
        live_pids(&[u32::MAX]).is_empty(),
        "a nonexistent pid must never look alive"
    );

    // This test process is certainly alive.
    let me = std::process::id();
    assert_eq!(live_pids(&[me]), vec![me]);

    // A real child: alive, then terminated, then gone — and the terminator says so.
    let mut child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .expect("spawn sleep");
    let pid = child.id();
    assert_eq!(live_pids(&[pid]), vec![pid], "the child should be alive");

    let start = aida_core::liveness::process_start_identity(pid);
    let survivors = terminate_pids_with_grace(&[TerminateTarget::new(pid, start)], 0);
    assert!(
        survivors.is_empty(),
        "a plain `sleep` must not survive SIGTERM+SIGKILL: {survivors:?}"
    );
    let _ = child.wait();
    assert!(
        live_pids(&[pid]).is_empty(),
        "the child should be gone after termination"
    );

    // Terminating something already gone is a no-op that reports no survivors, which is what
    // lets `agent stop` distinguish "already gone" from "stopped it".
    assert!(terminate_pids_with_grace(&[TerminateTarget::new(u32::MAX, None)], 0).is_empty());
}

// trace:BUG-2124 | ai:antigravity
#[test]
fn is_contained_launch_detection() {
    // Claude with contained: true is contained
    let claude_contained = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "claude",
        binary: "claude",
        default_args: vec![],
        prompt_style: AgentPromptStyle::Positional,
        contained: true,
    };
    assert!(is_contained_launch(&claude_contained));

    // Claude with contained: false is uncontained
    let claude_uncontained = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "claude",
        binary: "claude",
        default_args: vec![],
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    assert!(!is_contained_launch(&claude_uncontained));

    // Codex is never contained even if contained field is true
    let codex_config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "codex",
        binary: "codex",
        default_args: vec![],
        prompt_style: AgentPromptStyle::Positional,
        contained: true,
    };
    assert!(!is_contained_launch(&codex_config));

    // Antigravity is never contained
    let agy_config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "antigravity",
        binary: "agy",
        default_args: vec![],
        prompt_style: AgentPromptStyle::Flag("--prompt-interactive"),
        contained: true,
    };
    assert!(!is_contained_launch(&agy_config));

    // Unknown agent type is never contained
    let unknown_config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "other",
        binary: "other",
        default_args: vec![],
        prompt_style: AgentPromptStyle::Positional,
        contained: true,
    };
    assert!(!is_contained_launch(&unknown_config));

    // agent_launch_env_inputs
    let plan = AgentLaunchPlan {
        project_root: std::env::temp_dir(),
        launch_cwd: std::env::temp_dir(),
        role: Some("implementer".into()),
        role_instance: RoleInstanceKind::Driver,
        seat: None,
        current_spec: None,
        name: "test-agent".into(),
        lease_id: None,
        native_session_id: None,
        resumed_from: None,
    };
    let contained_env = agent_launch_env_inputs(&claude_contained, &plan, None);
    assert!(contained_env
        .iter()
        .any(|(k, v)| *k == "AIDA_CONTAINED" && v == "1"));

    let uncontained_env = agent_launch_env_inputs(&claude_uncontained, &plan, None);
    assert!(!uncontained_env.iter().any(|(k, _)| *k == "AIDA_CONTAINED"));
}

// trace:BUG-2124 | ai:antigravity
#[test]
fn run_tracked_agent_contained_exports_aida_contained_and_uncontained_strips_it() {
    // Keep process-bound grants and ambient launch state out of sibling tests.
    // trace:BUG-2588 | ai:codex
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    std::fs::write(
        project.join(".aida/config.toml"),
        "store_path = \".aida-store\"\n",
    )
    .unwrap();
    let launcher = crate::current_user_id(None);
    let grant_id = crate::gate::seat_authority::test_support::mint_grant_for(
        &project,
        &launcher,
        "advisor",
        &["implementer"],
    );
    let fake_agent = tmp.path().join("agent");
    let env_out = tmp.path().join("env.txt");
    crate::test_exec::write_executable(
        &fake_agent,
        format!("#!/bin/sh\nenv | sort > '{}'\nexit 0\n", env_out.display(),),
    );
    let plan = AgentLaunchPlan {
        project_root: project.clone(),
        launch_cwd: project.clone(),
        role: Some("implementer".into()),
        role_instance: RoleInstanceKind::Driver,
        seat: None,
        current_spec: None,
        name: "test-agent".to_string(),
        lease_id: None,
        native_session_id: None,
        resumed_from: None,
    };
    let prompt_opts = AgentPromptOptions::new(None, false);

    // 1. Uncontained under a contained parent (ambient AIDA_CONTAINED=1) ->
    // refused before any spawn: containment is monotonic (STORY-2326).
    // trace:STORY-2326 | ai:claude
    {
        let _env = crate::test_env::EnvVarsGuard::apply(&[
            (
                crate::gate::seat_authority::GRANT_ENV,
                Some(grant_id.as_str()),
            ),
            ("AIDA_CONTAINED", Some("1")),
        ]);
        let config = AgentLaunchConfig {
            delegate_seats: Vec::new(),
            agent_type: "claude",
            binary: "claude",
            default_args: vec![
                "--permission-mode".to_string(),
                "bypassPermissions".to_string(),
            ],
            prompt_style: AgentPromptStyle::Positional,
            contained: false,
        };
        let prompt_args = agent_initial_prompt_args(&config, &plan, &prompt_opts);
        let err = run_tracked_agent(
            &fake_agent,
            &config,
            &plan,
            None,
            &prompt_args,
            None,
            false,
            false,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("refusing to launch it"),
            "{err:#}"
        );
        assert!(
            !env_out.exists(),
            "a refused launch must not spawn the child"
        );
    }

    // 2. Contained without ambient AIDA_CONTAINED -> exported in child
    {
        let _env = crate::test_env::EnvVarsGuard::apply(&[
            (
                crate::gate::seat_authority::GRANT_ENV,
                Some(grant_id.as_str()),
            ),
            ("AIDA_CONTAINED", None),
        ]);
        let config = AgentLaunchConfig {
            delegate_seats: Vec::new(),
            agent_type: "claude",
            binary: "claude",
            default_args: vec![],
            prompt_style: AgentPromptStyle::Positional,
            contained: true,
        };
        let prompt_args = agent_initial_prompt_args(&config, &plan, &prompt_opts);
        run_tracked_agent(
            &fake_agent,
            &config,
            &plan,
            None,
            &prompt_args,
            None,
            false,
            false,
        )
        .unwrap();
        let env_contents = std::fs::read_to_string(&env_out).unwrap();
        assert!(
            env_contents.lines().any(|l| l == "AIDA_CONTAINED=1"),
            "contained run_tracked_agent must export AIDA_CONTAINED=1: {env_contents}"
        );
    }
}

// trace:BUG-2124 | ai:antigravity
#[test]
fn agent_launch_env_inputs_contained_and_uncontained() {
    let plan = AgentLaunchPlan {
        project_root: std::path::PathBuf::from("/repo"),
        launch_cwd: std::path::PathBuf::from("/repo"),
        role: Some("implementer".into()),
        role_instance: RoleInstanceKind::Driver,
        seat: None,
        current_spec: None,
        name: "test-agent".to_string(),
        lease_id: None,
        native_session_id: None,
        resumed_from: None,
    };
    let uncontained_config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "claude",
        binary: "claude",
        default_args: vec![],
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    let inputs = agent_launch_env_inputs(&uncontained_config, &plan, None);
    assert!(
        !inputs.iter().any(|(k, _)| *k == "AIDA_CONTAINED"),
        "uncontained launch inputs must not include AIDA_CONTAINED"
    );

    let contained_config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "claude",
        binary: "claude",
        default_args: vec![],
        prompt_style: AgentPromptStyle::Positional,
        contained: true,
    };
    let inputs = agent_launch_env_inputs(&contained_config, &plan, None);
    assert!(
        inputs
            .iter()
            .any(|(k, v)| *k == "AIDA_CONTAINED" && v == "1"),
        "contained launch inputs must include AIDA_CONTAINED=1"
    );
}

// trace:BUG-2124 | ai:antigravity
#[test]
fn apply_agent_default_flags_sets_contained_flag_for_claude() {
    // Keep process-bound grants and ambient launch state out of sibling tests.
    // trace:BUG-2588 | ai:codex
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    // 1. Contained mode active
    std::fs::write(
        project.join(".aida/agents.toml"),
        "[agents]\ncontained = true\n",
    )
    .unwrap();
    let mut claude = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "claude",
        binary: "claude",
        default_args: Vec::new(),
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    apply_agent_default_flags(
        &mut claude,
        &project,
        AgentDefaultFlagOptions::new(true, Vec::new(), None),
        false,
    )
    .unwrap();
    assert!(claude.contained);

    let mut codex = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "codex",
        binary: "codex",
        default_args: Vec::new(),
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    // BUG-2144: a contained codex launch used to proceed marked uncontained;
    // per the advisor ruling on #2665 it is refused. trace:BUG-2144 | ai:claude
    apply_agent_default_flags(
        &mut codex,
        &project,
        AgentDefaultFlagOptions::new(true, Vec::new(), None),
        false,
    )
    .expect_err("a contained codex agent launch is refused");
    assert!(!codex.contained);

    // 2. Bypass mode active
    std::fs::write(
        project.join(".aida/agents.toml"),
        "[agents]\nbypass = true\n",
    )
    .unwrap();
    let mut claude_bypass = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "claude",
        binary: "claude",
        default_args: Vec::new(),
        prompt_style: AgentPromptStyle::Positional,
        contained: true,
    };
    apply_agent_default_flags(
        &mut claude_bypass,
        &project,
        AgentDefaultFlagOptions::new(true, Vec::new(), None),
        false,
    )
    .unwrap();
    assert!(!claude_bypass.contained);
}

// trace:BUG-2124 | ai:antigravity
#[test]
fn build_agent_new_bg_command_exports_when_contained_and_strips_when_uncontained() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().to_path_buf();
    std::fs::create_dir_all(project.join(".aida-store")).unwrap();

    let plan = AgentLaunchPlan {
        project_root: project.clone(),
        launch_cwd: project.clone(),
        role: None,
        role_instance: RoleInstanceKind::Driver,
        seat: None,
        current_spec: None,
        name: "test-bg-agent".to_string(),
        lease_id: None,
        native_session_id: None,
        resumed_from: None,
    };

    let fake_binary = std::path::Path::new("/bin/echo");

    // Contained Claude config
    let contained_config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "claude",
        binary: "claude",
        default_args: vec!["--settings=test.json".to_string()],
        prompt_style: AgentPromptStyle::Positional,
        contained: true,
    };
    let cmd_contained =
        build_agent_new_bg_command(fake_binary, &contained_config, &plan, &[], None).unwrap();
    let envs: Vec<(&std::ffi::OsStr, Option<&std::ffi::OsStr>)> =
        cmd_contained.get_envs().collect();
    assert!(
        envs.iter()
            .any(|(k, v)| *k == "AIDA_CONTAINED" && *v == Some(std::ffi::OsStr::new("1"))),
        "contained build_agent_new_bg_command must export AIDA_CONTAINED=1: {envs:?}"
    );

    // Uncontained Claude config (with --permission-mode bypass)
    let uncontained_config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "claude",
        binary: "claude",
        default_args: vec![
            "--settings=test.json".to_string(),
            "--permission-mode=bypass".to_string(),
        ],
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    let cmd_uncontained =
        build_agent_new_bg_command(fake_binary, &uncontained_config, &plan, &[], None).unwrap();
    let envs_uncontained: Vec<(&std::ffi::OsStr, Option<&std::ffi::OsStr>)> =
        cmd_uncontained.get_envs().collect();
    assert!(
        envs_uncontained
            .iter()
            .all(|(k, v)| *k != "AIDA_CONTAINED" || v.is_none()),
        "uncontained build_agent_new_bg_command must strip AIDA_CONTAINED: {envs_uncontained:?}"
    );
}

// trace:BUG-2124 | ai:antigravity
#[test]
fn uncontained_launchers_strip_inherited_aida_contained() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().to_path_buf();

    // trace:BUG-2389 | ai:codex
    let _ambient = crate::test_env::AmbientGuard::hermetic_and(
        &project,
        None,
        &[
            ("AIDA_HEADLESS_VENDOR", Some("claude")),
            ("AIDA_AGENT_CMD", Some("/bin/true")),
            ("AIDA_OS_WRAP", Some("0")),
            ("AIDA_CONTAINED", None),
        ],
    );

    // 1. phase_driver advisor
    let advisor_cmd = crate::phase_driver::build_phase_driver_advisor_command(
        &project,
        "claude",
        &[],
        &project.join("req"),
        &project.join("resp"),
        "CEILING",
        "10",
        session::HeadlessVendor::Claude,
        false,
    )
    .unwrap();
    assert!(
        advisor_cmd
            .get_envs()
            .any(|(k, v)| k == "AIDA_CONTAINED" && v.is_none()),
        "phase_driver advisor command must strip AIDA_CONTAINED"
    );

    // 2. phase_driver ci fix
    let ci_fix_cmd = crate::phase_driver_trait::build_phase_driver_ci_fix_command(
        &project,
        "claude",
        &[],
        "CEILING",
        "10",
        session::HeadlessVendor::Claude,
        false,
        "",
    )
    .unwrap();
    assert!(
        ci_fix_cmd
            .get_envs()
            .any(|(k, v)| k == "AIDA_CONTAINED" && v.is_none()),
        "phase_driver ci fix command must strip AIDA_CONTAINED"
    );

    // 3. burndown quiet
    let burndown_quiet_cmd = crate::burndown_run::build_burndown_quiet_command(
        crate::session::HeadlessVendor::Claude,
        "prompt",
        "mode",
        "",
        "CEILING",
        "10",
        false,
    )
    .unwrap();
    assert!(
        burndown_quiet_cmd
            .get_envs()
            .any(|(k, v)| k == "AIDA_CONTAINED" && v.is_none()),
        "burndown quiet command must strip AIDA_CONTAINED"
    );
    assert!(
        burndown_quiet_cmd
            .get_envs()
            .any(|(k, v)| k == "AIDA_SESSION_PURPOSE" && v.is_none()),
        "burndown quiet command must strip AIDA_SESSION_PURPOSE"
    );

    // 4. burndown verbose
    let burndown_verbose_cmd = crate::burndown_run::build_burndown_verbose_command(
        crate::session::HeadlessVendor::Claude,
        "prompt",
        "mode",
        "child-grant-id",
        "CEILING",
        "10",
        false,
    )
    .unwrap();
    assert!(
        burndown_verbose_cmd
            .get_envs()
            .any(|(k, v)| k == "AIDA_CONTAINED" && v.is_none()),
        "burndown verbose command must strip AIDA_CONTAINED"
    );
    assert!(
        burndown_verbose_cmd
            .get_envs()
            .any(|(k, v)| k == "AIDA_SESSION_PURPOSE" && v.is_none()),
        "burndown verbose command must strip AIDA_SESSION_PURPOSE"
    );

    // 5. autopilot intake
    let cfg = crate::intake::IntakeConfig::default();
    let intake_cmd = crate::autopilot_intake::build_autopilot_intake_command(
        crate::session::HeadlessVendor::Claude,
        "prompt",
        "mode",
        "child-grant-id",
        false,
        &[],
        &[],
        &cfg,
        "none",
        crate::backlog::RiskLevel::Low,
        None,
        false,
    )
    .unwrap();
    assert!(
        intake_cmd
            .get_envs()
            .any(|(k, v)| k == "AIDA_CONTAINED" && v.is_none()),
        "autopilot intake command must strip AIDA_CONTAINED"
    );
    assert!(
        intake_cmd
            .get_envs()
            .any(|(k, v)| k == "AIDA_SESSION_PURPOSE" && v.is_none()),
        "autopilot intake command must strip AIDA_SESSION_PURPOSE"
    );

    // 6. questions clarify
    let clarify_cmd = crate::questions::build_questions_clarify_command(
        crate::session::HeadlessVendor::Claude,
        "prompt",
        "child-grant-id",
        false,
    )
    .unwrap();
    assert!(
        clarify_cmd
            .get_envs()
            .any(|(k, v)| k == "AIDA_CONTAINED" && v.is_none()),
        "questions clarify command must strip AIDA_CONTAINED"
    );
    assert!(
        clarify_cmd
            .get_envs()
            .any(|(k, v)| k == "AIDA_SESSION_PURPOSE" && v.is_none()),
        "questions clarify command must strip AIDA_SESSION_PURPOSE"
    );

    // 7. compete judge
    let judge_cmd = crate::compete_cmd::build_compete_judge_command(
        &project,
        "claude",
        &[],
        crate::compete::JudgeVendor::Claude,
    )
    .unwrap();
    assert!(
        judge_cmd
            .get_envs()
            .any(|(k, v)| k == "AIDA_CONTAINED" && v.is_none()),
        "compete judge command must strip AIDA_CONTAINED"
    );

    // 8. compete arm
    let arm_cmd =
        crate::compete_cmd::build_compete_arm_command(&project, &project, "claude", &[], "claude")
            .unwrap();
    assert!(
        arm_cmd
            .get_envs()
            .any(|(k, v)| k == "AIDA_CONTAINED" && v.is_none()),
        "compete arm command must strip AIDA_CONTAINED"
    );
}

// trace:BUG-2006 | ai:antigravity
#[test]
fn apply_queue_work_contained_env_sets_and_removes() {
    let _guard = crate::test_env::EnvVarsGuard::snapshot(&["AIDA_CONTAINED"]);

    crate::queue_cmd::apply_queue_work_contained_env(true);
    assert_eq!(
        std::env::var("AIDA_CONTAINED").as_deref(),
        Ok("1"),
        "apply_queue_work_contained_env(true) must set AIDA_CONTAINED=1"
    );

    crate::queue_cmd::apply_queue_work_contained_env(false);
    assert!(
        std::env::var("AIDA_CONTAINED").is_err(),
        "apply_queue_work_contained_env(false) must remove AIDA_CONTAINED"
    );
}

/// BUG-2007 S1: codex rejects a repeated `--no-daemon`, so the injected copy
/// must not double an operator-supplied one (config default or extra flag).
// trace:BUG-2007 | ai:claude
#[test]
fn codex_fresh_launch_does_not_double_no_daemon() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let project = tmp.path().join("project");
    std::fs::create_dir_all(home.join(".aida")).unwrap();
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    std::fs::write(
        project.join(".aida/agents.toml"),
        "[agents.codex]\ndefault_flags = [\"--no-daemon\", \"--project-codex\"]\n",
    )
    .unwrap();
    // BUG-2394: an unset `[agents] mcp` is `aida` for Codex, so these launches
    // carry the aida MCP overrides. Pin CODEX_HOME to an empty dir so the
    // host's own ~/.codex servers never reach the expected argv.
    let codex_home = tmp.path().join("codex-home");
    let _home_guard = crate::test_env::EnvVarsGuard::set(&[
        ("AIDA_HOME", home.to_str().unwrap()),
        ("CODEX_HOME", codex_home.to_str().unwrap()),
    ]);

    let launcher = || AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "codex",
        binary: "codex",
        default_args: vec![CODEX_NO_DAEMON_FLAG.to_string()],
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };

    // Config default carries it.
    let mut from_config = launcher();
    apply_agent_default_flags(
        &mut from_config,
        &project,
        AgentDefaultFlagOptions::new(true, Vec::new(), None),
        false,
    )
    .unwrap();
    assert_eq!(
        from_config.default_args,
        vec![
            "--no-daemon",
            "--project-codex",
            "-c",
            "mcp_servers.aida.command=\"aida\"",
            "-c",
            "mcp_servers.aida.args=[\"mcp-serve\"]",
        ]
    );

    // `--extra-flag=--no-daemon` with config defaults skipped.
    let mut from_extra = launcher();
    apply_agent_default_flags(
        &mut from_extra,
        &project,
        AgentDefaultFlagOptions::new(false, vec!["--no-daemon".to_string()], None),
        false,
    )
    .unwrap();
    assert_eq!(from_extra.default_args, vec!["--no-daemon"]);

    // Fresh launch with nothing extra still gets exactly one injected copy.
    let mut plain = launcher();
    apply_agent_default_flags(
        &mut plain,
        &project,
        AgentDefaultFlagOptions::new(false, Vec::new(), None),
        false,
    )
    .unwrap();
    assert_eq!(plain.default_args, vec!["--no-daemon"]);
}

// trace:BUG-2007 | ai:claude
#[test]
fn codex_resume_carries_exactly_one_no_daemon() {
    let args = agent_resume_args("codex", "sid-1", "read context").unwrap();
    assert_eq!(
        args.iter().filter(|a| *a == CODEX_NO_DAEMON_FLAG).count(),
        1,
        "{args:?}"
    );
    // A resume argv that already carries the flag is collapsed, not doubled.
    let mut resume = vec![
        "resume".to_string(),
        "sid-1".to_string(),
        "--no-daemon".to_string(),
        "--no-daemon".to_string(),
    ];
    dedupe_codex_no_daemon("codex", &mut resume);
    assert_eq!(resume, vec!["resume", "sid-1", "--no-daemon"]);
    // Other agents' argv is never touched.
    let mut claude = vec!["--no-daemon".to_string(), "--no-daemon".to_string()];
    dedupe_codex_no_daemon("claude", &mut claude);
    assert_eq!(claude.len(), 2);
}

// trace:TASK-B6B1278890774EF993D2EBC327862470-117 | ai:codex
#[test]
fn task_117_agent_list_and_aliases_keep_their_flags_and_avoid_launch_rewrite() {
    for name in ["list", "ls", "status"] {
        for flag in ["--all", "--stale", "--ended"] {
            let args: Vec<String> = ["aida", "agent", name, flag]
                .into_iter()
                .map(str::to_owned)
                .collect();
            let rewritten = crate::rewrite_agent_default_new(&args);
            assert_eq!(rewritten, args, "listing must never turn into agent new");
            let cli = crate::TEST_CLI.try_parse_from(rewritten).unwrap();
            let parsed = &cli
                .command
                .registered::<crate::agent_launch::AgentArgs>()
                .inner;
            let (all, stale, ended) = match parsed {
                AgentCommand::List {
                    all, stale, ended, ..
                } if name != "status" => (*all, *stale, *ended),
                AgentCommand::Status { all, stale, ended } if name == "status" => {
                    (*all, *stale, *ended)
                }
                other => panic!("wrong command for {name}: {other:?}"),
            };
            assert_eq!(
                (all, stale, ended),
                (flag == "--all", flag == "--stale", flag == "--ended")
            );
        }
    }
    let args: Vec<String> = ["aida", "agent", "list-roles", "--json"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let cli = crate::TEST_CLI
        .try_parse_from(crate::rewrite_agent_default_new(&args))
        .unwrap();
    assert!(matches!(
        cli.command
            .registered::<crate::agent_launch::AgentArgs>()
            .inner,
        AgentCommand::ListRoles { json: true }
    ));
    let mut command = crate::TEST_CLI.built_command();
    command.build();
    let agent = command.find_subcommand("agent").unwrap();
    assert!(agent.get_subcommands().any(|sub| sub.get_name() == "list"));
    assert!(!agent.get_subcommands().any(|sub| sub.get_name() == "ls"));
    let list = agent.find_subcommand("list").unwrap();
    assert!(list.get_visible_aliases().any(|alias| alias == "ls"));
}

// trace:BUG-2387 | ai:codex
#[test]
fn codex_derisk_agent_argv_expands_workflow_after_context_preamble() {
    let tmp = TempDir::new().unwrap();
    let plan =
        prepare_agent_launch_dry(tmp.path(), Some("advisor".into()), None, "codex", None).unwrap();
    let launch = derisk_launch_request("BUG-2387");
    let options = AgentPromptOptions::new(Some(launch.prompt.clone()), false);
    for vendor in ["codex", "claude"] {
        let config = AgentLaunchConfig {
            delegate_seats: Vec::new(),
            agent_type: vendor,
            binary: vendor,
            default_args: Vec::new(),
            prompt_style: AgentPromptStyle::Positional,
            contained: false,
        };
        let args = agent_initial_prompt_args(&config, &plan, &options);
        assert_eq!(args.len(), 1);
        let body = &args[0];
        if vendor == "claude" {
            assert_eq!(body, &launch.prompt);
        } else {
            assert!(body.starts_with("Read your AIDA launch context first:"));
            assert!(body.contains("cat \"$AIDA_AGENT_CONTEXT_FILE\""));
            assert!(body.contains("# De-risk a Supervised Spec"));
            assert!(body.contains("decision risk"));
            assert!(body.contains("Codex prompt arguments: `BUG-2387`"));
            assert!(!body.lines().any(|line| line.starts_with("/aida-")));
            assert!(body.ends_with("Do not implement the spec."));
            assert!(render_agent_show_prompt(&options, &args).contains(body));
        }
    }
    let guided = guided_review_launch_request("BUG-2387");
    let config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "codex",
        binary: "codex",
        default_args: Vec::new(),
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    let args = agent_initial_prompt_args(
        &config,
        &plan,
        &AgentPromptOptions::new(Some(guided.prompt.clone()), false),
    );
    assert_eq!(args, vec![guided.prompt]);
}

// Every `aida agent` subcommand, hidden ones included, passes through the
// bare-agent rewrite: `aida agent wake arm <agent>` (the manual-arm command
// mail-wake failures print) was turned into `agent new wake` and exited 2.
// trace:STORY-2256 | ai:claude
#[test]
fn story_2256_every_agent_subcommand_passes_the_default_new_rewrite() {
    let mut command = crate::TEST_CLI.built_command();
    command.build();
    let agent = command.find_subcommand("agent").unwrap();
    for sub in agent.get_subcommands() {
        let mut names = vec![sub.get_name().to_string()];
        names.extend(sub.get_all_aliases().map(str::to_owned));
        for name in names {
            let args: Vec<String> = ["aida", "agent", &name]
                .into_iter()
                .map(str::to_owned)
                .collect();
            assert_eq!(
                crate::rewrite_agent_default_new(&args),
                args,
                "`aida agent {name}` must not be rewritten to `agent new`"
            );
        }
    }
    let args: Vec<String> = ["aida", "agent", "wake", "arm", "codex-agent-05"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let cli = crate::TEST_CLI
        .try_parse_from(crate::rewrite_agent_default_new(&args))
        .unwrap();
    assert!(matches!(
        &cli.command
            .registered::<crate::agent_launch::AgentArgs>()
            .inner,
        AgentCommand::Wake { .. }
    ));
}

// trace:STORY-2765 | ai:codex
#[test]
fn story_2765_direct_track_admission_precedes_setup() {
    let _env = crate::test_env::EnvVarsGuard::set(&[("AIDA_TRACK", "main")]);
    let tmp = TempDir::new().unwrap();
    let storage = crate::test_env::home_fixture_storage(tmp.path().join(".aida-store"));
    let mut req = Requirement::new("track admission".into(), String::new());
    req.spec_id = Some("STORY-2765".into());
    req.status = RequirementStatus::Approved;
    req.tags.insert("track:integration".into());
    let mut store = aida_core::RequirementsStore::default();
    store.requirements.push(req);
    storage.save(&store).unwrap();
    for background in [false, true] {
        let error = crate::agent_launch::preflight_agent_new_track(
            tmp.path(),
            Some("implementer"),
            Some("STORY-2765"),
            false,
            background,
        )
        .unwrap_err();
        assert!(error.to_string().contains("set AIDA_TRACK=integration"));
    }
    for (role, resume) in [("reviewer", false), ("implementer", true)] {
        crate::agent_launch::preflight_agent_new_track(
            tmp.path(),
            Some(role),
            Some("STORY-2765"),
            resume,
            false,
        )
        .unwrap();
    }
    assert_eq!(
        storage.load().unwrap().requirements[0].status,
        RequirementStatus::Approved
    );
    drop(_env);
    let _matching = crate::test_env::EnvVarsGuard::set(&[("AIDA_TRACK", "integration")]);
    crate::agent_launch::preflight_agent_new_track(
        tmp.path(),
        None,
        Some("STORY-2765"),
        false,
        true,
    )
    .unwrap();
    store.requirements[0].tags.insert("track:main".into());
    storage.save(&store).unwrap();
    let error = crate::agent_launch::preflight_agent_new_track(
        tmp.path(),
        None,
        Some("STORY-2765"),
        false,
        false,
    )
    .unwrap_err();
    assert!(error
        .to_string()
        .contains("tagged for several tracks (integration, main)"));
}

/// A scope that is not a stored spec (PR-N, ad-hoc) has no track tags, so the
/// preflight admits the implementer launch instead of refusing it as unknown.
// trace:STORY-2765 | ai:claude
#[test]
fn story_2765_track_preflight_skips_scopes_that_are_not_stored_specs() {
    let _env = crate::test_env::EnvVarsGuard::set(&[("AIDA_TRACK", "main")]);
    let tmp = TempDir::new().unwrap();
    let storage = crate::test_env::home_fixture_storage(tmp.path().join(".aida-store"));
    let mut req = Requirement::new("track admission".into(), String::new());
    req.spec_id = Some("STORY-2765".into());
    req.status = RequirementStatus::Approved;
    req.tags.insert("track:integration".into());
    let mut store = aida_core::RequirementsStore::default();
    store.requirements.push(req);
    storage.save(&store).unwrap();
    for scope in ["PR-4005", "ad-hoc-cleanup"] {
        for background in [false, true] {
            crate::agent_launch::preflight_agent_new_track(
                tmp.path(),
                Some("implementer"),
                Some(scope),
                false,
                background,
            )
            .unwrap();
        }
    }
    // The stored foreign-track spec is still refused from the same store.
    crate::agent_launch::preflight_agent_new_track(
        tmp.path(),
        Some("implementer"),
        Some("STORY-2765"),
        false,
        false,
    )
    .unwrap_err();
}

/// With no store on disk the preflight is read-only: it admits the launch
/// (no track constraint) and creates nothing under the project root.
// trace:STORY-2765 | ai:claude
#[test]
fn story_2765_track_preflight_never_creates_a_missing_store() {
    let _env = crate::test_env::EnvVarsGuard::set(&[("AIDA_TRACK", "main")]);
    let tmp = TempDir::new().unwrap();
    for background in [false, true] {
        crate::agent_launch::preflight_agent_new_track(
            tmp.path(),
            Some("implementer"),
            Some("STORY-2765"),
            false,
            background,
        )
        .unwrap();
    }
    assert!(!tmp.path().join(".aida-store").exists());
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
}

/// Every path under `root` except git internals and the store itself: a
/// refused launch must leave no handle, lease, session or worktree behind.
// trace:STORY-2765 | ai:claude
fn story_2765_launch_footprint(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    fn walk(dir: &std::path::Path, root: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let rel = path.strip_prefix(root).unwrap().to_path_buf();
            if rel.ends_with(".git") || rel.ends_with(".aida-store") {
                continue;
            }
            out.push(rel);
            if path.is_dir() {
                walk(&path, root, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

/// Drive the real foreground and `--bg` entry points. The invalid build
/// profile makes the pre-consent binary check fail, so a track admission that
/// moved after consent (or was deleted) surfaces as a different error.
// trace:STORY-2765 | ai:claude
#[test]
fn story_2765_entry_points_refuse_foreign_track_before_consent_and_setup() {
    // Keep process-bound grants and ambient launch state out of sibling tests.
    // trace:BUG-2588 | ai:codex
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("project");
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    // A minted advisor grant, so the delegation preflight that precedes track
    // admission passes whatever grant the test runner's own env carries.
    let _ambient = crate::test_env::AmbientGuard::hermetic_with_seat_and(
        &project,
        "advisor",
        &["implementer", "reviewer"],
        &[
            ("AIDA_TRACK", Some("main")),
            ("AIDA_BUILD_PROFILE", Some("invalid-for-test")),
        ],
    );
    assert!(crate::aida_bin::process().is_err());
    assert!(crate::test_git::git_command()
        .args(["init", "-q", "-b", "main"])
        .arg(&project)
        .status()
        .unwrap()
        .success());
    std::fs::write(
        project.join(".aida/config.toml"),
        "store_path = \".aida-store\"\n",
    )
    .unwrap();
    let storage = crate::test_env::home_fixture_storage(project.join(".aida-store"));
    let mut req = Requirement::new("track admission".into(), String::new());
    req.spec_id = Some("STORY-2765".into());
    req.status = RequirementStatus::Approved;
    req.tags.insert("track:integration".into());
    let mut store = aida_core::RequirementsStore::default();
    store.requirements.push(req);
    storage.save(&store).unwrap();

    let launch = |background: bool, role: &str, resume: AgentResumeOptions| {
        let launch = if background {
            agent_new_bg_dispatch
        } else {
            agent_new_with_config
        };
        launch(
            AgentLaunchConfig {
                delegate_seats: Vec::new(),
                agent_type: "claude",
                binary: "/usr/bin/true",
                default_args: vec!["--permission-mode".into(), "bypassPermissions".into()],
                prompt_style: AgentPromptStyle::Positional,
                contained: false,
            },
            Some(role.into()),
            Some("STORY-2765".into()),
            false,
            Some(&project),
            AgentContextOptions::new(false, false),
            false,
            false,
            false,
            false,
            AgentPromptOptions::new(Some("fresh work".into()), false),
            resume,
            AgentDefaultFlagOptions::new(false, Vec::new(), None),
            Some("story-2765-launch".into()),
            None,
            false,
        )
        .unwrap_err()
        .to_string()
    };

    for background in [false, true] {
        let before = story_2765_launch_footprint(tmp.path());
        // A fresh implementer launch is refused on track, ahead of the
        // pre-consent binary check and of every resource setup step.
        let error = launch(
            background,
            "implementer",
            AgentResumeOptions::new(true, None, false, true),
        );
        assert!(error.contains("set AIDA_TRACK=integration"), "{error}");
        assert_eq!(story_2765_launch_footprint(tmp.path()), before);
        assert_eq!(
            storage.load().unwrap().requirements[0].status,
            RequirementStatus::Approved
        );
        // Review and explicit-resume launches keep their existing admission:
        // they pass the track check and stop at the later binary check.
        for (role, resume) in [
            ("reviewer", AgentResumeOptions::new(true, None, false, true)),
            (
                "implementer",
                AgentResumeOptions::new(false, Some("latest".into()), false, false),
            ),
        ] {
            let error = launch(background, role, resume);
            assert!(!error.contains("AIDA_TRACK"), "{role}: {error}");
        }
    }
}

// STORY-2745 review F2: both background launch shapes carry `--seat` into
// the worker's environment (`AIDA_ROTATION_SEAT`), and a seatless launch
// never passes a seat through.
// trace:STORY-2745 | ai:claude
#[test]
fn story2745_background_workers_carry_the_named_seat() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().to_path_buf();
    std::fs::create_dir_all(project.join(".aida-store")).unwrap();
    let plan = |seat: Option<&str>| AgentLaunchPlan {
        project_root: project.clone(),
        launch_cwd: project.clone(),
        role: None,
        role_instance: RoleInstanceKind::Driver,
        seat: seat.map(str::to_string),
        current_spec: None,
        name: "integ-7".to_string(),
        lease_id: None,
        native_session_id: None,
        resumed_from: None,
    };
    let seat_of = |envs: Vec<(String, Option<String>)>| {
        envs.into_iter()
            .find(|(k, _)| k == crate::agent_rotation::SEAT_ENV)
            .and_then(|(_, v)| v)
    };
    let binary = std::path::Path::new("/bin/echo");

    // `claude --bg`.
    let claude = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "claude",
        binary: "claude",
        default_args: Vec::new(),
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    let claude_env = |seat| {
        build_agent_new_bg_command(binary, &claude, &plan(seat), &[], None)
            .unwrap()
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        seat_of(claude_env(Some("integration"))).as_deref(),
        Some("integration")
    );
    assert_eq!(seat_of(claude_env(None)), None);

    // The detached Codex worker (`aida agent new codex --bg`).
    let codex = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "codex",
        binary: "codex",
        default_args: Vec::new(),
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    let codex_env = |seat| {
        crate::agent_launch::agent_codex_background::test_worker_env(binary, &codex, &plan(seat))
            .unwrap()
            .into_iter()
            .map(|(k, v)| (k, Some(v)))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        seat_of(codex_env(Some("integration"))).as_deref(),
        Some("integration")
    );
    assert_eq!(seat_of(codex_env(None)), None);
}

// The detached Codex supervisor's init carries the seat to the worker's
// registry row.
// trace:STORY-2745 | ai:claude
#[test]
fn story2745_codex_supervisor_init_carries_the_seat() {
    let src = include_str!("../agent_codex_background.rs");
    let register = src
        .split("agent_registry::register_detached_worker(")
        .nth(1)
        .unwrap();
    let register = &register[..register.find("})").unwrap()];
    assert!(register.contains("seat: init.seat.clone()"), "{register}");
    let init = src.split("let init = SupervisorInit {").nth(1).unwrap();
    assert!(init[..init.find("};").unwrap()].contains("seat: plan.seat.clone()"));
}

// trace:TASK-4292 | ai:codex
#[test]
fn task_4292_scoped_launch_and_refusals() {
    task_4292_launch_fixture(None);
}

macro_rules! audit_case {
    ($name:ident, $sink:literal) => {
        #[test]
        fn $name() {
            task_4292_launch_fixture(Some($sink));
        }
    };
}
audit_case!(task_4292_audit_refuses_launch, "directory");
audit_case!(task_4292_audit_refuses_linked_log, "linked log");
audit_case!(task_4292_audit_refuses_linked_metadata, "linked metadata");
audit_case!(task_4292_audit_refuses_replaced_log, "replaced log");
audit_case!(task_4292_audit_requires_readback, "unreadable record");

#[test]
fn task_4292_failed_spawn_is_audited() {
    task_4292_launch_fixture(Some("failed to spawn"));
}
macro_rules! bug_2908_case {
    ($test:ident, $questions:literal, $declines:literal, $left_out:literal) => {
        #[test]
        fn $test() {
            if let Some(output) = crate::test_env::run_path_isolated_test_output() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                for (line, count) in [
                    ("You can start this one session", $questions),
                    ("Nothing was started.", $declines),
                    (
                        "Left out of this start: --dangerously-skip-permissions",
                        $left_out,
                    ),
                ] {
                    assert_eq!(stderr.matches(line).count(), count, "{stderr}");
                }
                if $declines > 0 {
                    assert!(!stderr.contains("no --role given"), "{stderr}");
                }
                // trace:STORY-HOME-1053 | ai:claude
                let warned = stderr.contains("warning: running without AIDA containment");
                if stringify!($test).ends_with("_start") {
                    assert!(warned, "{stderr}");
                }
                return;
            }
            task_4292_launch_fixture(Some(stringify!($test)));
        }
    };
}
bug_2908_case!(bug_2908_confirm, 1, 0, 0);
bug_2908_case!(bug_2908_home_flags, 1, 0, 1);
bug_2908_case!(bug_2908_project_flags, 1, 0, 1);
bug_2908_case!(bug_2908_explicit, 0, 0, 1);
bug_2908_case!(bug_2908_containment_off, 0, 0, 0);
bug_2908_case!(bug_2908_declines, 4, 3, 0);
bug_2908_case!(bug_2908_refusals, 0, 0, 0);
// trace:BUG-2953 | ai:claude
bug_2908_case!(bug_2953_aida_ancestor_named, 0, 0, 0);
bug_2908_case!(bug_2953_aida_ancestor_still_refused, 0, 0, 0);
// trace:STORY-HOME-1053 | ai:claude
bug_2908_case!(story_home_1053_config_start, 0, 0, 1);
bug_2908_case!(story_home_1053_config_refusals, 0, 0, 0);
bug_2908_case!(story_home_1053_menu_start, 0, 0, 1);
bug_2908_case!(story_home_1053_unreadable_policy, 1, 0, 1);
// trace:STORY-4076 | ai:claude
bug_2908_case!(story_4076_empty_marker_question, 1, 0, 1);
bug_2908_case!(story_4076_stale_marker_question, 1, 0, 1);
bug_2908_case!(story_home_1053_foreground_lost_mid_lookup, 0, 0, 0);
/// Publish `antigravity = "none"` on origin/main and return that commit.
fn story_home_1053_publish(root: &std::path::Path) -> String {
    let git = |args: &[&str]| {
        let out = crate::test_git::git_command()
            .arg("-C")
            .arg(root)
            .args(["-c", "user.name=t", "-c", "user.email=t@localhost"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    let config = root.join(".aida/config.toml");
    let body = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        format!("{body}[contained.vendors]\nantigravity = \"none\"\n"),
    )
    .unwrap();
    git(&["add", ".aida/config.toml"]);
    git(&["commit", "-q", "--no-verify", "-m", "operator choice"]);
    git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(&["remote", "add", "origin", "/nonexistent/aida-origin"]);
    git(&[
        "symbolic-ref",
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/main",
    ]);
    git(&["rev-parse", "refs/remotes/origin/main"])
}
fn task_4292_launch_fixture(failure: Option<&str>) {
    use crate::agent_launch::{handle_agent_command, AgentArgs};
    use crate::gate::seat_authority::{GRANT_ENV, TASK_4292_TERMINAL};
    use std::{fs, os::fd::AsRawFd};
    // trace:BUG-2842 | ai:codex
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    // trace:TASK-4419 | ai:claude
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let bug = failure.filter(|case| {
        ["bug_2908_", "bug_2953_", "story_home_1053_", "story_4076_"]
            .iter()
            .any(|prefix| case.starts_with(prefix))
    });
    let failure = failure.filter(|_| bug.is_none());
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("project");
    let config = root.join(".aida/agents.toml");
    let knob = "[agents]\ncontained = true\n";
    crate::test_env::write_project_config_fixture(&root, "store_path = \".aida-store\"\n");
    crate::test_env_base::write_launch_profile_fixture(&root);
    fs::write(&config, knob).unwrap();
    crate::test_git::commit_fixture(&root);
    if bug
        .is_some_and(|case| case.starts_with("story_home_1053_") || case.starts_with("story_4076_"))
    {
        let origin = story_home_1053_publish(&root);
        // The published policy blob is gone: the strict read fails.
        // trace:STORY-HOME-1053 | ai:claude
        if bug == Some("story_home_1053_unreadable_policy") {
            let git = |args: &[&str]| {
                let out = crate::test_git::git_command()
                    .arg("-C")
                    .arg(&root)
                    .args(args)
                    .output();
                String::from_utf8(out.unwrap().stdout).unwrap()
            };
            // Local HEAD moves on, so only the published blob goes missing.
            let local = root.join(".aida/config.toml");
            let body = fs::read_to_string(&local).unwrap();
            fs::write(&local, format!("{body}# local\n")).unwrap();
            git(&[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@localhost",
                "commit",
                "-qam",
                "local",
            ]);
            let blob = git(&["rev-parse", &format!("{origin}:.aida/config.toml")]);
            let (dir, file) = blob.trim().split_at(2);
            fs::remove_file(root.join(".git/objects").join(dir).join(file)).unwrap();
            assert!(crate::agent_config::trusted_agy_uncontained_consent(&root).is_err());
        }
    }
    std::env::set_current_dir(&root).unwrap();
    let store_path = root.join(".aida-store");
    let storage = crate::test_env::home_fixture_storage(&store_path);
    let mut req = Requirement::new("scoped fake agent".into(), String::new());
    req.spec_id = Some("TASK-4292".into());
    req.status = RequirementStatus::Approved;
    let mut store = aida_core::RequirementsStore::default();
    store.requirements.push(req);
    storage.save(&store).unwrap();
    fs::create_dir_all(store_path.join("registry")).unwrap();
    let team = "[members]\nqueue-handle = ['advisor', 'implementer']\n";
    fs::write(store_path.join("registry/team.toml"), team).unwrap();
    let vendor = aida_core::vendors::AGY_EXECUTABLE;
    let binary = tmp.path().join(vendor);
    let ran = tmp.path().join("ran");
    let exe = crate::aida_bin::running_executable_fallback();
    let script = match failure {
        Some("failed to spawn") => "#!/missing-interpret-task-4292\n".to_string(),
        _ if bug.is_some() => format!(
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 1.0; exit; fi\nprintf '%s\\n' launch \"$@\" >> '{}'\n{}",
            ran.display(),
            if bug == Some("bug_2908_containment_off") { String::new() } else {
                format!("'{}' task_4292_child_gate --ignored --nocapture && echo verified >> '{}'\n", exe.display(), ran.display())
            },
        ),
        _ => format!(
            "#!/bin/sh\n: > '{}'\nif [ \"$1\" = --version ]; then echo 1.0; exit; fi\nexec '{}' task_4292_child_gate --ignored --nocapture\n",
            ran.display(), exe.display(),
        ),
    };
    crate::test_exec::write_executable(&binary, script);
    let mut ambient = crate::test_env::AmbientGuard::hermetic(&root, None);
    ambient.set_terminal(true);
    ambient.set_key("USER", "operator");
    ambient.set_key("AIDA_USER", "queue-handle");
    let env = aida_core::exec_context::Environment::capture();
    let path = env.var("PATH").unwrap();
    ambient.set_key("PATH", format!("{}:{path}", tmp.path().display()));
    let launch = |args: &[&str]| -> Result<()> {
        let role = ["--role", "implementer"];
        let argv = ["aida", "agent", "new", vendor]
            .into_iter()
            .chain(
                role.into_iter()
                    .filter(|_| bug != Some("bug_2908_declines")),
            )
            .chain([
                "--spec",
                "TASK-4292",
                "--no-context",
                "--no-prompt",
                "--no-title",
            ])
            .chain(args.iter().copied());
        let cli = crate::TEST_CLI.try_parse_from(argv)?;
        handle_agent_command(&cli.command.registered::<AgentArgs>().inner)
    };
    type ObservedProcess = (u32, String, Vec<String>, Option<String>);
    fn process(parent: u32, name: &str, cmd: &str) -> ObservedProcess {
        let argv = cmd.split_whitespace().map(str::to_owned).collect();
        (parent, name.into(), argv, None)
    }
    fn plain(pid: u32) -> Option<ObservedProcess> {
        Some(match pid {
            4 => process(3, "aida", "aida"),
            3 => process(6, "bash", "bash"),
            6 => process(7, "tmux", "tmux new-session -s aida-x"),
            7 => process(1, "terminal", "terminal --cwd /home/joe/ai/aida"),
            1 => process(0, "init", "init"),
            _ => return None,
        })
    }
    TASK_4292_TERMINAL.set(Some((3, true, plain, Some("uncontained"))));
    let opt_in = ["--uncontained"];
    let refused = |args: &[&str], needle: &str| {
        let error = launch(args).unwrap_err().to_string();
        assert!(error.contains(needle), "{error}");
        assert!(!ran.exists());
        assert!(list_leases(&root).is_empty());
        assert!(agent_registry::load_entries(&root).is_empty());
        error
    };
    let mut expected_config = knob.to_owned();
    if failure.is_none() && bug.is_none() {
        fn parent(pid: u32, next: u32, name: &str, cmd: &str) -> Option<ObservedProcess> {
            if pid == 3 {
                Some(process(next, name, cmd))
            } else {
                plain(pid)
            }
        }
        for observe in [
            (|_| None) as fn(_) -> _,
            |pid| parent(pid, 4, "bash", "bash"),
            |pid| parent(pid, 1, "bash", "bash --norc -e /bin/aida_runme.sh"),
            |pid| parent(pid, 1, "python3", "python3 -u aida_runner.py"),
            |pid| parent(pid, 1, "python3.12", "python3.12 -u aida_runner.py"),
            |pid| parent(pid, 1, "bash", "bash -c aida_runme.sh"),
            |pid| parent(pid, 1, "bash", "bash --unknown x"),
            |pid| parent(pid, 1, "python3", "python3 -m aida_runner"),
            |pid| parent(pid, 1, "codex", "codex"),
            |pid| parent(pid, 1, "worker", "/bin/aida"),
            |pid| parent(pid, 1, "aida-deputy-shell", "worker"),
        ] {
            TASK_4292_TERMINAL.set(Some((3, true, observe, Some("uncontained"))));
            refused(&opt_in, "plain terminal");
        }
        for (leader, foreground) in [(2, true), (3, false)] {
            TASK_4292_TERMINAL.set(Some((leader, foreground, plain, Some("uncontained"))));
            refused(&opt_in, "plain terminal");
        }
        for answer in [Some("yes"), Some(""), None] {
            TASK_4292_TERMINAL.set(Some((3, true, plain, answer)));
            refused(&opt_in, "must be typed");
        }
        crate::gate::review_authority::with_pid_namespace(Some("42"), || {
            refused(&opt_in, "plain terminal");
        });
        launch(&[]).unwrap();
        assert!(!ran.exists());
        TASK_4292_TERMINAL.set(Some((3, true, plain, Some("uncontained"))));
        for flag in ["--resume=latest", "--bg"] {
            refused(&["--uncontained", flag], "cannot be used with");
        }
        refused(&[opt_in[0], "--extra-flag=--help"], "vendor passthrough");
        let vendor = aida_core::vendors::profile(aida_core::vendors::LaunchVendor::Agy);
        expected_config = format!(
            "{knob}[agents.{}]\ndefault_flags = ['--help']\n",
            vendor.launch_name
        );
        fs::write(&config, &expected_config).unwrap();
        for (key, value) in [
            ("AIDA_AGENT_NAME", "seated"),
            (GRANT_ENV, "invalid"),
            (crate::deputy::JOB_ENV, "job"),
            (crate::deputy_shell::JOB_ENV, "job"),
            ("AIDA_CONTAINED", "1"),
            ("AIDA_CONTAINED", "typo"),
            ("AIDA_HEADLESS", "1"),
        ] {
            ambient.set_key(key, value);
            refused(&opt_in, "plain terminal");
            if matches!(
                key,
                "AIDA_HEADLESS" | crate::deputy::JOB_ENV | crate::deputy_shell::JOB_ENV
            ) {
                assert!(!refused(&[], "--vendor claude").contains("--uncontained"));
            }
            ambient.unset_key(key);
        }
        fs::write(crate::events::events_path(&root), "{torn").unwrap();
        crate::events::TASK_4292_AFTER_APPEND.set(Some(|root, _| {
            let log = crate::events::events_path(root);
            let file = fs::OpenOptions::new().append(true).open(log).unwrap();
            std::io::Write::write_all(&mut &file, b"\n").unwrap();
        }));
    }
    let input = tmp.path().join("stdin");
    fs::write(&input, "yes\n").unwrap();
    let stdin = fs::File::open(input).unwrap();
    // SAFETY: this exact-test process owns stdin for its remaining lifetime.
    assert_eq!(unsafe { libc::dup2(stdin.as_raw_fd(), 0) }, 0);
    if let Some(case) = bug {
        let vendor = aida_core::vendors::LaunchVendor::Agy.as_str();
        let native = case == "bug_2908_containment_off";
        let flag = ["--dangerously-skip-permissions", "--help"][usize::from(native)];
        let table = format!("[agents.{vendor}]\ndefault_flags = ['{flag}']\n");
        let worktrees = || {
            std::process::Command::new("git")
                .args(["worktree", "list", "--porcelain"])
                .output()
                .unwrap()
        };
        let before = worktrees();
        let nothing_started = || {
            assert!(!ran.exists());
            assert!(list_leases(&root).is_empty());
            assert!(agent_registry::load_entries(&root).is_empty());
            assert!(!crate::events::events_path(&root).exists());
            let after = worktrees();
            assert!(before.status.success() && after.status.success());
            assert_eq!(after.stdout, before.stdout);
        };
        let terminal = |observe: fn(u32) -> Option<ObservedProcess>, answer| {
            TASK_4292_TERMINAL.set(Some((3, true, observe, answer)));
        };
        match case {
            "bug_2908_declines" => {
                for answer in [Some(""), Some("wrong"), None] {
                    terminal(plain, answer);
                    launch(&[]).unwrap();
                    nothing_started();
                }
                thread_local! { static CHECKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }
                terminal(
                    |pid| {
                        (pid != 4 || !CHECKED.replace(true))
                            .then(|| plain(pid))
                            .flatten()
                    },
                    Some("uncontained"),
                );
                refused(&[], "operator consent requires a plain terminal");
                nothing_started();
                return;
            }
            "bug_2908_refusals" => {
                for (key, needle) in [
                    ("AIDA_HEADLESS", "--vendor claude"),
                    (crate::deputy::JOB_ENV, "--vendor claude"),
                    (crate::deputy_shell::JOB_ENV, "--vendor claude"),
                    ("AIDA_CONTAINED", "this session is contained"),
                    (GRANT_ENV, "without an AIDA seat"),
                ] {
                    ambient.set_key(key, "1");
                    let error = refused(&[], needle);
                    assert!(!error.contains("--uncontained"));
                    if key == GRANT_ENV {
                        refused(&opt_in, needle);
                    }
                    ambient.unset_key(key);
                }
                terminal(
                    |pid| match pid {
                        3 => Some(process(1, "codex", "codex")),
                        _ => plain(pid),
                    },
                    Some("uncontained"),
                );
                refused(&[], "--vendor claude");
                terminal(plain, Some("uncontained"));
                for flag in [
                    "--extra-flag=--help",
                    "--resume=latest",
                    "--no-exec",
                    "--show-prompt",
                    "--show-context",
                    "--effort=high",
                ] {
                    refused(&[flag], "--vendor claude");
                }
                refused(&["--bg"], "background launch is unsupported");
                let effort = ["--uncontained", "--effort=high"];
                refused(&effort, "--effort cannot be combined");
                fs::remove_file(&config).unwrap();
                fs::create_dir(&config).unwrap();
                refused(&[], "reading agent defaults config");
                nothing_started();
                return;
            }
            // A terminal pane that an AIDA program (aida-herdr) started.
            // trace:BUG-2953 | ai:claude
            "bug_2953_aida_ancestor_named" | "bug_2953_aida_ancestor_still_refused" => {
                fn herdr(pid: u32) -> Option<ObservedProcess> {
                    Some(match pid {
                        3 => process(6, "bash", "bash"),
                        6 => process(7, "aida-herdr", "aida-herdr server --socket x"),
                        7 => process(1, "systemd", "systemd --user"),
                        _ => return plain(pid),
                    })
                }
                terminal(herdr, Some("uncontained"));
                let remedy =
                    "An AIDA program (aida-herdr) is in this terminal's process ancestry; \
                              run it from a terminal that program did not start.";
                let asked = refused(&[], "--vendor claude");
                let explicit = refused(&opt_in, "operator consent requires a plain terminal");
                nothing_started();
                if case == "bug_2953_aida_ancestor_named" {
                    assert!(asked.ends_with(&format!("\n{remedy}")), "{asked}");
                    assert!(explicit.ends_with(&format!("\n{remedy}")), "{explicit}");
                } else {
                    let error = crate::gate::seat_authority::terminal_operator(None).unwrap_err();
                    assert_eq!(
                        error.to_string(),
                        "operator consent requires a plain terminal"
                    );
                    terminal(plain, None);
                    crate::gate::seat_authority::terminal_operator(None).unwrap();
                }
                return;
            }
            // The committed choice in a terminal the operator check refuses.
            // trace:STORY-HOME-1053 | ai:claude
            "story_home_1053_config_start"
            | "story_home_1053_config_refusals"
            | "story_home_1053_menu_start" => {
                fn herdr(pid: u32) -> Option<ObservedProcess> {
                    match pid {
                        6 => Some(process(7, "aida-herdr", "aida-herdr server")),
                        _ => plain(pid),
                    }
                }
                // An explicit --uncontained still needs the operator check, pid namespace included.
                terminal(plain, Some("uncontained"));
                crate::gate::review_authority::with_pid_namespace(Some("42"), || {
                    refused(&opt_in, "plain terminal");
                });
                terminal(herdr, Some("uncontained"));
                if case == "story_home_1053_config_refusals" {
                    use crate::gate::seat_authority::{
                        interactive_operator_context, standing_consent_context, GRANT_FILE_ENV,
                    };
                    let env = aida_core::exec_context::Environment::capture;
                    assert!(standing_consent_context(&env(), false).is_ok());
                    // Terminal fds outside the terminal's foreground process
                    // group, or under no session leader, carry no standing
                    // consent. trace:STORY-4076 | ai:claude
                    for (leader, foreground) in [(3, false), (1, true)] {
                        TASK_4292_TERMINAL.set(Some((leader, foreground, herdr, None)));
                        assert!(standing_consent_context(&env(), false).is_err());
                        refused(&[], "--vendor claude");
                    }
                    terminal(herdr, Some("uncontained"));
                    // A herdr-ancestry marked lane is refused the committed
                    // choice, which it would otherwise use; only the marker
                    // input refuses it. trace:STORY-4076 | ai:claude
                    for marker in ["", "stale-lease"] {
                        let lane = crate::headless_background::LANE_MARKER_ENV;
                        ambient.set_key(lane, marker);
                        assert!(standing_consent_context(&env(), false).is_ok());
                        assert!(standing_consent_context(&env(), true).is_err());
                        refused(&[], "--vendor claude");
                        ambient.unset_key(lane);
                    }
                    for (key, needle) in [
                        (GRANT_FILE_ENV, "--vendor claude"),
                        ("AIDA_HEADLESS", "--vendor claude"),
                        (crate::deputy::JOB_ENV, "--vendor claude"),
                        (crate::deputy_shell::JOB_ENV, "--vendor claude"),
                        ("AIDA_AGENT_NAME", "--vendor claude"),
                        ("AIDA_CONTAINED", "this session is contained"),
                        (GRANT_ENV, "without an AIDA seat"),
                    ] {
                        ambient.set_key(key, "1");
                        assert!(standing_consent_context(&env(), false).is_err(), "{key}");
                        assert!(interactive_operator_context(&env()).is_err(), "{key}");
                        refused(&[], needle);
                        ambient.unset_key(key);
                    }
                    ambient.set_terminal(false);
                    refused(&[], "--vendor claude");
                    ambient.set_terminal(true);
                    refused(&["--bg"], "background launch is unsupported");
                    // The choice only in the user config and on the local
                    // branch (origin unpublished) stands in for nothing.
                    let home = crate::aida_home_dir().unwrap().join(".aida");
                    fs::create_dir_all(&home).unwrap();
                    let none = "[contained.vendors]\nantigravity = \"none\"\n";
                    fs::write(home.join("config.toml"), none).unwrap();
                    for args in [
                        ["symbolic-ref", "--delete", "refs/remotes/origin/HEAD"],
                        ["update-ref", "-d", "refs/remotes/origin/main"],
                    ] {
                        let git = crate::test_git::git_command()
                            .arg("-C")
                            .arg(&root)
                            .args(args)
                            .status();
                        assert!(git.unwrap().success());
                    }
                    assert!(crate::trusted_config::trusted_default_branch_sha(&root).is_some());
                    assert!(interactive_operator_context(&env()).is_ok());
                    refused(&[], "--vendor claude");
                    nothing_started();
                    return;
                }
                // The menu entry: a bare `agent new` that resolves to Antigravity.
                let menu = ["vendor = \"antigravity\"\n", ""]
                    [usize::from(case != "story_home_1053_menu_start")];
                fs::write(&config, format!("{knob}{menu}{table}")).unwrap();
            }
            // An unreadable published policy grants nothing, but the
            // per-launch question is still asked at a plain terminal.
            // trace:STORY-HOME-1053 | ai:claude
            "story_home_1053_unreadable_policy" => {
                terminal(plain, Some("uncontained"));
                fs::write(&config, format!("{knob}{table}")).unwrap();
            }
            // A plain operator terminal with an empty or stale lane marker:
            // the published choice is not used and the question is asked.
            // trace:STORY-4076 | ai:claude
            "story_4076_empty_marker_question" | "story_4076_stale_marker_question" => {
                let marker = ["", "stale-lease"][usize::from(case.contains("stale"))];
                ambient.set_key(crate::headless_background::LANE_MARKER_ENV, marker);
                terminal(plain, Some("uncontained"));
                fs::write(&config, format!("{knob}{table}")).unwrap();
            }
            // The foreground is lost while the published choice is looked
            // up: it grants nothing, and the question path then refuses.
            // trace:STORY-4076 | ai:claude
            "story_home_1053_foreground_lost_mid_lookup" => {
                terminal(plain, Some("uncontained"));
                fs::write(&config, format!("{knob}{table}")).unwrap();
                let hook = &crate::agent_config::STORY_4076_AFTER_LOOKUP;
                hook.set(Some(|| {
                    TASK_4292_TERMINAL.set(Some((3, false, plain, Some("uncontained"))));
                }));
                refused(&[], "--vendor claude");
                assert!(hook.take().is_none(), "the lookup ran");
                nothing_started();
                return;
            }
            "bug_2908_home_flags" => {
                let home = crate::aida_home_dir().unwrap().join(".aida");
                fs::create_dir_all(&home).unwrap();
                fs::write(home.join("agents.toml"), table).unwrap();
            }
            "bug_2908_project_flags" | "bug_2908_explicit" => {
                fs::write(&config, format!("{knob}{table}")).unwrap()
            }
            "bug_2908_containment_off" => fs::write(&config, table).unwrap(),
            "bug_2908_confirm" => {}
            _ => unreachable!(),
        }
        assert!(!crate::agent_rotation::rotation_supported(vendor)); // The loop must never renew consent.
        if case == "story_home_1053_menu_start" {
            // The menu's Antigravity entry, as a bare `agent new` resolves it.
            let cli = crate::TEST_CLI
                .try_parse_from(["aida", "agent", "new"])
                .unwrap();
            let mut args = cli.command.registered::<AgentArgs>();
            let AgentCommand::New { command, .. } = &mut args.inner else {
                unreachable!();
            };
            let mut menu = crate::agent_launch::agent_new_command_for_type("antigravity");
            let Some(AgentNewCommand::Antigravity {
                common,
                uncontained: false,
            }) = &mut menu
            else {
                panic!("the menu's Antigravity entry asks for no --uncontained");
            };
            common.role = Some("implementer".into());
            common.spec = Some("TASK-4292".into());
            *command = menu;
            handle_agent_command(&args.inner).unwrap();
        } else {
            launch(&opt_in[..usize::from(case == "bug_2908_explicit")]).unwrap();
        }
        let args = fs::read_to_string(&ran).unwrap();
        assert_eq!(args.lines().filter(|arg| *arg == "launch").count(), 1);
        assert_eq!(args.lines().any(|arg| arg == "verified"), !native);
        assert_eq!(args.lines().any(|arg| arg == flag), native);
        assert_eq!(agent_registry::load_entries(&root).len(), 1);
        let events = crate::events::read_all(&root);
        let audited = events
            .iter()
            .filter(|e| matches!(e.kind, crate::events::EventKind::UncontainedLaunch { .. }));
        assert_eq!(audited.count(), usize::from(!native));
        if case.starts_with("story_4076_") {
            let row = events.iter().find_map(|event| match &event.kind {
                crate::events::EventKind::UncontainedLaunch {
                    operator_shell_name,
                    consent_source,
                    ..
                } => Some((operator_shell_name.as_str(), consent_source.is_some())),
                _ => None,
            });
            assert_eq!(row, Some(("operator", false)));
        }
        if case.ends_with("_start") && case.starts_with("story_home_1053_") {
            let origin =
                crate::trusted_config::rev_parse_commit(&root, "refs/remotes/origin/main").unwrap();
            let row = events.iter().find_map(|event| match &event.kind {
                crate::events::EventKind::UncontainedLaunch {
                    operator_shell_name,
                    consent_source,
                    ..
                } => Some((operator_shell_name, consent_source)),
                _ => None,
            });
            let (name, source) = row.unwrap();
            assert_eq!(name, "trusted-config");
            let source = source.as_ref().unwrap();
            assert_eq!(
                (source.path.as_str(), &source.commit),
                (".aida/config.toml", &origin)
            );
        }
        return;
    }
    let sink = failure.filter(|reason| *reason != "failed to spawn");
    if let Some(sink) = sink {
        use std::os::unix::fs::symlink;
        let log = crate::events::events_path(&root);
        let hook = &crate::events::TASK_4292_AFTER_APPEND;
        match sink {
            "directory" => fs::create_dir(log).unwrap(),
            "linked log" => symlink(&binary, log).unwrap(),
            "linked metadata" => {
                let metadata = root.join(".aida");
                let moved = tmp.path().join("metadata");
                fs::rename(&metadata, &moved).unwrap();
                symlink(moved, metadata).unwrap();
            }
            "replaced log" => hook.set(Some(|root, _| {
                let log = crate::events::events_path(root);
                fs::rename(&log, log.with_extension("old")).unwrap();
                fs::write(log, "").unwrap();
            })),
            "unreadable record" => hook.set(Some(|_, file| file.set_len(0).unwrap())),
            _ => unreachable!(),
        }
    }
    let outcome = launch(&opt_in);
    let entries = agent_registry::load_entries(&root);
    if let Some(expected) = sink.map(|_| "launch audit").or(failure) {
        assert!(!ran.exists());
        let error = format!("{:#}", outcome.unwrap_err());
        assert!(error.contains(expected), "{error}");
        assert!(entries.is_empty());
    } else {
        outcome.unwrap();
        assert!(ran.exists());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].1.current_spec.as_deref(), Some("TASK-4292"));
        assert_ne!(root, entries[0].1.worktree_path);
    }
    assert_eq!(fs::read_to_string(config).unwrap(), expected_config);
    if failure == Some("failed to spawn") {
        let mut rows = crate::events::read_all(&root).into_iter().rev();
        let failed = rows.next().unwrap();
        assert_eq!(rows.next().unwrap().run_uuid, failed.run_uuid);
        assert!(
            matches!(&failed.kind, crate::events::EventKind::UncontainedLaunch { failure: Some(error), .. } if error.contains("failed to spawn"))
        );
    }
}

#[test]
#[ignore = "run in the fake vendor under its actual launch environment"]
fn task_4292_child_gate() {
    use crate::events::EventKind::UncontainedLaunch;
    let _env = crate::test_env::EnvVarsGuard::snapshot(&[]);
    let env = aida_core::exec_context::Environment::capture();
    let root = std::path::PathBuf::from(env.get("AIDA_PROJECT_ROOT").unwrap());
    let vendor = env.var("AIDA_AGENT_TYPE").unwrap();
    let cwd = std::env::current_dir().unwrap();
    let event = crate::events::read_all(&root).pop().unwrap();
    // A committed choice is named as such; otherwise the terminal operator is.
    // trace:STORY-HOME-1053 | ai:claude
    // trace:STORY-4076 | ai:claude
    let committed = crate::agent_config::trusted_agy_uncontained_consent(&root)
        .ok()
        .flatten()
        .filter(|_| {
            env.get(crate::headless_background::LANE_MARKER_ENV)
                .is_none()
        });
    let operator = ["operator", "trusted-config"][usize::from(committed.is_some())];
    assert!(
        matches!(&event.kind, UncontainedLaunch { vendor: name, operator_shell_name, containment_debt, cwd: dir, failure: None, consent_source }
        if name == vendor && operator_shell_name == operator && containment_debt == "TASK-3048" && dir == &cwd && consent_source == &committed)
    );
    assert_eq!(env.var("AIDA_CONTAINMENT_POSTURE").unwrap(), "none");
    let grant = crate::gate::seat_authority::current_grant(&root).unwrap();
    assert_eq!(grant.subject, env.var("AIDA_AGENT_NAME").unwrap());
    assert_eq!(grant.seat, "implementer");
    let leases = list_leases(&root);
    assert!(leases.iter().any(|lease| lease.worktree_path == cwd));
    let error = crate::lane_host::preflight(&root, vendor, true).unwrap_err();
    assert!(error.to_string().contains("containment checks failed"));
}

#[test]
fn story_985_dispatch_refuses_before_launch() {
    let project = TempDir::new().unwrap();
    #[rustfmt::skip]
    let cases = [
        ("claude", "HIGH", vec![], "low, medium, high, xhigh, max"),
        ("codex", "max", vec![], "low, medium, high, xhigh"),
        ("antigravity", "", vec![], "low, medium, high, xhigh, max"),
        ("claude", "high", vec!["--extra-flag=--effort", "--extra-flag=low"], "give only one"),
        ("antigravity", "high", vec!["--extra-flag=--effort=low"], "give only one"),
        ("codex", "high", vec!["--extra-flag=-c", "--extra-flag=model_reasoning_effort=low"], "give only one"),
        ("codex", "high", vec!["--extra-flag=--config", "--extra-flag=model_reasoning_effort=low"], "give only one"),
        ("antigravity", "high", vec!["--uncontained"], "--effort cannot be combined with --uncontained"),
    ];
    for (vendor, level, extra, expected) in cases {
        let mut args = vec!["agent", "new", vendor, "--effort", level, "--cwd"];
        args.push(project.path().to_str().unwrap());
        args.extend(extra);
        let parsed = crate::agent_launch::AgentArgs::try_parse_from(args).unwrap();
        let err = crate::agent_launch::handle_agent_command(&parsed.inner)
            .unwrap_err()
            .to_string();
        assert!(err.contains(expected), "{vendor}: {err}");
        if expected.starts_with("low") {
            assert!(
                err.contains(&format!("for {vendor}; valid levels: {expected}")),
                "{err}"
            );
            assert!(err.ends_with(expected), "{err}");
        }
        assert_eq!(std::fs::read_dir(project.path()).unwrap().count(), 0);
    }
}
