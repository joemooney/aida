//! Session/terminal/agent dispatchers, dispatch health, agent new/resume and tracked agent launch (STORY-1488 slice 1)
// trace:STORY-1488 | ai:claude

use crate::process_retry::RetryEtxtbsy;
#[cfg(test)]
use crate::{
    alias, branch_exists_anywhere, cli, help, history, intent, lease_path, leases_dir,
    leases_json_rows, process_probe, remove_session_lease_record_only, select_lease_listing,
    worker, worktree_lease, DatabaseBackend, LeaseState, Requirement, RequirementStatus,
    ScaffoldCommand,
};
// trace:TASK-3428 | ai:codex
use crate::{
    advance_backend, agent_describe, agent_gc, agent_launch_project_root_from, agent_launch_prompt,
    agent_ls, agent_output_mode, agent_register, agent_registry, agent_rotation, agent_stop,
    ahead_behind_vs_ref, aida_bin, aida_home_dir, apply_agent_default_flags,
    apply_presentation_env_policy, assert_no_worktree_tangle, authority_stderr_is_terminal,
    authority_stdin_is_terminal, authority_stdout_is_terminal, brief, build_agent_classify_context,
    bypass_confirm, canonical_role_name, child_role_project_root, collect_agent_briefs_inner,
    collect_pending_brief_counts, commit, compete, config_lookup, confirm, current_branch_at,
    current_user_id, describe_presentation_env, detect_distributed_store_from, docs,
    drain_mode_agent_new_guard, ensure_agent_launch_cwd_not_git_metadata, epic_agent_new_guard,
    find_aida_project_root_from, find_executable_on_path, find_main_worktree_root,
    focus_scope_guard_for_spec, forge, gate_agent_bypass, git_capture, handle_agent_list_roles,
    init_cmd, install_child_signal_forwarder, launch, lease_blocks_agent_dispatch, leases,
    list_leases, list_leases_strict, live_spec_claim_by_other, load_agents_bypass,
    load_agents_contained, load_agents_mcp, load_agents_tool_bool, mail_wake, mailbox_store,
    main_worktree_root_from, maintenance_schedule, merge_agent_views_with_lease_fallback,
    orchestrator, parse_review_scope, pending_approval, queue_cmd, queue_role_fallback,
    read_project_config_value, redact_secrets, render_mailbox_notice, resolve_child_role,
    resolve_default_branch_ref, resolve_gh_binary, resolve_presentation_env_policy,
    resolve_role_instance_for_launch, role, role_guidance_for, run, same_agent_role_view,
    seat_occupancy, seats, session, session_gc, session_handoff_check, session_handoff_seat,
    session_handoff_standing_orders, session_harness_worktree_register,
    session_harness_worktree_release, session_leases, session_leases_prune_stale, session_manifest,
    session_manifest_dispatch, session_prune, session_reap, session_show, session_start,
    sh_single_quote, shell_join_display, spec_matches, terminal_cmd, truncate, upstream_ref_for,
    worktree, BriefListEntry, Command, ResolvedClaudeLaunch, RoleInstanceKind, SessionLease,
    StakeholderAction, Storage, TerminalCommand,
};
use anyhow::{Context, Result};
use colored::Colorize;
use std::io::IsTerminal;
use uuid::Uuid;

// trace:STORY-1728 | ai:claude
#[path = "agent_launch_args.rs"]
pub(crate) mod agent_launch_args;
pub(crate) use agent_launch_args::*;

pub(crate) fn validate_session_start_args(args: &[String]) -> Result<()> {
    let has_owns = args
        .iter()
        .any(|arg| arg == "--owns" || arg.starts_with("--owns="));
    let has_spec = args
        .iter()
        .any(|arg| arg == "--spec" || arg.starts_with("--spec="));
    if has_owns && has_spec {
        return Err(anyhow::anyhow!(
            "error: Cannot specify both --owns and --spec"
        ));
    }
    Ok(())
}

/// trace:FR-1-043 | ai:claude
pub(crate) fn handle_session_command(cmd: &SessionCommand) -> Result<()> {
    match cmd {
        // trace:BUG-522 | ai:claude — renamed from `session list`;
        // `list` stays a deprecated clap alias routing to the same
        // handler. Emit a one-line pointer when the old name is used.
        SessionCommand::Conversations {
            limit,
            no_color,
            all,
        } => {
            if std::env::args().any(|a| a == "list") {
                eprintln!(
                    "note: `aida session list` is deprecated — use `aida session conversations` (the historical conversation view). `aida session leases` shows live work leases."
                );
            }
            session::list(*limit, *no_color, *all)
        }
        SessionCommand::Resume { id, limit } => session::resume(id.clone(), *limit),
        SessionCommand::Focus { target } => terminal_cmd::focus_session(target),
        SessionCommand::Send {
            target,
            text,
            enter,
            mail,
        } => terminal_cmd::send_session(target, text, *enter, *mail),
        SessionCommand::New {
            title,
            permission_mode,
            sandbox,
            role,
            no_title,
        } => {
            // STORY-495: faithful default — resolve to None (native) unless an
            // explicit `--permission-mode` or the uniform `[agents] bypass`
            // knob says otherwise.
            let vendor = session::interactive_session_vendor()?;
            let mut mode =
                session_launch_mode(&vendor, permission_mode.as_deref(), *sandbox, true)?;
            session::preflight_interactive_session(&vendor, mode.mode.as_deref(), mode.contained)?;
            let mut argv = mode
                .mode
                .iter()
                .flat_map(|m| ["--permission-mode".to_string(), m.clone()])
                .collect::<Vec<_>>();
            if vendor == "claude" {
                gate_agent_bypass(
                    &find_main_worktree_root().unwrap_or(std::env::current_dir()?),
                    &vendor,
                    &mut argv,
                    false,
                    permission_mode.is_some(),
                )?;
            }
            if mode.mode.as_deref() == Some("bypassPermissions")
                && !argv.iter().any(|a| a == "bypassPermissions")
            {
                mode.mode = None;
            }
            if vendor == "claude" && mode.mode.is_none() && !mode.contained {
                maybe_show_faithful_launcher_notice();
            }
            session::new_session_for_vendor(
                crate::seat_clone::launcher_main().as_deref(),
                &vendor,
                None,
                title.clone(),
                mode.mode.as_deref(),
                role.clone(),
                None,
                mode.contained,
                !*no_title,
            )
        }
        SessionCommand::Start {
            owns,
            branch,
            base,
            reuse_branch,
            path,
            forge,
            branch_style,
            launch,
            title,
            no_title,
            name,
            permission_mode,
            sandbox,
            role,
            force_claim,
            pool,
            no_pool,
        } => {
            let args: Vec<String> = std::env::args().collect();
            validate_session_start_args(&args)?;
            // STORY-495: faithful default for the `--launch` path.
            let vendor = if *launch {
                session::interactive_session_vendor()?
            } else {
                "claude".into()
            };
            let mut mode =
                session_launch_mode(&vendor, permission_mode.as_deref(), *sandbox, *launch)?;
            // session_start_with_receipt runs the one vendor preflight before
            // any worktree or lease setup.
            if *launch && vendor == "claude" {
                let mut argv = mode
                    .mode
                    .iter()
                    .flat_map(|m| ["--permission-mode".to_string(), m.clone()])
                    .collect::<Vec<_>>();
                gate_agent_bypass(
                    &find_main_worktree_root().unwrap_or(std::env::current_dir()?),
                    "claude",
                    &mut argv,
                    false,
                    permission_mode.is_some(),
                )?;
                if mode.mode.as_deref() == Some("bypassPermissions")
                    && !argv.iter().any(|a| a == "bypassPermissions")
                {
                    mode.mode = None;
                }
            }
            if *launch && vendor == "claude" && mode.mode.is_none() && !mode.contained {
                maybe_show_faithful_launcher_notice();
            }
            // STORY-714: --pool / --no-pool win over the config; None = config.
            let use_pool = if *pool {
                Some(true)
            } else if *no_pool {
                Some(false)
            } else {
                None
            };
            let start = || {
                // trace:STORY-4658 | ai:codex
                crate::project_pause::check_start(
                    owns,
                    role.as_deref(),
                    (branch.as_deref(), path.as_deref().map(std::path::Path::new)),
                )?;
                session_start(
                    owns,
                    branch.as_deref(),
                    base.as_deref(),
                    *reuse_branch,
                    path.as_deref(),
                    forge.as_deref(),
                    branch_style,
                    *launch,
                    title.clone(),
                    !*no_title,
                    name.clone(),
                    mode.mode.as_deref(),
                    mode.contained,
                    role.clone(),
                    *force_claim,
                    use_pool,
                    !*launch,
                    /* review_coexistence */ None,
                    // trace:BUG-2169 | ai:claude
                    mode.contained && vendor == "claude",
                )
            };
            // BUG-1918: `--launch` claims FOR the agent it starts; without
            // it, the caller is the one who will work the lease.
            // trace:BUG-1918 | ai:claude
            if *launch {
                crate::gate::review_authority::as_launcher(start)
            } else {
                start()
            }
        }
        SessionCommand::HarnessWorktreeRegister {
            agent_id,
            cwd,
            agent_type,
            branch,
            scope,
        } => session_harness_worktree_register(
            agent_id,
            cwd,
            agent_type.as_deref(),
            branch.as_deref(),
            scope.as_deref(),
        ),
        SessionCommand::HarnessWorktreeRelease { agent_id } => {
            session_harness_worktree_release(agent_id)
        }
        // trace:TASK-1454 | ai:claude
        SessionCommand::PendingApprovalSet {
            session,
            tool,
            message,
        } => {
            let project_root = find_main_worktree_root()?;
            pending_approval::write_marker(
                &project_root,
                session,
                tool.as_deref(),
                message.as_deref(),
                chrono::Utc::now(),
            )?;
            println!("recorded pending-approval marker for session {session}");
            Ok(())
        }
        // trace:TASK-1454 | ai:claude
        SessionCommand::PendingApprovalClear { session } => {
            let project_root = find_main_worktree_root()?;
            pending_approval::clear_marker(&project_root, session)?;
            println!("cleared pending-approval marker for session {session}");
            Ok(())
        }
        SessionCommand::End {
            id,
            spec,
            branch,
            yes,
            force,
            purge_cc,
            wait_ci,
            watch_ci,
            skip_ci,
            return_to_pool,
            remove,
            include_in_use,
            discard_unpushed,
        } => crate::session_end::session_end_with_discard_unpushed(
            id.as_deref(),
            spec.as_deref(),
            branch.as_deref(),
            *yes,
            *force,
            *purge_cc,
            *wait_ci,
            *watch_ci,
            *skip_ci,
            *return_to_pool,
            *remove,
            *include_in_use,
            *discard_unpushed,
        ),
        SessionCommand::Leases {
            verbose,
            all,
            json,
            prune_stale,
            yes,
        } => {
            // BUG-1764: `--prune-stale` is a MUTATION, not a listing — it
            // releases foreign claims the staleness predicate reports dead.
            // Route it before the read-only renderer so the two never
            // interleave output. trace:BUG-1764 | ai:claude
            if *prune_stale {
                session_leases_prune_stale(*yes)
            } else {
                session_leases(*verbose, *all, *json)
            }
        }
        SessionCommand::Show { id, plan } => session_show(id.as_deref(), *plan),
        SessionCommand::Handoff {
            check,
            write,
            show,
            seat,
            final_,
            rotated,
            snapshot,
            body_only,
            standing_orders,
            until,
            spec,
            reason,
        } => {
            if let Some(args) = standing_orders {
                session_handoff_standing_orders(args, seat.as_deref())
            } else if write.is_some() || *show {
                session_handoff_seat(
                    write.as_deref(),
                    *show,
                    seat.as_deref(),
                    *final_,
                    *rotated,
                    until.as_deref(),
                    spec.as_deref(),
                    reason.as_deref(),
                    *snapshot,
                    *body_only,
                )
            } else {
                session_handoff_check(*check)
            }
        }
        SessionCommand::Prune {
            days,
            dry_run,
            yes,
            orphans,
            escalations,
        } => session_prune(*days, *dry_run, *yes, *orphans, *escalations),
        SessionCommand::Gc { dry_run, yes } => session_gc(*dry_run, *yes),
        // trace:TASK-1177 | ai:claude
        SessionCommand::Reap {
            dry_run,
            yes,
            json,
            release_unknown_owner,
        } => session_reap::run_session_reap(session_reap::ReapOptions {
            dry_run: *dry_run,
            yes: *yes,
            json: *json,
            quiet_when_empty: false,
            // trace:BUG-2197 | ai:claude
            release_unknown_owner: *release_unknown_owner,
            release_protected: true,
        }),
        // trace:STORY-2351 | ai:claude
        SessionCommand::Hygiene {
            dry_run,
            idle_hours,
        } => crate::session_hygiene::run(&crate::session_hygiene::HygieneOptions {
            dry_run: *dry_run,
            idle_hours: *idle_hours,
        }),
        SessionCommand::Manifest { cmd } => session_manifest_dispatch(cmd),
        // trace:TASK-1607 | ai:claude
        SessionCommand::Seat { cmd } => seat_occupancy::cmd::dispatch(cmd),
    }
}

// trace:STORY-995 | ai:codex
pub(crate) fn handle_terminal_command(cmd: &TerminalCommand) -> Result<()> {
    match cmd {
        TerminalCommand::Install { target } => terminal_cmd::install_terminal(target),
    }
}

pub(crate) fn handle_agent_command(cmd: &AgentCommand) -> Result<()> {
    match cmd {
        // trace:BUG-b6b1278890774ef993d2ebc327862470-159 | ai:codex
        AgentCommand::New {
            command,
            role,
            spec,
            delegate_seats,
            git_read_only,
        } => {
            use crate::vendors::vendor_question as vq;
            let mut resolved;
            let mut vendor_asked = false;
            let vendor_typed = command.is_some();
            let command = if let Some(command) = command {
                anyhow::ensure!(
                    role.is_none() && spec.is_none() && delegate_seats.is_empty(),
                    "place --role, --spec and --delegate-seat after the explicit vendor subcommand"
                );
                command
            } else {
                let root = find_main_worktree_root().unwrap_or(std::env::current_dir()?);
                let configured = aida_core::agents_config::resolve_default_vendor(&root);
                // trace:STORY-3801 | ai:codex
                // `[agents] ask = false` asks neither question. trace:STORY-3801 | ai:claude
                let ask = vq::questions_on(&root, true);
                let terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
                let tty = ask && terminal;
                let rows = tty
                    .then(|| vq::installed_vendor_rows(&root))
                    .unwrap_or_default();
                let vendor = match vq::decide_vendor(None, tty, &rows, configured.as_deref()) {
                    vq::VendorDecision::Use(vendor) => vendor,
                    vq::VendorDecision::Ask { options, default } => {
                        match pick_vendor_interactively(&options, default)? {
                            Some(token) => {
                                vendor_asked = true;
                                Some(token.to_string())
                            }
                            None => return Ok(()),
                        }
                    }
                };
                resolved = match vendor {
                    Some(vendor) => agent_new_command_for_type(&vendor).ok_or_else(|| {
                        anyhow::anyhow!("unsupported interactive vendor `{vendor}`")
                    })?,
                    None if (terminal && !ask)
                        || role.is_some()
                        || spec.is_some()
                        || !delegate_seats.is_empty() =>
                    {
                        agent_new_command_for_type("claude").unwrap()
                    }
                    None => match pick_agent_type_interactively()? {
                        Some(command) => command,
                        None => return Ok(()),
                    },
                };
                let (AgentNewCommand::Claude { common }
                | AgentNewCommand::Codex { common, .. }
                | AgentNewCommand::Antigravity { common, .. }) = &mut resolved;
                common.role = role.clone();
                common.spec = spec.clone();
                common.delegate_seats = delegate_seats.clone();
                &resolved
            };
            crate::vendors::validate_agent_new_options(command)?;
            // Resolve this declaration independently of approval posture. It grants no authority.
            // trace:STORY-1486 | ai:codex
            let options = command.options();
            let root = child_role_project_root(options.cwd.as_deref())?;
            crate::launch_permission_profile::validate_recipe(&root)?;
            // The launcher asks after its refusals. trace:STORY-3801 | ai:claude
            vq::set_open_questions(vq::OpenQuestions {
                vendor_typed,
                vendor_asked,
                role_typed: options.role.is_some(),
                effort: vq::effort_open(options, vq::questions_on(&root, interactive_agent_new())),
            });
            dispatch_agent_new(command, *git_read_only)
        }
        AgentCommand::Register {
            pid,
            agent_type,
            role,
            spec,
            name,
            description,
        } => agent_register(
            *pid,
            agent_type,
            role,
            spec.as_deref(),
            name.as_deref(),
            description.as_deref(),
        ),
        AgentCommand::List { mail: true, .. } => crate::agent_registry_root::agent_ls_mail(),
        AgentCommand::List {
            all, stale, ended, ..
        } => agent_ls(*all, *stale, *ended),
        AgentCommand::Status { all, stale, ended } => agent_ls(*all, *stale, *ended),
        AgentCommand::Gc {
            dry_run,
            older_than,
        } => agent_gc(*dry_run, *older_than),
        AgentCommand::DispatchHealth { force } => agent_dispatch_health(*force),
        AgentCommand::Pause {
            agent,
            reason,
            resets,
        } => agent_pause(agent, reason, resets.as_deref()),
        AgentCommand::Resume { agent } => agent_resume(agent),
        AgentCommand::Describe { agent, description } => agent_describe(agent, description),
        AgentCommand::Stop { name } => agent_stop(name),
        AgentCommand::Logs { attempt } => agent_claude_background::logs(attempt, false),
        AgentCommand::Attach { attempt } => agent_claude_background::logs(attempt, true),
        AgentCommand::ListRoles { json } => handle_agent_list_roles(*json),
        AgentCommand::Wake { command } => agent_wake(command),
        // trace:STORY-2254 | ai:claude
        AgentCommand::LaunchStatus { attempt } => agent_codex_background::launch_status(attempt),
        AgentCommand::RecoverLaunch {
            attempt,
            retire_unknown,
        } => agent_codex_background::recover_launch(attempt, *retire_unknown),
    }
}

/// STORY-2254: refuse entering a scope a detached launch attempt still owns
/// (active, pending or unknown). The shared admission record covers the gap
/// before that attempt's lease exists; no flag bypasses it.
// trace:STORY-2254 | ai:claude
pub(crate) fn refuse_detached_scope_owner(
    project_root: &std::path::Path,
    role: Option<&str>,
    spec: Option<&str>,
) -> Result<()> {
    let Some(spec) = spec else {
        return Ok(());
    };
    let role = role.unwrap_or_else(|| agent_new_scope_role(spec));
    if let Some(blocker) = codex_bg_receipt::scope_entry_blocker(project_root, role, spec) {
        anyhow::bail!("refusing to launch: {blocker}");
    }
    Ok(())
}

// trace:STORY-2254 | ai:claude
#[path = "codex_bg_receipt.rs"]
pub(crate) mod codex_bg_receipt;
// trace:STORY-2254 | ai:claude
#[path = "agent_codex_background.rs"]
pub(crate) mod agent_codex_background;
// trace:TASK-3219 | ai:codex
#[path = "agent_claude_background.rs"]
pub(crate) mod agent_claude_background;

/// `aida internal codex-bg-supervise`.
// trace:STORY-2254 | ai:claude
pub(crate) fn codex_bg_supervise_main(attempt: &str) -> Result<()> {
    agent_codex_background::supervise_main(attempt)
}

/// `aida internal codex-bg-barrier`.
// trace:STORY-2254 | ai:claude
pub(crate) fn codex_bg_barrier_main() -> Result<()> {
    agent_codex_background::barrier_main()
}

/// `aida agent wake arm|retire <agent>`.
// trace:STORY-HOME-096 | ai:claude
fn agent_wake(cmd: &AgentWakeCommand) -> Result<()> {
    let project_root =
        main_worktree_root_from(&find_aida_project_root_from(&std::env::current_dir()?)?);
    agent_wake_in(&project_root, cmd)
}

pub(crate) fn agent_wake_in(project_root: &std::path::Path, cmd: &AgentWakeCommand) -> Result<()> {
    use agent_registry::MailWake;
    let (agent, state) = match cmd {
        AgentWakeCommand::Arm { agent } => (agent, MailWake::Armed),
        AgentWakeCommand::Retire { agent } => (agent, MailWake::Retired),
    };
    let entry = agent_registry::resolve_live_target(project_root, agent)?;
    require_wake_authority(
        &entry,
        crate::collect_mail_identity_facts().own_handle(),
        crate::gate::seat_authority::require_direct_human,
    )?;
    if state == MailWake::Armed {
        if aida_core::mailbox_identity::normalize_agent_type(&entry.agent_type) != "codex" {
            anyhow::bail!(
                "{agent} is a {} session; only Codex sessions can be woken for mail (mail \
                 arrives on its next turn)",
                entry.agent_type
            );
        }
        if entry.name.is_none() {
            anyhow::bail!("{agent} has no handle to read mail as");
        }
        if crate::mailbox_wake_run::row_thread(&entry).is_none() {
            anyhow::bail!(
                "{agent} has not reported its Codex thread yet; retry once it has started"
            );
        }
    }
    let entry = agent_registry::set_mail_wake(project_root, agent, state)?;
    let identity = entry
        .name
        .clone()
        .unwrap_or_else(|| format!("{}#{}", entry.agent_type, entry.pid));
    println!("{identity}: mail wake {}", state.as_str());
    Ok(())
}

/// Who may arm or retire a session's mail wake: the session itself (its
/// verified own handle names the row) or the human operator at a direct
/// terminal, as `agent stop` is the operator's or the owner's act. Another
/// agent is refused.
// trace:STORY-HOME-096 | ai:claude
pub(crate) fn require_wake_authority(
    target: &agent_registry::AgentRegistryEntry,
    own_handle: Option<&str>,
    direct_human: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let is_owner = match (own_handle, target.name.as_deref()) {
        (Some(own), Some(name)) => own.eq_ignore_ascii_case(name),
        _ => false,
    };
    if is_owner {
        return Ok(());
    }
    direct_human().map_err(|why| {
        why.context(
            "only the session itself or the operator at a terminal may arm or retire its mail wake",
        )
    })
}

// trace:STORY-759 | ai:codex
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DispatchHealthState {
    Moving,
    Stalled,
    Salvageable,
    /// The row's process lives in a PID namespace this shell cannot check,
    /// so nothing here may call it dead or route salvage at it.
    // trace:TASK-2272 | ai:claude
    Unverified,
}

impl DispatchHealthState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Moving => "moving",
            Self::Stalled => "stalled",
            Self::Salvageable => "salvageable",
            Self::Unverified => "unverified",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DispatchReportInput {
    pub(crate) agent: String,
    pub(crate) agent_type: String,
    pub(crate) spec: Option<String>,
    pub(crate) status: agent_registry::AgentStatus,
    // trace:TASK-2272 | ai:claude
    pub(crate) liveness: agent_registry::LivenessBasis,
    pub(crate) liveness_stalled: Option<bool>,
    pub(crate) paused: bool,
    pub(crate) worktree: std::path::PathBuf,
    pub(crate) branch: Option<String>,
    pub(crate) dirty: bool,
    pub(crate) ahead_main: Option<u32>,
    pub(crate) ahead_upstream: Option<u32>,
    pub(crate) has_upstream: bool,
    pub(crate) pending_briefs: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DispatchReportRow {
    pub(crate) agent: String,
    pub(crate) agent_type: String,
    pub(crate) spec: String,
    pub(crate) state: DispatchHealthState,
    pub(crate) worktree: String,
    pub(crate) branch: String,
    pub(crate) dirty: bool,
    pub(crate) ahead_main: Option<u32>,
    pub(crate) pushed: bool,
    pub(crate) pending_briefs: usize,
    pub(crate) guidance: String,
}

pub(crate) fn dispatch_report_row(
    input: &DispatchReportInput,
    paused_vendor_types: &[String],
    force_fallback: bool,
) -> DispatchReportRow {
    // A heartbeat-only row is not provably dead: this shell cannot check its
    // pid, so "dead agent … salvage" advice would be harmful if it is alive.
    // trace:TASK-2272 | ai:claude
    let state = if !input.liveness.is_process() {
        DispatchHealthState::Unverified
    } else if input.status == agent_registry::AgentStatus::Stale && input.dirty {
        DispatchHealthState::Salvageable
    } else if input.liveness_stalled == Some(true) {
        DispatchHealthState::Stalled
    } else {
        DispatchHealthState::Moving
    };
    let spec = input.spec.clone().unwrap_or_else(|| "(none)".to_string());
    let branch = input
        .branch
        .clone()
        .unwrap_or_else(|| "(unknown)".to_string());
    let pushed = input.ahead_main.unwrap_or(0) > 0
        && input.has_upstream
        && input.ahead_upstream.unwrap_or(0) == 0;
    let fallback = select_dispatch_fallback(
        &input.agent_type,
        &["codex", "antigravity", "claude"],
        paused_vendor_types,
        force_fallback,
    );
    let mut guidance = match state {
        DispatchHealthState::Moving => {
            if input.paused {
                "paused marker set; do not route new fallback unless forced".to_string()
            } else {
                "watch for HEAD or dirty-status progress".to_string()
            }
        }
        DispatchHealthState::Salvageable => format!(
            "dead agent with dirty worktree; salvage in `{}` and commit before rebriefing",
            input.worktree.display()
        ),
        DispatchHealthState::Stalled => {
            "dead agent with no worktree progress; resume from durable branch state".to_string()
        }
        // trace:TASK-2272 | ai:claude
        DispatchHealthState::Unverified => {
            "unverified (can't check liveness from here); run `aida agent list` outside the sandbox"
                .to_string()
        }
    };
    // An unverified seat may be alive: never route a resume or fallback at it.
    // trace:TASK-2272 | ai:claude
    if state != DispatchHealthState::Unverified && pushed && spec != "(none)" {
        guidance = format!(
            "fresh-launch resume: aida agent new {} --spec {} --cwd {}",
            input.agent_type,
            spec,
            input.worktree.display()
        );
    } else if matches!(state, DispatchHealthState::Stalled) {
        if let Some(vendor) = fallback {
            guidance = dispatch_fallback_guidance(&vendor, &spec);
        }
    }

    DispatchReportRow {
        agent: input.agent.clone(),
        agent_type: input.agent_type.clone(),
        spec,
        state,
        worktree: input.worktree.display().to_string(),
        branch,
        dirty: input.dirty,
        ahead_main: input.ahead_main,
        pushed,
        pending_briefs: input.pending_briefs,
        guidance,
    }
}

pub(crate) fn select_dispatch_fallback(
    current_vendor: &str,
    candidates: &[&str],
    paused_vendor_types: &[String],
    force: bool,
) -> Option<String> {
    candidates
        .iter()
        .copied()
        .filter(|v| *v != current_vendor)
        .find(|v| force || !paused_vendor_types.iter().any(|p| p == v))
        .map(str::to_string)
}

pub(crate) fn dispatch_fallback_guidance(vendor: &str, spec: &str) -> String {
    match compete::vendor_adapter(vendor) {
        Some(compete::VendorAdapter::HumanBriefed) => {
            format!("human-briefed fallback: aida brief {vendor} {spec} --notify")
        }
        Some(adapter) => {
            let argv = compete::headless_argv(&adapter, "BRIEF")
                .unwrap_or_default()
                .into_iter()
                .take_while(|arg| arg != "BRIEF")
                .collect::<Vec<_>>()
                .join(" ");
            format!("headless fallback: aida agent new {vendor} --spec {spec} ({argv})")
        }
        None => format!("unknown fallback vendor `{vendor}`"),
    }
}

// The no-progress liveness DELTA-comparator: given a prior and a current
// snapshot, decide whether an agent is stalled (child reaped AND neither HEAD
// nor the dirty fingerprint moved). Fully unit-tested, but not yet wired into
// the `dispatch health` report through per-clone snapshot persistence.
// trace:STORY-759 | ai:codex+claude
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub(crate) struct DispatchLivenessSnapshot {
    pub(crate) child_reaped: bool,
    pub(crate) head: String,
    pub(crate) dirty_fingerprint: String,
}

pub(crate) fn dispatch_liveness_stalled(
    previous: &DispatchLivenessSnapshot,
    current: &DispatchLivenessSnapshot,
) -> bool {
    current.child_reaped
        && previous.head == current.head
        && previous.dirty_fingerprint == current.dirty_fingerprint
}

pub(crate) type DispatchSnapshotLedger =
    std::collections::BTreeMap<String, DispatchLivenessSnapshot>;

pub(crate) fn dispatch_snapshot_path(project_root: &std::path::Path) -> std::path::PathBuf {
    project_root.join(".aida").join("dispatch-snapshots.json")
}

pub(crate) fn load_dispatch_snapshots(project_root: &std::path::Path) -> DispatchSnapshotLedger {
    let path = dispatch_snapshot_path(project_root);
    let Ok(body) = std::fs::read_to_string(&path) else {
        return DispatchSnapshotLedger::new();
    };
    serde_json::from_str(&body).unwrap_or_default()
}

pub(crate) fn persist_dispatch_snapshots(
    project_root: &std::path::Path,
    snapshots: &DispatchSnapshotLedger,
) {
    let path = dispatch_snapshot_path(project_root);
    let Some(parent) = path.parent() else {
        return;
    };
    // trace:TASK-1094 | ai:codex
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let Ok(body) = serde_json::to_string_pretty(snapshots) else {
        return;
    };
    let _ = std::fs::write(path, body);
}

pub(crate) fn dispatch_liveness_snapshot(
    status: agent_registry::AgentStatus,
    head: String,
    dirty_fingerprint: String,
) -> DispatchLivenessSnapshot {
    DispatchLivenessSnapshot {
        child_reaped: status == agent_registry::AgentStatus::Stale,
        head,
        dirty_fingerprint,
    }
}

pub(crate) fn render_dispatch_toon(rows: &[DispatchReportRow]) -> String {
    let body: Vec<Vec<String>> = rows
        .iter()
        .map(|r| {
            vec![
                r.agent.clone(),
                r.spec.clone(),
                r.state.as_str().to_string(),
                r.agent_type.clone(),
                r.branch.clone(),
                r.dirty.to_string(),
                r.ahead_main.map(|n| n.to_string()).unwrap_or_default(),
                r.pushed.to_string(),
                r.pending_briefs.to_string(),
                r.guidance.clone(),
            ]
        })
        .collect();
    crate::toon::table_raw(
        "dispatch",
        &[
            "agent",
            "spec",
            "state",
            "vendor",
            "branch",
            "dirty",
            "ahead_main",
            "pushed",
            "pending_briefs",
            "guidance",
        ],
        &body,
    )
}

pub(crate) fn dispatch_worktree_dirty_fingerprint(path: &std::path::Path) -> String {
    // trace:BUG-1985 | ai:claude
    let out = aida_core::git_ops::host_git_command(path)
        .args(["status", "--porcelain"])
        .output();
    match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => "unknown".to_string(),
    }
}

pub(crate) fn agent_identity(view: &agent_registry::AgentRegistryView) -> String {
    view.name
        .clone()
        .unwrap_or_else(|| format!("{}#{}", view.agent_type, view.pid))
}

pub(crate) fn agent_dispatch_health(force_fallback: bool) -> Result<()> {
    let project_root =
        main_worktree_root_from(&find_aida_project_root_from(&std::env::current_dir()?)?);
    let leases = list_leases(&project_root);
    let ctx = build_agent_classify_context(&project_root, &leases);
    let registry_agents = agent_registry::list_agent_views(&project_root, &ctx);
    let agents =
        merge_agent_views_with_lease_fallback(&project_root, &leases, registry_agents, &ctx);
    let pending: std::collections::HashMap<String, usize> =
        collect_pending_brief_counts(&project_root)
            .into_iter()
            .collect();
    let paused_vendor_types: Vec<String> = agents
        .iter()
        .filter(|a| a.availability.is_paused())
        .map(|a| a.agent_type.clone())
        .collect();
    let previous_snapshots = load_dispatch_snapshots(&project_root);
    let mut current_snapshots = DispatchSnapshotLedger::new();
    let rows: Vec<DispatchReportRow> = agents
        .iter()
        .filter(|a| a.current_spec.is_some())
        .map(|agent| {
            let worktree = &agent.worktree_path;
            let agent_name = agent_identity(agent);
            let branch = current_branch_at(worktree);
            let dirty_text = dispatch_worktree_dirty_fingerprint(worktree);
            let dirty = !dirty_text.is_empty() && dirty_text != "unknown";
            let current_snapshot = dispatch_liveness_snapshot(
                agent.status,
                git_capture(worktree, &["rev-parse", "HEAD"]).unwrap_or_else(|| "unknown".into()),
                dirty_text.clone(),
            );
            let liveness_stalled = previous_snapshots
                .get(&agent_name)
                .map(|previous| dispatch_liveness_stalled(previous, &current_snapshot));
            current_snapshots.insert(agent_name.clone(), current_snapshot);
            let (ahead_main, _behind_main) = branch
                .as_deref()
                .and_then(|b| {
                    ahead_behind_vs_ref(worktree, b, "origin/main")
                        .or_else(|| ahead_behind_vs_ref(worktree, b, "main"))
                })
                .map(|(a, b)| (Some(a), Some(b)))
                .unwrap_or((None, None));
            let upstream = upstream_ref_for(worktree, branch.as_deref().unwrap_or(""));
            let (ahead_upstream, has_upstream) = match (branch.as_deref(), upstream) {
                (Some(b), Some(u)) => (ahead_behind_vs_ref(worktree, b, &u).map(|(a, _)| a), true),
                _ => (None, false),
            };
            let input = DispatchReportInput {
                agent: agent_name,
                agent_type: agent.agent_type.clone(),
                spec: agent.current_spec.clone(),
                status: agent.status,
                // trace:TASK-2272 | ai:claude
                liveness: agent.liveness,
                liveness_stalled,
                paused: agent.availability.is_paused(),
                worktree: worktree.clone(),
                branch,
                dirty,
                ahead_main,
                ahead_upstream,
                has_upstream,
                pending_briefs: pending.get(&agent.agent_type).copied().unwrap_or(0),
            };
            dispatch_report_row(&input, &paused_vendor_types, force_fallback)
        })
        .collect();
    persist_dispatch_snapshots(&project_root, &current_snapshots);

    if agent_output_mode() {
        println!("{}", render_dispatch_toon(&rows));
        return Ok(());
    }

    println!("{}", "Dispatch health".bold());
    if rows.is_empty() {
        println!("  (no active agent/spec rows)");
        return Ok(());
    }
    for row in rows {
        println!(
            "  {} [{}] {} via {} on {}",
            row.spec.bold(),
            row.state.as_str(),
            row.agent.cyan(),
            row.agent_type,
            row.branch
        );
        println!(
            "      worktree: {}{}",
            row.worktree.dimmed(),
            if row.dirty {
                " (dirty)".yellow().to_string()
            } else {
                String::new()
            }
        );
        if let Some(ahead) = row.ahead_main {
            println!(
                "      branch: {} ahead of main{}",
                ahead,
                if row.pushed { " (pushed)" } else { "" }
            );
        }
        if row.pending_briefs > 0 {
            println!("      pending briefs: {}", row.pending_briefs);
        }
        println!("      guidance: {}", row.guidance);
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/dispatch_health_tests.rs"]
mod dispatch_health_tests;

/// TASK-837: the canonical list of agent types `aida agent new` can launch, in
/// menu order. Derived from the `AgentNewCommand` variants — keep in sync if a
/// new launcher variant is added. Each entry is `(label, type-token)`: the
/// label is what the picker shows, the token is the `agent new <token>` lane.
// trace:TASK-837 | ai:claude
pub(crate) fn agent_type_picker_choices() -> Vec<(&'static str, &'static str)> {
    vec![
        ("Claude", "claude"),
        ("Codex", "codex"),
        ("Antigravity", "antigravity"),
    ]
}

pub(crate) fn agent_selection_allows_agent_type(
    selection: init_cmd::AgentSelection,
    agent_type: &str,
) -> bool {
    match agent_type {
        "claude" => selection.claude,
        "codex" => selection.codex,
        "antigravity" => selection.antigravity,
        _ => true,
    }
}

// trace:BUG-1020 | ai:codex
pub(crate) fn enabled_agent_type_picker_choices_for_project(
    project_root: &std::path::Path,
) -> Vec<(&'static str, &'static str)> {
    let choices = agent_type_picker_choices();
    let Some(selection) = init_cmd::read_enabled_agent_selection(project_root) else {
        return choices;
    };
    choices
        .into_iter()
        .filter(|(_, token)| agent_selection_allows_agent_type(selection, token))
        .collect()
}

pub(crate) fn disabled_agent_type_hint(agent_type: &str, project_root: &std::path::Path) -> String {
    let source_path = init_cmd::read_enabled_agent_selection_with_source(project_root)
        .map(|s| s.path)
        .unwrap_or_else(|| project_root.join(".aida/config.toml"));
    let enabled = enabled_agent_type_picker_choices_for_project(project_root)
        .into_iter()
        .map(|(_, token)| token)
        .collect::<Vec<_>>()
        .join(", ");
    let enabled_hint = if enabled.is_empty() {
        "none".to_string()
    } else {
        enabled
    };
    format!(
        "`{agent_type}` is disabled by `[agents] enabled` in {} (enabled: {enabled_hint}). \
         Enable it there, or launch one of the enabled agent types.",
        source_path.display()
    )
}

pub(crate) fn enforce_agent_type_enabled(
    project_root: &std::path::Path,
    agent_type: &str,
) -> Result<()> {
    let Some(selection) = init_cmd::read_enabled_agent_selection(project_root) else {
        return Ok(());
    };
    if agent_selection_allows_agent_type(selection, agent_type) {
        return Ok(());
    }
    anyhow::bail!("{}", disabled_agent_type_hint(agent_type, project_root))
}

/// TASK-837: map a picked agent-type token to its default-options
/// `AgentNewCommand` (the same value clap would build for a bare
/// `aida agent new <type>` with no extra flags).
// trace:TASK-837 | ai:claude
pub(crate) fn agent_new_command_for_type(token: &str) -> Option<AgentNewCommand> {
    let common = AgentNewOptions::default();
    match token {
        "claude" => Some(AgentNewCommand::Claude { common }),
        "codex" => Some(AgentNewCommand::Codex {
            common,
            spec_positional: None,
        }),
        "antigravity" => Some(AgentNewCommand::Antigravity {
            common,
            uncontained: false,
        }),
        _ => None,
    }
}

/// TASK-837: arrow-key agent-type picker for a bare `aida agent new`. Mirrors
/// the role picker (`pick_role_with_header`): `inquire::Select` writes its
/// prompt to stderr (so eval-captured stdout stays clean), up/down move, Enter
/// selects, Esc/Ctrl-C cancels. Returns `Ok(Some(cmd))` on selection,
/// `Ok(None)` on cancel. Non-interactive stdin → `Ok(None)` so scripts get the
/// usual clap help/usage instead of a hung prompt.
// trace:TASK-837 | ai:claude
pub(crate) fn pick_agent_type_interactively() -> Result<Option<AgentNewCommand>> {
    use std::io::IsTerminal;
    // Non-TTY (piped/headless): don't block on a picker — fall through to the
    // historical clap-help behavior by re-emitting the help for `agent new`.
    if !std::io::stdin().is_terminal() {
        let mut cmd = crate::CLI_SUPPORT.built_command();
        if let Some(agent) = cmd.find_subcommand_mut("agent") {
            if let Some(new) = agent.find_subcommand_mut("new") {
                let _ = new.clone().print_help();
                println!();
            }
        }
        return Ok(None);
    }

    let project_root =
        main_worktree_root_from(&find_aida_project_root_from(&std::env::current_dir()?)?);
    let choices = enabled_agent_type_picker_choices_for_project(&project_root);
    if choices.is_empty() {
        let source_path = init_cmd::read_enabled_agent_selection_with_source(&project_root)
            .map(|s| s.path)
            .unwrap_or_else(|| project_root.join(".aida/config.toml"));
        anyhow::bail!(
            "no agent launch profiles are enabled by `[agents] enabled` in {}",
            source_path.display()
        );
    }
    if choices.len() == 1 {
        return Ok(agent_new_command_for_type(choices[0].1));
    }
    let labels: Vec<&str> = choices.iter().map(|(label, _)| *label).collect();
    let select = crate::prompt_select::select("Select an agent type to launch:", labels)
        .with_help_message(
            "Use arrow keys to move, type to filter, Enter to select, Esc to cancel",
        );

    match select.raw_prompt() {
        Ok(choice) => {
            let token = choices[choice.index].1;
            Ok(agent_new_command_for_type(token))
        }
        Err(inquire::InquireError::OperationCanceled)
        | Err(inquire::InquireError::OperationInterrupted) => Ok(None),
        Err(e) => Err(anyhow::anyhow!("agent-type picker failed: {e}")),
    }
}

/// STORY-3801: the vendor question. Blocked vendors are listed with their
/// reason above the picker and are not offered; Enter takes the default.
// trace:STORY-3801 | ai:codex
fn pick_vendor_interactively(
    options: &[crate::vendors::vendor_question::VendorRow],
    default: &'static str,
) -> Result<Option<&'static str>> {
    for row in options {
        if let Some(reason) = &row.blocked {
            eprintln!("  {} cannot start here: {reason}", row.label);
        }
    }
    let startable: Vec<_> = options.iter().filter(|r| r.blocked.is_none()).collect();
    let message = format!("Which vendor should start? Enter takes {default}:");
    let labels: Vec<&str> = startable.iter().map(|r| r.label).collect();
    let select = crate::prompt_select::select(&message, labels)
        .with_help_message("Use arrow keys to move, Enter to select, Esc to cancel");
    match select.raw_prompt() {
        Ok(choice) => Ok(Some(startable[choice.index].token)),
        Err(inquire::InquireError::OperationCanceled)
        | Err(inquire::InquireError::OperationInterrupted) => Ok(None),
        Err(e) => Err(anyhow::anyhow!("vendor picker failed: {e}")),
    }
}

/// STORY-3801: the reasoning-level question; the default is listed first, so
/// Enter takes it.
// trace:STORY-3801 | ai:claude
fn pick_effort_interactively(options: &[String], default: &str) -> Result<Option<String>> {
    let message = format!("Which reasoning level? Enter takes {default}:");
    let select = crate::prompt_select::select(&message, options.to_vec())
        .with_help_message("Use arrow keys to move, Enter to select, Esc to cancel");
    match select.prompt() {
        Ok(choice) => Ok(Some(choice)),
        Err(inquire::InquireError::OperationCanceled)
        | Err(inquire::InquireError::OperationInterrupted) => Ok(None),
        Err(e) => Err(anyhow::anyhow!("reasoning-level picker failed: {e}")),
    }
}

/// A person is at this terminal: both ends are a TTY and no headless run or
/// agent harness drives it.
// trace:STORY-3801 | ai:claude
fn interactive_agent_new() -> bool {
    std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && !aida_core::exec_context::Environment::capture()
            .to_pairs()
            .iter()
            .any(|(name, value)| {
                !value.is_empty() && inline_grant_blocking_env(&name.to_string_lossy())
            })
}

/// Ask for the reasoning level `aida agent new` left open and print the
/// command that repeats the answers. `false` when the question was cancelled.
// trace:STORY-3801 | ai:claude
fn ask_open_questions(
    project_root: &std::path::Path,
    config: &mut AgentLaunchConfig,
    role: Option<&str>,
    uncontained: bool,
) -> Result<bool> {
    use crate::vendors::vendor_question as vq;
    let open = vq::take_open_questions();
    let levels = (open.effort && !uncontained)
        .then(|| vq::launch_effort_levels(config.agent_type, &config.default_args))
        .flatten();
    let configured = levels.and_then(|_| vq::configured_effort(project_root, config, role));
    let decision = vq::decide_effort(None, open.effort, levels, configured.as_deref());
    let mut level = None;
    let asked = matches!(decision, vq::EffortDecision::Ask { .. });
    if let vq::EffortDecision::Ask { options, default } = decision {
        let Some(choice) = pick_effort_interactively(&options, &default)? else {
            return Ok(false);
        };
        level = vq::effort_for_choice(&choice);
        if let Some(level) = &level {
            crate::vendors::review_runner::review_vendor(config.agent_type)?
                .insert_effort_args(&mut config.default_args, level);
        }
    }
    if open.vendor_asked || asked {
        let mut args: Vec<String> = std::env::args().skip(1).collect();
        if let (false, Some(role)) = (open.role_typed, role) {
            args.extend(["--role".to_string(), role.to_string()]);
        }
        let vendor = (!open.vendor_typed).then_some(config.agent_type);
        let line = vq::repeat_command(&args, vendor, level.as_deref());
        eprintln!("To start this again without questions: {line}");
    }
    Ok(true)
}

// trace:STORY-4486 | ai:codex
fn agent_new_role_and_posture(
    options: &AgentNewOptions,
    vendor: &str,
    has_spec: bool,
    terminal: bool,
) -> Result<(Option<String>, bool)> {
    // A restore takes the role it was typed with, else its row's; never the
    // grant's. trace:STORY-HOME-1158 | ai:claude
    let restoring = options.rotate && options.resume.is_some();
    let grant = if options.role.is_none() && !has_spec && terminal && !restoring {
        let root = child_role_project_root(options.cwd.as_deref())?;
        crate::gate::seat_authority::current_grant(&root)
    } else {
        None
    };
    // A restore without `--role` takes its row's, posture included.
    let target = options
        .resume
        .as_deref()
        .filter(|_| restoring && options.role.is_none());
    let from_row = target.and_then(|t| {
        crate::agent_restore_proof::restore_row_role(options.cwd.as_deref(), vendor, t)
    });
    let typed = options.role.as_deref().or(from_row.as_deref());
    let role = role::agent_new_role(typed, has_spec, terminal, grant.as_ref());
    if let (None, Some(entered)) = (typed, &role) {
        eprintln!("role: {entered} (from aida role enter)");
    }
    // Explicit posture flags and lanes take precedence over role settings.
    // trace:STORY-HOME-1113 | ai:claude
    let role_uncontained = !options.no_default_flags
        && !options.sandbox
        && options.permission_mode.is_none()
        && !options.bg
        && options.spec.is_none()
        && if let Some(r) = &role {
            let base = options.cwd.clone().map_or_else(std::env::current_dir, Ok)?;
            let root = agent_launch_project_root_from(&find_aida_project_root_from(&base)?);
            crate::agent_config::load_role_uncontained(&root, r)?
        } else {
            false
        };
    Ok((role, role_uncontained))
}

/// TASK-837: dispatch a resolved `AgentNewCommand` to its launcher. Factored
/// out of `handle_agent_command` so both the explicit `aida agent new <type>`
/// path and the interactive picker share one code path.
// trace:TASK-837 | ai:claude
pub(crate) fn dispatch_agent_new(cmd: &AgentNewCommand, git_read_only: bool) -> Result<()> {
    // trace:BUG-2996 | ai:claude
    let _settings = crate::agent_config::AgentsSnapshot::start();
    let options = cmd.options();
    let AgentNewOptions {
        permission_mode,
        rotate,
        role: _,
        delegate_seats,
        spec,
        force,
        cwd,
        model,
        effort,
        sandbox,
        no_context,
        no_title,
        show_context,
        noexec,
        show_prompt,
        verbose,
        prompt,
        prompt_file,
        no_prompt,
        no_resume,
        resume,
        allow_duplicate,
        no_duplicate_check,
        no_default_flags,
        extra_flags,
        name,
        description,
        grant_inline,
        bg,
        seat,
        bypass_sandbox,
        no_mail_wake,
        branch,
        base,
    } = options;
    let codex_bg = match cmd {
        AgentNewCommand::Codex {
            spec_positional, ..
        } if *bg => Some(spec_positional),
        _ => None,
    };
    let has_spec = spec.is_some() || codex_bg.is_some_and(Option::is_some);
    let vendor = cmd.launch_vendor().as_str();
    let (role, role_uncontained) =
        agent_new_role_and_posture(options, vendor, has_spec, std::io::stdin().is_terminal())?;
    if role_uncontained {
        eprintln!(
            "containment: off ([agents.roles.{}] contained = false in ~/.aida/agents.toml)",
            role.as_deref().unwrap_or_default()
        );
    }
    let role_permission_mode = role_uncontained.then(|| "bypassPermissions".to_string());
    let permission_mode = if role_permission_mode.is_some() {
        &role_permission_mode
    } else {
        permission_mode
    };
    let bypass_sandbox = &(*bypass_sandbox || role_uncontained);
    // trace:STORY-2215 STORY-2254 | ai:claude — detached launches never mint inline.
    // trace:STORY-b6b1278890774ef993d2ebc327862470-1112 | ai:antigravity — rotating launches never mint inline.
    GRANT_INLINE_OFFER.store(
        inline_offer_enabled(*grant_inline, *bg, *rotate),
        std::sync::atomic::Ordering::Relaxed,
    );
    match cmd {
        AgentNewCommand::Claude { .. } => agent_new_claude(
            role.clone(),
            spec.clone(),
            *force,
            cwd.as_deref(),
            permission_mode.as_deref(),
            *sandbox,
            AgentContextOptions::new(!*no_context, *show_context),
            !*no_title,
            *noexec,
            *show_prompt,
            *verbose,
            AgentPromptOptions::new(
                resolve_launch_prompt(prompt.clone(), prompt_file.as_deref(), *no_prompt)?,
                *no_prompt,
            ),
            AgentResumeOptions::new(
                !*no_resume,
                resume.clone(),
                *allow_duplicate,
                !*no_duplicate_check,
            ),
            AgentDefaultFlagOptions::new(!*no_default_flags, extra_flags.clone(), model.clone())
                .with_effort(effort.clone())
                .rotating(*rotate)
                .seated(seat.clone())
                .delegating(delegate_seats.clone())
                .declaring_git_policy(git_read_only)
                .role_bypassing(role_uncontained),
            name.clone(),
            description.clone(),
            *bg,
        ),
        _ if codex_bg.is_some() => {
            // trace:STORY-2254 | ai:claude
            let spec = match (spec.clone(), codex_bg.unwrap().clone()) {
                (Some(flag), Some(positional)) if flag != positional => anyhow::bail!(
                    "conflicting specs: --spec {flag} and positional {positional}; give one"
                ),
                (flag, positional) => flag.or(positional),
            };
            agent_codex_background::agent_new_codex_bg(agent_codex_background::CodexBgRequest {
                role: role.clone(),
                spec,
                force: *force,
                cwd: cwd.clone(),
                bypass_sandbox: *bypass_sandbox,
                context: AgentContextOptions::new(!*no_context, *show_context),
                noexec: *noexec,
                show_prompt: *show_prompt,
                verbose: *verbose,
                prompt: AgentPromptOptions::new(
                    resolve_launch_prompt(prompt.clone(), prompt_file.as_deref(), *no_prompt)?,
                    *no_prompt,
                ),
                resume: AgentResumeOptions::new(false, resume.clone(), *allow_duplicate, true),
                flag_options: AgentDefaultFlagOptions::new(
                    !*no_default_flags,
                    extra_flags.clone(),
                    model.clone(),
                )
                .with_effort(effort.clone())
                .rotating(*rotate)
                .seated(seat.clone())
                .delegating(delegate_seats.clone())
                .declaring_git_policy(git_read_only),
                name: name.clone(),
                description: description.clone(),
                no_mail_wake: *no_mail_wake,
                branch: branch.clone(),
                base: base.clone(),
            })
        }
        AgentNewCommand::Codex { .. } => agent_new_codex_wake(
            role.clone(),
            spec.clone(),
            *force,
            cwd.as_deref(),
            *bypass_sandbox,
            AgentContextOptions::new(!*no_context, *show_context),
            !*no_title,
            *noexec,
            *show_prompt,
            *verbose,
            AgentPromptOptions::new(
                resolve_launch_prompt(prompt.clone(), prompt_file.as_deref(), *no_prompt)?,
                *no_prompt,
            ),
            AgentResumeOptions::new(
                !*no_resume,
                resume.clone(),
                *allow_duplicate,
                !*no_duplicate_check,
            ),
            // trace:STORY-B6B1278890774EF993D2EBC327862470-150 | ai:claude
            AgentDefaultFlagOptions::new(!*no_default_flags, extra_flags.clone(), model.clone())
                .with_effort(effort.clone())
                .rotating(*rotate)
                .seated(seat.clone())
                .delegating(delegate_seats.clone())
                .declaring_git_policy(git_read_only),
            name.clone(),
            description.clone(),
            *no_mail_wake,
        ),
        AgentNewCommand::Antigravity { uncontained, .. } => agent_new_antigravity(
            role.clone(),
            spec.clone(),
            *force,
            cwd.as_deref(),
            *bypass_sandbox,
            AgentContextOptions::new(!*no_context, *show_context),
            !*no_title,
            *noexec,
            *show_prompt,
            *verbose,
            AgentPromptOptions::new(
                resolve_launch_prompt(prompt.clone(), prompt_file.as_deref(), *no_prompt)?,
                *no_prompt,
            ),
            AgentResumeOptions::new(
                !*no_resume,
                resume.clone(),
                *allow_duplicate,
                !*no_duplicate_check,
            ),
            AgentDefaultFlagOptions {
                uncontained: Some(*uncontained),
                ..AgentDefaultFlagOptions::new(!*no_default_flags, extra_flags.clone(), None)
                    .with_effort(effort.clone())
                    .seated(seat.clone()) // trace:STORY-4551 | ai:claude
                    .delegating(delegate_seats.clone())
                    .declaring_git_policy(git_read_only)
            },
            name.clone(),
            description.clone(),
        ),
    }
}

// trace:STORY-528 | ai:claude
pub(crate) fn agent_pause(agent: &str, reason: &str, resets: Option<&str>) -> Result<()> {
    let project_root =
        main_worktree_root_from(&find_aida_project_root_from(&std::env::current_dir()?)?);
    let reason = agent_registry::PauseReason::parse(reason).ok_or_else(|| {
        anyhow::anyhow!(
            "invalid pause reason '{}' (expected: budget, rate-limit, manual, unknown)",
            reason
        )
    })?;
    let expected_back = match resets {
        Some(when) => Some(parse_resets_when(when)?),
        None => None,
    };
    let entry = agent_registry::pause_agent(&project_root, agent, reason, expected_back)?;
    let identity = entry
        .name
        .clone()
        .unwrap_or_else(|| format!("{}#{}", entry.agent_type, entry.pid));
    let detail = agent_registry::pause_detail(reason, entry.expected_back);
    println!("{} {} {}", "⏸".yellow(), identity.cyan(), detail);
    Ok(())
}

// trace:STORY-528 | ai:claude
pub(crate) fn agent_resume(agent: &str) -> Result<()> {
    let project_root =
        main_worktree_root_from(&find_aida_project_root_from(&std::env::current_dir()?)?);
    agent_resume_in(&project_root, agent)
}

/// `aida agent resume` against an explicit project root (testable seam).
// trace:BUG-2151 | ai:claude
pub(crate) fn agent_resume_in(project_root: &std::path::Path, agent: &str) -> Result<()> {
    let project_root = project_root.to_path_buf();
    match agent_registry::resume_agent(&project_root, agent) {
        Ok(entry) => {
            let identity = entry
                .name
                .clone()
                .unwrap_or_else(|| format!("{}#{}", entry.agent_type, entry.pid));
            println!(
                "{} {} resumed (available)",
                crate::glyph(crate::glyphs::Glyph::FlowActive).green(),
                identity.cyan()
            );
            Ok(())
        }
        Err(live_err) => {
            match agent_registry::resolve_resumable_ended_agent(&project_root, agent) {
                Ok(entry) => agent_resume_ended(&project_root, entry),
                Err(ended_err) => anyhow::bail!("{live_err}; {ended_err}"),
            }
        }
    }
}

// trace:STORY-790 | ai:codex
pub(crate) fn agent_resume_ended(
    project_root: &std::path::Path,
    entry: agent_registry::AgentRegistryEntry,
) -> Result<()> {
    // A resume enters its recorded scope: honour detached ownership.
    // trace:STORY-2254 | ai:claude
    refuse_detached_scope_owner(
        project_root,
        entry.role.as_deref(),
        entry.current_spec.as_deref(),
    )?;
    if !entry.worktree_path.exists() {
        anyhow::bail!(
            "cannot resume {}: recorded worktree is gone ({})",
            entry.name.as_deref().unwrap_or(entry.id.as_str()),
            entry.worktree_path.display()
        );
    }
    let native_session_id = entry.native_session_id.as_deref().ok_or_else(|| {
        anyhow::anyhow!(
            "cannot resume {}: registry entry has no native session id",
            entry.name.as_deref().unwrap_or(entry.id.as_str())
        )
    })?;
    let resume_prompt =
        "Read the fresh AIDA resume context first: cat \"$AIDA_AGENT_CONTEXT_FILE\"";
    // BUG-2151: every resume entry point (`agent resume`, `agent new
    // --resume`, the TTY picker, the `--bg` path) funnels through here, so a
    // contained parent is enforced HERE — before the session/binary checks
    // and any side effect. trace:BUG-2151 | ai:claude
    let mut config = agent_resume_launch_config(
        &entry.agent_type,
        &entry.worktree_path,
        native_session_id,
        resume_prompt,
    )?;
    // trace:BUG-2467 | ai:codex — resume preserves explicit narrowing. The
    // issuer still validates this selection against the current parent grant.
    config.delegate_seats = entry.delegate_seats.clone();
    let launch_cwd = verify_agent_native_session_available(
        project_root,
        &entry.agent_type,
        &entry.worktree_path,
        native_session_id,
    )?;
    let binary_name = config.binary;
    let binary = find_executable_on_path(binary_name).ok_or_else(|| {
        anyhow::anyhow!(
            "`{}` is not on PATH — install {} or activate the environment that provides it",
            binary_name,
            entry.agent_type
        )
    })?;
    let plan = AgentLaunchPlan {
        project_root: project_root.to_path_buf(),
        launch_cwd,
        role: entry.role.clone(),
        role_instance: RoleInstanceKind::Driver,
        seat: entry.seat.clone(),
        current_spec: entry.current_spec.clone(),
        name: entry
            .name
            .clone()
            .unwrap_or_else(|| format!("{}-resumed", entry.id)),
        lease_id: None,
        native_session_id: Some(native_session_id.to_string()),
        resumed_from: Some(entry.id.clone()),
    };
    let launch_context = prepare_agent_resume_context(&config, &plan, &entry)?;
    eprintln!(
        "{} resuming {} (stable name: {}) in {}",
        crate::glyph(crate::glyphs::Glyph::FlowActive)
            .green()
            .bold(),
        config.agent_type,
        plan.name.cyan(),
        plan.launch_cwd.display().to_string().cyan()
    );
    eprintln!(
        "  {}: {}",
        "native session".bold(),
        native_session_id.cyan()
    );
    eprintln!(
        "  {}: {}",
        "context".bold(),
        launch_context.path.display().to_string().cyan()
    );
    run_tracked_agent(
        &binary,
        &config,
        &plan,
        Some(&launch_context),
        &[],
        entry.description.clone(),
        true,
        false,
    )
}

/// BUG-2151: the launch config for resuming an ended agent. Under a contained
/// parent (`AIDA_CONTAINED`, strict parse) a claude session resumes with the
/// same contained posture (sandbox settings, `AIDA_CONTAINED=1` kept on the
/// child) and codex/agy are refused; otherwise the resume is uncontained as
/// before. The write roots are the resumed agent's own `worktree` (where the
/// child runs), never the launcher's cwd.
// trace:BUG-2151 | ai:claude
pub(crate) fn agent_resume_launch_config(
    agent_type: &str,
    worktree: &std::path::Path,
    native_session_id: &str,
    resume_prompt: &str,
) -> Result<AgentLaunchConfig> {
    let (agent_type, binary): (&'static str, &'static str) = match agent_type {
        "claude" => ("claude", "claude"),
        "codex" => ("codex", "codex"),
        "antigravity" => ("antigravity", "agy"),
        other => anyhow::bail!("agent type `{other}` does not have a supported resume adapter"),
    };
    let mut config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type,
        binary,
        default_args: Vec::new(),
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    if session::aida_contained_env()? && agent_type == "claude" {
        // trace:BUG-2131 | ai:claude
        aida_core::git_ops::ensure_git_supports_contained()?;
        // The child runs in `worktree`, so its write boundary is that
        // worktree — not the launcher's cwd (`tool_contained_flags` would
        // resolve the parent's git root). trace:BUG-2151 | ai:claude
        config.default_args = session::claude_contained_flags_for(
            crate::seat_clone::launcher_main().as_deref(),
            worktree,
        )?;
        config.contained = true;
    }
    config.default_args.extend(agent_resume_args(
        agent_type,
        native_session_id,
        resume_prompt,
    )?);
    refuse_uncontained_child_of_contained_parent(&config)?;
    Ok(config)
}

// trace:STORY-790 | ai:codex
pub(crate) fn verify_agent_native_session_available(
    project_root: &std::path::Path,
    agent_type: &str,
    worktree: &std::path::Path,
    native_session_id: &str,
) -> Result<std::path::PathBuf> {
    match agent_type {
        "claude" => return claude_agent_resume_cwd(project_root, worktree, native_session_id),
        "antigravity" => {
            let Some(home) = crate::home_dir() else {
                anyhow::bail!(
                    "cannot resume antigravity session {native_session_id}: no home directory"
                );
            };
            let brain = home
                .join(".gemini")
                .join("antigravity-cli")
                .join("brain")
                .join(native_session_id);
            if !brain.exists() {
                anyhow::bail!(
                    "cannot resume antigravity session {native_session_id}: brain directory not found at {}",
                    brain.display()
                );
            }
        }
        _ => {}
    }
    Ok(worktree.to_path_buf())
}

/// Recover older registry rows that recorded the main checkout for a seat.
// trace:BUG-2619 | ai:codex
fn claude_agent_resume_cwd(
    project_root: &std::path::Path,
    recorded_cwd: &std::path::Path,
    id: &str,
) -> Result<std::path::PathBuf> {
    anyhow::ensure!(
        crate::codex_resume::valid_thread_id(id),
        "invalid Claude session id"
    );
    let project_dir = session::claude_project_dir(recorded_cwd)?;
    let name = format!("{id}.jsonl");
    let expected = project_dir.join(&name);
    if expected.is_file() {
        return Ok(recorded_cwd.to_path_buf());
    }

    let projects = project_dir
        .parent()
        .context("missing Claude projects directory")?;
    let mut found = Vec::new();
    match std::fs::read_dir(projects) {
        Ok(dirs) => {
            for dir in dirs {
                let dir = dir.with_context(|| format!("reading {}", projects.display()))?;
                if !dir.file_type()?.is_dir() {
                    continue;
                }
                let transcript = dir.path().join(&name);
                match transcript.symlink_metadata() {
                    Ok(metadata) if metadata.is_file() => found.push(dir.path()),
                    Ok(_) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => {
                        return Err(err)
                            .with_context(|| format!("checking {}", transcript.display()));
                    }
                }
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err).with_context(|| format!("reading {}", projects.display())),
    }
    anyhow::ensure!(
        !found.is_empty(),
        "cannot resume claude session {id}: transcript not found at {} or under {}",
        expected.display(),
        projects.display()
    );
    found.sort();
    let locations = found
        .iter()
        .map(|dir| dir.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    // The transcript location is evidence for lookup only. Recovery cannot
    // infer a cwd by reversing Claude's lossy directory encoding, and it
    // must not move a contained resume away from its recorded write roots.
    anyhow::ensure!(
        !session::aida_contained_env()?,
        "cannot resume claude session {id}: expected transcript at {}; found in {locations}; contained resume requires the recorded worktree",
        expected.display()
    );
    if found.len() == 1 {
        let mut candidates = Vec::new();
        for tree in crate::seat_trees(project_root) {
            if tree.clone
                && crate::seat_clone::host_recorded_clone(project_root, &tree.path).is_none()
            {
                continue;
            }
            let Ok(cwd) = tree.path.canonicalize() else {
                continue;
            };
            if cwd.is_dir() && session::claude_project_dir(&cwd)? == found[0] {
                candidates.push(cwd);
            }
        }
        candidates.sort();
        candidates.dedup();
        if let [cwd] = candidates.as_slice() {
            return Ok(cwd.clone());
        }
    }
    anyhow::bail!(
        "cannot resume claude session {id}: expected transcript at {}; found in {locations}, but cannot uniquely recover the launch directory within the permitted worktrees",
        expected.display()
    )
}

/// Parse a `--resets` value: an RFC3339 timestamp, or a relative duration
/// (`2h` / `90m` / `45s`) added to now. trace:STORY-528 | ai:claude
pub(crate) fn parse_resets_when(raw: &str) -> Result<chrono::DateTime<chrono::Utc>> {
    let raw = raw.trim();
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Ok(dt.with_timezone(&chrono::Utc));
    }
    let (num, unit) = raw.split_at(raw.find(|c: char| !c.is_ascii_digit()).unwrap_or(raw.len()));
    let n: i64 = num.parse().map_err(|_| {
        anyhow::anyhow!(
            "invalid --resets value '{}' (expected RFC3339 timestamp or relative duration like 2h/90m/45s)",
            raw
        )
    })?;
    let delta = match unit.trim() {
        "h" => chrono::Duration::hours(n),
        "m" => chrono::Duration::minutes(n),
        "s" => chrono::Duration::seconds(n),
        other => anyhow::bail!("invalid --resets unit '{}' (expected h, m, or s)", other),
    };
    Ok(chrono::Utc::now() + delta)
}

// trace:BUG-2124 | ai:antigravity
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentLaunchConfig {
    pub(crate) agent_type: &'static str,
    pub(crate) binary: &'static str,
    pub(crate) default_args: Vec<String>,
    pub(crate) prompt_style: AgentPromptStyle,
    pub(crate) contained: bool,
    // trace:BUG-2467 | ai:codex
    pub(crate) delegate_seats: Vec<String>,
}

// Compatibility name; prompt transport and expansion belong to the registry.
// trace:STORY-2539 | ai:codex
pub(crate) use aida_core::vendors::PromptTransport as AgentPromptStyle;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct AgentLaunchPlan {
    pub(crate) project_root: std::path::PathBuf,
    pub(crate) launch_cwd: std::path::PathBuf,
    pub(crate) role: Option<String>,
    pub(crate) role_instance: RoleInstanceKind,
    /// The named seat (`--seat`); exported to the child as
    /// `AIDA_ROTATION_SEAT` and recorded on its registry row, so mail can
    /// address it as `seat:<name>`.
    // trace:STORY-2745 | ai:claude
    pub(crate) seat: Option<String>,
    pub(crate) current_spec: Option<String>,
    pub(crate) name: String,
    /// SPIKE-34: id of the lease created by `prepare_agent_launch` when
    /// `--spec` was supplied. None otherwise. Lets the `--bg` dispatch
    /// path attach Claude Code's sessionId back to the AIDA manifest so
    /// `aida status` cross-references the right pair. trace:SPIKE-34
    pub(crate) lease_id: Option<String>,
    // trace:STORY-790 | ai:codex
    /// Native vendor conversation id when AIDA can seed it before launch.
    /// `agent resume` uses this rather than an AIDA lease id.
    pub(crate) native_session_id: Option<String>,
    // trace:STORY-790 | ai:codex
    /// Registry id of the ended launcher session this launch resumes. Under
    /// rotation: generation 1 resumes `native_session_id`, later ones start fresh.
    // trace:STORY-HOME-1158 | ai:claude
    pub(crate) resumed_from: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AgentContextOptions {
    pub(crate) enabled: bool,
    pub(crate) show: bool,
}

impl AgentContextOptions {
    pub(crate) fn new(enabled: bool, show: bool) -> Self {
        Self { enabled, show }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct AgentLaunchContext {
    pub(crate) path: std::path::PathBuf,
    pub(crate) token: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentPromptOptions {
    pub(crate) explicit_prompt: Option<String>,
    pub(crate) auto_prompt: bool,
}

/// BUG-1696: resolve a launch prompt from `--prompt` or `--prompt-file`.
///
/// Orchestrator seats build dispatches as `--prompt "$(cat brief.txt)"` inside a nested
/// `bash -lc`. When that quoting collapses the launcher receives an empty string, spawns an
/// interactive agent that sits at an idle prompt, and blocks the caller on it — once for
/// 3h04m, reporting exit 0. `--prompt-file` takes the shell out of the path, and the
/// emptiness check makes the remaining failure loud instead of silent.
// trace:BUG-1696 | ai:claude
pub(crate) fn resolve_launch_prompt(
    prompt: Option<String>,
    prompt_file: Option<&std::path::Path>,
    no_prompt: bool,
) -> Result<Option<String>> {
    if no_prompt {
        return Ok(None);
    }
    let resolved = match prompt_file {
        Some(path) => Some(
            std::fs::read_to_string(path)
                .with_context(|| format!("failed to read --prompt-file `{}`", path.display()))?,
        ),
        None => prompt,
    };
    let Some(text) = resolved else {
        return Ok(None);
    };
    if text.trim().is_empty() {
        let (source, fix) = match prompt_file {
            Some(path) => (
                format!("--prompt-file `{}` is empty", path.display()),
                "Write the brief into that file",
            ),
            None => (
                "--prompt resolved to an empty string (nested shell quoting does this)".to_string(),
                "Pass the brief with `--prompt-file <PATH>` instead of interpolating it into the \
                 command line",
            ),
        };
        anyhow::bail!(
            "{source}; refusing to launch an agent with no initial message — it would sit idle \
             at a prompt while the caller blocks on it. {fix}, or use `--no-prompt` for a \
             deliberately unprompted seat."
        );
    }
    Ok(Some(text))
}

impl AgentPromptOptions {
    pub(crate) fn new(explicit_prompt: Option<String>, no_prompt: bool) -> Self {
        Self {
            explicit_prompt: if no_prompt { None } else { explicit_prompt },
            auto_prompt: !no_prompt,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentDefaultFlagOptions {
    pub(crate) use_config_defaults: bool,
    pub(crate) extra_flags: Vec<String>,
    pub(crate) model_override: Option<String>,
    pub(crate) effort_override: Option<String>,
    /// `--rotate`: supervise the child across context rotations.
    // trace:STORY-B6B1278890774EF993D2EBC327862470-101 | ai:claude
    pub(crate) rotate: bool,
    pub(crate) delegate_seats: Vec<String>,
    /// `--seat <name>`: the named seat the child holds.
    // trace:STORY-2745 | ai:claude
    pub(crate) seat: Option<String>,
    // Only agent-new CLI declarations; other callers retain their existing output.
    // trace:STORY-1486 | ai:codex
    pub(crate) declared_git_read_only: Option<bool>,
    pub(crate) uncontained: Option<bool>,
    role_bypass: bool,
}

impl AgentDefaultFlagOptions {
    pub(crate) fn new(
        use_config_defaults: bool,
        extra_flags: Vec<String>,
        model_override: Option<String>,
    ) -> Self {
        Self {
            use_config_defaults,
            extra_flags,
            model_override,
            effort_override: None,
            rotate: false,
            delegate_seats: Vec::new(),
            seat: None,
            declared_git_read_only: None,
            uncontained: None,
            role_bypass: false,
        }
    }

    // trace:BUG-2996 | ai:codex
    fn role_bypassing(mut self, role_bypass: bool) -> Self {
        self.role_bypass = role_bypass;
        self
    }

    // trace:BUG-2996 | ai:codex
    fn can_drop_bypass(&self, explicit_permission: bool) -> bool {
        self.use_config_defaults
            && (!explicit_permission || self.role_bypass)
            && !bypass_confirm::args_have_bypass(&self.extra_flags)
            && !self.extra_flags.first().is_some_and(|arg| {
                bypass_confirm::args_have_bypass(&["--permission-mode".into(), arg.clone()])
            })
    }

    pub(crate) fn with_effort(mut self, effort: Option<String>) -> Self {
        self.effort_override = effort;
        self
    }

    // trace:STORY-1486 | ai:codex
    fn declaring_git_policy(mut self, downgrade: bool) -> Self {
        self.declared_git_read_only = Some(downgrade);
        self
    }

    // trace:BUG-2467 | ai:codex
    pub(crate) fn delegating(mut self, seats: Vec<String>) -> Self {
        self.delegate_seats = seats;
        self
    }

    /// Set `--seat`.
    // trace:STORY-2745 | ai:claude
    pub(crate) fn seated(mut self, seat: Option<String>) -> Self {
        self.seat = seat;
        self
    }

    /// Set `--rotate`.
    // trace:STORY-B6B1278890774EF993D2EBC327862470-101 | ai:claude
    pub(crate) fn rotating(mut self, rotate: bool) -> Self {
        self.rotate = rotate;
        self
    }
}

/// STORY-495: each agent's bypass flag(s), injected when the uniform
/// `[agents] bypass = true` knob is on and the launch has no explicit posture.
/// Mirrors the per-tool opt-in flags the launchers already inject for
/// `--bypass-sandbox` / `--permission-mode`. trace:STORY-495 | ai:claude
pub(crate) fn tool_bypass_flags(agent_type: &str) -> Vec<String> {
    match agent_type {
        "claude" => vec![
            "--permission-mode".to_string(),
            "bypassPermissions".to_string(),
        ],
        "codex" => vec!["--dangerously-bypass-approvals-and-sandbox".to_string()],
        "antigravity" => vec!["--dangerously-skip-permissions".to_string()],
        _ => Vec::new(),
    }
}

/// BUG-1699: split per-tool `default_flags` into (kept, dropped-as-conflicting) for a launch
/// whose posture the launcher already set explicitly. A posture flag and its value are dropped
/// together, in both the `--flag value` and `--flag=value` spellings, so the emitted argv
/// carries exactly one posture rather than two that the vendor CLI silently arbitrates.
/// Pure and total, so the partition is unit-tested without spawning.
// trace:BUG-1699 | ai:claude
pub(crate) fn split_posture_flags(
    agent_type: &str,
    flags: Vec<String>,
) -> (Vec<String>, Vec<String>) {
    // Flags that select an approval/sandbox posture. `true` = consumes a following value.
    let posture: &[(&str, bool)] = match agent_type {
        "claude" => &[
            ("--permission-mode", true),
            ("--settings", true),
            ("--setting-sources", true),
            ("--dangerously-skip-permissions", false),
            // trace:BUG-2151 | ai:claude
            ("--allow-dangerously-skip-permissions", false),
        ],
        "codex" => &[
            // trace:TASK-2631 | ai:codex — native posture also governs CLI aliases.
            ("-s", true),
            ("-a", true),
            ("--yolo", false),
            ("--approve-for-me", false),
            ("--sandbox", true),
            ("--ask-for-approval", true),
            ("--dangerously-bypass-approvals-and-sandbox", false),
            ("--full-auto", false),
        ],
        "antigravity" => &[("--dangerously-skip-permissions", false)],
        _ => &[],
    };
    let mut kept = Vec::new();
    let mut dropped = Vec::new();
    let mut idx = 0;
    while idx < flags.len() {
        let arg = &flags[idx];
        let matched = posture.iter().find(|(name, takes_value)| {
            arg == name || (*takes_value && arg.starts_with(&format!("{name}=")))
                // trace:TASK-2631 | ai:codex — clap accepts attached short-option values.
                || (agent_type == "codex" && matches!(*name, "-s" | "-a") && arg.starts_with(*name))
        });
        match matched {
            Some((name, takes_value)) => {
                dropped.push(arg.clone());
                // `--flag value` spends the next token too; `--flag=value` does not.
                if *takes_value && arg == name {
                    if let Some(value) = flags.get(idx + 1) {
                        dropped.push(value.clone());
                        idx += 1;
                    }
                }
                idx += 1;
            }
            None => {
                kept.push(arg.clone());
                idx += 1;
            }
        }
    }
    (kept, dropped)
}

/// BUG-2158: the ONLY passthrough flags (`--extra-flag`, `[agents.claude]
/// default_flags`) a claude child of a contained parent may carry. `true` =
/// the flag takes a value (`--flag value` or `--flag=value`).
///
/// An allowlist, not a denylist: the contained write boundary is itself a set
/// of Edit/Write allow rules in `--settings`, so any flag that widens tools,
/// directories, plugins, MCP servers or agents (`--add-dir`, `--allowedTools`,
/// `--tools`, `--plugin-dir`, `--plugin-url`, `--mcp-config`, `--agents`, …)
/// widens the boundary — and a denylist misses the next one Claude ships.
/// Everything here only selects the model or how much the model thinks or
/// logs; none of it grants a capability. Keep it that way: adding a flag
/// needs a containment argument, not a convenience one.
// trace:BUG-2158 | ai:claude
pub(crate) const CONTAINED_CLAUDE_PASSTHROUGH_ALLOWLIST: &[(&str, bool)] =
    &[("--model", true), ("--effort", true), ("--verbose", false)];

/// BUG-2158: refuse any passthrough flag a contained parent's claude child
/// would carry that is not on [`CONTAINED_CLAUDE_PASSTHROUGH_ALLOWLIST`].
/// `source` names where the flags came from, for the message. Short flags,
/// stray positionals, and a value that itself looks like a flag are refused
/// too — the parse never guesses.
// trace:BUG-2158 | ai:claude
pub(crate) fn refuse_unallowlisted_contained_passthrough(
    flags: &[String],
    source: &str,
) -> Result<()> {
    let allowed = || {
        CONTAINED_CLAUDE_PASSTHROUGH_ALLOWLIST
            .iter()
            .map(|(name, _)| *name)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let refuse = |flag: &str| -> Result<()> {
        anyhow::bail!(
            "[contained] this session is contained (AIDA_CONTAINED), so a claude child may only \
             carry the passthrough flags {} — refusing to launch it with `{flag}` (from \
             {source}), which could widen the containment boundary. Drop it, or launch from an \
             uncontained shell.",
            allowed()
        )
    };
    let mut idx = 0;
    while idx < flags.len() {
        let arg = flags[idx].as_str();
        let name = arg.split('=').next().unwrap_or(arg);
        let Some((_, takes_value)) = CONTAINED_CLAUDE_PASSTHROUGH_ALLOWLIST
            .iter()
            .find(|(allowed, _)| *allowed == name && arg.starts_with("--"))
        else {
            return refuse(arg);
        };
        let inline_value = arg.len() > name.len();
        if !*takes_value && inline_value {
            return refuse(arg);
        }
        if *takes_value && !inline_value {
            match flags.get(idx + 1) {
                Some(value) if !value.starts_with('-') => idx += 1,
                Some(value) => return refuse(value),
                None => return refuse(arg),
            }
        }
        idx += 1;
    }
    Ok(())
}

/// BUG-2394: re-key a Codex launch's `[agents] mcp` overrides on the tree the
/// seat runs in. [`apply_agent_default_flags`] runs before the seat exists, so
/// it read Codex's project trust for the launcher's `project_root`; Codex
/// trusts (and loads `.codex/config.toml` for) the directory it runs in. The
/// overrides computed for `project_root` are swapped for those of `launch_cwd`
/// when they differ. They are located by value, so a launch that skipped the
/// config defaults (`--no-default-flags`) is left alone; `defaults_applied`
/// covers the one case where the earlier set was empty.
// trace:BUG-2394 | ai:claude
pub(crate) fn rescope_codex_mcp_flags(
    config: &mut AgentLaunchConfig,
    project_root: &std::path::Path,
    launch_cwd: &std::path::Path,
    defaults_applied: bool,
) -> Result<()> {
    if config.agent_type != "codex" || launch_cwd == project_root {
        return Ok(());
    }
    let (_, old) = session::codex_mcp_launch_flags(project_root, project_root)?;
    let (_, new) = session::codex_mcp_launch_flags(project_root, launch_cwd)?;
    if old == new {
        return Ok(());
    }
    let args = &mut config.default_args;
    if old.is_empty() {
        if defaults_applied {
            args.extend(new);
        }
        return Ok(());
    }
    if let Some(at) = args.windows(old.len()).position(|w| w == old.as_slice()) {
        args.splice(at..at + old.len(), new);
    }
    Ok(())
}

/// BUG-2169 S2: point a contained claude launch's `--settings` at the tree
/// the seat will run in. The posture is resolved before the session's tree
/// exists, so [`tool_contained_flags`] scoped the write boundary to the
/// LAUNCHER's git root: a seat launched from the main checkout got the main
/// checkout as its boundary, and a clone seat got none of its own. Once the
/// plan names the tree, the settings are rebuilt from that tree's git root,
/// exactly as `agent resume` does. A launch that is not a contained claude
/// launch is left alone.
// trace:BUG-2169 | ai:claude
pub(crate) fn rescope_contained_settings(
    config: &mut AgentLaunchConfig,
    tree: &std::path::Path,
    role: Option<&str>,
) -> Result<()> {
    // TASK-2712: a native Codex launch's `--add-dir` write set follows the
    // lane's tree the same way; its role decides the gate-ledger grant
    // (reviewer only).
    // trace:TASK-2712 | ai:claude
    // TASK-2032: an entry point run from the host project; the host main is
    // resolved here, once, for both vendors. trace:TASK-2032 | ai:claude
    let host_main = crate::seat_clone::launcher_main();
    if config.agent_type == "codex" {
        return crate::codex_native_sandbox::rescope_codex_native_flags(
            host_main.as_deref(),
            &mut config.default_args,
            tree,
            role,
        );
    }
    if config.agent_type != "claude" || !is_contained_launch(config) {
        return Ok(());
    }
    let at: Vec<usize> = (0..config.default_args.len())
        .filter(|&i| config.default_args[i] == "--settings")
        .collect();
    if at.is_empty() {
        return Ok(());
    }
    // BUG-2985: Claude writes its cwd, even outside Git (no write roots).
    crate::contained_boundary::refuse_hook_overlap([tree])?; // trace:BUG-2985 | ai:claude
    let roots = session::contained_session_write_roots_from(tree);
    let flags = session::claude_contained_flags_for_roots(host_main.as_deref(), &roots)?;
    let settings = flags
        .last()
        .cloned()
        .context("contained launch flags carry no settings document")?;
    for i in at {
        match config.default_args.get_mut(i + 1) {
            Some(slot) => *slot = settings.clone(),
            None => config.default_args.push(settings.clone()),
        }
    }
    Ok(())
}

// trace:BUG-1178 | ai:codex
pub(crate) fn tool_contained_flags(
    host_main: Option<&std::path::Path>,
    agent_type: &str,
) -> Result<Vec<String>> {
    Ok(match agent_type {
        "claude" => {
            let mut flags = Vec::new();
            flags.extend(session::claude_contained_flags(host_main)?);
            flags
        }
        // trace:STORY-1124 | ai:codex
        // TASK-2712: the posture plus the shared write set (`--add-dir`),
        // resolved from this process's tree; `rescope_contained_settings`
        // re-derives it once the lane's tree is known.
        // trace:TASK-2712 | ai:claude
        "codex" => crate::codex_native_sandbox::codex_native_sandbox_flags(host_main)?,
        _ => Vec::new(),
    })
}

// trace:BUG-1178 | ai:codex
pub(crate) fn claude_args_request_dontask(args: &[String]) -> bool {
    args.windows(2)
        .any(|w| w[0] == "--permission-mode" && w[1] == "dontAsk")
}

// trace:BUG-1178 | ai:codex
pub(crate) fn guard_interactive_claude_dontask(agent_type: &str, args: &[String]) -> Result<()> {
    if agent_type == "claude" && claude_args_request_dontask(args) {
        anyhow::bail!(
            "refusing to launch interactive Claude with --permission-mode dontAsk; \
             use contained mode without dontAsk for a promptable TTY, or run a headless drain \
             when no human can answer permission prompts"
        );
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentResumeOptions {
    pub(crate) prompt_enabled: bool,
    pub(crate) direct_target: Option<String>,
    pub(crate) allow_duplicate: bool,
    pub(crate) duplicate_check: bool,
}

impl AgentResumeOptions {
    pub(crate) fn new(
        prompt_enabled: bool,
        direct_target: Option<String>,
        allow_duplicate: bool,
        duplicate_check: bool,
    ) -> Self {
        Self {
            prompt_enabled,
            direct_target,
            allow_duplicate,
            duplicate_check,
        }
    }
}

// trace:STORY-991 | ai:codex
pub(crate) fn agent_resume_prompt_enabled(project_root: &std::path::Path) -> bool {
    let cfg = read_project_config_value(project_root);
    config_lookup(cfg.as_ref(), "agent", "resume_prompt")
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

pub(crate) fn spec_rank(agent: &agent_registry::AgentRegistryView, spec: Option<&str>) -> u8 {
    match spec {
        Some(spec)
            if agent
                .current_spec
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(spec)) =>
        {
            0
        }
        _ => 1,
    }
}

pub(crate) fn agent_launch_views(
    project_root: &std::path::Path,
) -> Vec<agent_registry::AgentRegistryView> {
    let leases = list_leases(project_root);
    let ctx = build_agent_classify_context(project_root, &leases);
    let registry_agents = agent_registry::list_agent_views(project_root, &ctx);
    merge_agent_views_with_lease_fallback(project_root, &leases, registry_agents, &ctx)
}

pub(crate) fn matching_live_duplicate(
    agents: &[agent_registry::AgentRegistryView],
    agent_type: &str,
    role: Option<&str>,
    spec: Option<&str>,
) -> Option<agent_registry::AgentRegistryView> {
    let mut matches: Vec<_> = agents
        .iter()
        .filter(|agent| {
            same_agent_role_view(agent, agent_type, role)
                && agent.ended_at.is_none()
                && agent.status != agent_registry::AgentStatus::Stale
        })
        .cloned()
        .collect();
    matches.sort_by(|a, b| {
        spec_rank(a, spec)
            .cmp(&spec_rank(b, spec))
            .then_with(|| b.started_at.cmp(&a.started_at))
            .then_with(|| a.id.cmp(&b.id))
    });
    matches.into_iter().next()
}

pub(crate) fn matching_ended_resume_candidates(
    project_root: &std::path::Path,
    agent_type: &str,
    role: Option<&str>,
    spec: Option<&str>,
    limit: usize,
) -> Vec<agent_registry::AgentRegistryView> {
    let leases = list_leases(project_root);
    let ctx = build_agent_classify_context(project_root, &leases);
    matching_ended_resume_views_from(
        agent_registry::ended_resumable_agent_views(project_root, &ctx),
        agent_type,
        role,
        spec,
        limit,
    )
}

pub(crate) fn matching_ended_resume_views_from(
    agents: Vec<agent_registry::AgentRegistryView>,
    agent_type: &str,
    role: Option<&str>,
    spec: Option<&str>,
    limit: usize,
) -> Vec<agent_registry::AgentRegistryView> {
    let mut matches: Vec<_> = agents
        .into_iter()
        .filter(|agent| {
            same_agent_role_view(agent, agent_type, role)
                && agent.ended_at.is_some()
                && agent.native_session_id.is_some()
        })
        .collect();
    matches.sort_by(|a, b| {
        spec_rank(a, spec)
            .cmp(&spec_rank(b, spec))
            .then_with(|| b.ended_at.cmp(&a.ended_at))
            .then_with(|| a.id.cmp(&b.id))
    });
    matches.truncate(limit);
    matches
}

pub(crate) fn agent_launch_should_prompt(
    headless: bool,
    stdin_tty: bool,
    stderr_tty: bool,
) -> bool {
    stdin_tty && stderr_tty && !headless
}

// trace:BUG-1019 | ai:codex
pub(crate) fn live_duplicate_allows_anyway_prompt(
    project_root: &std::path::Path,
    role: Option<&str>,
    current_spec: Option<&str>,
    worktree_path: &std::path::Path,
) -> bool {
    let cfg = agent_registry::Config::load(project_root);
    agent_registry::same_scope_conflict(project_root, &cfg, role, current_spec, worktree_path)
        .is_none()
}

pub(crate) fn agent_identity_for_view(agent: &agent_registry::AgentRegistryView) -> String {
    agent
        .name
        .clone()
        .unwrap_or_else(|| format!("{}#{}", agent.agent_type, agent.pid))
}

pub(crate) fn local_time_label(at: chrono::DateTime<chrono::Utc>) -> String {
    at.with_timezone(&chrono::Local)
        .format("%Y-%m-%d %H:%M:%S %Z")
        .to_string()
}

pub(crate) fn render_live_duplicate_block(agent: &agent_registry::AgentRegistryView) -> String {
    let now = chrono::Utc::now();
    let elapsed = agent_registry::humanize_elapsed(agent_registry::elapsed_secs_clamped(
        now,
        agent.started_at,
    ));
    let identity = agent_identity_for_view(agent);
    format!(
        "A live {vendor}/{role} agent already exists:\n  name: {name}\n  spec: {spec}\n  pid: {pid}\n  tty: {tty}\n  started: {started}\n  elapsed: {elapsed}\n  resume: aida agent resume {name}",
        vendor = agent.agent_type,
        role = agent.role.as_deref().unwrap_or("(none)"),
        name = identity,
        spec = agent.current_spec.as_deref().unwrap_or("(none)"),
        pid = if agent.source == "lease" {
            "-".to_string()
        } else {
            agent.pid.to_string()
        },
        tty = agent.tty.as_deref().unwrap_or("(unknown)"),
        started = local_time_label(agent.started_at),
        elapsed = elapsed,
    )
}

pub(crate) fn resume_unavailable_reason(
    project_root: &std::path::Path,
    agent: &agent_registry::AgentRegistryView,
) -> Option<String> {
    if !agent.worktree_path.exists() {
        return Some(format!(
            "worktree missing: {}",
            agent.worktree_path.display()
        ));
    }
    let native = agent.native_session_id.as_deref()?;
    verify_agent_native_session_available(
        project_root,
        &agent.agent_type,
        &agent.worktree_path,
        native,
    )
    .err()
    .map(|err| err.to_string())
}

pub(crate) fn format_agent_resume_candidate(
    project_root: &std::path::Path,
    agent: &agent_registry::AgentRegistryView,
) -> String {
    let now = chrono::Utc::now();
    let age = agent
        .ended_at
        .map(|at| agent_registry::humanize_elapsed(agent_registry::elapsed_secs_clamped(now, at)))
        .unwrap_or_else(|| "?".to_string());
    let id = agent_identity_for_view(agent);
    let title = agent.description.as_deref().unwrap_or("(none)");
    let base = format!(
        "{id}  age:{age}  role:{role}  spec:{spec}  worktree:{worktree}  title:{title}",
        role = agent.role.as_deref().unwrap_or("(none)"),
        spec = agent.current_spec.as_deref().unwrap_or("(none)"),
        worktree = agent.worktree_path.display(),
    );
    match resume_unavailable_reason(project_root, agent) {
        Some(reason) => format!("{}  unavailable: {}", base.dimmed(), reason.dimmed()),
        None => base,
    }
}

pub(crate) fn choose_latest_resume_candidate(
    project_root: &std::path::Path,
    agent_type: &str,
    role: Option<&str>,
    spec: Option<&str>,
) -> Result<Option<agent_registry::AgentRegistryEntry>> {
    let Some(candidate) = matching_ended_resume_candidates(project_root, agent_type, role, spec, 1)
        .into_iter()
        .next()
    else {
        return Ok(None);
    };
    agent_registry::resolve_resumable_ended_agent(project_root, &candidate.id).map(Some)
}

pub(crate) fn maybe_handle_agent_resume_or_duplicate(
    project_root: &std::path::Path,
    agent_type: &str,
    role: Option<&str>,
    spec: Option<&str>,
    resume: &AgentResumeOptions,
) -> Result<bool> {
    if let Some(target) = resume.direct_target.as_deref() {
        let entry = if target.eq_ignore_ascii_case("latest") {
            choose_latest_resume_candidate(project_root, agent_type, role, spec)?.ok_or_else(
                || anyhow::anyhow!("no ended resumable {agent_type} agent found for this role"),
            )?
        } else {
            agent_registry::resolve_resumable_ended_agent(project_root, target)?
        };
        agent_resume_ended(project_root, entry)?;
        return Ok(true);
    }

    let headless = std::env::var("AIDA_HEADLESS").as_deref() == Ok("1");
    let interactive = agent_launch_should_prompt(
        headless,
        std::io::stdin().is_terminal(),
        std::io::stderr().is_terminal(),
    );

    // A generic pool member is not a duplicate: it launches beside the live
    // members under its own handle. trace:TASK-b6b1278890774ef993d2ebc327862470-121 | ai:claude
    if resume.duplicate_check && !agent_registry::is_pool_launch(role, spec) {
        if let Some(live) =
            matching_live_duplicate(&agent_launch_views(project_root), agent_type, role, spec)
        {
            let block = render_live_duplicate_block(&live);
            if !live_duplicate_allows_anyway_prompt(project_root, role, spec, project_root) {
                eprintln!("{block}");
                enforce_agent_singleton_preflight(project_root, role, spec, project_root)?;
                return Ok(true);
            }
            if interactive {
                eprintln!("{block}");
                if !resume.allow_duplicate {
                    // ?-exempt: the duplicate block above is the local context card.
                    let launch = inquire::Confirm::new("Launch another anyway?")
                        .with_default(false)
                        .prompt()
                        .unwrap_or(false);
                    if !launch {
                        eprintln!("Launch cancelled.");
                        return Ok(true);
                    }
                }
            } else {
                eprintln!("warning: {block}");
            }
        }
    }

    if !(resume.prompt_enabled && agent_resume_prompt_enabled(project_root) && interactive) {
        return Ok(false);
    }

    let candidates = matching_ended_resume_candidates(project_root, agent_type, role, spec, 5);
    if candidates.is_empty() {
        return Ok(false);
    }
    let fresh_label = "Start a new session".to_string();
    let labels: Vec<String> = std::iter::once(fresh_label.clone())
        .chain(
            candidates
                .iter()
                .map(|agent| format_agent_resume_candidate(project_root, agent)),
        )
        .collect();
    let prompt = format!(
        "Resume a recent {agent_type}/{role} session?",
        role = role.unwrap_or("implementer")
    );
    let pick = match crate::prompt_select::select(&prompt, labels.clone())
        .with_help_message("arrows to move, type to filter, Enter to choose, Esc to start new")
        .prompt()
    {
        Ok(pick) => pick,
        Err(inquire::InquireError::OperationCanceled)
        | Err(inquire::InquireError::OperationInterrupted) => return Ok(false),
        Err(e) => return Err(anyhow::anyhow!("agent resume picker failed: {e}")),
    };
    if pick == fresh_label {
        return Ok(false);
    }
    let idx = labels
        .iter()
        .position(|l| l == &pick)
        .map(|p| p.saturating_sub(1))
        .unwrap_or(0);
    if let Some(reason) = resume_unavailable_reason(project_root, &candidates[idx]) {
        eprintln!(
            "cannot resume {}: {reason}",
            agent_identity_for_view(&candidates[idx])
        );
        return Ok(true);
    }
    let entry = agent_registry::resolve_resumable_ended_agent(project_root, &candidates[idx].id)?;
    agent_resume_ended(project_root, entry)?;
    Ok(true)
}

/// BUG-2151: the Claude `agent new` launch posture.
// trace:BUG-2151 | ai:claude
pub(crate) struct ClaudeNewPosture {
    /// Contained settings are composed by `apply_agent_default_flags` only
    /// after passthrough validation; `contained` carries the posture until then.
    pub(crate) default_args: Vec<String>,
    pub(crate) contained: bool,
    /// The launcher set the posture itself, so the `[agents]` knobs and
    /// per-tool posture flags must not add another.
    pub(crate) explicit: bool,
}

/// BUG-2151 (ruling on BUG-2133: containment is monotonic). Resolve the
/// posture for `aida agent new claude`:
///
/// - A contained PARENT (`AIDA_CONTAINED`, parsed strictly by the caller)
///   always wins: the child is contained, and `--permission-mode` (the only
///   claude posture flag) is refused rather than honoured.
/// - `--permission-mode` / `--sandbox` are operator posture flags and may
///   override the `[agents] contained` CONFIG knob, never the env.
/// - `--bg` is NOT a posture flag. Under the contained knob a detached launch
///   stays contained; only an uncontained `--bg` launch is forced to
///   `bypassPermissions` (no answerable TTY).
// trace:BUG-2151 | ai:claude
pub(crate) fn resolve_claude_new_posture(
    permission_mode: Option<&str>,
    sandbox: bool,
    bg: bool,
    parent_contained: bool,
    knob_contained: impl FnOnce() -> Result<bool>,
) -> Result<ClaudeNewPosture> {
    // STORY-495: faithful default — inject `--permission-mode` only when the
    // operator passed it explicitly. Otherwise leave Claude on its native
    // posture and let the uniform `[agents] bypass` knob (applied in
    // `apply_agent_default_flags`) decide whether to flip the whole fleet.
    if sandbox && permission_mode.is_some() {
        anyhow::bail!(
            "--sandbox and --permission-mode are mutually exclusive Claude launch postures"
        );
    }
    // trace:BUG-2172 | ai:codex
    crate::session::refuse_contained_permission_override(permission_mode, parent_contained)?;
    let contained_posture = || -> Result<ClaudeNewPosture> {
        // trace:TASK-2708 | ai:codex — decide posture without composing a
        // boundary. Invalid passthrough flags must refuse before trusted
        // wrapper policy lookup or any launch setup.
        Ok(ClaudeNewPosture {
            default_args: Vec::new(),
            contained: true,
            explicit: true,
        })
    };
    if let Some(m) = permission_mode {
        return Ok(ClaudeNewPosture {
            default_args: vec!["--permission-mode".to_string(), m.to_string()],
            contained: false,
            explicit: true,
        });
    }
    if sandbox || parent_contained {
        return contained_posture();
    }
    if bg {
        if knob_contained()? {
            eprintln!(
                "{} --bg under [agents] contained: the detached session stays contained.",
                crate::glyph(crate::glyphs::Glyph::InfoAlt).cyan()
            );
            return contained_posture();
        }
        // STORY-495: a detached `--bg` launch has no answerable TTY, so a
        // native (prompting) child would hang forever on the first
        // permission prompt. Force bypass and say so. An explicit
        // `--permission-mode` still wins (handled above).
        eprintln!(
            "{} --bg detaches from this terminal (no answerable prompt); forcing \
             --permission-mode bypassPermissions. Pass --permission-mode <mode> to override.",
            crate::glyph(crate::glyphs::Glyph::InfoAlt).cyan()
        );
        return Ok(ClaudeNewPosture {
            default_args: vec![
                "--permission-mode".to_string(),
                "bypassPermissions".to_string(),
            ],
            contained: false,
            explicit: true,
        });
    }
    Ok(ClaudeNewPosture {
        default_args: Vec::new(),
        contained: false,
        explicit: false,
    })
}

/// BUG-2151: fail closed on the final `agent new` argv. When this process is
/// contained (`AIDA_CONTAINED`, parsed strictly — a typo errors), the child
/// must be a containable tool, must be marked contained (so the child env
/// keeps `AIDA_CONTAINED=1`), and must carry no posture flag beyond the
/// containment flags themselves (no `--permission-mode`, no
/// `--dangerously-*`, no second `--settings`) — whatever the launcher flags,
/// the agents.toml defaults, or a `--` passthrough tried to add.
// trace:BUG-2151 | ai:claude
pub(crate) fn refuse_uncontained_child_of_contained_parent(
    config: &AgentLaunchConfig,
) -> Result<()> {
    if !session::aida_contained_env()? {
        // Final defaults and explicit bypass options are checked before a
        // role, lease, worktree or registry row can be created.
        // trace:TASK-3048 | ai:codex
        if let Some(vendor) = session::HeadlessVendor::parse(config.agent_type) {
            crate::containment::refuse_unreceipted_bypass(vendor.as_str(), &config.default_args)?;
        }
        return Ok(());
    }
    let containable = session::HeadlessVendor::parse(config.agent_type)
        .is_some_and(|v| session::containment_applied(v, true, None));
    if !containable {
        anyhow::bail!(
            "[contained] this session is contained (AIDA_CONTAINED), but `{}` cannot run an \
             AIDA-contained session — refusing to launch it uncontained. Launch \
             `aida agent new claude`, or launch from an uncontained shell.",
            config.agent_type
        );
    }
    let (_, posture) = split_posture_flags(config.agent_type, config.default_args.clone());
    let mut posture_names: Vec<&str> = posture
        .iter()
        .filter(|a| a.starts_with("--"))
        .map(|a| a.split('=').next().unwrap_or(a))
        .collect();
    posture_names.sort_unstable();
    let only_containment = posture_names == ["--setting-sources", "--settings"];
    if !is_contained_launch(config) || !only_containment {
        anyhow::bail!(
            "[contained] this session is contained (AIDA_CONTAINED), so every agent it \
             launches must be contained too — refusing to launch `{}` with posture flags \
             [{}]. Drop the posture override, or launch from an uncontained shell.",
            config.agent_type,
            posture.join(" ")
        );
    }
    Ok(())
}

/// TASK-1781: `--no-default-flags` skips agents.toml, and with it the
/// `[agents] contained` knob. It is the operator's escape hatch from those
/// defaults, so a contained parent may not use it.
// trace:TASK-1952 | trace:TASK-1781 | ai:claude
pub(crate) fn refuse_no_default_flags_under_contained_parent(
    parent_contained: bool,
    flag_options: &AgentDefaultFlagOptions,
) -> Result<()> {
    if parent_contained && !flag_options.use_config_defaults {
        anyhow::bail!(
            "[contained] this session is contained (AIDA_CONTAINED), so it may not pass \
             --no-default-flags: that flag skips agents.toml, including the [agents] contained \
             posture, and is reserved for the operator. Drop it, or launch from an \
             uncontained shell."
        );
    }
    Ok(())
}

/// The child role: for a restore only the typed one (the row has the rest),
/// else flag, picker, default; `None` when the picker was cancelled.
// trace:STORY-HOME-1158 | ai:claude
fn launch_role(
    restoring: bool,
    cwd: Option<&std::path::Path>,
    role: Option<String>,
    vendor: &str,
) -> Result<Option<Option<String>>> {
    if restoring {
        return Ok(Some(role));
    }
    Ok(resolve_child_role(&child_role_project_root(cwd)?, role, vendor)?.map(Some))
}

// why: command-dispatch fn whose params mirror distinct CLI flags; bundling into a struct adds indirection without clarifying the call sites.
#[allow(clippy::too_many_arguments)]
pub(crate) fn agent_new_claude(
    role: Option<String>,
    spec: Option<String>,
    force: bool,
    cwd: Option<&std::path::Path>,
    permission_mode: Option<&str>,
    sandbox: bool,
    context: AgentContextOptions,
    title: bool,
    noexec: bool,
    show_prompt: bool,
    verbose: bool,
    prompt: AgentPromptOptions,
    resume: AgentResumeOptions,
    flag_options: AgentDefaultFlagOptions,
    name: Option<String>,
    description: Option<String>,
    bg: bool,
) -> Result<()> {
    // BUG-2151: resolve the launch posture BEFORE the role picker, so a
    // contained parent (or a malformed AIDA_CONTAINED) refuses before any
    // interaction. trace:BUG-2151 | ai:claude
    let parent_contained = session::aida_contained_env()?;
    refuse_no_default_flags_under_contained_parent(parent_contained, &flag_options)?;
    let knob_contained = || -> Result<bool> {
        if !flag_options.use_config_defaults {
            return Ok(false);
        }
        let base = cwd
            .map(std::path::PathBuf::from)
            .unwrap_or(std::env::current_dir()?);
        let root = agent_launch_project_root_from(&find_aida_project_root_from(&base)?);
        crate::agent_config::load_agents_contained(&root)
    };
    // Fresh foreground and AIDA-supervised background launches own wrapper composition.
    // trace:TASK-3219 | ai:codex
    let wrapper_root = child_role_project_root(cwd)?;
    let _wrapper_composition = (session::claude_uses_contained_wrapper(&wrapper_root)?)
        .then(session::ClaudeWrapperComposition::enter);
    let ClaudeNewPosture {
        mut default_args,
        contained,
        explicit,
    } = resolve_claude_new_posture(
        permission_mode,
        sandbox,
        bg,
        parent_contained,
        knob_contained,
    )?;
    drop(_wrapper_composition);
    // TASK-646: resolve the child role (flag → picker → implementer default)
    // before any launch work. A cancelled picker aborts cleanly.
    let restoring = flag_options.rotate && resume.direct_target.is_some();
    let role = match launch_role(restoring, cwd, role, "claude")? {
        Some(r) => r,
        None => {
            eprintln!(
                "{} launch cancelled — no role selected.",
                crate::glyph(crate::glyphs::Glyph::Cross).yellow()
            );
            return Ok(());
        }
    };
    // The picker has now resolved the child seat; never report the raw CLI role.
    // trace:STORY-1486 | ai:codex
    crate::launch_permission_profile::print_git_policy(
        &child_role_project_root(cwd)?,
        role.as_deref(),
        flag_options.declared_git_read_only,
        noexec,
        verbose,
        show_prompt || context.show,
    );
    // SPIKE-34: when `--bg` is set, append it to the argv so `claude --bg`
    // dispatches the session to the background supervisor instead of
    // running foreground in this terminal. Forces the bg-aware dispatch
    // path below. trace:SPIKE-34 | ai:claude
    if bg && !(contained && session::claude_uses_contained_wrapper(&wrapper_root)?) {
        default_args.push("--bg".to_string());
    }
    let config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "claude",
        binary: "claude",
        default_args,
        prompt_style: session::HeadlessVendor::Claude.profile().interactive_prompt,
        contained,
    };
    if bg {
        agent_new_bg_dispatch(
            config,
            role,
            spec,
            force,
            cwd,
            context,
            title,
            noexec,
            show_prompt,
            verbose,
            prompt,
            resume,
            flag_options,
            name,
            description,
            explicit,
        )
    } else {
        agent_new_with_config(
            config,
            role,
            spec,
            force,
            cwd,
            context,
            title,
            noexec,
            show_prompt,
            verbose,
            prompt,
            resume,
            flag_options,
            name,
            description,
            explicit,
        )
    }
}

// trace:STORY-433 | ai:codex
// why: command-dispatch fn whose params mirror distinct CLI flags; bundling into a struct adds indirection without clarifying the call sites.
#[allow(clippy::too_many_arguments)]
pub(crate) fn agent_new_codex(
    role: Option<String>,
    spec: Option<String>,
    force: bool,
    cwd: Option<&std::path::Path>,
    bypass_sandbox: bool,
    context: AgentContextOptions,
    title: bool,
    noexec: bool,
    show_prompt: bool,
    verbose: bool,
    prompt: AgentPromptOptions,
    resume: AgentResumeOptions,
    flag_options: AgentDefaultFlagOptions,
    name: Option<String>,
    description: Option<String>,
) -> Result<()> {
    agent_new_codex_wake(
        role,
        spec,
        force,
        cwd,
        bypass_sandbox,
        context,
        title,
        noexec,
        show_prompt,
        verbose,
        prompt,
        resume,
        flag_options,
        name,
        description,
        false,
    )
}

/// [`agent_new_codex`] with the launch's `--no-mail-wake` choice.
// trace:STORY-HOME-096 | ai:claude
// why: command-dispatch fn whose params mirror distinct CLI flags; bundling into a struct adds indirection without clarifying the call sites.
#[allow(clippy::too_many_arguments)]
pub(crate) fn agent_new_codex_wake(
    role: Option<String>,
    spec: Option<String>,
    force: bool,
    cwd: Option<&std::path::Path>,
    bypass_sandbox: bool,
    context: AgentContextOptions,
    title: bool,
    noexec: bool,
    show_prompt: bool,
    verbose: bool,
    prompt: AgentPromptOptions,
    resume: AgentResumeOptions,
    flag_options: AgentDefaultFlagOptions,
    name: Option<String>,
    description: Option<String>,
    no_mail_wake: bool,
) -> Result<()> {
    // TASK-1781: a contained parent refuses codex before the role picker.
    // trace:TASK-1952 | trace:TASK-1781 | ai:claude
    refuse_uncontained_child_of_contained_parent(&AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "codex",
        binary: "codex",
        default_args: Vec::new(),
        prompt_style: session::HeadlessVendor::Codex.profile().interactive_prompt,
        contained: false,
    })?;
    // TASK-646: resolve the child role before launch (flag → picker → default).
    let restoring = flag_options.rotate && resume.direct_target.is_some();
    let role = match launch_role(restoring, cwd, role, "codex")? {
        Some(r) => r,
        None => {
            eprintln!(
                "{} launch cancelled — no role selected.",
                crate::glyph(crate::glyphs::Glyph::Cross).yellow()
            );
            return Ok(());
        }
    };
    // The picker has now resolved the child seat; never report the raw CLI role.
    // trace:STORY-1486 | ai:codex
    crate::launch_permission_profile::print_git_policy(
        &child_role_project_root(cwd)?,
        role.as_deref(),
        flag_options.declared_git_read_only,
        noexec,
        verbose,
        show_prompt || context.show,
    );
    // BUG-2007: a codex TUI attached to the shared app-server daemon runs its
    // hooks (and tools) with the daemon's environment, i.e. whichever shell
    // first started the daemon, so the child got another session's role and
    // grant. Run it standalone so its own AIDA_SESSION_ROLE/grant apply.
    // trace:BUG-2007 | ai:claude
    let mut default_args = vec![CODEX_NO_DAEMON_FLAG.to_string()];
    if bypass_sandbox {
        default_args.push("--dangerously-bypass-approvals-and-sandbox".to_string());
    }
    let config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "codex",
        binary: "codex",
        default_args,
        prompt_style: session::HeadlessVendor::Codex.profile().interactive_prompt,
        contained: false,
    };
    // STORY-495: `--bypass-sandbox` is an explicit posture; without it the
    // uniform knob is free to inject the bypass flag.
    agent_new_with_config_wake(
        config,
        role,
        spec,
        force,
        cwd,
        context,
        title,
        noexec,
        show_prompt,
        verbose,
        prompt,
        resume,
        flag_options,
        name,
        description,
        bypass_sandbox,
        no_mail_wake,
        None,
    )
}

/// Who allowed an uncontained start: the operator at a plain terminal, or the
/// operator's committed default-branch config.
// trace:STORY-HOME-1053 | ai:claude
pub(crate) enum UncontainedConsent {
    Terminal(String),
    TrustedConfig(crate::events::ConfigConsent),
}

// trace:STORY-434 | ai:codex
// why: command-dispatch fn whose params mirror distinct CLI flags; bundling into a struct adds indirection without clarifying the call sites.
#[allow(clippy::too_many_arguments)]
pub(crate) fn agent_new_antigravity(
    role: Option<String>,
    spec: Option<String>,
    force: bool,
    cwd: Option<&std::path::Path>,
    bypass_sandbox: bool,
    context: AgentContextOptions,
    title: bool,
    noexec: bool,
    show_prompt: bool,
    verbose: bool,
    prompt: AgentPromptOptions,
    mut resume: AgentResumeOptions,
    mut flag_options: AgentDefaultFlagOptions,
    name: Option<String>,
    description: Option<String>,
) -> Result<()> {
    // trace:BUG-2908 | ai:codex
    let vendor = session::HeadlessVendor::Agy.profile();
    // Before the containment question, before a grant is asked for.
    // trace:STORY-4551 | ai:claude
    crate::vendors::refuse_seat_role(vendor, role.as_deref(), flag_options.seat.as_deref())?;
    // trace:TASK-4292 | ai:codex
    let uncontained = flag_options.uncontained == Some(true);
    use crate::launch_defaults::{configured_containment, uncontained_seat_hint};
    // trace:BUG-2953 | ai:claude
    let mut operator = uncontained
        .then(|| crate::gate::seat_authority::terminal_operator(Some("uncontained")))
        .transpose()
        .map(|name| name.map(UncontainedConsent::Terminal))
        .map_err(|check| {
            let error = uncontained_seat_hint(anyhow::anyhow!("{check:#}"));
            crate::launch_defaults::with_consent_reason(error, &check)
        })?;
    if uncontained && resume.direct_target.is_some() {
        anyhow::bail!("--uncontained conflicts with --resume");
    }
    // TASK-1781: a contained parent refuses agy before the role picker.
    // trace:TASK-1952 | trace:TASK-1781 | ai:claude
    refuse_uncontained_child_of_contained_parent(&AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: "antigravity",
        binary: "agy",
        // Refuse the explicit legacy bypass before the role picker too.
        // trace:TASK-3048 | ai:codex
        default_args: if bypass_sandbox {
            tool_bypass_flags("antigravity")
        } else {
            Vec::new()
        },
        prompt_style: session::HeadlessVendor::Agy.profile().interactive_prompt,
        contained: false,
    })?;
    // Vendor validation has already refused --bg.
    let may_ask = !uncontained
        && flag_options.use_config_defaults
        && !(noexec || show_prompt || context.show)
        && resume.direct_target.is_none()
        && flag_options.extra_flags.is_empty()
        && flag_options.effort_override.is_none();
    if uncontained || may_ask {
        let base = cwd
            .map(std::path::PathBuf::from)
            .unwrap_or(std::env::current_dir()?);
        let root = agent_launch_project_root_from(&find_aida_project_root_from(&base)?);
        let refused =
            may_ask && configured_containment(&root, vendor.launch_name, bypass_sandbox)?.is_err();
        // The operator's committed choice stands in for the question, but only
        // in an interactive human shell (never a lane), checked before the
        // read; TASK-1781 has already refused above. An unreadable choice
        // grants nothing and leaves the per-launch question.
        // trace:STORY-HOME-1053 | ai:claude
        let env = aida_core::exec_context::Environment::capture();
        // trace:STORY-4076 | ai:claude
        let lane = env
            .get(crate::headless_background::LANE_MARKER_ENV)
            .is_some();
        let interactive = crate::gate::seat_authority::standing_consent_context(&env, lane).is_ok();
        let committed = if refused && interactive {
            crate::agent_config::trusted_agy_uncontained_consent(&root).unwrap_or_else(|error| {
                eprintln!("Your committed choice to start without containment could not be read, so it does not apply here: {error:#}");
                None
            })
        } else {
            None
        };
        // The same foreground check again, after the lookup and right before
        // consent is granted. trace:STORY-4076 | ai:claude
        let committed = committed
            .filter(|_| crate::gate::seat_authority::standing_consent_context(&env, lane).is_ok());
        let ask = refused
            && committed.is_none()
            && crate::gate::seat_authority::terminal_operator(None).is_ok();
        if let Some(consent) = committed {
            operator = Some(UncontainedConsent::TrustedConfig(consent));
        }
        if ask || uncontained || operator.is_some() {
            let flags = if flag_options.use_config_defaults {
                crate::agent_config::load_agent_default_flags(&root, vendor.launch_name)?
            } else {
                Vec::new()
            };
            if ask {
                eprintln!("Antigravity can't run inside AIDA's containment yet. You can start this one session without it.");
            }
            if !flags.is_empty() {
                eprintln!(
                    "Left out of this start: {} (from your agents.toml)",
                    flags.join(" ").escape_debug()
                );
            }
            if ask {
                match crate::gate::seat_authority::terminal_operator(Some("uncontained")) {
                    Ok(value) => operator = Some(UncontainedConsent::Terminal(value)),
                    Err(error)
                        if error.to_string() == "confirmation must be typed at a terminal" =>
                    {
                        eprintln!("Nothing was started.");
                        return Ok(());
                    }
                    Err(error) => return Err(error),
                }
            }
            flag_options.uncontained = Some(true);
            flag_options.use_config_defaults = false;
        }
    }
    resume.prompt_enabled &= operator.is_none();
    // TASK-646: resolve the child role before launch (flag → picker → default).
    let role = match resolve_child_role(&child_role_project_root(cwd)?, role, "antigravity")? {
        Some(r) => Some(r),
        None => {
            eprintln!(
                "{} launch cancelled — no role selected.",
                crate::glyph(crate::glyphs::Glyph::Cross).yellow()
            );
            return Ok(());
        }
    };
    // The picker offers no advisor here; a picked role is checked anyway.
    // trace:STORY-4551 | ai:claude
    crate::vendors::refuse_seat_role(vendor, role.as_deref(), flag_options.seat.as_deref())?;
    // The picker has now resolved the child seat; never report the raw CLI role.
    // trace:STORY-1486 | ai:codex
    crate::launch_permission_profile::print_git_policy(
        &child_role_project_root(cwd)?,
        role.as_deref(),
        flag_options.declared_git_read_only,
        noexec,
        verbose,
        show_prompt || context.show,
    );
    let mut default_args = Vec::new();
    if bypass_sandbox {
        default_args.push("--dangerously-skip-permissions".to_string());
    }
    let config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: vendor.launch_name,
        binary: "agy",
        default_args,
        prompt_style: vendor.interactive_prompt,
        contained: false,
    };
    // STORY-495: `--bypass-sandbox` is an explicit posture; without it the
    // uniform knob is free to inject the bypass flag.
    agent_new_with_config_wake(
        config,
        role,
        spec,
        force,
        cwd,
        context,
        title,
        noexec,
        show_prompt,
        verbose,
        prompt,
        resume,
        flag_options,
        name,
        description,
        bypass_sandbox || operator.is_some(),
        false,
        operator,
    )
}

// why: command-dispatch fn whose params mirror distinct CLI flags; bundling into a struct adds indirection without clarifying the call sites.
#[allow(clippy::too_many_arguments)]
pub(crate) fn agent_new_with_config(
    config: AgentLaunchConfig,
    role: Option<String>,
    spec: Option<String>,
    force: bool,
    cwd: Option<&std::path::Path>,
    context: AgentContextOptions,
    title: bool,
    noexec: bool,
    show_prompt: bool,
    verbose: bool,
    prompt: AgentPromptOptions,
    resume: AgentResumeOptions,
    flag_options: AgentDefaultFlagOptions,
    name: Option<String>,
    description: Option<String>,
    explicit_permission: bool,
) -> Result<()> {
    agent_new_with_config_wake(
        config,
        role,
        spec,
        force,
        cwd,
        context,
        title,
        noexec,
        show_prompt,
        verbose,
        prompt,
        resume,
        flag_options,
        name,
        description,
        explicit_permission,
        false,
        None,
    )
}

/// [`agent_new_with_config`] with the launch's `--no-mail-wake` choice.
// trace:STORY-HOME-096 | ai:claude
// why: command-dispatch fn whose params mirror distinct CLI flags; bundling into a struct adds indirection without clarifying the call sites.
#[allow(clippy::too_many_arguments)]
pub(crate) fn agent_new_with_config_wake(
    mut config: AgentLaunchConfig,
    role: Option<String>,
    mut spec: Option<String>,
    force: bool,
    cwd: Option<&std::path::Path>,
    context: AgentContextOptions,
    title: bool,
    noexec: bool,
    show_prompt: bool,
    verbose: bool,
    prompt: AgentPromptOptions,
    mut resume: AgentResumeOptions,
    flag_options: AgentDefaultFlagOptions,
    name: Option<String>,
    mut description: Option<String>,
    explicit_permission: bool,
    no_mail_wake: bool,
    operator: Option<UncontainedConsent>,
) -> Result<()> {
    let base = cwd
        .map(std::path::PathBuf::from)
        .unwrap_or(std::env::current_dir()?);
    let discovered_root = find_aida_project_root_from(&base)?;
    let project_root = agent_launch_project_root_from(&discovered_root);
    // This scope belongs only to fresh foreground agent-new, never resume/background.
    // trace:TASK-3219 | ai:codex
    let wrapper = config.agent_type == crate::vendors::supervised_background_name()
        && config.contained
        && session::claude_uses_contained_wrapper(&project_root)?;
    enforce_agent_type_enabled(&project_root, config.agent_type)?;
    let binary = find_executable_on_path(config.binary).ok_or_else(|| {
        anyhow::anyhow!(
            "`{}` is not on PATH — install {} or activate the environment \
             that provides it, then retry `aida agent new {}`",
            config.binary,
            config.agent_type,
            config.agent_type
        )
    })?;
    // Rotation covers claude and codex: `--rotate`, else
    // `[agents.<vendor>] rotate = true` on a terminal launch (a scripted or
    // piped launch never rotates unless it passed `--rotate`).
    // trace:STORY-B6B1278890774EF993D2EBC327862470-101 | ai:claude
    // trace:STORY-B6B1278890774EF993D2EBC327862470-150 | ai:claude
    let explicit_rotate = flag_options.rotate;
    let config_rotate = flag_options.use_config_defaults
        && crate::agent_rotation::rotation_supported(config.agent_type)
        && load_agents_tool_bool(&project_root, config.agent_type, "rotate")?.unwrap_or(false);
    // An old `rotate = true` never fails a start it can not apply to.
    // trace:STORY-4551 | ai:claude
    if !crate::agent_rotation::rotation_supported(config.agent_type)
        && load_agents_tool_bool(&project_root, config.agent_type, "rotate").ok()
            == Some(Some(true))
    {
        eprintln!(
            "  rotation: off; `rotate = true` in [agents.{}] has no effect, this session can not \
             be supervised across rotations yet",
            config.agent_type
        );
    }
    let mut rotate = crate::agent_rotation::rotation_enabled(
        config.agent_type,
        explicit_rotate,
        config_rotate,
        std::io::stdin().is_terminal(),
    );
    // `--rotate --resume` restores a crashed seat; the config default leaves
    // a resume unsupervised. trace:STORY-HOME-1158 | ai:claude
    let (mut restore, mut restored) = (None, None);
    anyhow::ensure!(
        !(rotate && explicit_rotate && noexec) || resume.direct_target.is_some(),
        "`--rotate` takes `--no-exec` only with `--resume`, to check a restore"
    );
    if rotate && resume.direct_target.is_some() {
        match explicit_rotate {
            true => restore = resume.direct_target.take(),
            false => {
                eprintln!("  rotation: off for a resumed session");
                rotate = false;
            }
        }
    }
    // A supervised launch starts a new session, so the resume picker never
    // turns it into an unsupervised resume.
    if rotate {
        resume.prompt_enabled = false;
    }
    // trace:BUG-2394 | ai:claude
    let codex_mcp_defaults = flag_options.use_config_defaults;
    let composition = wrapper.then(session::ClaudeWrapperComposition::enter);
    // A named seat is validated before any side effect. trace:STORY-2745 | ai:claude
    let seat = flag_options
        .seat
        .as_deref()
        .map(crate::seat_rotation::sanitize_seat)
        .transpose()?;
    let explicit_args = config.default_args.len();
    // trace:BUG-2996 | ai:codex
    let can_drop_bypass = flag_options.can_drop_bypass(explicit_permission);
    // BUG-2985: checked once rescoped to plan.launch_cwd. trace:BUG-2985 | ai:claude
    let deferred = crate::contained_boundary::DeferHookCheck::enter();
    apply_agent_default_flags(
        &mut config,
        &project_root,
        flag_options,
        explicit_permission,
    )?;
    drop(deferred);
    anyhow::ensure!(
        operator.is_none() || config.default_args.len() == explicit_args,
        "--uncontained requires a fresh launch without vendor passthrough flags; drop --extra-flag or use --no-default-flags"
    );
    drop(composition);
    // BUG-2151: a contained parent contains every child, whatever the flags.
    // Checked before any preview or side effect. trace:BUG-2151 | ai:claude
    refuse_uncontained_child_of_contained_parent(&config)?;
    guard_interactive_claude_dontask(config.agent_type, &config.default_args)?;
    // A restore is checked before every preview and every write.
    // trace:STORY-HOME-1158 | ai:claude
    if let Some(target) = restore.as_deref() {
        use crate::agent_restore_proof as restore;
        #[rustfmt::skip]
        let ask = restore::RestoreAsk { role: role.as_deref(), spec: spec.is_some(), bg: false, cwd, name: name.as_deref(), seat: seat.as_deref() };
        let (row, dir) = restore::restore_checks(&project_root, config.agent_type, target, &ask)?;
        restore::print_restore_checked(&row, &dir, noexec);
        if noexec {
            return Ok(());
        }
        config.delegate_seats = row.delegate_seats.clone();
        // BUG-3037: a restore keeps the crashed seat's description unless one is
        // given; nothing asks for one. trace:BUG-3037 | ai:claude
        description =
            agent_registry::normalize_description(description).or(row.description.clone());
        restored = Some(restore::restore_plan(&project_root, row, dir));
    }

    // BUG-408: `--show-context` is a PURE PREVIEW. Render the launch-context
    // snapshot from a dry plan and return without launching — no `session_start`,
    // so no worktree, no lease, no spec status flip. Previously this fell through
    // to the full launch path, creating the worktree + lease + flipping the spec
    // to InProgress before printing — the opposite of a dry preview.
    // trace:BUG-408 | ai:claude
    if context.show {
        return preview_context(&project_root, role, spec, &config, name, cwd, true).map(drop);
    }
    // TASK-1467: `--show-prompt` is a narrower dry preview than `--no-exec` —
    // just the initial prompt that would be sent, explicit or generated.
    // Same dry plan, same "no side effects" contract, checked before
    // `--no-exec` so `--show-prompt --no-exec` degrades to the narrower ask.
    if show_prompt {
        let plan =
            prepare_agent_launch_dry_at(&project_root, role, spec, config.agent_type, name, cwd)?;
        config.default_args.extend(agent_seed_session_args(
            config.agent_type,
            plan.native_session_id.as_deref(),
        ));
        let prompt_args = agent_initial_prompt_args(&config, &plan, &prompt);
        return print_agent_show_prompt(&prompt, &prompt_args);
    }
    if noexec {
        let plan =
            prepare_agent_launch_dry_at(&project_root, role, spec, config.agent_type, name, cwd)?;
        config.default_args.extend(agent_seed_session_args(
            config.agent_type,
            plan.native_session_id.as_deref(),
        ));
        let prompt_args = agent_initial_prompt_args(&config, &plan, &prompt);
        return print_agent_launch_noexec(
            &binary,
            &config,
            &plan,
            &prompt,
            &prompt_args,
            true,
            context.enabled,
        );
    }

    // Previews return before the notice writes its first-use marker.
    // trace:STORY-1486 | ai:codex
    // STORY-495: surface the one-time faithful-launcher pointer when a Claude
    // launch lands on the native posture (no `--permission-mode` in the argv).
    // A forced/explicit bypass (incl. `--bg`) injects the flag, so this no-ops
    // for those paths.
    if config.agent_type == "claude"
        && !config.default_args.iter().any(|a| a == "--permission-mode")
    {
        maybe_show_faithful_launcher_notice();
    }

    // Check ownership before any bypass/resume prompt; previews above remain pure.
    // trace:BUG-2002 | ai:codex
    let existing_owner =
        preflight_agent_launch_lease(&project_root, role.as_deref(), spec.as_deref(), cwd)?;
    // Refuse delegation before allocating a lease or worktree. An ambient
    // role is no substitute for a validated parent grant.
    // trace:BUG-2188 | ai:codex
    let expected_role = role
        .as_deref()
        .or_else(|| {
            existing_owner
                .as_ref()
                .and_then(|lease| lease.role.as_deref())
        })
        .or_else(|| spec.as_deref().map(agent_new_scope_role));
    preflight_agent_new_delegation_with_rotate(&project_root, expected_role, rotate)?;
    crate::gate::seat_authority::validate_launch_delegable_seats(
        &project_root,
        expected_role,
        &config.delegate_seats,
    )?;

    // Refuse a scope conflict before the bypass consent and resume prompts:
    // a human must never answer them for a launch that cannot proceed.
    // trace:TASK-b6b1278890774ef993d2ebc327862470-121 | ai:claude
    let early_role_instance = resolve_role_instance_for_launch(
        &project_root,
        role.as_deref(),
        spec.as_deref(),
        cwd.unwrap_or(&project_root),
    );
    // trace:BUG-1697 | ai:claude
    if launch_runs_scope_preflight(&resume) && early_role_instance == RoleInstanceKind::Driver {
        spec = scope_preflight_before_consent(&project_root, role.as_deref(), spec, cwd)?;
    }

    // Track admission refuses before the bypass consent and resume prompts,
    // like the scope conflict above; only an explicit resume target is exempt.
    // trace:STORY-2765 | ai:claude
    preflight_agent_new_track(
        &project_root,
        launch_track_role(role.as_deref(), existing_owner.as_ref()),
        spec.as_deref(),
        resume.direct_target.is_some(),
        false,
    )?;

    // Validate before any real agent launch even when --verbose is absent;
    // preview mode validates in its renderer above. Resolve the binary BEFORE
    // the consent gate so an unresolvable build fails fast rather than after a
    // human has already answered the bypass prompt. trace:TASK-1499 | ai:codex
    let _resolved_aida = aida_bin::process()?;

    gate_agent_bypass(
        &project_root,
        config.agent_type,
        &mut config.default_args,
        false,
        explicit_permission,
    )?;

    // STORY-717: focus-scope drift guard at the agent-launch work-start moment.
    // Spawning an agent on `--spec` outside the active focus subtree applies the
    // [focus] out_of_scope policy (warn nudges + proceeds, block refuses without
    // --force, off silent). Runs AFTER the `--show-context` preview return (a
    // dry preview is never blocked) and before the worktree/lease/status-flip
    // side effects of `prepare_agent_launch`. trace:STORY-717 | ai:claude
    if let Some(spec_id) = spec.as_deref() {
        // BUG-653: an epic isn't directly implementable — give the
        // epic-appropriate message before the readiness gate dead-ends.
        epic_agent_new_guard(&project_root, spec_id)?;
        // BUG-1701: a drain-groomed spec belongs in the one-shot lane, not here.
        // trace:BUG-1701 | ai:claude
        drain_mode_agent_new_guard(&project_root, spec_id, force, true)?;
        focus_scope_guard_for_spec(&project_root, spec_id, force)?;
    }

    if maybe_handle_agent_resume_or_duplicate(
        &project_root,
        config.agent_type,
        role.as_deref(),
        spec.as_deref(),
        &resume,
    )? {
        return Ok(());
    }

    // trace:STORY-2254 | ai:claude
    refuse_detached_scope_owner(&project_root, role.as_deref(), spec.as_deref())?;
    // After every refusal and before the lease and worktree exist.
    // trace:STORY-3801 | ai:claude
    if !ask_open_questions(
        &project_root,
        &mut config,
        role.as_deref(),
        operator.is_some(),
    )? {
        return Ok(());
    }
    // A launch that fails before its child spawns releases its handle.
    // trace:STORY-1843 | ai:claude
    let mut handle_guard = crate::agent_handle::LaunchReservationGuard::new(&project_root);
    // A restore's relay run binds the row's handle: no launcher reservation. trace:STORY-HOME-1158 | ai:claude
    let (mut plan, mut setup_receipt) = match restored {
        Some(plan) => (plan, None),
        None => prepare_agent_launch_attempt(
            &project_root,
            role,
            spec,
            config.agent_type,
            name,
            cwd,
            // trace:BUG-2169 | ai:claude
            launch_wants_seat_clone(&config),
        )?,
    };
    plan.seat = seat.clone().or(plan.seat.take()); // trace:STORY-2745 | ai:claude
                                                   // trace:BUG-2169 | ai:claude
    {
        let _composition = wrapper.then(session::ClaudeWrapperComposition::enter);
        rescope_contained_settings(&mut config, &plan.launch_cwd, plan.role.as_deref())?;
    }
    // trace:BUG-2394 | ai:claude
    rescope_codex_mcp_flags(
        &mut config,
        &project_root,
        &plan.launch_cwd,
        codex_mcp_defaults,
    )?;
    config.default_args.extend(agent_seed_session_args(
        config.agent_type,
        plan.native_session_id.as_deref(),
    ));
    enforce_agent_singleton(&project_root, &plan, resume.duplicate_check)?;
    let description = agent_registry::normalize_description(description);
    // TASK-965: worktree-tangle spawn gate — refuse a fan-out into the primary
    // checkout. trace:TASK-965 | ai:claude
    assert_no_worktree_tangle(&plan, &project_root)?;
    let prompt_args = agent_initial_prompt_args(&config, &plan, &prompt);

    eprintln!(
        "{} launching {} (stable name: {}) in {}",
        crate::glyph(crate::glyphs::Glyph::FlowActive)
            .green()
            .bold(),
        config.agent_type,
        plan.name.cyan(),
        plan.launch_cwd.display().to_string().cyan()
    );
    // trace:TASK-2631 | ai:codex
    if config.agent_type == "codex" {
        eprintln!(
            "  posture: {}",
            resolved_agent_permission_summary(config.agent_type, &config.default_args)
        );
    }
    if let Some(spec) = &plan.current_spec {
        eprintln!("  {}: {}", "spec".bold(), spec.cyan());
    }
    if let Some(role) = &plan.role {
        eprintln!("  {}: {}", "role".bold(), role.cyan());
    }
    // trace:STORY-4551 | ai:claude
    if let Some(seat) = plan
        .seat
        .as_deref()
        .filter(|_| crate::vendors::product_seat_only_named(config.agent_type))
    {
        eprintln!(
            "  {}: {} (role {}, no containment)",
            "seat".bold(),
            seat.cyan(),
            plan.role.as_deref().unwrap_or("(none)")
        );
    }
    if plan.role_instance == RoleInstanceKind::Companion {
        eprintln!(
            "  {}: {} (driver seat already live; read/converse/draft only)",
            "instance".bold(),
            plan.role_instance.as_str().cyan()
        );
    }
    // BUG-558: surface the agent's addressable identity — the stable name is now
    // its mailbox/queue handle (AIDA_USER), so a coordinator reaches it with
    // `aida mailbox send --to <name>` / `aida queue add --for <name>`.
    eprintln!(
        "  {}: {} (e.g. `aida mailbox send --to {}`)",
        "address".bold(),
        plan.name.cyan(),
        plan.name
    );
    let launch_context = prepare_agent_launch_context(&config, &plan, context, true)?;
    if let Some(ctx) = &launch_context {
        eprintln!(
            "  {}: {}",
            "context".bold(),
            ctx.path.display().to_string().cyan()
        );
    }
    eprintln!(
        "  {} multiple concurrent {} sessions are supported; registry entries are PID-keyed.",
        crate::glyph(crate::glyphs::Glyph::Info).cyan(),
        config.agent_type
    );

    // TASK-1498: `--verbose` launch-time diagnostics — a REAL launch (unlike
    // `--no-exec`, which previews and exits). Printed to stderr, same as the
    // banner lines above, so stdout stays exactly what it is today when
    // `--verbose` is not passed. trace:TASK-1498 | ai:claude
    if verbose {
        eprint!(
            "{}",
            render_agent_launch_diagnostics(
                &binary,
                &config,
                &plan,
                &prompt,
                &prompt_args,
                true,
                context.enabled,
            )?
        );
    }

    // Decide the session's mail wake before the child takes the terminal,
    // so its one warning stays visible. trace:STORY-HOME-096 | ai:claude
    // A bad `mail_wake` value degrades to the default with a warning: wake
    // problems never refuse the launch.
    let wake_default = load_agents_tool_bool(&project_root, config.agent_type, "mail_wake")
        .unwrap_or_else(|why| {
            eprintln!(
                "  {} {why:#}; this launch uses the default",
                "warning:".yellow().bold()
            );
            None
        });
    let launch_wake = crate::mail_wake::launch_wake(
        config.agent_type,
        no_mail_wake,
        wake_default,
        (crate::mail_wake::WakeAdapter::for_vendor(config.agent_type)
            == crate::mail_wake::WakeAdapter::Codex
            && !no_mail_wake)
            .then(|| crate::mail_wake::codex_version(&binary))
            .flatten()
            .as_deref(),
    );
    if let Some(warning) = &launch_wake.warning {
        eprintln!("  {} {warning}", "warning:".yellow().bold());
    }
    // Retain routing intent through rotations; policy changes cannot downgrade it.
    let _wrapper_owner = wrapper.then(session::ClaudeWrapperComposition::enter);
    let audit = if let Some(operator) = operator {
        let cwd = plan.launch_cwd.canonicalize()?;
        Some((operator, cwd, uuid::Uuid::new_v4().to_string()))
    } else {
        None
    };
    let record = |failure| -> Result<()> {
        let Some((operator, cwd, attempt)) = &audit else {
            return Ok(());
        };
        let (operator_shell_name, consent_source) = match operator {
            UncontainedConsent::Terminal(name) => (name.clone(), None),
            UncontainedConsent::TrustedConfig(consent) => {
                ("trusted-config".into(), Some(consent.clone()))
            }
        };
        let kind = crate::events::EventKind::UncontainedLaunch {
            vendor: config.agent_type.into(),
            operator_shell_name,
            containment_debt: "TASK-3048".into(),
            cwd: cwd.clone(),
            failure,
            consent_source,
        };
        let event = crate::events::Event::new(plan.current_spec.clone(), attempt, kind);
        crate::events::emit_recorded(&plan.project_root, &event)
            .map_err(anyhow::Error::msg)
            .context("could not write the uncontained launch audit")
    };
    record(None)?;
    if audit.is_some() {
        eprintln!("warning: running without AIDA containment at the operator's request");
    }
    let started = std::cell::Cell::new(false);
    let result = run_tracked_agent_after_spawn(
        &binary,
        &config,
        &plan,
        launch_context.as_ref(),
        &prompt_args,
        description,
        title,
        verbose,
        Some(ForegroundLaunchOptions {
            mail_wake: launch_wake.state,
            can_drop_bypass,
        }),
        rotate,
        || {
            started.set(true);
            handle_guard.disarm();
            if let Some(receipt) = setup_receipt.as_mut() {
                receipt.disarm();
            }
        },
    );
    if let Err(error) = &result {
        if audit.is_some() && !started.get() {
            record(Some(format!("{error:#}"))).with_context(|| format!("{error:#}"))?;
        }
    }
    result
}

/// SPIKE-34: shape-mirror of `agent_new_with_config` for the `claude --bg`
/// dispatch path. The semantic difference is fundamental:
///   - Foreground: AIDA spawns claude, waits for exit, owns the PID.
///   - Background: `claude --bg` returns ~immediately after handing the
///     session to Claude Code's per-user supervisor; the PID AIDA would
///     see is the launcher, not the session.
///
/// So we don't call `run_tracked_agent` here — we shell out, capture
/// stdout, parse the `backgrounded · <short-id>` line, write the
/// captured sessionId onto the lease's manifest (when one exists), and
/// return success. After that, `aida status`'s SPIKE-30 cross-substrate
/// section + `claude agents` both see the session.
/// trace:SPIKE-34 | ai:claude
// why: command-dispatch fn whose params mirror distinct CLI flags; bundling into a struct adds indirection without clarifying the call sites.
#[allow(clippy::too_many_arguments)]
pub(crate) fn agent_new_bg_dispatch(
    mut config: AgentLaunchConfig,
    role: Option<String>,
    mut spec: Option<String>,
    force: bool,
    cwd: Option<&std::path::Path>,
    context: AgentContextOptions,
    _title: bool,
    noexec: bool,
    show_prompt: bool,
    verbose: bool,
    prompt: AgentPromptOptions,
    mut resume: AgentResumeOptions,
    flag_options: AgentDefaultFlagOptions,
    name: Option<String>,
    description: Option<String>,
    explicit_permission: bool,
) -> Result<()> {
    let base = cwd
        .map(std::path::PathBuf::from)
        .unwrap_or(std::env::current_dir()?);
    let discovered_root = find_aida_project_root_from(&base)?;
    let project_root = agent_launch_project_root_from(&discovered_root);
    let wrapper = config.agent_type == crate::vendors::supervised_background_name()
        && config.contained
        && session::claude_uses_contained_wrapper(&project_root)?;
    if wrapper {
        // S3 starts fresh only. In particular an interactive background
        // dispatcher must not offer the resume picker.
        resume.prompt_enabled = false;
        anyhow::ensure!(
            !flag_options.rotate,
            "AIDA background launches do not support --rotate"
        );
        anyhow::ensure!(
            resume.direct_target.is_none(),
            session::CLAUDE_WRAPPER_RESUME_UNSUPPORTED
        );
        anyhow::ensure!(
            prompt.auto_prompt || prompt.explicit_prompt.is_some(),
            "AIDA background launches need a prompt"
        );
    }
    let _composition = wrapper.then(session::ClaudeWrapperComposition::enter);
    enforce_agent_type_enabled(&project_root, config.agent_type)?;
    let binary = find_executable_on_path(config.binary).ok_or_else(|| {
        anyhow::anyhow!(
            "`claude` is not on PATH — install Claude Code (or activate the \
             environment that provides it), then retry `aida agent new claude --bg`"
        )
    })?;
    // A named seat is validated before any side effect. trace:STORY-2745 | ai:claude
    let seat = flag_options
        .seat
        .as_deref()
        .map(crate::seat_rotation::sanitize_seat)
        .transpose()?;
    // BUG-2985: checked once rescoped to plan.launch_cwd. trace:BUG-2985 | ai:claude
    let deferred = crate::contained_boundary::DeferHookCheck::enter();
    apply_agent_default_flags(
        &mut config,
        &project_root,
        flag_options,
        explicit_permission,
    )?;
    drop(deferred);
    // BUG-2151: a contained parent contains every child, whatever the flags.
    // Checked before any preview or side effect. trace:BUG-2151 | ai:claude
    refuse_uncontained_child_of_contained_parent(&config)?;
    guard_interactive_claude_dontask(config.agent_type, &config.default_args)?;
    // BUG-2169 S2: refuse a contained `--bg` under os_wrap before any preview
    // or side effect: no claim, lease, clone or pin is made for a launch that
    // cannot run. `build_agent_new_bg_command` re-checks the planned tree.
    // trace:BUG-2169 | ai:claude
    if !wrapper {
        refuse_bg_under_os_wrap(&config, &project_root)?;
    }

    // BUG-408: `--show-context` is a PURE PREVIEW. Render the launch-context
    // snapshot from a dry plan and return without launching — no `session_start`,
    // so no worktree, no lease, no spec status flip. Previously this fell through
    // to the full launch path, creating the worktree + lease + flipping the spec
    // to InProgress before printing — the opposite of a dry preview.
    // trace:BUG-408 | ai:claude
    if context.show {
        return preview_context(&project_root, role, spec, &config, name, cwd, false).map(drop);
    }
    // TASK-1467: see the foreground path's comment — same narrower-preview-first
    // ordering and no-side-effects contract for the `--bg` dispatch.
    if show_prompt {
        let plan =
            prepare_agent_launch_dry_at(&project_root, role, spec, config.agent_type, name, cwd)?;
        config.default_args.extend(agent_seed_session_args(
            config.agent_type,
            plan.native_session_id.as_deref(),
        ));
        let prompt_args = agent_initial_prompt_args(&config, &plan, &prompt);
        return print_agent_show_prompt(&prompt, &prompt_args);
    }
    if noexec {
        let plan =
            prepare_agent_launch_dry_at(&project_root, role, spec, config.agent_type, name, cwd)?;
        config.default_args.extend(agent_seed_session_args(
            config.agent_type,
            plan.native_session_id.as_deref(),
        ));
        let prompt_args = agent_initial_prompt_args(&config, &plan, &prompt);
        return print_agent_launch_noexec(
            &binary,
            &config,
            &plan,
            &prompt,
            &prompt_args,
            false,
            context.enabled,
        );
    }

    // Previews return before the notice writes its first-use marker.
    // trace:STORY-1486 | ai:codex
    // STORY-495: surface the one-time faithful-launcher pointer when a Claude
    // launch lands on the native posture (no `--permission-mode` in the argv).
    // A forced/explicit bypass (incl. `--bg`) injects the flag, so this no-ops
    // for those paths.
    if config.agent_type == "claude"
        && !config.default_args.iter().any(|a| a == "--permission-mode")
    {
        maybe_show_faithful_launcher_notice();
    }

    // Check ownership before any bypass/resume prompt; previews above remain pure.
    // trace:BUG-2002 | ai:codex
    let existing_owner =
        preflight_agent_launch_lease(&project_root, role.as_deref(), spec.as_deref(), cwd)?;
    // Refuse delegation before allocating a lease or worktree. An ambient
    // role is no substitute for a validated parent grant.
    // trace:BUG-2188 | ai:codex
    let expected_role = role
        .as_deref()
        .or_else(|| {
            existing_owner
                .as_ref()
                .and_then(|lease| lease.role.as_deref())
        })
        .or_else(|| spec.as_deref().map(agent_new_scope_role));
    preflight_agent_new_delegation(&project_root, expected_role)?;
    crate::gate::seat_authority::validate_launch_delegable_seats(
        &project_root,
        expected_role,
        &config.delegate_seats,
    )?;

    // Same ordering as the foreground path: refuse a scope conflict before
    // the bypass consent gate. trace:TASK-b6b1278890774ef993d2ebc327862470-121 | ai:claude
    // trace:BUG-1697 | ai:claude
    if launch_runs_scope_preflight(&resume) {
        spec = scope_preflight_before_consent(&project_root, role.as_deref(), spec, cwd)?;
    }

    // Same track admission, lease-role fallback and ordering as the
    // foreground path. trace:STORY-2765 | ai:claude
    preflight_agent_new_track(
        &project_root,
        launch_track_role(role.as_deref(), existing_owner.as_ref()),
        spec.as_deref(),
        resume.direct_target.is_some(),
        true,
    )?;

    // Validate before the detached/background launch too, and before the
    // consent gate for the same fail-fast reason. trace:TASK-1499 | ai:codex
    let _resolved_aida = aida_bin::process()?;

    gate_agent_bypass(
        &project_root,
        config.agent_type,
        &mut config.default_args,
        true,
        false,
    )?;

    // STORY-717: focus-scope drift guard (same as the foreground path) for the
    // `--bg` dispatch. trace:STORY-717 | ai:claude
    if let Some(spec_id) = spec.as_deref() {
        // BUG-653: epic-aware dead-end guard, same as the foreground path.
        epic_agent_new_guard(&project_root, spec_id)?;
        // BUG-1701: same routing guard; `--bg` detaches, so the message drops the
        // "holds your caller" clause. trace:BUG-1701 | ai:claude
        drain_mode_agent_new_guard(&project_root, spec_id, force, false)?;
        focus_scope_guard_for_spec(&project_root, spec_id, force)?;
    }

    if maybe_handle_agent_resume_or_duplicate(
        &project_root,
        config.agent_type,
        role.as_deref(),
        spec.as_deref(),
        &resume,
    )? {
        return Ok(());
    }

    // trace:STORY-2254 | ai:claude
    refuse_detached_scope_owner(&project_root, role.as_deref(), spec.as_deref())?;
    // A launch that fails before its child spawns releases its handle.
    // trace:STORY-1843 | ai:claude
    let mut handle_guard = crate::agent_handle::LaunchReservationGuard::new(&project_root);
    let (mut plan, mut setup_receipt) = prepare_agent_launch_attempt(
        &project_root,
        role,
        spec,
        config.agent_type,
        name,
        cwd,
        // trace:BUG-2169 | ai:claude
        launch_wants_seat_clone(&config),
    )?;
    plan.seat = seat.clone(); // trace:STORY-2745 | ai:claude
                              // trace:BUG-2169 | ai:claude
    rescope_contained_settings(&mut config, &plan.launch_cwd, plan.role.as_deref())?;
    config.default_args.extend(agent_seed_session_args(
        config.agent_type,
        plan.native_session_id.as_deref(),
    ));
    enforce_agent_singleton(&project_root, &plan, resume.duplicate_check)?;
    let description = agent_registry::normalize_description(description);
    // TASK-965: worktree-tangle spawn gate — refuse a fan-out into the primary
    // checkout. trace:TASK-965 | ai:claude
    assert_no_worktree_tangle(&plan, &project_root)?;
    let prompt_args = agent_initial_prompt_args(&config, &plan, &prompt);

    eprintln!(
        "{} dispatching {} (stable name: {}) to {} in {}",
        crate::glyph(crate::glyphs::Glyph::FlowActive)
            .green()
            .bold(),
        config.agent_type,
        plan.name.cyan(),
        if wrapper {
            "AIDA's contained background supervisor"
        } else {
            "Claude Code's background supervisor"
        },
        plan.launch_cwd.display().to_string().cyan()
    );
    if let Some(spec) = &plan.current_spec {
        eprintln!("  {}: {}", "spec".bold(), spec.cyan());
    }
    if let Some(role) = &plan.role {
        eprintln!("  {}: {}", "role".bold(), role.cyan());
    }

    let launch_context = prepare_agent_launch_context(&config, &plan, context, false)?;
    if let Some(ctx) = &launch_context {
        eprintln!(
            "  {}: {}",
            "context".bold(),
            ctx.path.display().to_string().cyan()
        );
    }

    // TASK-1498: `--verbose` pre-spawn diagnostics, same contract as the
    // foreground path — printed to stderr before the child is spawned.
    // trace:TASK-1498 | ai:claude
    if verbose {
        eprint!(
            "{}",
            render_agent_launch_diagnostics(
                &binary,
                &config,
                &plan,
                &prompt,
                &prompt_args,
                false,
                context.enabled,
            )?
        );
    }

    // BUG-049: pre-trust the seat before `claude --bg` starts in it, so the
    // session keeps the project allow-list. Implementer lanes only: a review
    // seat must not run under the reviewed tree's own settings.
    // trace:BUG-B6B1278890774EF993D2EBC327862470-049 | ai:claude
    if config.agent_type == "claude" && !wrapper {
        crate::claude_trust::report(&crate::claude_trust::ensure_role_seat_trusted(
            &plan.launch_cwd,
            plan.role.as_deref(),
        ));
    }

    // The native daemon path below remains unchanged when the opt-in is unset.
    // trace:TASK-3219 | ai:codex
    if wrapper {
        agent_claude_background::dispatch(
            &binary,
            &config,
            &plan,
            launch_context.as_ref(),
            &prompt_args,
            description,
            || {
                handle_guard.disarm();
                if let Some(receipt) = setup_receipt.as_mut() {
                    receipt.disarm();
                }
            },
        )?;
        return Ok(());
    }

    let mut command = build_agent_new_bg_command(
        &binary,
        &config,
        &plan,
        &prompt_args,
        launch_context.as_ref(),
    )?;

    let mut grant_rollback = IssuedLaunchGrant::from_command(&command);
    if config.agent_type == "codex" {
        command.env(crate::gate::seat_authority::GRANT_ENV, "");
        crate::vendors::profile::finalize_codex(&mut command)?;
    }
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let output = command
        .output_retrying_etxtbsy()
        .with_context(|| format!("failed to spawn {}", binary.display()))?;
    // TASK-1498: `--verbose` child-result diagnostics for the `--bg` shape —
    // `claude --bg` returns immediately after handing off, so "exit" here is
    // the dispatcher's own exit, not the backgrounded session's.
    // trace:TASK-1498 | ai:claude
    if verbose {
        eprintln!(
            "  {}: dispatcher exited: success={} code={}",
            "diagnostics".bold(),
            output.status.success(),
            output
                .status
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "signal".to_string())
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if !output.status.success() {
        eprintln!("{}", stderr.trim_end());
        anyhow::bail!(
            "`claude --bg` exited with status {}",
            output.status.code().unwrap_or(-1)
        );
    }
    // trace:BUG-2188 | ai:codex
    grant_rollback.disarm();
    handle_guard.disarm();
    if let Some(receipt) = setup_receipt.as_mut() {
        receipt.disarm();
    }
    // Mirror claude's own output so the operator sees the helper
    // commands (`claude attach <id>`, `claude logs <id>`, etc.) without
    // an extra step. trace:SPIKE-34 | ai:claude
    print!("{stdout}");
    if !stderr.is_empty() {
        eprint!("{stderr}");
    }

    let session_id = parse_bg_session_id(&stdout);
    match (&session_id, &plan.lease_id) {
        (Some(sid), Some(lease_id)) => {
            // BUG-1918: the backgrounded agent — not this launcher — works
            // the lease; record its session id as one of the lease's authors.
            // trace:BUG-1918 | ai:claude
            crate::gate::review_authority::record_lease_identity(
                &plan.project_root,
                lease_id,
                &[format!("session:{sid}")],
            );
            if let Err(err) = link_bg_session(&plan, lease_id, sid) {
                eprintln!(
                    "  {} couldn't record claude sessionId on lease manifest: {err}",
                    "warning:".yellow().bold()
                );
            } else {
                eprintln!(
                    "  {}: lease {} ↔ claude {}",
                    "linked".green().bold(),
                    &lease_id[..lease_id.len().min(8)].yellow(),
                    sid.chars().take(8).collect::<String>().yellow()
                );
            }
        }
        (Some(_), None) => {} // no lease to link
        (None, _) => {
            eprintln!(
                "  {} couldn't parse `backgrounded · <id>` line from claude output \
                 — lease will not be linked to the Claude session",
                "warning:".yellow().bold()
            );
        }
    }

    // The session is now owned by Claude's daemon. AIDA doesn't track
    // its PID here — `aida status` (SPIKE-30) reads `claude agents
    // --json` for the truth and joins via the manifest's
    // claude_session_id we just wrote.
    Ok(())
}

/// Link lease `lease_id` to the `--bg` Claude session `sid`: record the id on
/// the lease manifest (SPIKE-34), THEN give any registry entry that
/// session's SessionStart hook already wrote this launch's identity. The
/// order matters (BUG-2167): a hook firing after the save resolves the lease
/// itself, and one that fired before it is corrected here, so no window
/// leaves a row registered from the spare's stale environment.
// trace:SPIKE-34 | ai:claude
// trace:TASK-1955 | ai:claude (BUG-2167)
pub(crate) fn link_bg_session(plan: &AgentLaunchPlan, lease_id: &str, sid: &str) -> Result<()> {
    let manifest_path = session_manifest::manifest_path(&plan.project_root, lease_id);
    let mut manifest = session_manifest::load(&manifest_path).unwrap_or_else(|_| {
        session_manifest::SessionManifest {
            session_id: lease_id.to_string(),
            planned_at: chrono::Utc::now(),
            plan_source: "agent new --bg".to_string(),
            claude_session_id: None,
            batch_name: None,
            agent_name: None,
            plan: None,
            seat: None,
            items: Vec::new(),
        }
    });
    manifest.claude_session_id = Some(sid.to_string());
    // A hook that fires after this save names the row from it (TASK-2102).
    // trace:TASK-1955 | ai:claude (TASK-2102)
    manifest.agent_name = Some(plan.name.clone()).filter(|n| !n.trim().is_empty());
    // ...and records its named seat, which the spare's env cannot carry.
    // trace:STORY-2745 | ai:claude
    manifest.seat = plan.seat.clone();
    session_manifest::save(&manifest_path, &manifest)?;
    agent_registry::adopt_bg_session_identity(
        &plan.project_root,
        sid,
        &plan.name,
        plan.current_spec.as_deref(),
        plan.role.as_deref(),
        plan.seat.as_deref(),
        &plan.launch_cwd,
    );
    Ok(())
}

/// SPIKE-34: pull the short sessionId from `claude --bg`'s stdout. The
/// observed format is one `backgrounded · <8-hex>` line among the
/// helper-command rows. trace:SPIKE-34 | ai:claude
pub(crate) fn parse_bg_session_id(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("backgrounded") else {
            continue;
        };
        let id = rest.trim_start_matches(|c: char| !c.is_ascii_alphanumeric());
        if !id.is_empty() && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
            return Some(id.to_string());
        }
    }
    None
}

// trace:STORY-790 | ai:codex
pub(crate) fn agent_native_session_id_for_new(agent_type: &str) -> Option<String> {
    match agent_type {
        "claude" => Some(Uuid::now_v7().to_string()),
        _ => None,
    }
}

// trace:STORY-790 | ai:codex
pub(crate) fn agent_seed_session_args(
    agent_type: &str,
    native_session_id: Option<&str>,
) -> Vec<String> {
    match (agent_type, native_session_id) {
        ("claude", Some(id)) => vec!["--session-id".to_string(), id.to_string()],
        _ => Vec::new(),
    }
}

/// Keeps an interactive codex off the shared app-server daemon (BUG-2007).
pub(crate) const CODEX_NO_DAEMON_FLAG: &str = "--no-daemon";

/// codex rejects a repeated `--no-daemon` ("cannot be used multiple times"), so
/// when the operator's `--extra-flag` or agents.toml `default_flags` already
/// carry it, the injected copy must not double it. Keeps the first occurrence.
// trace:BUG-2007 | ai:claude
pub(crate) fn dedupe_codex_no_daemon(agent_type: &str, args: &mut Vec<String>) {
    if agent_type != "codex" {
        return;
    }
    let mut seen = false;
    args.retain(|a| {
        if a != CODEX_NO_DAEMON_FLAG {
            return true;
        }
        !std::mem::replace(&mut seen, true)
    });
}

// trace:STORY-790 | ai:codex
pub(crate) fn agent_resume_args(
    agent_type: &str,
    native_session_id: &str,
    prompt: &str,
) -> Result<Vec<String>> {
    let mut args = match agent_type {
        "claude" => vec!["--resume".to_string(), native_session_id.to_string()],
        // trace:BUG-2007 | ai:claude
        "codex" => vec![
            "resume".to_string(),
            native_session_id.to_string(),
            CODEX_NO_DAEMON_FLAG.to_string(),
        ],
        "antigravity" => vec![
            "--conversation".to_string(),
            native_session_id.to_string(),
            "--prompt-interactive".to_string(),
        ],
        other => anyhow::bail!("agent type `{other}` does not have a supported resume adapter"),
    };
    // trace:BUG-2007 | ai:claude
    dedupe_codex_no_daemon(agent_type, &mut args);
    if !prompt.trim().is_empty() {
        args.push(prompt.to_string());
    }
    Ok(args)
}

#[cfg(test)]
#[path = "tests/spike_34_bg_dispatch_tests.rs"]
mod spike_34_bg_dispatch_tests;

// trace:BUG-b6b1278890774ef993d2ebc327862470-159 | ai:codex
pub(crate) fn session_launch_mode(
    vendor: &str,
    flag: Option<&str>,
    sandbox: bool,
    launches: bool,
) -> Result<ResolvedClaudeLaunch> {
    if vendor == "claude" {
        return resolve_interactive_launch_mode(flag, sandbox, launches);
    }
    anyhow::ensure!(
        flag.is_none(),
        "--permission-mode is only supported by claude"
    );
    let root = find_main_worktree_root().unwrap_or(std::env::current_dir()?);
    let contained = sandbox || load_agents_contained(&root)? || session::aida_contained_env()?;
    // No preflight here: each entry point runs it exactly once.
    Ok(ResolvedClaudeLaunch {
        mode: None,
        contained,
    })
}

/// `launches`: this command will actually start claude. Only then does a
/// contained parent (`AIDA_CONTAINED`, parsed strictly) govern the posture.
pub(crate) fn resolve_interactive_launch_mode(
    flag: Option<&str>,
    sandbox: bool,
    launches: bool,
) -> Result<ResolvedClaudeLaunch> {
    // trace:BUG-2157 | ai:claude
    let parent_contained = launches && session::aida_contained_env()?;
    let root = find_main_worktree_root().ok();
    resolve_interactive_launch_mode_under_parent(flag, sandbox, root.as_deref(), parent_contained)
}

/// BUG-2157 (ruling on BUG-2151: a contained parent's env ALWAYS wins and no
/// flag overrides it). `aida session new` / `session start --launch` under a
/// contained parent launch a contained claude — whatever the `[agents]`
/// knobs say — and refuse `--permission-mode` instead of honouring it.
/// The write roots are the session's worktree: both paths launch claude in
/// it (`session start --launch` chdirs there first), and the contained flags
/// resolve their roots from that cwd.
// trace:BUG-2157 | ai:claude
pub(crate) fn resolve_interactive_launch_mode_under_parent(
    flag: Option<&str>,
    sandbox: bool,
    root: Option<&std::path::Path>,
    parent_contained: bool,
) -> Result<ResolvedClaudeLaunch> {
    if !parent_contained {
        return resolve_interactive_launch_mode_for_root(flag, sandbox, root);
    }
    // trace:BUG-2172 | ai:codex
    session::refuse_contained_permission_override(flag.filter(|s| !s.is_empty()), true)?;
    // trace:BUG-2131 | ai:claude
    aida_core::git_ops::ensure_git_supports_contained()?;
    Ok(ResolvedClaudeLaunch {
        mode: None,
        contained: true,
    })
}

// trace:BUG-1178 | ai:codex
pub(crate) fn resolve_interactive_launch_mode_for_root(
    flag: Option<&str>,
    sandbox: bool,
    root: Option<&std::path::Path>,
) -> Result<ResolvedClaudeLaunch> {
    if sandbox && flag.filter(|s| !s.is_empty()).is_some() {
        anyhow::bail!(
            "--sandbox and --permission-mode are mutually exclusive Claude launch postures"
        );
    }
    if let Some(m) = flag.filter(|s| !s.is_empty()) {
        return Ok(ResolvedClaudeLaunch {
            mode: Some(m.to_string()),
            contained: false,
        });
    }
    if let Some(root) = root {
        let bypass = load_agents_bypass(root).unwrap_or(false);
        // BUG-2146: a malformed agents.toml refuses the launch. trace:BUG-2146 | ai:claude
        let contained = sandbox || load_agents_contained(root)?;
        if bypass && contained {
            anyhow::bail!(
                "[agents] bypass and [agents] contained are mutually exclusive launch postures"
            );
        }
        if contained {
            // trace:BUG-2131 | ai:claude
            aida_core::git_ops::ensure_git_supports_contained()?;
            return Ok(ResolvedClaudeLaunch {
                mode: None,
                contained: true,
            });
        }
        if bypass {
            return Ok(ResolvedClaudeLaunch {
                mode: Some("bypassPermissions".to_string()),
                contained: false,
            });
        }
    }
    Ok(ResolvedClaudeLaunch {
        mode: None,
        contained: sandbox,
    })
}

/// STORY-495: one-time, discoverable migration pointer printed the first time
/// an interactive Claude launch lands on the faithful native default (no
/// `--permission-mode` injected). A marker under `~/.aida/` makes it fire at
/// most once per machine. Best-effort: any IO error silently no-ops so the
/// notice never blocks a launch.
pub(crate) fn maybe_show_faithful_launcher_notice() {
    let Some(home) = aida_home_dir() else {
        return;
    };
    let marker = home.join(".faithful-launcher-notice");
    if marker.exists() {
        return;
    }
    eprintln!(
        "{} {}",
        crate::glyph(crate::glyphs::Glyph::InfoAlt).cyan(),
        "AIDA launchers now honor Claude's native permission posture (it will \
         prompt). To restore bypass-by-default for every agent, set `[agents] \
         bypass = true` in ~/.aida/agents.toml (or per-project .aida/agents.toml), \
         or pass --permission-mode bypassPermissions per launch."
            .dimmed()
    );
    if let Some(parent) = marker.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&marker, "shown\n");
}

pub(crate) fn agent_initial_prompt_args(
    config: &AgentLaunchConfig,
    plan: &AgentLaunchPlan,
    options: &AgentPromptOptions,
) -> Vec<String> {
    let prompt = if let Some(prompt) = options
        .explicit_prompt
        .as_deref()
        .filter(|prompt| !prompt.trim().is_empty())
    {
        Some(prompt.to_string())
    } else if options.auto_prompt {
        // STORY-1471: every launch gets a role-aware first message — the
        // role's contract for `--spec`, or a short orientation without one.
        // trace:STORY-1471 | ai:claude
        Some(agent_launch_prompt::role_launch_prompt(
            &plan.project_root,
            config.agent_type,
            plan.role.as_deref(),
            plan.current_spec.as_deref(),
            orchestrated_implementer_ship_instruction(
                std::env::var(orchestrator::VARIANT_ENV).ok().as_deref(),
            ),
        ))
    } else {
        None
    };
    let Some(prompt) = prompt else {
        return Vec::new();
    };
    // De-risk launches carry an invocation after the launch-context preamble.
    // Keep previews and real launches on the same Codex renderer.
    // trace:BUG-2387 | ai:codex
    let prompt = if config.agent_type == "codex" {
        session::codex_interactive_prompt(&prompt)
    } else {
        prompt
    };
    config.prompt_style.expand(prompt)
}

pub(crate) fn orchestrated_implementer_ship_instruction(variant: Option<&str>) -> &'static str {
    match variant.map(str::trim).filter(|v| !v.is_empty()) {
        Some("full" | "through-ci" | "through-merge" | "skip-build") => {
            "then use `aida pr ship --no-merge` (or plain `aida pr ship`, which will refuse the merge leg inside the drive) and exit after the PR-open checkpoint."
        }
        _ => "then use `aida pr ship` and exit after the IMPLEMENTER COMPLETE banner.",
    }
}

#[cfg(test)]
pub(crate) fn render_agent_initial_prompt_with_ship_instruction(
    agent_type: &str,
    spec: &str,
    ship_instruction: &str,
) -> String {
    agent_launch_prompt::render_role_launch_prompt(
        agent_type,
        Some("implementer"),
        Some(spec),
        None,
        ship_instruction,
    )
}

#[cfg(test)]
mod bug742_pickup_contract_tests {
    use super::{
        orchestrated_implementer_ship_instruction,
        render_agent_initial_prompt_with_ship_instruction,
    };

    #[test]
    fn through_ci_pickup_guidance_opens_pr_without_merge() {
        let instruction = orchestrated_implementer_ship_instruction(Some("through-ci"));
        assert!(instruction.contains("aida pr ship --no-merge"));
        assert!(instruction.contains("PR-open checkpoint"));

        let prompt =
            render_agent_initial_prompt_with_ship_instruction("codex", "BUG-742", instruction);
        assert!(prompt.contains("aida pr ship --no-merge"));
        assert!(!prompt.contains("IMPLEMENTER COMPLETE banner"));
    }

    #[test]
    fn plain_pickup_guidance_keeps_direct_ship_cadence() {
        let instruction = orchestrated_implementer_ship_instruction(None);
        assert!(instruction.contains("aida pr ship"));
        assert!(instruction.contains("IMPLEMENTER COMPLETE banner"));
        assert!(!instruction.contains("--no-merge"));
    }
}

// BUG-1510: the dispatch-time integrity check. Only fires when exactly one
// pending (unacked) brief exists for the agent — with zero pending briefs
// there is nothing to compare against, and with more than one there is no
// single "the brief" driving this dispatch (an agent's ordinary backlog of
// future work is not a mismatch). This mirrors the one incident this spec
// was filed from: one live brief, one live lease, disagreeing spec ids.
// trace:BUG-1510 | ai:claude
pub(crate) fn dispatch_lease_brief_conflict<'a>(
    briefs: &'a [BriefListEntry],
    dispatch_spec: &str,
) -> Option<&'a BriefListEntry> {
    let mut pending = briefs.iter().filter(|b| !b.acked);
    let only = pending.next()?;
    if pending.next().is_some() {
        return None;
    }
    if only.spec_id.eq_ignore_ascii_case(dispatch_spec) {
        None
    } else {
        Some(only)
    }
}

// Only a grant explicitly placed on a constructed child command is owned;
// the parent's ambient grant is never read or revoked here.
// trace:BUG-2188 | ai:codex
struct IssuedLaunchGrant(Option<String>);
impl IssuedLaunchGrant {
    fn from_command(command: &std::process::Command) -> Self {
        Self(command.get_envs().find_map(|(key, value)| {
            (key == std::ffi::OsStr::new(crate::gate::seat_authority::GRANT_ENV))
                .then_some(value)
                .flatten()
                .and_then(|value| value.to_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        }))
    }
    fn disarm(&mut self) {
        self.0 = None;
    }
}
impl Drop for IssuedLaunchGrant {
    fn drop(&mut self) {
        if let Some(id) = &self.0 {
            if let Err(error) = crate::gate::seat_authority::revoke_by_id(id) {
                eprintln!("could not revoke failed child launch grant: {error:#}");
            }
        }
    }
}

// Match session_start's scope default without accepting ambient role labels.
// trace:BUG-2188 | ai:codex
pub(crate) fn agent_new_scope_role(scope: &str) -> &'static str {
    if parse_review_scope(scope).is_some() {
        "reviewer"
    } else {
        "implementer"
    }
}

/// The role track admission judges: the explicit `--role`, else the existing
/// owner's lease role (else `preflight_agent_new_track` derives it from scope).
/// Shared so the foreground and `--bg` paths cannot derive different roles.
// trace:STORY-2765 | ai:claude
pub(crate) fn launch_track_role<'a>(
    role: Option<&'a str>,
    existing_owner: Option<&'a SessionLease>,
) -> Option<&'a str> {
    role.or_else(|| existing_owner.and_then(|lease| lease.role.as_deref()))
}

/// Fresh direct launches share queue track admission before resource setup.
/// Explicit resumes and review scopes retain their existing admission.
// trace:STORY-2765 | ai:codex
pub(crate) fn preflight_agent_new_track(
    project_root: &std::path::Path,
    role: Option<&str>,
    spec: Option<&str>,
    resume: bool,
    background: bool,
) -> Result<()> {
    let Some(spec) = spec else {
        return Ok(());
    };
    let role = role.unwrap_or_else(|| agent_new_scope_role(spec));
    if resume || canonical_role_name(role) != "implementer" {
        return Ok(());
    }
    // Read-only: an absent store carries no track constraint, and the
    // preflight must never create one. trace:STORY-2765 | ai:claude
    let path = aida_core::store_locate::detect_distributed_store_from(project_root)
        .unwrap_or_else(|| project_root.join(".aida-store"));
    if !path.exists() {
        return Ok(());
    }
    let store = Storage::new(path).load_for_read()?;
    // A scope that is not a stored spec (PR-N, ad-hoc) has no track tags to
    // judge; later launch steps own its validation.
    let Some(req) = store
        .requirements
        .iter()
        .find(|req| spec_matches(req, spec))
    else {
        return Ok(());
    };
    let unattended = background
        || aida_core::exec_context::Environment::capture()
            .var("AIDA_HEADLESS")
            .ok()
            .as_deref()
            == Some("1");
    if let Some(refusal) = crate::queue_cmd::track_refusal(&req.tags, &req.status, unattended) {
        anyhow::bail!(
            "{}",
            crate::queue_cmd::queue_fresh_pickup_reason_label(&refusal)
                .expect("track refusals have a reason")
        );
    }
    Ok(())
}

// Agent-new has always required delegated grants for seated children. Keep
// that policy, and give scrubbed launchers the actual terminal recovery.
// trace:BUG-2188 | ai:codex
pub(crate) fn preflight_agent_new_delegation(
    project_root: &std::path::Path,
    role: Option<&str>,
) -> Result<()> {
    preflight_agent_new_delegation_with_rotate(project_root, role, false)
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-1112 | ai:antigravity
pub(crate) fn preflight_agent_new_delegation_with_rotate(
    project_root: &std::path::Path,
    role: Option<&str>,
    rotate: bool,
) -> Result<()> {
    if let Some(role) = role {
        let seat = canonical_role_name(role);
        // trace:STORY-2215 | ai:claude
        offer_inline_parent_grant(project_root, &seat, rotate)?;
        let parent = crate::gate::seat_authority::current_grant(project_root);
        crate::gate::seat_authority::validate_child_delegation(project_root, &seat).map_err(
            |cause| {
                anyhow::anyhow!(
                    "{}",
                    agent_new_delegation_refusal(project_root, &seat, parent.as_ref(), &cause)
                )
            },
        )?;
    }
    Ok(())
}

/// STORY-2215: this process's `aida agent new --grant-inline` mode. Only
/// [`dispatch_agent_new`] (the `aida agent new` command itself) turns the
/// offer on; every other launcher keeps the pure refusal. A process flag
/// rather than a parameter: the preflight sits under three launchers' long
/// signatures and is reached once per process.
// trace:STORY-2215 | ai:claude
static GRANT_INLINE_OFFER: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Whether `aida agent new` turns the offer on. Never for `--bg` (a background
/// child of a seat that needs a grant is refused anyway, and one of a baseline
/// seat runs ungranted) and never for `--rotate` (a rotating relay must start
/// under an explicit `aida role enter` parent grant).
// trace:STORY-2215 | ai:claude
// trace:STORY-b6b1278890774ef993d2ebc327862470-1112 | ai:antigravity
pub(crate) fn inline_offer_enabled(
    mode: crate::agent_launch_args::GrantInline,
    bg: bool,
    rotate: bool,
) -> bool {
    mode == crate::agent_launch_args::GrantInline::Auto && !bg && !rotate
}

/// Everything that decides whether `agent new` may offer the one-time grant.
// trace:STORY-2215 | ai:claude
#[derive(Debug, Clone, Default)]
pub(crate) struct InlineGrantContext {
    /// `--grant-inline auto` on `aida agent new`.
    pub offer_enabled: bool,
    /// Rotation is active (`--rotate` or `[agents.<vendor>] rotate = true` on a TTY).
    // trace:STORY-b6b1278890774ef993d2ebc327862470-1112 | ai:antigravity
    pub rotate: bool,
    /// No grant at all is exported (an invalid or expired one does not count).
    pub grant_absent: bool,
    pub stdin_tty: bool,
    pub stdout_tty: bool,
    pub stderr_tty: bool,
    /// This shell is a contained seat (`AIDA_CONTAINED`, or unparseable).
    pub contained: bool,
    /// The roster lets this user hold the inline parent's seat and delegate
    /// the requested one, so a yes could actually launch.
    pub roster_allows: bool,
    /// The process environment, `(name, value)`.
    pub env: Vec<(String, String)>,
}

/// Whether `name` marks a headless run or an agent harness, which must never
/// be offered a grant a human keystroke would otherwise prove.
// trace:STORY-2215 | ai:claude
fn inline_grant_blocking_env(name: &str) -> bool {
    name == "AIDA_HEADLESS"
        || name == "CLAUDECODE"
        || name.starts_with("CODEX_")
        || name.starts_with("AIDA_AGENT_")
}

/// The pure eligibility check for the inline grant offer. Every condition
/// must hold; any miss keeps today's refusal.
// trace:STORY-2215 | ai:claude
pub(crate) fn inline_grant_eligible(ctx: &InlineGrantContext) -> bool {
    ctx.offer_enabled
        && !ctx.rotate
        && ctx.grant_absent
        && ctx.stdin_tty
        && ctx.stdout_tty
        && ctx.stderr_tty
        && !ctx.contained
        && ctx.roster_allows
        && !ctx
            .env
            .iter()
            .any(|(name, value)| !value.trim().is_empty() && inline_grant_blocking_env(name))
}

/// STORY-2215: at a human terminal with no seat grant, offer to launch `seat`
/// under a one-time `advisor` grant from the human, minted in-process through
/// `aida role enter`'s issuance body. On yes the grant is exported to THIS
/// launcher process only (never the user's shell) so the child grant derives
/// from it exactly as today. On no, or when ineligible, nothing changes and
/// the caller refuses as before.
// trace:STORY-2215 | ai:claude
fn offer_inline_parent_grant(
    project_root: &std::path::Path,
    seat: &str,
    rotate: bool,
) -> Result<()> {
    use crate::gate::kernel_deps as k;
    let offer_enabled = GRANT_INLINE_OFFER.load(std::sync::atomic::Ordering::Relaxed);
    // Every launcher but an interactive `aida agent new` (and every `--bg`,
    // rotating, or `--grant-inline no` one) stops here, before any grant or
    // roster read, so its preflight is exactly the pre-STORY-2215 refusal path.
    if !offer_enabled || rotate {
        return Ok(());
    }
    let grant_absent = matches!(
        crate::gate::seat_authority::grant_check(project_root),
        crate::gate::seat_authority::GrantCheck::Absent
    );
    let ctx = InlineGrantContext {
        offer_enabled,
        rotate,
        grant_absent,
        // Read only when an offer is otherwise possible.
        roster_allows: grant_absent
            && crate::gate::seat_authority::inline_parent_roster_allows(
                project_root,
                "advisor",
                seat,
            ),
        stdin_tty: k::authority_stdin_is_terminal(),
        stdout_tty: k::authority_stdout_is_terminal(),
        stderr_tty: k::authority_stderr_is_terminal(),
        contained: session::aida_contained_env().unwrap_or(true),
        env: std::env::vars().collect(),
    };
    if !inline_grant_eligible(&ctx) {
        return Ok(());
    }
    let card = inline_grant_card(
        seat,
        inline_grant_lifetime_hours(project_root),
        chrono::Local::now(),
    );
    let question = format!(
        "No parent grant in this shell. Launch the {seat} under a one-time grant from you (operator)?"
    );
    // The grant facts print before the question, not only on `?`: the answer
    // mints authority, so the operator sees what it mints. Enter accepts;
    // end of input (Ctrl-D) mints nothing. A read error
    // (no usable terminal) is a no too.
    // trace:STORY-2215 | ai:claude
    println!("{}", card.render());
    let yes = crate::context_prompt::confirm_inline_grant(&question, &card).unwrap_or(false);
    if !yes {
        return Ok(());
    }
    match crate::gate::seat_authority::issue_inline_parent(project_root, "advisor", seat) {
        // This process has not spawned the child yet.
        Ok(grant) => adopt_launcher_grant(&grant),
        Err(cause) => eprintln!("Could not mint the one-time grant: {cause:#}"),
    }
    Ok(())
}

/// Make `grant` the grant this launcher process exports, before it spawns
/// the child it launches under it: the inline one-time parent, and a relay's
/// renewed grant. The one place a launcher changes its own selector. It
/// carries no authority; every later check runs the grant verdict.
// trace:STORY-2215 | ai:claude
// trace:BUG-2585 | ai:claude
pub(crate) fn adopt_launcher_grant(grant: &crate::gate::seat_authority::SeatGrant) {
    // Edition 2021: set_var is safe; the user's shell is a different process.
    std::env::set_var(crate::gate::seat_authority::GRANT_ENV, &grant.id)
}

/// Hours the one-time grant lasts: `[seat] inline_grant_max_hours` (default
/// 8h) under `[seat] max_grant_hours`, the same bound `issue_inline_parent`
/// applies when it mints.
// trace:STORY-2215 | ai:claude
// trace:STORY-2828 | ai:claude
fn inline_grant_lifetime_hours(project_root: &std::path::Path) -> i64 {
    crate::gate::seat_authority::inline_parent_max(project_root).num_hours()
}

/// What a yes to the one-time grant offer mints: the launched seat, the
/// parent seat and its delegation scope, the expiry, and the binding.
// trace:STORY-2215 | ai:claude
fn inline_grant_card(
    seat: &str,
    hours: i64,
    now: chrono::DateTime<chrono::Local>,
) -> crate::context_prompt::ContextCard {
    let until = now + chrono::Duration::hours(hours);
    crate::context_prompt::ContextCard {
        decision: format!("whether to launch the {seat} under a one-time grant you issue now"),
        provenance: vec![
            format!("Launched seat: {seat} (it receives its own child grant)"),
            format!("Parent seat: advisor, delegating only the {seat} seat"),
            format!(
                "Expires: {hours}h after you answer (about {})",
                until.format("%Y-%m-%d %H:%M %Z")
            ),
            "One-time: bound to this launcher process only, never exported to your shell; the next launch asks again".to_string(),
        ],
        answers: vec![
            format!("y (or Enter): issue the grant and launch the {seat}"),
            "n: issue nothing and refuse with the recovery command".to_string(),
            "?: show this context again".to_string(),
        ],
        recommended_default: format!("y: press Enter or y to issue the one-time grant and launch the {seat}"),
    }
}

/// The `agent new` delegation refusal, with exactly one recovery command.
/// No grant: the command that starts one. A grant that does not delegate the
/// seat: re-enter the grant's OWN seat keeping every seat it already
/// delegates. Any other refusal (a roster denial) re-entry cannot fix, so it
/// carries no command.
// trace:BUG-B6B1278890774EF993D2EBC327862470-052 | ai:claude
pub(crate) fn agent_new_delegation_refusal(
    project_root: &std::path::Path,
    seat: &str,
    parent: Option<&crate::gate::seat_authority::SeatGrant>,
    cause: &anyhow::Error,
) -> String {
    let retry = |command: String| {
        format!(
            "From a human terminal in {}, run `eval \"$({command})\"`, then retry the original `aida agent new` command in that same shell with its {} intact; remove only AIDA_SESSION_PURPOSE. An ambient AIDA_SESSION_ROLE does not supply a grant.",
            project_root.display(),
            crate::gate::seat_authority::GRANT_ENV
        )
    };
    match parent {
        None => format!(
            "cannot launch child seat `{seat}`: no valid parent seat grant is active. {}",
            retry(format!("aida role enter advisor --delegate-seat {seat}"))
        ),
        Some(parent) if !parent.delegable_seats.iter().any(|s| s == seat) => format!(
            "cannot launch child seat `{seat}`: the active `{}` grant does not delegate `{seat}`. {}",
            parent.seat,
            retry(crate::gate::seat_authority::widen_delegation_command(
                &parent.seat,
                &parent.delegable_seats,
                seat
            ))
        ),
        Some(_) => format!("cannot launch child seat `{seat}`: {cause:#}"),
    }
}

thread_local! {
    // Only session_start's successful setup may dispatch its just-created lease.
    // This is invocation-local, never an environment or caller-supplied grant.
    static FRESH_DISPATCH: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

// trace:STORY-2325 | ai:codex
pub(crate) fn dispatch_fresh_session<T>(id: &str, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<String>);
    impl Drop for Restore {
        fn drop(&mut self) {
            FRESH_DISPATCH.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(FRESH_DISPATCH.with(|slot| slot.replace(Some(id.to_owned()))));
    run()
}

/// An explicit owning cwd is read-only re-entry, never a claim or forced takeover.
/// Both launch paths call this before prompts, and plan creation checks it again.
// trace:BUG-2002 | ai:codex
pub(crate) fn preflight_agent_launch_lease(
    project_root: &std::path::Path,
    role: Option<&str>,
    spec: Option<&str>,
    explicit_cwd: Option<&std::path::Path>,
) -> Result<Option<SessionLease>> {
    if role.is_some_and(queue_cmd::role_is_stakeholder_only) {
        return Ok(None);
    }
    let Some(spec) = spec else { return Ok(None) };
    // A spec another lane folded is refused here, early; `fold::publish`
    // still decides at the lease write. trace:TASK-3870 | ai:claude
    let fold_check = queue_cmd::fold::Check::plain(project_root, spec, None)?;
    queue_cmd::fold::warn(fold_check.map_or(Ok(None), |check| check.run())?);
    let leases = list_leases_strict(project_root, &[spec]).map_err(anyhow::Error::msg)?;
    let mut matching = leases.into_iter().filter(|lease| {
        lease_blocks_agent_dispatch(lease) && lease.scope.eq_ignore_ascii_case(spec)
    });
    let Some(lease) = matching.next() else {
        return Ok(None);
    };
    if matching.next().is_some() {
        anyhow::bail!("multiple sessions own this work; inspect `aida session leases --all` before dispatching");
    }
    let same_cwd = explicit_cwd
        .and_then(|path| path.canonicalize().ok())
        .zip(lease.worktree_path.canonicalize().ok())
        .is_some_and(|(cwd, owned)| cwd == owned && owned.is_dir());
    let same_role = role.is_none_or(|role| lease.role.as_deref() == Some(role));
    let fresh = FRESH_DISPATCH.with(|slot| slot.borrow().as_deref() == Some(lease.id.as_str()))
        && match crate::ownership::reader::lease_record(project_root, &lease) {
            Ok(None) => true, // This invocation's setup receipt covers a failed diagnostic dual-write.
            Ok(Some(record)) => record
                .holder
                .as_ref()
                .is_some_and(|h| h.session == lease.id),
            Err(_) => false,
        };
    let active = !fresh && agent_launch_lease_is_active(project_root, &lease);
    if !same_cwd || !same_role || active {
        anyhow::bail!(
            "this work is already owned by session {} ({}, worktree: {}).\n  \
             Abort this dispatch, or re-enter the owning worktree after its agent exits: \
             use `--cwd '{}'` with the owning role and `--no-resume`.\n  \
             Inspect every blocking lease with `aida session leases --all`; \
             do not end the session merely to redispatch it.",
            lease.id,
            lease.role.as_deref().unwrap_or("unset role"),
            lease.worktree_path.display(),
            sh_single_quote(&lease.worktree_path.display().to_string()),
        );
    }
    crate::gate::operator_hold::enforce_reasoned_operator_hold(project_root, spec)?;
    // BUG-2169: a seat clone's branch comes from its sandboxed probe; host
    // git never runs in it. trace:TASK-2053 | ai:claude
    let current = if lease.tree_kind == crate::seat_clone::TreeKind::Clone {
        match crate::seat_clone::probe(project_root, &lease.worktree_path) {
            crate::seat_clone::Probe::Known(facts) => facts.branch,
            crate::seat_clone::Probe::Unknown(why)
            | crate::seat_clone::Probe::HasSubmodules(why) => {
                anyhow::bail!("could not verify the owning seat clone's branch: {why}")
            }
        }
    } else {
        let branch = aida_core::git_ops::host_git_command(&lease.worktree_path)
            .args(["symbolic-ref", "--short", "HEAD"])
            .output()
            .context("could not verify the owning worktree branch")?;
        branch
            .status
            .success()
            .then(|| String::from_utf8_lossy(&branch.stdout).trim().to_string())
    };
    if current.as_deref() != Some(lease.branch.as_str()) {
        anyhow::bail!(
            "the owning worktree no longer matches its recorded branch; inspect `aida session leases --all` before redispatching"
        );
    }
    // Ownership and tree occupancy are independent: death never permits double occupancy.
    // trace:STORY-2325 | ai:codex
    dispatch_occupancy_verdict(
        fresh,
        aida_core::worktree_holders::check_worktree_removal(&lease.worktree_path),
    )
    .context("owning tree is still in use; re-entry refused")?;
    Ok(Some(lease))
}

// Only invocation-local fresh setup may downgrade a holderless namespace
// refusal. Independent re-entry and visible holders always retain the tree.
// trace:STORY-2325 | ai:codex
fn dispatch_occupancy_verdict(
    fresh: bool,
    verdict: std::result::Result<(), aida_core::worktree_holders::WorktreeInUse>,
) -> std::result::Result<(), aida_core::worktree_holders::WorktreeInUse> {
    if fresh {
        aida_core::worktree_holders::downgrade_unverified(verdict).map(|warning| {
            if let Some(warning) = warning {
                eprintln!("{warning}");
            }
        })
    } else {
        verdict
    }
}

#[cfg(test)]
mod dispatch_occupancy_tests {
    use super::*;
    // trace:STORY-2325 | ai:codex
    #[test]
    fn only_fresh_dispatch_accepts_a_holderless_unverified_namespace() {
        use aida_core::worktree_holders::{HoldKind, WorktreeHolder, WorktreeInUse};
        let mut refusal = WorktreeInUse {
            worktree: std::env::temp_dir().join("owned"),
            holders: vec![],
            unverified: Some("separate pid namespace".into()),
            pid_namespace: true,
        };
        assert!(dispatch_occupancy_verdict(true, Err(refusal.clone())).is_ok());
        assert!(dispatch_occupancy_verdict(false, Err(refusal.clone())).is_err());
        refusal.holders.push(WorktreeHolder {
            pid: 42,
            command: "worker".into(),
            hold: HoldKind::Cwd,
        });
        assert!(dispatch_occupancy_verdict(true, Err(refusal)).is_err());
    }
}

// A child gets its own lease identity, or sheds the launcher's unrelated one.
// trace:BUG-2002 | ai:codex
fn apply_agent_lease_identity(command: &mut std::process::Command, lease_id: Option<&str>) {
    if let Some(id) = lease_id {
        command.env("AIDA_SESSION_ID", id);
    } else {
        command.env_remove("AIDA_SESSION_ID");
    }
}

// trace:BUG-2002 | ai:codex
fn agent_launch_lease_is_active(project_root: &std::path::Path, lease: &SessionLease) -> bool {
    // trace:STORY-2325 | ai:codex
    !matches!(
        crate::ownership::reader::lease_owner(project_root, lease),
        crate::ownership::OwnerVerdict::Dead { .. }
    )
}

pub(crate) fn prepare_agent_launch(
    project_root: &std::path::Path,
    role: Option<String>,
    spec: Option<String>,
    agent_type: &str,
    custom_name: Option<String>,
) -> Result<AgentLaunchPlan> {
    prepare_agent_launch_with_cwd(
        project_root,
        role,
        spec,
        agent_type,
        custom_name,
        None,
        false,
    )
}

// trace:BUG-2002 | ai:codex
fn prepare_agent_launch_with_cwd(
    project_root: &std::path::Path,
    role: Option<String>,
    spec: Option<String>,
    agent_type: &str,
    custom_name: Option<String>,
    explicit_cwd: Option<&std::path::Path>,
    // BUG-2169: the seat runs contained, so its tree may be a private clone.
    contained_seat: bool,
) -> Result<AgentLaunchPlan> {
    prepare_agent_launch_attempt(
        project_root,
        role,
        spec,
        agent_type,
        custom_name,
        explicit_cwd,
        contained_seat,
    )
    .map(|(plan, mut receipt)| {
        if let Some(receipt) = receipt.as_mut() {
            receipt.disarm();
        }
        plan
    })
}

/// [`prepare_agent_launch_attempt_inner`], releasing the handle it reserved
/// when preparation fails after the reservation (cwd checks, worktree or
/// lease setup).
// trace:STORY-1843 | ai:claude
fn prepare_agent_launch_attempt(
    project_root: &std::path::Path,
    role: Option<String>,
    spec: Option<String>,
    agent_type: &str,
    custom_name: Option<String>,
    explicit_cwd: Option<&std::path::Path>,
    contained_seat: bool,
) -> Result<(
    AgentLaunchPlan,
    Option<crate::session_start::SessionStartReceipt>,
)> {
    prepare_agent_launch_attempt_on_branch(
        project_root,
        role,
        spec,
        agent_type,
        custom_name,
        explicit_cwd,
        contained_seat,
        LaneBranch::default(),
    )
}

/// The branch a fresh spec lease's worktree is created on (`agent new codex
/// --bg --branch/--base`). The default lets session setup derive the branch
/// and fork it from the project's default branch.
// trace:BUG-2390 | ai:claude
#[derive(Debug, Clone, Default)]
pub(crate) struct LaneBranch {
    pub branch: Option<String>,
    pub base: Option<String>,
}

/// [`prepare_agent_launch_attempt`] with an explicit lane branch/base for a
/// freshly created lease. A lease that already owns the scope is re-entered
/// as it is; its branch is not changed.
// trace:BUG-2390 | ai:claude
#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_agent_launch_attempt_on_branch(
    project_root: &std::path::Path,
    role: Option<String>,
    spec: Option<String>,
    agent_type: &str,
    custom_name: Option<String>,
    explicit_cwd: Option<&std::path::Path>,
    contained_seat: bool,
    lane_branch: LaneBranch,
) -> Result<(
    AgentLaunchPlan,
    Option<crate::session_start::SessionStartReceipt>,
)> {
    let mut guard = crate::agent_handle::LaunchReservationGuard::new(project_root);
    let prepared = prepare_agent_launch_attempt_inner(
        project_root,
        role,
        spec,
        agent_type,
        custom_name,
        explicit_cwd,
        contained_seat,
        &lane_branch,
    );
    if prepared.is_ok() {
        guard.disarm();
    }
    prepared
}

/// Refuse to re-enter a spec's existing lease for a launch that named a lane
/// branch the lease is not on: re-entry keeps the lease's worktree and
/// branch as they are, so the lane would silently work somewhere else.
// trace:BUG-2390 | ai:claude
pub(crate) fn ensure_reentered_lease_on_lane_branch(
    lease: &crate::leases::SessionLease,
    lane_branch: &LaneBranch,
) -> Result<()> {
    match lane_branch.branch.as_deref() {
        Some(wanted) if wanted != lease.branch => anyhow::bail!(
            "refusing to launch on branch `{wanted}`: {} already has a session ({}) in {} on \
             branch `{}`, and re-entering it keeps that branch. End that session \
             (`aida session end {}`) or launch without `--branch`.",
            lease.scope,
            lease.id,
            lease.worktree_path.display(),
            lease.branch,
            lease.id
        ),
        _ => Ok(()),
    }
}

// trace:BUG-2188 BUG-2168 | ai:codex
#[allow(clippy::too_many_arguments)]
fn prepare_agent_launch_attempt_inner(
    project_root: &std::path::Path,
    role: Option<String>,
    spec: Option<String>,
    agent_type: &str,
    custom_name: Option<String>,
    explicit_cwd: Option<&std::path::Path>,
    contained_seat: bool,
    lane_branch: &LaneBranch,
) -> Result<(
    AgentLaunchPlan,
    Option<crate::session_start::SessionStartReceipt>,
)> {
    // trace:BUG-2168 | ai:codex
    let requested_cwd = explicit_cwd
        .map(|path| -> Result<std::path::PathBuf> {
            let path = if path.is_absolute() {
                path.to_path_buf()
            } else {
                std::env::current_dir()?.join(path)
            };
            if spec.is_none() {
                let path = path
                    .canonicalize()
                    .with_context(|| format!("cannot use explicit --cwd {}", path.display()))?;
                anyhow::ensure!(
                    path.is_dir(),
                    "explicit --cwd {} is not a directory",
                    path.display()
                );
                ensure_agent_launch_cwd_not_git_metadata(&path)?;
                Ok(path)
            } else {
                Ok(path)
            }
        })
        .transpose()?;
    let launch_cwd = requested_cwd.as_deref().unwrap_or(project_root);

    // Persona launches never turn an optional `--spec` into ownership. They
    // stay in the project checkout and carry no lease/worktree.
    // trace:TASK-1261 | ai:codex
    if role
        .as_deref()
        .is_some_and(queue_cmd::role_is_stakeholder_only)
    {
        let name = agent_registry::generate_or_validate_name(
            project_root,
            agent_type,
            role.as_deref(),
            custom_name.as_deref(),
            /* reserve */ true,
        )?;
        ensure_agent_launch_cwd_not_git_metadata(project_root)?;
        return Ok((
            AgentLaunchPlan {
                project_root: project_root.to_path_buf(),
                launch_cwd: launch_cwd.to_path_buf(),
                role,
                role_instance: RoleInstanceKind::Driver,
                seat: None,
                current_spec: None,
                name,
                lease_id: None,
                native_session_id: agent_native_session_id_for_new(agent_type),
                resumed_from: None,
            },
            None,
        ));
    }
    match spec {
        Some(spec) => {
            // BUG-1510: refuse to mint a lease whose scope disagrees with the
            // one pending brief this agent is about to act on. Observed
            // end-to-end 2026-09-20 — a session's lease named one spec, its
            // brief named another, the session correctly did the brief's
            // work, and every downstream artifact (status/PR/verdict/shelve)
            // attached to the wrong spec. Checked here, before the lease is
            // minted, so a mismatch never gets the chance to be recorded.
            let pending_briefs =
                collect_agent_briefs_inner(project_root, Some(agent_type), false, false)
                    .unwrap_or_default();
            if let Some(conflict) = dispatch_lease_brief_conflict(&pending_briefs, &spec) {
                anyhow::bail!(
                    "refusing to dispatch: the lease about to be taken names `{}`, but the one \
                     pending brief for this agent names `{}` ({}).\n  \
                     A session's lease and its brief must name the same spec, or work done \
                     correctly against the brief gets recorded against the wrong one. \
                     Re-run with `--spec {}`, or ack the stale brief first: `aida brief ack {}`.",
                    spec,
                    conflict.spec_id,
                    conflict.path.display(),
                    conflict.spec_id,
                    conflict.path.display()
                );
            }

            // Recheck after prompts too: a lease may have appeared since preflight.
            // trace:BUG-2002 | ai:codex
            if let Some(lease) = preflight_agent_launch_lease(
                project_root,
                role.as_deref(),
                Some(&spec),
                explicit_cwd,
            )? {
                // trace:BUG-2390 | ai:claude
                ensure_reentered_lease_on_lane_branch(&lease, lane_branch)?;
                let plan_role = lease.role.clone().or(role);
                let name = agent_registry::generate_or_validate_name(
                    project_root,
                    agent_type,
                    plan_role.as_deref(),
                    custom_name.as_deref(),
                    /* reserve */ true,
                )?;
                ensure_agent_launch_cwd_not_git_metadata(&lease.worktree_path)?;
                return Ok((
                    AgentLaunchPlan {
                        project_root: project_root.to_path_buf(),
                        launch_cwd: lease.worktree_path,
                        role: plan_role,
                        role_instance: RoleInstanceKind::Driver,
                        seat: None,
                        current_spec: Some(spec),
                        name,
                        lease_id: Some(lease.id),
                        native_session_id: agent_native_session_id_for_new(agent_type),
                        resumed_from: None,
                    },
                    None,
                ));
            }

            // trace:STORY-4658 | ai:codex
            crate::project_pause::check_start(
                &spec,
                role.as_deref(),
                (lane_branch.branch.as_deref(), requested_cwd.as_deref()),
            )?;
            // Validate the requested name before creating resources.
            // trace:BUG-2188 | ai:codex
            let prepared_name = agent_registry::generate_or_validate_name(
                project_root,
                agent_type,
                role.as_deref().or(Some(agent_new_scope_role(&spec))),
                custom_name.as_deref(),
                /* reserve */ true,
            )?;
            let requested_path = requested_cwd
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned());
            let previous_cwd = std::env::current_dir()?;
            std::env::set_current_dir(project_root)
                .with_context(|| format!("failed to cd to {}", project_root.display()))?;
            // BUG-1918: `agent new` claims FOR the agent it launches.
            // trace:BUG-1918 | ai:claude
            let start_result = crate::gate::review_authority::as_launcher(|| {
                crate::session_start::session_start_with_receipt(
                    &spec,
                    // trace:BUG-2390 | ai:claude
                    lane_branch.branch.as_deref(),
                    lane_branch
                        .base
                        .as_deref()
                        .map(crate::session_start::SessionBase::Local),
                    /* reuse_branch */ false,
                    /* explicit_path */
                    requested_path.as_deref(),
                    /* forge_override */ None,
                    /* branch_style */ "auto",
                    /* launch_claude */ false,
                    /* launch_title */ None,
                    /* launch_set_title */ false,
                    /* launch_name */ None,
                    // STORY-495: inert here (launch_claude=false). The agent-new
                    // launch path injects its own posture via `config.default_args`.
                    /* launch_permission_mode */
                    None,
                    /* launch_contained */
                    false,
                    role.clone(),
                    /* force_claim */ false,
                    // STORY-714: config-driven (no per-command flag on this path
                    // yet) — [worktree_pool] enabled decides.
                    /* use_pool */
                    requested_cwd.as_ref().map(|_| false),
                    /* self_claim */
                    false,
                    /* review_coexistence */ None,
                    // trace:BUG-2169 | ai:claude
                    contained_seat,
                    true,
                    // A lane naming both its branch and an existing tree
                    // (dispatch `take` on a branch checked out elsewhere)
                    // re-enters that tree; session setup checks it is a
                    // registered worktree on the branch that no lease holds.
                    // trace:TASK-2823 | ai:claude
                    if lane_branch.branch.is_some() && requested_path.is_some() {
                        crate::session_start::PathReentry::LaneWorktree
                    } else {
                        crate::session_start::PathReentry::None
                    },
                    None,
                    /* done_rework_admitted */ false,
                    false,
                )
            });
            let restore_result = std::env::set_current_dir(&previous_cwd);
            restore_result
                .with_context(|| format!("failed to restore cwd to {}", previous_cwd.display()))?;
            let receipt = start_result.map_err(|cause| anyhow::anyhow!(
                "failed to create session worktree for `{spec}` under {}{}: {cause:#}. Inspect `aida session leases --all` and `git worktree list`; re-enter the recorded owning worktree with `aida agent new {agent_type} --spec {spec} --cwd <owning-worktree> --no-resume`, or fix the reported git/path error before retrying.",
                project_root.display(), requested_cwd.as_ref().map(|path| format!(" (requested --cwd {})", path.display())).unwrap_or_default()
            ))?;

            // Setup may have re-entered a lease created during prompts.
            // Revalidate ownership rather than treating it as our allocation.
            // trace:BUG-2188 | ai:codex
            if !receipt.owns_setup() {
                preflight_agent_launch_lease(
                    project_root,
                    role.as_deref(),
                    Some(&spec),
                    explicit_cwd,
                )?;
            }
            let lease_id = receipt
                .lease_id
                .as_deref()
                .context("session setup returned no lease identity")?;
            let lease = list_leases_strict(project_root, &[&spec])
                .map_err(anyhow::Error::msg)?
                .into_iter()
                .find(|lease| lease.id == lease_id)
                .context("session setup receipt's exact lease is no longer visible")?;
            if !receipt.owns_setup() {
                // trace:BUG-2390 | ai:claude
                ensure_reentered_lease_on_lane_branch(&lease, lane_branch)?;
            }
            let plan_role = lease.role.clone().or(role.clone());
            let name = prepared_name;
            let lease_id = Some(lease.id.clone());
            ensure_agent_launch_cwd_not_git_metadata(&lease.worktree_path)?;
            Ok((
                AgentLaunchPlan {
                    project_root: project_root.to_path_buf(),
                    launch_cwd: lease.worktree_path,
                    role: plan_role,
                    role_instance: RoleInstanceKind::Driver,
                    seat: None,
                    current_spec: Some(spec),
                    name,
                    lease_id,
                    native_session_id: agent_native_session_id_for_new(agent_type),
                    resumed_from: None,
                },
                Some(receipt),
            ))
        }
        None => {
            let plan_role = role.clone();
            let role_instance = resolve_role_instance_for_launch(
                project_root,
                plan_role.as_deref(),
                None,
                launch_cwd,
            );
            let name = agent_registry::generate_or_validate_name(
                project_root,
                agent_type,
                plan_role.as_deref(),
                custom_name.as_deref(),
                /* reserve */ true,
            )?;
            ensure_agent_launch_cwd_not_git_metadata(project_root)?;
            Ok((
                AgentLaunchPlan {
                    project_root: project_root.to_path_buf(),
                    launch_cwd: launch_cwd.to_path_buf(),
                    role: plan_role,
                    role_instance,
                    seat: None,
                    current_spec: None,
                    name,
                    lease_id: None,
                    native_session_id: agent_native_session_id_for_new(agent_type),
                    resumed_from: None,
                },
                None,
            ))
        }
    }
}

// trace:STORY-791 | ai:codex
pub(crate) fn enforce_agent_singleton(
    project_root: &std::path::Path,
    plan: &AgentLaunchPlan,
    duplicate_check: bool,
) -> Result<()> {
    // BUG-1697: `--no-duplicate-check` is documented to skip the same-vendor/same-role
    // check entirely. It used to stop at the resume path, so the new-launch singleton had
    // no escape hatch and a hung holder could block every later seat on the scope.
    // trace:BUG-1697 | ai:claude
    if !duplicate_check {
        return Ok(());
    }
    if plan.role_instance == RoleInstanceKind::Companion {
        return Ok(());
    }
    enforce_agent_singleton_preflight(
        project_root,
        plan.role.as_deref(),
        plan.current_spec.as_deref(),
        &plan.launch_cwd,
    )
}

// trace:STORY-791 | ai:codex
pub(crate) fn enforce_agent_singleton_preflight(
    project_root: &std::path::Path,
    role: Option<&str>,
    current_spec: Option<&str>,
    worktree_path: &std::path::Path,
) -> Result<()> {
    let cfg = agent_registry::Config::load(project_root);
    if let Some(conflict) =
        agent_registry::same_scope_conflict(project_root, &cfg, role, current_spec, worktree_path)
    {
        // Name the way out: a spec-less launch of a spec-scoped role takes its
        // own scope with `--spec`; a same-spec clash needs a different spec.
        // trace:TASK-b6b1278890774ef993d2ebc327862470-121 | ai:claude
        let fix = match (role, current_spec) {
            (Some(r), None) if !agent_registry::is_repo_scoped_role(r) => {
                "\nfix: launch with `--spec <ID>` so this agent holds its own spec scope (own worktree + lease); several agents may share a role when each holds its own spec."
            }
            (_, Some(_)) => {
                "\nfix: that spec is already claimed; pick a different approved spec with `--spec <ID>`, or stop the holder first."
            }
            _ => "\nfix: stop the holder first (`aida agent list` names it); this role allows one agent per scope.",
        };
        anyhow::bail!(
            "agent role `{}` is already active on this scope: {} (session {}, spec {}, pid {}).{fix}",
            role.unwrap_or("(none)"),
            conflict.name_or_id,
            conflict.session_id,
            conflict.spec.as_deref().unwrap_or("(none)"),
            conflict.pid
        );
    }
    Ok(())
}

/// Whether a launch runs the scope check before the consent prompts. A direct
/// `--resume <id|latest>` reopens an ended agent in that agent's own scope, so
/// the launch's cwd/role/spec say nothing about it; it skips the check here as
/// it always has in `maybe_handle_agent_resume_or_duplicate`.
// trace:TASK-b6b1278890774ef993d2ebc327862470-121 | ai:claude
pub(crate) fn launch_runs_scope_preflight(resume: &AgentResumeOptions) -> bool {
    resume.duplicate_check && resume.direct_target.is_none()
}

/// The pre-consent scope check for a new launch; returns the spec the launch
/// proceeds on (the picked one when the operator took a spec from the queue,
/// whose lease ownership is then checked like an explicit `--spec`).
// trace:TASK-b6b1278890774ef993d2ebc327862470-121 | ai:claude
pub(crate) fn scope_preflight_before_consent(
    project_root: &std::path::Path,
    role: Option<&str>,
    spec: Option<String>,
    cwd: Option<&std::path::Path>,
) -> Result<Option<String>> {
    match singleton_preflight_or_pick_spec(
        project_root,
        role,
        spec.as_deref(),
        cwd.unwrap_or(project_root),
    )? {
        Some(picked) => {
            preflight_agent_launch_lease(project_root, role, Some(&picked), cwd)?;
            eprintln!("launching on {picked}");
            Ok(Some(picked))
        }
        None => Ok(spec),
    }
}

/// An approved, unclaimed spec the scope-conflict picker can offer: `(spec id, title)`.
// trace:TASK-b6b1278890774ef993d2ebc327862470-121 | ai:claude
pub(crate) type SpecChoice = (String, String);

/// The launch-time scope check: [`enforce_agent_singleton_preflight`], and on a
/// refusal of a spec-scoped role at a terminal, an offer to take an approved
/// unclaimed spec queued for the role instead. `Ok(Some(id))` = launch on that
/// spec; `Ok(None)` = no conflict, launch as asked.
// trace:TASK-b6b1278890774ef993d2ebc327862470-121 | ai:claude
pub(crate) fn singleton_preflight_or_pick_spec(
    project_root: &std::path::Path,
    role: Option<&str>,
    current_spec: Option<&str>,
    worktree_path: &std::path::Path,
) -> Result<Option<String>> {
    let interactive = agent_launch_should_prompt(
        std::env::var("AIDA_HEADLESS").as_deref() == Ok("1"),
        authority_stdin_is_terminal(),
        authority_stderr_is_terminal(),
    );
    singleton_preflight_or_pick_spec_with(
        project_root,
        role,
        current_spec,
        worktree_path,
        interactive,
        |role| approved_unclaimed_queued_specs(project_root, role, worktree_path),
        choose_spec_for_scope_conflict,
    )
}

/// [`singleton_preflight_or_pick_spec`] with the terminal check, the candidate
/// read and the chooser injected, so the decision is testable without a TTY.
// trace:TASK-b6b1278890774ef993d2ebc327862470-121 | ai:claude
pub(crate) fn singleton_preflight_or_pick_spec_with(
    project_root: &std::path::Path,
    role: Option<&str>,
    current_spec: Option<&str>,
    worktree_path: &std::path::Path,
    interactive: bool,
    candidates: impl FnOnce(&str) -> Vec<SpecChoice>,
    choose: impl FnOnce(&[SpecChoice]) -> Result<Option<String>>,
) -> Result<Option<String>> {
    let Err(refusal) =
        enforce_agent_singleton_preflight(project_root, role, current_spec, worktree_path)
    else {
        return Ok(None);
    };
    // Only a spec-scoped role can take its own spec; a repo-scoped seat's
    // only way out is stopping the holder.
    let Some(role) = role.filter(|r| !agent_registry::is_repo_scoped_role(r)) else {
        return Err(refusal);
    };
    if !interactive {
        return Err(refusal);
    }
    let offer: Vec<SpecChoice> = candidates(role)
        .into_iter()
        .filter(|(id, _)| current_spec.is_none_or(|s| !s.eq_ignore_ascii_case(id)))
        .collect();
    if offer.is_empty() {
        return Err(refusal);
    }
    eprintln!("{refusal:#}");
    let Some(picked) = choose(&offer)? else {
        return Err(refusal);
    };
    // The pick is re-checked: the spec may have been claimed meanwhile.
    enforce_agent_singleton_preflight(project_root, Some(role), Some(&picked), worktree_path)?;
    Ok(Some(picked))
}

/// Approved specs queued for `role` that no live session or agent holds.
/// Best-effort: an unreadable store or queue offers nothing.
// trace:TASK-b6b1278890774ef993d2ebc327862470-121 | ai:claude
pub(crate) fn approved_unclaimed_queued_specs(
    project_root: &std::path::Path,
    role: &str,
    worktree_path: &std::path::Path,
) -> Vec<SpecChoice> {
    use aida_core::DatabaseBackend;
    let Some(store_path) = detect_distributed_store_from(project_root) else {
        return Vec::new();
    };
    let Ok(backend) = advance_backend(&store_path) else {
        return Vec::new();
    };
    let Ok(entries) = queue_role_fallback::queue_entries_routed_to_role(
        &backend,
        &canonical_role_name(role),
        false,
    ) else {
        return Vec::new();
    };
    let leases = list_leases(project_root);
    // trace:STORY-2325 | ai:codex
    let is_live = |lease: &SessionLease| {
        !matches!(
            crate::ownership::reader::lease_owner(project_root, lease),
            crate::ownership::OwnerVerdict::Dead { .. }
        )
    };
    let cfg = agent_registry::Config::load(project_root);
    entries
        .iter()
        .filter_map(|entry| {
            let req = backend.get_requirement(&entry.requirement_id).ok()??;
            if req.status != aida_core::RequirementStatus::Approved {
                return None;
            }
            let id = req.spec_id.clone()?;
            let leased =
                live_spec_claim_by_other(&leases, None, &[id.as_str()], &is_live).is_some();
            let held = agent_registry::same_scope_conflict(
                project_root,
                &cfg,
                Some(role),
                Some(&id),
                worktree_path,
            )
            .is_some();
            (!leased && !held).then_some((id, req.title))
        })
        .collect()
}

/// Ask which offered spec to take; Esc or "Cancel" keeps the refusal.
// trace:TASK-b6b1278890774ef993d2ebc327862470-121 | ai:claude
pub(crate) fn choose_spec_for_scope_conflict(offer: &[SpecChoice]) -> Result<Option<String>> {
    let cancel = "Cancel".to_string();
    let labels: Vec<String> = offer
        .iter()
        .map(|(id, title)| format!("{id}  {title}"))
        .chain(std::iter::once(cancel.clone()))
        .collect();
    // ?-exempt: the refusal printed above is the local context card.
    let pick = match crate::prompt_select::select(
        "Launch on an approved unclaimed spec from the queue instead?",
        labels.clone(),
    )
    .with_help_message("arrows to move, type to filter, Enter to choose, Esc to cancel")
    .prompt()
    {
        Ok(pick) => pick,
        Err(inquire::InquireError::OperationCanceled)
        | Err(inquire::InquireError::OperationInterrupted) => return Ok(None),
        Err(e) => return Err(anyhow::anyhow!("spec picker failed: {e}")),
    };
    Ok(labels
        .iter()
        .position(|l| *l == pick)
        .and_then(|i| offer.get(i))
        .map(|(id, _)| id.clone()))
}

// trace:STORY-436 | ai:codex
pub(crate) fn prepare_agent_launch_context(
    config: &AgentLaunchConfig,
    plan: &AgentLaunchPlan,
    options: AgentContextOptions,
    interactive: bool,
) -> Result<Option<AgentLaunchContext>> {
    if !options.enabled {
        return Ok(None);
    }
    let token = std::env::var("AIDA_AGENT_REGISTRY_TOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| Uuid::now_v7().to_string());
    let dir = plan
        .project_root
        .join(".aida")
        .join("agents")
        .join("context");
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("creating agent context dir {}", dir.display()))?;
    let path = dir.join(format!("{}-{token}.context.md", config.agent_type));
    if let Some(warning) = refresh_adoption_projection(&plan.launch_cwd) {
        eprintln!("{warning}");
    }
    let body = render_agent_launch_context_for(config, plan, &token, interactive)?;
    std::fs::write(&path, &body).with_context(|| format!("writing {}", path.display()))?;
    if options.show {
        println!("{body}");
    }
    Ok(Some(AgentLaunchContext { path, token }))
}

// trace:STORY-790 | ai:codex
pub(crate) fn prepare_agent_resume_context(
    config: &AgentLaunchConfig,
    plan: &AgentLaunchPlan,
    previous: &agent_registry::AgentRegistryEntry,
) -> Result<AgentLaunchContext> {
    let token = Uuid::now_v7().to_string();
    let dir = plan
        .project_root
        .join(".aida")
        .join("agents")
        .join("context");
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("creating agent context dir {}", dir.display()))?;
    let path = dir.join(format!("{}-resume-{token}.context.md", config.agent_type));
    let mut body = render_agent_resume_drift_brief(plan, previous)?;
    body.push('\n');
    body.push_str(&render_agent_launch_context(config, plan, &token)?);
    std::fs::write(&path, &body).with_context(|| format!("writing {}", path.display()))?;
    Ok(AgentLaunchContext { path, token })
}

// trace:STORY-790 | ai:codex
pub(crate) fn render_agent_resume_drift_brief(
    plan: &AgentLaunchPlan,
    previous: &agent_registry::AgentRegistryEntry,
) -> Result<String> {
    let mut out = String::new();
    out.push_str("# DRIFT BRIEF\n\n");
    out.push_str("This is a fresh AIDA snapshot for a resumed native agent transcript.\n\n");
    out.push_str(&format!("- Resumed from registry entry: {}\n", previous.id));
    if let Some(ended_at) = previous.ended_at {
        out.push_str(&format!(
            "- Previous session ended at: {}\n",
            ended_at.to_rfc3339()
        ));
    }
    if let Some(spec) = plan.current_spec.as_deref() {
        // Then-vs-now: the status frozen when the previous session ended,
        // against the status at resume time — the drift itself, not just the
        // present. trace:STORY-790 | ai:claude
        let now_status = current_spec_status_line(&plan.project_root, spec)
            .unwrap_or_else(|| "unknown".to_string());
        match previous.spec_status_at_end.as_deref() {
            Some(then) if then != now_status => {
                out.push_str(&format!(
                    "- Spec status: {then} (at exit) → {now_status} (now)\n"
                ));
            }
            Some(then) => {
                out.push_str(&format!("- Spec status: {then} (unchanged since exit)\n"));
            }
            None => {
                out.push_str(&format!(
                    "- Spec status now: {now_status} (status at previous exit not recorded)\n"
                ));
            }
        }
        out.push_str(&format!(
            "- PR state now: {}\n",
            pr_state_for_spec(&plan.project_root, spec)
                .unwrap_or_else(|| "not detected".to_string())
        ));
    }
    if let Some(ended_at) = previous.ended_at {
        out.push_str(&format!(
            "- Main commits since previous exit: {}\n",
            main_commit_count_since(&plan.project_root, ended_at)
                .unwrap_or_else(|| "unknown".to_string())
        ));
        // Coordination drift, scoped to ended_at: mail addressed to this
        // agent (or broadcast) and briefs filed since it exited — the two
        // channels where work routes to an absent agent.
        // trace:STORY-790 | ai:claude
        out.push_str(&format!(
            "- Mail for this agent since previous exit: {}\n",
            mail_count_for_agent_since(&plan.project_root, previous, ended_at)
        ));
        out.push_str(&format!(
            "- Briefs filed for this agent since previous exit: {}\n",
            brief_count_for_agent_since(&plan.project_root, previous, ended_at)
        ));
    }
    out.push_str("\nResume rule: reconcile this drift before continuing the old transcript.\n");
    Ok(out)
}

/// Mail addressed to the resumed agent — by name, role, agent type, or
/// broadcast — with a timestamp at or after the previous session's end.
// trace:STORY-790 | ai:claude
pub(crate) fn mail_count_for_agent_since(
    project_root: &std::path::Path,
    previous: &agent_registry::AgentRegistryEntry,
    ended_at: chrono::DateTime<chrono::Utc>,
) -> usize {
    let cutoff = ended_at.timestamp_millis();
    let msgs = mailbox_store::read_local_messages(project_root).unwrap_or_default();
    msgs.iter()
        .filter(|m| m.timestamp >= cutoff)
        .filter(|m| match &m.to {
            aida_core::mailbox::Recipient::Broadcast => true,
            aida_core::mailbox::Recipient::Agent(who) => {
                previous.name.as_deref() == Some(who.as_str())
                    || previous.role.as_deref() == Some(who.as_str())
                    || previous.agent_type == *who
            }
        })
        .count()
}

/// Briefs filed under `.aida/agent-briefs/<name|type>/` since the previous
/// session ended (file mtime is the filing time).
// trace:STORY-790 | ai:claude
pub(crate) fn brief_count_for_agent_since(
    project_root: &std::path::Path,
    previous: &agent_registry::AgentRegistryEntry,
    ended_at: chrono::DateTime<chrono::Utc>,
) -> usize {
    let cutoff: std::time::SystemTime = ended_at.into();
    let mut count = 0;
    for who in [previous.name.as_deref(), Some(previous.agent_type.as_str())]
        .into_iter()
        .flatten()
    {
        let dir = project_root.join(".aida").join("agent-briefs").join(who);
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for e in entries.flatten() {
                if let Ok(mtime) = e.metadata().and_then(|m| m.modified()) {
                    if mtime >= cutoff {
                        count += 1;
                    }
                }
            }
        }
    }
    count
}

// trace:STORY-790 | ai:codex
pub(crate) fn current_spec_status_line(
    project_root: &std::path::Path,
    spec: &str,
) -> Option<String> {
    let storage = Storage::new(project_root.join(".aida-store"));
    let store = storage.load().ok()?;
    let req = store
        .requirements
        .iter()
        .find(|req| spec_matches(req, spec))?;
    Some(format!("{} — {}", req.status, req.title))
}

// trace:STORY-790 | ai:codex
pub(crate) fn main_commit_count_since(
    project_root: &std::path::Path,
    since: chrono::DateTime<chrono::Utc>,
) -> Option<String> {
    let default_ref = resolve_default_branch_ref(project_root)?;
    let since_arg = since.to_rfc3339();
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(project_root)
        .args([
            "rev-list",
            "--count",
            &format!("--since={since_arg}"),
            &default_ref,
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

// trace:STORY-790 | ai:codex
pub(crate) fn pr_state_for_spec(project_root: &std::path::Path, spec: &str) -> Option<String> {
    let gh = resolve_gh_binary()?;
    let out = std::process::Command::new(gh)
        .current_dir(project_root)
        .args([
            "pr",
            "list",
            "--state",
            "all",
            "--search",
            spec,
            "--json",
            "number,state,title",
            "--limit",
            "5",
        ])
        .output_at_launch(crate::forge_calls::record)
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let first = value.as_array()?.first()?;
    let number = first.get("number")?.as_u64()?;
    let state = first.get("state")?.as_str()?;
    let title = first.get("title").and_then(|v| v.as_str()).unwrap_or("");
    Some(format!("PR-{number} {state} — {title}"))
}

/// BUG-408: the dry counterpart of `prepare_agent_launch`. Computes what the
/// launch plan WOULD be — resolved role, generated stable name, current spec —
/// WITHOUT any side effects: no `session_start`, so no worktree is created, no
/// lease is written, and the spec's status is not flipped to InProgress. Used
/// by `--show-context`, which is a pure preview. The working directory is
/// reported as the project root (the dedicated worktree only exists after a
/// real launch); the preview banner makes that explicit. `generate_or_validate_name`
/// runs with `reserve: false` here, so it inspects the registry and handle
/// reservations to pick a unique name but reserves nothing.
/// trace:BUG-408 | ai:claude
pub(crate) fn prepare_agent_launch_dry(
    project_root: &std::path::Path,
    role: Option<String>,
    spec: Option<String>,
    agent_type: &str,
    custom_name: Option<String>,
) -> Result<AgentLaunchPlan> {
    let plan_role = role;
    let persona = plan_role
        .as_deref()
        .is_some_and(queue_cmd::role_is_stakeholder_only);
    let role_instance = resolve_role_instance_for_launch(
        project_root,
        plan_role.as_deref(),
        spec.as_deref(),
        project_root,
    );
    let name = agent_registry::generate_or_validate_name(
        project_root,
        agent_type,
        plan_role.as_deref(),
        custom_name.as_deref(),
        /* reserve */ false,
    )?;
    ensure_agent_launch_cwd_not_git_metadata(project_root)?;
    Ok(AgentLaunchPlan {
        project_root: project_root.to_path_buf(),
        launch_cwd: project_root.to_path_buf(),
        role: plan_role,
        role_instance,
        seat: None,
        // Personas may discuss a supplied spec but never own it.
        current_spec: if persona { None } else { spec },
        name,
        lease_id: None,
        native_session_id: agent_native_session_id_for_new(agent_type),
        resumed_from: None,
    })
}

// trace:BUG-2168 | ai:codex
fn prepare_agent_launch_dry_at(
    project_root: &std::path::Path,
    role: Option<String>,
    spec: Option<String>,
    agent_type: &str,
    name: Option<String>,
    cwd: Option<&std::path::Path>,
) -> Result<AgentLaunchPlan> {
    let mut plan = prepare_agent_launch_dry(project_root, role, spec, agent_type, name)?;
    if let Some(cwd) = cwd {
        let cwd = if cwd.is_absolute() {
            cwd.to_path_buf()
        } else {
            std::env::current_dir()?.join(cwd)
        };
        if plan.current_spec.is_none() {
            plan.launch_cwd = cwd
                .canonicalize()
                .with_context(|| format!("cannot use explicit --cwd {}", cwd.display()))?;
            anyhow::ensure!(
                plan.launch_cwd.is_dir(),
                "explicit --cwd {} is not a directory",
                plan.launch_cwd.display()
            );
        } else {
            plan.launch_cwd = cwd;
        }
        ensure_agent_launch_cwd_not_git_metadata(&plan.launch_cwd)?;
    }
    Ok(plan)
}

/// BUG-408: shared `--show-context` preview for both the foreground and `--bg`
/// launch paths. Builds a dry plan, renders the launch-context snapshot, and
/// prints a preview banner + the body. No session is started, no worktree or
/// lease is created, and the spec status is untouched. trace:BUG-408 | ai:claude
pub(crate) fn print_dry_launch_context(
    project_root: &std::path::Path,
    role: Option<String>,
    spec: Option<String>,
    config: &AgentLaunchConfig,
    name: Option<String>,
) -> Result<()> {
    preview_context(project_root, role, spec, config, name, None, true).map(drop)
}
// trace:BUG-2168 | ai:codex
fn preview_context(
    project_root: &std::path::Path,
    role: Option<String>,
    spec: Option<String>,
    config: &AgentLaunchConfig,
    name: Option<String>,
    cwd: Option<&std::path::Path>,
    interactive: bool,
) -> Result<String> {
    let plan = prepare_agent_launch_dry_at(project_root, role, spec, config.agent_type, name, cwd)?;
    let token = std::env::var("AIDA_AGENT_REGISTRY_TOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| Uuid::now_v7().to_string());
    let body = render_agent_launch_context_for(config, &plan, &token, interactive)?;
    println!(
        "# DRY PREVIEW — no session was started.\n\
         A dedicated worktree + lease are created (and the spec flips to InProgress) \
         only on a real launch (drop `--show-context`).\n"
    );
    let confirm = bypass_confirm::load(project_root);
    // trace:BUG-1720 | ai:codex
    let has_bypass = bypass_confirm::args_have_bypass(&config.default_args);
    let decision = bypass_confirm::decide(
        has_bypass,
        bypass_confirm::BypassSource::Configured,
        confirm.on,
        authority_stdin_is_terminal() && authority_stdout_is_terminal(),
    );
    println!(
        "confirm_bypass: {} ({}) · preview decision: {:?} (stdin was not read)",
        if confirm.on { "on" } else { "off" },
        confirm.source,
        decision
    );
    println!("{body}");
    Ok(body)
}

// trace:STORY-436 | ai:codex
pub(crate) fn render_agent_launch_context(
    config: &AgentLaunchConfig,
    plan: &AgentLaunchPlan,
    token: &str,
) -> Result<String> {
    render_agent_launch_context_for(config, plan, token, true)
}

fn render_agent_launch_context_for(
    config: &AgentLaunchConfig,
    plan: &AgentLaunchPlan,
    token: &str,
    interactive: bool,
) -> Result<String> {
    let role = plan.role.as_deref().unwrap_or("unspecified");
    let mut out = String::new();
    out.push_str("# AIDA Launch Context\n\n");
    out.push_str("This is a point-in-time spawn snapshot. Briefs, queue changes, leases, and registry heartbeats filed after launch are not reflected here; use AIDA's shell/event-driven watchers rather than recurring model-side polling.\n\n");
    out.push_str("## Launch\n\n");
    out.push_str(&format!("- Agent: {}\n", config.agent_type));
    out.push_str(&format!("- Role: {role}\n"));
    out.push_str(&format!(
        "- Current spec: {}\n",
        plan.current_spec.as_deref().unwrap_or("(none)")
    ));
    out.push_str(&format!(
        "- Project root: {}\n",
        plan.project_root.display()
    ));
    out.push_str(&format!(
        "- Working directory: {}\n",
        plan.launch_cwd.display()
    ));
    // TASK-1482: surface any intentional presentation-env inheritance in the
    // durable snapshot too, not just the `--no-exec` preview — the operator
    // reading this file later should see it, not just the launcher's stdout.
    out.push_str(&format!(
        "- Presentation env: {}\n",
        describe_presentation_env(&resolve_presentation_env_policy(&plan.project_root)?)
    ));
    // STORY-711 slice 2: when a pending brief for this spec/agent carries an
    // `authorized_by` token, carry it into the durable launch-context
    // snapshot — the automatic advisor-lock gate reads this line at commit
    // time (`locking_gate::my_lock_token`), never a bare env var (spoofable +
    // vanishes on respawn). trace:TASK-1140 | ai:claude
    if let Some(spec) = plan.current_spec.as_deref() {
        if let Some(authorized_by) =
            launch_authorized_by(&plan.project_root, config.agent_type, spec)
        {
            out.push_str(&format!("- Authorized by: {authorized_by}\n"));
        }
    }
    out.push_str(&format!("- Context token: {token}\n\n"));

    // trace:STORY-b6b1278890774ef993d2ebc327862470-930 | ai:codex
    let native_implementer = interactive
        && canonical_role_name(role) == "implementer"
        && agent_containment_posture(config) == "native"
        && !crate::autopilot::current_headless();
    out.push_str("## Role Guidance\n\n");
    out += &role_guidance_for(&plan.project_root, role, native_implementer);
    out.push_str("\n\n");
    out.push_str(&render_adoption_guidance_section(&plan.launch_cwd));

    // A cold product/advisor session must see the independence boundary and
    // the live item at its gate without relying on a prior conversation.
    // Mechanised recurring duties stay in the Due Jobs section below.
    // trace:STORY-1351 | ai:codex
    if matches!(canonical_role_name(role).as_str(), "product" | "advisor") {
        out.push_str("## Seat Gate\n\n");
        out.push_str(&render_seat_gate_section(&plan.project_root, role));
        out.push('\n');
    }

    out.push_str("## Active Session\n\n");
    if let Some(spec) = &plan.current_spec {
        let ship_instruction = match native_implementer {
            true => "then follow the interactive native sandbox guidance below.",
            false => orchestrated_implementer_ship_instruction(
                std::env::var(orchestrator::VARIANT_ENV).ok().as_deref(),
            ),
        };
        out.push_str(&format!(
            "- **Spec: {spec} (your scope for this session)**\n"
        ));
        let lease = list_leases(&plan.project_root)
            .into_iter()
            .filter(|lease| lease.scope.eq_ignore_ascii_case(spec))
            .max_by_key(|lease| lease.started_at);
        if let Some(lease) = lease {
            out.push_str(&format!("- Lease: {}\n", lease.id));
            out.push_str(&format!(
                "- Lease role: {}\n",
                lease.role.as_deref().unwrap_or("(unset)")
            ));
            out.push_str(&format!("- Branch: {}\n", lease.branch));
            out.push_str(&format!("- Worktree: {}\n", lease.worktree_path.display()));
        } else {
            out.push_str(&format!("- No active lease found for {spec}.\n"));
        }
        out.push_str(&format!(
            "\n**SCOPE BINDING**: This session was launched with `--spec {spec}`. \
You are scoped to {spec}. Drive it to completion, {ship_instruction} Do not \
pick up other specs from this session; if you need the next pickup, start a \
fresh `aida agent new ... --spec NEXT-ID` session.\n"
        ));
    } else {
        out.push_str("- No spec was provided at launch; start from the relevant queue head or pending brief.\n");
    }
    out.push('\n');

    if native_implementer {
        use crate::codex_native_sandbox::normal_terminal_publication;
        let publication = normal_terminal_publication(&plan.launch_cwd, false);
        out.push_str(&format!("## Interactive Native Sandbox\n\nGit metadata is read-only here, so do not commit, push or open a PR.\n\n{publication}\n\nRun one build at a time per build folder and wait for the result before ending the turn because build completion does not wake this session.\n\n"));
    }

    out.push_str("## Pending Briefs\n\n");
    // BUG-569: bare agent-type snapshot scan — stay silent on type-class ambiguity.
    let briefs =
        collect_agent_briefs_inner(&plan.project_root, Some(config.agent_type), false, false)
            .unwrap_or_default();
    if briefs.is_empty() {
        out.push_str("_No pending briefs for this agent at launch._\n\n");
    } else {
        for brief in briefs {
            let title = brief_title(&brief.path).unwrap_or_else(|| "(title unavailable)".into());
            out.push_str(&format!(
                "- {} — {} — {}\n",
                brief.spec_id,
                title,
                brief.path.display()
            ));
        }
        out.push('\n');
    }

    // STORY-619: make the launch snapshot self-describing about the mailbox for
    // EVERY vendor. Only Claude Code gets the prompt-bound aida-mail-notice.sh
    // hook; codex/antigravity/etc. get nothing automatic. The launcher already
    // writes this context file, so embedding the current unread snapshot + the
    // zero-token shell/event wait here closes the Claude-only delivery-awareness
    // gap. The agent's identity is plan.name (the
    // AIDA_USER the launcher exports for the spawned agent, per BUG-558).
    // trace:STORY-619 | ai:claude
    out.push_str("## Mailbox\n\n");
    // A seat with no live wake waits by a command of its own.
    // trace:STORY-4551 | ai:claude
    let wait_seat = plan
        .seat
        .as_deref()
        .filter(|_| crate::mail_wake::waits_by_own_command(config.agent_type));
    out.push_str(&render_launch_mailbox_section_for(
        &plan.project_root,
        &plan.name,
        wait_seat,
    ));
    out.push('\n');

    // TASK-1806: the active mandate, for every vendor. Claude Code and Codex
    // print it from their SessionStart / per-turn hooks; Antigravity installs
    // neither, so without this an agy seat or relay lane never sees it.
    // Omitted entirely when no mandate is active.
    // trace:TASK-1955 | ai:claude (TASK-1806)
    if let Some(section) = render_launch_mandate_section(
        crate::gate::mandate::mandate_dir().ok().as_deref(),
        &plan.project_root,
        chrono::Utc::now(),
    ) {
        out.push_str(&section);
    }

    // STORY-2243: the operator's standing goal, advisor seat only, for every
    // vendor (read from the store, not from any harness `/goal`).
    // trace:STORY-2243 | ai:claude
    if let Some(section) = crate::goal_cmd::goal_advisor::render_launch_goal_section(
        &plan.project_root.join(".aida-store"),
        role,
    ) {
        out.push_str(&section);
    }

    // STORY-1226: the seat's due jobs from the `[schedule]` registry, so a
    // freshly launched seat starts with the periodic work that applies to it
    // — identical under every vendor (one registry, one view). No vendor is
    // instructed to create an in-session recurring poll.
    // trace:STORY-1226 | ai:claude
    out.push_str("## Due Jobs\n\n");
    out.push_str(&render_launch_due_jobs_section(
        &plan.project_root,
        plan.role.as_deref(),
        config.agent_type,
    ));
    out.push('\n');

    out.push_str("## Queue Snapshot\n\n");
    if plan.current_spec.is_none() {
        if let Some(line) = queue_head_line(&plan.project_root, plan.role.as_deref()) {
            out.push_str(&line);
            out.push('\n');
        } else {
            out.push_str("- No queue head could be resolved for this role.\n");
        }
    } else {
        out.push_str("- A spec was provided explicitly; queue head selection is bypassed.\n");
    }
    out.push('\n');

    out.push_str("## Next Commands\n\n");
    out.push_str(&format!(
        "- **What do I do next?** `{}`\n",
        seat_next_command(role)
    ));
    out.push_str("- Read AGENTS.md and any agent-specific setup document under docs/agents/.\n");
    out.push_str("- Check pending briefs with `aida brief list --for-agent ");
    out.push_str(config.agent_type);
    out.push_str("`.\n");
    if let Some(spec) = &plan.current_spec {
        out.push_str(&format!(
            "- Inspect the assigned spec with `aida show {spec}`.\n"
        ));
    }
    if native_implementer {
        return Ok(out);
    }
    out.push_str("- Ship with a trailing-parens spec trailer in the commit subject, ");
    out.push_str(orchestrated_implementer_ship_instruction(
        std::env::var(orchestrator::VARIANT_ENV).ok().as_deref(),
    ));
    out.push('\n');
    Ok(out)
}

// trace:STORY-1351 | ai:codex
pub(crate) fn seat_next_command(role: &str) -> String {
    match canonical_role_name(role).as_str() {
        "advisor" => "aida advisor".to_string(),
        "product" => "aida queue next --for product".to_string(),
        other => format!("aida queue next --for {other}"),
    }
}

// trace:STORY-1351 | ai:codex
pub(crate) fn render_seat_gate_section(project_root: &std::path::Path, role: &str) -> String {
    let seat = canonical_role_name(role);
    let responsibility = match seat.as_str() {
        "advisor" => "Independent gate: disposition, grounded design forks, rework sufficiency, and merge readiness. Never implement or merge code you authored.",
        "product" => "Product gate: requirement quality, acceptance, ordering, and wave continuity. Never approve your own disputed judgment or merge implementation.",
        _ => "Follow the active role contract.",
    };
    let waiting = queue_head_line(project_root, Some(&seat))
        .unwrap_or_else(|| format!("- Nothing is waiting on the `{seat}` role queue."));
    format!("{responsibility}\n\nAt your gate now:\n{waiting}\n")
}

/// The launch-context `## Mandate` section: the `aida mandate status --line`
/// output while a mandate is active, `None` otherwise.
// trace:TASK-1955 | ai:claude (TASK-1806)
pub(crate) fn render_launch_mandate_section(
    mandate_dir: Option<&std::path::Path>,
    project_root: &std::path::Path,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<String> {
    let line = crate::mandate::current_status_line(mandate_dir?, Some(project_root), now)?;
    Some(format!(
        "## Mandate\n\n{line}\n(Point-in-time; run `aida mandate status --line` for the current state.)\n\n"
    ))
}

/// STORY-619: build the launch-context `## Mailbox` body for a spawned agent.
///
/// Closes the cross-vendor delivery-awareness gap: only Claude Code gets the
/// prompt-bound `aida-mail-notice.sh` hook, so codex/antigravity/etc. otherwise
/// get no mailbox awareness at all. Because the launcher writes the context file
/// as plain text and EVERY vendor reads it at startup, embedding (a) the current
/// unread-mail snapshot and (b) the explicit inbox command + zero-token wait
/// makes the snapshot self-describing for any vendor.
///
/// Reuses the existing notice renderer (`render_mailbox_notice`) and the pure
/// `build_notice` core rather than duplicating inbox logic. `agent_name` is the
/// spawned agent's stable identity (the `AIDA_USER` the launcher exports, per
/// BUG-558), so the snapshot is keyed to the agent's own inbox. The guidance
/// line always renders (even when caught up) so the agent learns the mailbox
/// exists and how to wait for it without waking the model.
// trace:STORY-619 trace:BUG-1589 | ai:claude+codex
pub(crate) fn render_launch_mailbox_section(
    project_root: &std::path::Path,
    agent_name: &str,
) -> String {
    render_launch_mailbox_section_for(project_root, agent_name, None)
}

/// [`render_launch_mailbox_section`] for a session that holds `wait_seat` and
/// has no live wake: its guidance is the wait it starts itself.
// trace:STORY-4551 | ai:claude
pub(crate) fn render_launch_mailbox_section_for(
    project_root: &std::path::Path,
    agent_name: &str,
    wait_seat: Option<&str>,
) -> String {
    let mut out = String::new();

    // The orphan-store worktree (canonical mailbox layer) lives at
    // <project_root>/.aida-store; the local layer is <project_root>/.aida/mailbox.
    // Mirror handle_mailbox_command's derivation. Reads return empty (never
    // error) when the store/mailbox is absent, so an offline or fresh clone
    // simply yields the caught-up branch + guidance.
    let store_root = project_root.join(".aida-store");
    let local = mailbox_store::read_local_messages(project_root).unwrap_or_default();
    let canonical = mailbox_store::read_canonical_messages(&store_root).unwrap_or_default();
    let merged = aida_core::mailbox::merge_dedup(&local, &canonical);
    // trace:STORY-1843 | ai:claude — mail the agent read through an inbox
    // (a receipt in any worktree, no watermark move) is not unread here.
    let evidence = mailbox_store::ReadEvidence::load_fail_closed(project_root);
    let merged = evidence.without_receipted_for(agent_name, &merged);
    let partial = evidence.partial();
    let watermarks = evidence.watermarks;
    let identities = [agent_name.to_string()];
    let summary = aida_core::mailbox::build_notice(
        identities.iter().map(String::as_str),
        &merged,
        &watermarks,
        aida_core::mailbox::NOTICE_DEFAULT_CAP,
    );

    if summary.is_empty() {
        out.push_str(&format!(
            "- No unread mailbox messages for `{agent_name}` at launch.\n"
        ));
    } else {
        out.push_str(&render_mailbox_notice(&summary, &identities));
        out.push('\n');
    }
    if partial {
        out.push_str(&format!(
            "- Note: {}.\n",
            mailbox_store::PARTIAL_EVIDENCE_NOTE
        ));
    }

    if let Some(seat) = wait_seat {
        out.push_str(&seat_wait_guidance(seat));
        return out;
    }
    // Always include the guidance — only Claude Code gets the auto-hook, so every
    // other vendor relies on this line to know the mailbox exists and how to
    // wait outside the model until it becomes actionable.
    out.push_str(
        "Other agents send you mail here. Only Claude Code auto-surfaces new mail; \
every other vendor must use a shell/event-driven wait. Check your inbox with \
`aida mailbox inbox` (reads + acks) or `aida mailbox notice` (ambient, \
non-marking peek). For unattended waiting, keep the model asleep behind a \
`Monitor` over `aida watch --emit-wakes` or a background shell wait around \
`aida awaiting --notice`; never create model-side CronCreate, /loop, or \
ScheduleWakeup mailbox polls.\n",
    );

    out
}

/// The three sentences that tell a seat without a live wake how it waits.
// trace:STORY-4551 | ai:claude
pub(crate) fn seat_wait_guidance(seat: &str) -> String {
    format!(
        "Start `aida watch --until-wake --seat {seat}` as a background command and end your \
turn. When it ends, read what it printed, act on it, and start it again with the command \
in its last line. Never ask for mail in a loop.\n"
    )
}

/// STORY-1226: build the launch-context `## Due Jobs` body for a spawned seat.
///
/// Lists the registry's seat jobs that apply to `role` — due ones as
/// due-lines (with the `aida schedule done <job>` report-back), the rest as
/// "next due" so the seat knows its periodic responsibilities at launch. A
/// Every vendor gets the same jobs and report-back contract, while recurring
/// waiting stays in the shell/substrate rather than in model turns.
// trace:STORY-1226 trace:BUG-1589 | ai:claude+codex
pub(crate) fn render_launch_due_jobs_section(
    project_root: &std::path::Path,
    role: Option<&str>,
    agent_type: &str,
) -> String {
    let mut out = String::new();
    let seat = role.map(canonical_role_name);
    let mut due = maintenance_schedule::due_seat_jobs(project_root, seat.as_deref());
    // A launched agent is never the human at the operator terminal, so an
    // operator escalation never enters its launch context — not even when
    // the seat is unknown and every seat's jobs are listed.
    // trace:TASK-B6B1278890774EF993D2EBC327862470-142 | ai:claude
    due.retain(|j| !crate::mail_backlog::is_operator_job(&j.seats));
    if due.is_empty() {
        out.push_str(&format!(
            "- No scheduled seat jobs are due for `{}` at launch. Poll with `aida schedule due{}`.\n",
            seat.as_deref().unwrap_or("any seat"),
            seat.as_deref()
                .map(|s| format!(" --seat {s}"))
                .unwrap_or_default()
        ));
    } else {
        out.push_str(&maintenance_schedule::render_due_jobs_block(
            &due,
            seat.as_deref().unwrap_or("*"),
        ));
    }
    let _ = agent_type;
    out.push_str(
        "Recurring waits belong to AIDA's shell/event scheduler. Never mirror seat jobs with \
model-side CronCreate, /loop, or ScheduleWakeup; report completed jobs with \
`aida schedule done <job>` so the shared ledger stays true.\n",
    );
    out
}

/// STORY-711 slice 2: the `authorized_by` token recorded on the most recent
/// pending brief for `agent_type`/`spec_id`, if any. Lets
/// `render_agent_launch_context` carry an advisor's `aida brief <agent>
/// <SPEC> --authorized-by <advisor-id>` into the spawned session's durable
/// launch-context snapshot, which the automatic advisor-lock gate
/// (`locking_gate::my_lock_token`) later reads at commit time. `None` when no
/// pending brief for this spec/agent carries a token (the overwhelmingly
/// common case — most briefs carry no lock authorization at all).
// trace:TASK-1140 | ai:claude
pub(crate) fn launch_authorized_by(
    project_root: &std::path::Path,
    agent_type: &str,
    spec_id: &str,
) -> Option<String> {
    // BUG-569: bare agent-type snapshot scan — stay silent on type-class
    // ambiguity, mirroring the other launch-context reads in this function.
    let briefs = collect_agent_briefs_inner(project_root, Some(agent_type), false, false).ok()?;
    briefs
        .iter()
        .rev()
        .find(|b| b.spec_id.eq_ignore_ascii_case(spec_id))
        .and_then(|b| b.authorized_by.clone())
}

// trace:STORY-436 | ai:codex
pub(crate) fn brief_title(path: &std::path::Path) -> Option<String> {
    let body = std::fs::read_to_string(path).ok()?;
    body.lines()
        .find_map(|line| line.trim().strip_prefix("- Title:").map(str::trim))
        .filter(|title| !title.is_empty())
        .map(str::to_string)
}

// trace:STORY-436 | ai:codex
pub(crate) fn queue_head_line(
    project_root: &std::path::Path,
    role: Option<&str>,
) -> Option<String> {
    let storage = Storage::new(project_root.join(".aida-store"));
    let store = storage.load().ok()?;
    let user_id = current_user_id(None);
    // Role-routed work a peer queued lives in the PEER's file; fold it in so
    // the role-context snapshot's queue head matches `aida queue list`.
    // trace:BUG-774 | ai:claude
    let mut entries =
        queue_role_fallback::queue_list_with_role_fallback(&storage, &user_id, role, false).ok()?;
    entries.sort_by_key(|entry| entry.position);
    let head = entries.into_iter().find(|entry| match role {
        Some(role) => entry.for_role.as_deref() == Some(role),
        None => entry.for_role.is_none(),
    })?;
    let req = store
        .requirements
        .iter()
        .find(|req| req.id == head.requirement_id)?;
    Some(format!(
        "- Queue head: {} — {}",
        req.display_id(),
        req.title
    ))
}

// trace:TASK-1232 | ai:codex
pub(crate) fn resolved_agent_program_and_args(
    binary: &std::path::Path,
    config: &AgentLaunchConfig,
    plan: &AgentLaunchPlan,
    prompt_args: &[String],
    wrap_claude: bool,
) -> Result<(std::ffi::OsString, Vec<String>)> {
    let mut all_args: Vec<String> = config.default_args.clone();
    all_args.extend(prompt_args.iter().cloned());
    wrapped_agent_program_and_args(binary, config, plan, all_args, wrap_claude)
}

/// The `--version` probe for [`apply_harness_version`], resolved through the
/// SAME os_wrap decision as the child it stamps: when the child runs inside
/// bwrap, so does the probe (and a wrap that cannot be set up fails closed
/// rather than probing unconfined).
// trace:TASK-1793 | ai:claude
pub(crate) fn harness_version_probe_program_and_args(
    binary: &std::path::Path,
    config: &AgentLaunchConfig,
    plan: &AgentLaunchPlan,
    wrap_claude: bool,
) -> Result<(std::ffi::OsString, Vec<String>)> {
    wrapped_agent_program_and_args(
        binary,
        config,
        plan,
        vec!["--version".to_string()],
        wrap_claude,
    )
}

fn wrapped_agent_program_and_args(
    binary: &std::path::Path,
    config: &AgentLaunchConfig,
    plan: &AgentLaunchPlan,
    all_args: Vec<String>,
    wrap_claude: bool,
) -> Result<(std::ffi::OsString, Vec<String>)> {
    if wrap_claude && config.agent_type == "claude" {
        let (prog, args) = crate::session::os_wrapped_program_and_args(
            crate::seat_clone::launcher_main().as_deref(),
            &plan.launch_cwd,
            &binary.to_string_lossy(),
            all_args,
        )?;
        Ok((std::ffi::OsString::from(prog), args))
    } else {
        Ok((binary.as_os_str().to_os_string(), all_args))
    }
}

// trace:TASK-1232 | ai:codex
// trace:TASK-1467 | ai:claude
#[allow(clippy::too_many_arguments)]
pub(crate) fn print_agent_launch_noexec(
    binary: &std::path::Path,
    config: &AgentLaunchConfig,
    plan: &AgentLaunchPlan,
    prompt: &AgentPromptOptions,
    prompt_args: &[String],
    wrap_claude: bool,
    context_enabled: bool,
) -> Result<()> {
    print!(
        "{}",
        render_agent_launch_noexec(
            binary,
            config,
            plan,
            prompt,
            prompt_args,
            wrap_claude,
            context_enabled
        )?
    );
    Ok(())
}

/// TASK-1467: the complete resolved launch contract — argv, active role,
/// explicit-vs-generated prompt, the launch-context snapshot PATH it would
/// write (not its body — that's `--show-context`), the AIDA environment
/// inputs the child process would see, and the repository guidance files
/// (AGENTS.md/CLAUDE.md) the child is expected to consume. Built entirely
/// from the DRY plan (`prepare_agent_launch_dry`) — no worktree, lease,
/// status transition, network sync, or file write happens to produce it.
// trace:TASK-1232 | ai:codex
// trace:TASK-1467 | ai:claude
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_agent_launch_noexec(
    binary: &std::path::Path,
    config: &AgentLaunchConfig,
    plan: &AgentLaunchPlan,
    prompt: &AgentPromptOptions,
    prompt_args: &[String],
    wrap_claude: bool,
    context_enabled: bool,
) -> Result<String> {
    let (program, exec_args) =
        resolved_agent_program_and_args(binary, config, plan, prompt_args, wrap_claude)?;
    let mut argv = vec![program.to_string_lossy().to_string()];
    argv.extend(exec_args.clone());
    let agents_bypass = load_agents_bypass(&plan.project_root).unwrap_or(false);
    // trace:BUG-2146 | ai:claude
    let agents_contained = load_agents_contained(&plan.project_root)?;
    // TASK-1467: a dry-computed path — same naming scheme `prepare_agent_launch_context`
    // uses, but nothing is written here (no side effects). The real launch mints
    // its own token, so this path is illustrative of the SHAPE, not a promise of
    // the exact filename a subsequent real launch will use.
    let context_path = context_enabled.then(|| {
        plan.project_root
            .join(".aida")
            .join("agents")
            .join("context")
            .join(format!("{}-<token>.context.md", config.agent_type))
    });

    let mut out = String::new();
    out.push_str(
        "# AIDA agent launch preview — complete launch contract; no process was started.\n",
    );
    out.push_str(&format!("agent: {}\n", config.agent_type));
    out.push_str(&format!("name: {}\n", plan.name));
    if let Some(role) = &plan.role {
        out.push_str(&format!("role: {role}\n"));
    }
    out.push_str(&format!("role_instance: {}\n", plan.role_instance.as_str()));
    if let Some(spec) = &plan.current_spec {
        out.push_str(&format!("spec: {spec}\n"));
    }
    out.push_str(&format!("cwd: {}\n", plan.launch_cwd.display()));
    out.push_str(&format!("command: {}\n", shell_join_display(&argv)));
    // Resolve independently at preview time so operators can see the exact
    // coordinating executable and profile the child environment will inherit.
    // trace:TASK-1499 | ai:codex
    let aida = aida_bin::process()?;
    out.push_str(&format!(
        "aida_executable: {} (source: {}, profile: {})\n",
        aida.path.display(),
        aida.source,
        aida.profile.map(|p| p.name()).unwrap_or("n/a")
    ));
    if aida.stale {
        out.push_str("aida_build_stale: alternate build is newer than selected build\n");
    }
    // trace:STORY-1486 | ai:codex
    if plan
        .project_root
        .join(aida_core::scaffolding::launch_profile::PROFILE_PATH)
        .exists()
    {
        if plan.current_spec.is_some() {
            out.push_str("launch_profile_scope: primary checkout until launch; the spec's dedicated worktree and Git administrative roots are resolved during actual launch\n");
        }
        out.push_str(&crate::launch_permission_profile::render_roots(
            &plan.launch_cwd,
            &aida.path,
        )?);
    }
    out.push_str("permission_posture:\n");
    let confirm = bypass_confirm::load(&plan.project_root);
    out.push_str(&format!(
        "  confirm bypass: {} ({})\n",
        if confirm.on { "on" } else { "off" },
        confirm.source
    ));
    // trace:BUG-1720 | ai:codex
    let bypass_in_argv = bypass_confirm::args_have_bypass(&exec_args);
    let preview_decision = bypass_confirm::decide(
        bypass_in_argv,
        bypass_confirm::BypassSource::Configured,
        confirm.on,
        authority_stdin_is_terminal() && authority_stdout_is_terminal(),
    );
    out.push_str(&format!(
        "  confirm decision: {preview_decision:?} (preview; stdin was not read)\n"
    ));
    out.push_str(&format!("  agents.toml bypass: {agents_bypass}\n"));
    out.push_str(&format!("  agents.toml contained: {agents_contained}\n"));
    out.push_str(&format!(
        "  resolved: {}\n",
        resolved_agent_permission_summary(config.agent_type, &exec_args)
    ));
    if config.agent_type == "claude" {
        // TASK-1558 AC4: never make the operator guess which AIDA surface the seat got.
        // trace:TASK-1558 | ai:claude
        let surface = load_agents_mcp(&plan.project_root)
            .map(|s| s.as_str())
            .unwrap_or("(invalid — see [agents] mcp)");
        out.push_str(&format!("  aida surface (agents.toml mcp): {surface}\n"));
    }
    if config.agent_type == "codex" {
        // trace:BUG-2394 | ai:claude
        let surface = crate::agent_config::load_codex_agents_mcp(&plan.project_root)
            .map(|s| s.as_str())
            .unwrap_or("(invalid — see [agents] mcp)");
        out.push_str(&format!(
            "  aida surface (agents.toml mcp): {surface} ({})\n",
            session::CODEX_MCP_PLUGIN_NOTE
        ));
        out.push_str(&format!(
            "  codex sandbox: {}\n",
            resolved_flag_value(&exec_args, "--sandbox").unwrap_or("codex default")
        ));
        out.push_str(&format!(
            "  codex ask-for-approval: {}\n",
            resolved_flag_value(&exec_args, "--ask-for-approval").unwrap_or("codex default")
        ));
    }

    // TASK-1467: prompt source, distinguishing explicit --prompt from an
    // auto-generated one so a reader isn't guessing which they're looking at.
    out.push_str(&format!(
        "prompt_source: {}\n",
        prompt_source_label(prompt, prompt_args)
    ));

    // TASK-1467: where the launch-context snapshot WOULD be written (its
    // body is `--show-context`, not repeated here).
    match &context_path {
        Some(path) => out.push_str(&format!(
            "launch_context_snapshot: {} (not written by this preview)\n",
            path.display()
        )),
        None => out.push_str("launch_context_snapshot: (disabled — --no-context)\n"),
    }

    // TASK-1467: the AIDA_* environment the child process would see, mirroring
    // exactly what `run_tracked_agent` sets on the real launch.
    out.push_str("env:\n");
    for (key, value) in agent_launch_env_inputs(config, plan, context_path.as_deref()) {
        out.push_str(&format!("  {key}={value}\n"));
    }

    // TASK-1482: the operator-local presentation env this launch would strip
    // (default) or keep (explicit `[agents] inherit_env` opt-in) — distinct
    // from the `env:` section above, which is AIDA's OWN injected vars, not
    // ambient ones read from the launching shell.
    out.push_str(&format!(
        "presentation_env: {}\n",
        describe_presentation_env(&resolve_presentation_env_policy(&plan.project_root)?)
    ));

    // TASK-1467: repository guidance files the child is expected to read on
    // startup, with whether each is actually present in this checkout.
    out.push_str("guidance_files:\n");
    for (rel_path, present) in agent_guidance_files(config.agent_type, &plan.project_root) {
        let marker = if present { "present" } else { "absent" };
        out.push_str(&format!("  {rel_path} ({marker})\n"));
    }
    out.push_str(&format!(
        "adoption: {}\n",
        describe_adoption_state(&plan.launch_cwd)
    ));

    Ok(out)
}

/// TASK-1498: build a DISPLAY-only copy of `prompt_args` for verbose
/// diagnostics — the actual prompt text (last element; see
/// `agent_initial_prompt_args`, which returns `[]`, `[prompt]`, or `[flag,
/// prompt]`) is replaced with a length-only placeholder. The real
/// `prompt_args` passed to the actual launch is untouched; this copy is
/// used ONLY to build the diagnostic command line, so the initial message —
/// which may be long, may embed a `--prompt`-supplied secret, or may simply
/// not be the operator's business to have echoed to a terminal/log by
/// default — never appears in `--verbose` output. `prompt_source` already
/// says whether it was explicit or generated.
// trace:TASK-1498 | ai:claude
pub(crate) fn redact_prompt_arg_for_diagnostics(prompt_args: &[String]) -> Vec<String> {
    let Some((last, rest)) = prompt_args.split_last() else {
        return Vec::new();
    };
    let mut out = rest.to_vec();
    out.push(format!(
        "<redacted prompt — {} chars; see prompt_source>",
        last.chars().count()
    ));
    out
}

/// TASK-1498: apply the STORY-582 `redact_secrets` scrub to only the
/// `command: ...` line of a rendered launch contract, leaving every other
/// line (and their newlines) untouched. `redact_secrets` operates on
/// whitespace-split tokens and joins with a single space, which would
/// collapse a multi-line report onto one line if applied to the whole body —
/// scoping it to the one line that carries the generated child argv avoids
/// that while still catching a token/secret-looking value an `--extra-flag`
/// or default arg might carry.
// trace:TASK-1498 | ai:claude
pub(crate) fn redact_launch_command_line(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    for line in body.split_inclusive('\n') {
        if let Some(rest) = line.strip_prefix("command: ") {
            let (content, newline) = match rest.strip_suffix('\n') {
                Some(c) => (c, "\n"),
                None => (rest, ""),
            };
            out.push_str("command: ");
            out.push_str(&redact_secrets(content));
            out.push_str(newline);
        } else {
            out.push_str(line);
        }
    }
    out
}

/// TASK-1498: `--verbose` pre-spawn diagnostics for a launch that REALLY
/// executes — distinct from `--no-exec`, which previews the identical
/// contract and exits without spawning. Reuses `render_agent_launch_noexec`
/// verbatim for the body (argv, permission posture, prompt source, context
/// snapshot path, AIDA env inputs, guidance files) so the two can never
/// drift apart; only the banner line differs (this one says a process IS
/// being spawned), the prompt text is replaced by a length-only placeholder
/// (`redact_prompt_arg_for_diagnostics`), and the `command:` line is passed
/// through `redact_secrets` (`redact_launch_command_line`) so a
/// secret-looking argv value is never printed.
// trace:TASK-1498 | ai:claude
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_agent_launch_diagnostics(
    binary: &std::path::Path,
    config: &AgentLaunchConfig,
    plan: &AgentLaunchPlan,
    prompt: &AgentPromptOptions,
    prompt_args: &[String],
    wrap_claude: bool,
    context_enabled: bool,
) -> Result<String> {
    let display_prompt_args = redact_prompt_arg_for_diagnostics(prompt_args);
    let body = render_agent_launch_noexec(
        binary,
        config,
        plan,
        prompt,
        &display_prompt_args,
        wrap_claude,
        context_enabled,
    )?;
    let body = redact_launch_command_line(&body);
    let rest = body.splitn(2, '\n').nth(1).unwrap_or("");
    Ok(format!(
        "# AIDA agent launch diagnostics (--verbose) — resolved launch contract; spawning now.\n{rest}"
    ))
}

/// TASK-1467: label the prompt that would be sent as `explicit` (from
/// `--prompt`) or `generated` (the role-aware launch prompt), or note that no
/// initial message would be sent at all.
pub(crate) fn prompt_source_label(
    prompt: &AgentPromptOptions,
    prompt_args: &[String],
) -> &'static str {
    let explicit = prompt
        .explicit_prompt
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .is_some();
    match (explicit, prompt_args.is_empty()) {
        (true, _) => "explicit (--prompt/--prompt-file)",
        // trace:STORY-1471 | ai:claude
        (false, false) => "generated (role launch prompt)",
        (false, true) => "none (--no-prompt)",
    }
}

/// TASK-1467: `--show-prompt` — print ONLY the exact initial prompt text
/// that would be sent (explicit or generated), then exit. Narrower than
/// `--no-exec`; same no-side-effects contract (built from the dry plan).
pub(crate) fn print_agent_show_prompt(
    prompt: &AgentPromptOptions,
    prompt_args: &[String],
) -> Result<()> {
    print!("{}", render_agent_show_prompt(prompt, prompt_args));
    Ok(())
}

pub(crate) fn render_agent_show_prompt(
    prompt: &AgentPromptOptions,
    prompt_args: &[String],
) -> String {
    let mut out = String::new();
    out.push_str("# AIDA agent launch preview — initial prompt only; no process was started.\n");
    out.push_str(&format!(
        "source: {}\n\n",
        prompt_source_label(prompt, prompt_args)
    ));
    match prompt_args.last() {
        Some(text) => {
            out.push_str(text);
            out.push('\n');
        }
        None => out.push_str("(no initial message would be sent)\n"),
    }
    out
}

/// Ask the selected executable, never the launching session, for its version.
/// A failed probe clears inherited context so a different vendor cannot receive
/// its parent's version. Previews do not call this helper. `probe` is the
/// program + argv from [`harness_version_probe_program_and_args`], so the probe
/// runs under the same os_wrap boundary as the child.
// trace:TASK-1793 | ai:codex
pub(crate) fn apply_harness_version(
    command: &mut std::process::Command,
    (program, args): (std::ffi::OsString, Vec<String>),
) {
    command.env_remove("AIDA_HARNESS_VERSION");
    if let Some(version) = reported_harness_version(&program, &args, command.get_current_dir()) {
        command.env("AIDA_HARNESS_VERSION", version);
    }
}

// trace:TASK-1793 | ai:codex
#[cfg(unix)]
pub(crate) fn reported_harness_version(
    program: &std::ffi::OsStr,
    args: &[String],
    cwd: Option<&std::path::Path>,
) -> Option<String> {
    use crate::notify::ChildPoll;
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let start = std::time::Instant::now();
    let mut probe = Command::new(program);
    if let Some(cwd) = cwd {
        probe.current_dir(cwd);
    }
    // The probe carries no seat authority: both launch paths strip the
    // launching seat's grant from the child, so the probe must not hold it
    // either (nor the seat's role or purpose).
    // trace:TASK-1793 | ai:claude
    probe
        .env_remove(crate::gate::seat_authority::GRANT_ENV)
        .env_remove("AIDA_SESSION_ROLE")
        .env_remove("AIDA_SESSION_PURPOSE");
    // Nor the launching session's identity. trace:STORY-1843 | ai:claude
    for key in crate::agent_handle::INHERITED_SESSION_ENV {
        probe.env_remove(key);
    }
    let mut child = probe
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn_retrying_etxtbsy()
        .ok()?;
    let mut reaped = None;
    let output = (|| {
        let mut stdout = child.stdout.take()?;
        let fd = stdout.as_raw_fd();
        // SAFETY: fd belongs to this live stdout pipe; these fcntl operations
        // change only its file-status flags and do not take pointer arguments.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return None;
        }
        let mut bytes = Vec::new();
        let mut eof = false;
        loop {
            // Never retain more than 257 bytes, including a trailing newline.
            // A descendant holding the pipe open shares this same deadline.
            let mut chunk = [0u8; 258];
            match stdout.read(&mut chunk) {
                Ok(0) => eof = true,
                Ok(n) => {
                    if bytes.len() + n > 257 {
                        return None;
                    }
                    bytes.extend_from_slice(&chunk[..n]);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return None,
            }
            // Linux observes the exit WITHOUT reaping, so the leader's pid
            // stays reserved as the group id until the cleanup below.
            match crate::notify::poll_exit(&mut child).ok()? {
                ChildPoll::Running => {}
                ChildPoll::ExitedUnreaped if eof => return Some(bytes),
                ChildPoll::ExitedUnreaped => {}
                ChildPoll::Reaped(status) => {
                    reaped = Some(status);
                    if eof {
                        return Some(bytes);
                    }
                }
            }
            if start.elapsed() >= std::time::Duration::from_secs(2) {
                return None;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    })();
    // Signal the probe group only while its leader is unreaped: its pid is
    // then still the group id and cannot have been recycled. This also ends
    // descendants of an exited leader that still hold the pipe. A leader
    // already reaped by the non-Linux poll is never group-signalled.
    let status = match reaped {
        Some(status) => status,
        None => {
            crate::kill_process_group(child.id());
            let _ = child.kill();
            child.wait().ok()?
        }
    };
    if !status.success() {
        return None;
    }
    let output = String::from_utf8(output?).ok()?;
    let value = output.trim();
    (!value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control))
        .then(|| value.to_string())
}

#[cfg(not(unix))]
pub(crate) fn reported_harness_version(
    _program: &std::ffi::OsStr,
    _args: &[String],
    _cwd: Option<&std::path::Path>,
) -> Option<String> {
    None
}

/// The context of an `aida agent new` child, which runs in the lane's cwd.
// trace:STORY-2326 | ai:claude
fn agent_launch_context(
    host_main: Option<&std::path::Path>,
    config: &AgentLaunchConfig,
    plan: &AgentLaunchPlan,
    kind: aida_core::launch_policy::LaunchKind,
    program: std::ffi::OsString,
    args: Vec<String>,
) -> Result<crate::launch::LaunchContext> {
    let vendor = aida_core::launch_policy::LaunchVendor::parse(config.agent_type)?;
    let posture = match agent_containment_posture(config) {
        "aida" => session::ContainmentPosture::Aida,
        "native" => session::ContainmentPosture::Native,
        _ => session::ContainmentPosture::None,
    };
    Ok({
        let req = crate::launch::LaunchRequest {
            vendor,
            kind,
            program,
            args,
            tail: Vec::new(),
            posture,
            cwd: plan.launch_cwd.clone(),
            set_cwd: true,
            // trace:TASK-2032 | ai:claude
            host_main: host_main.map(std::path::Path::to_path_buf),
        };
        // trace:STORY-2538 | ai:codex
        let exec = crate::session::capture_launch_exec(&req.cwd, req.host_main.as_deref())?;
        crate::launch::LaunchContext::resolve(&exec, req)
    }?)
}

// trace:BUG-2006 | ai:antigravity
pub(crate) fn build_agent_new_bg_command(
    binary: &std::path::Path,
    config: &AgentLaunchConfig,
    plan: &AgentLaunchPlan,
    prompt_args: &[String],
    launch_context: Option<&AgentLaunchContext>,
) -> Result<std::process::Command> {
    refuse_bg_under_os_wrap(config, &plan.launch_cwd)?;
    // trace:STORY-2326 TASK-2032 | ai:claude
    let mut args = config.default_args.clone();
    args.extend(prompt_args.iter().cloned());
    let ctx = agent_launch_context(
        crate::seat_clone::launcher_main().as_deref(),
        config,
        plan,
        aida_core::launch_policy::LaunchKind::Background,
        binary.as_os_str().to_owned(),
        args,
    )?;
    let mut command = crate::launch::spawn_agent(&ctx)?;
    command
        .env("AIDA_AGENT_TYPE", config.agent_type)
        .env("AIDA_AGENT_NAME", &plan.name)
        // BUG-558: the spawned agent's mailbox/queue identity (BUG-89 resolves
        // it from AIDA_USER → USER) must be the agent's OWN stable name, not the
        // launching human's shell USER — otherwise the agent reads the human's
        // inbox and a coordinator's `--to <agent>` is invisible. Export
        // AIDA_USER = the stable name so mailbox + queue agree with the
        // registry/brief identity. trace:BUG-558 | ai:claude
        .env("AIDA_USER", &plan.name)
        .env("AIDA_PROJECT_ROOT", &plan.project_root);
    if config.agent_type != "codex" {
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
    }
    // The child is its own session: never the launcher's session identity,
    // and only this launch's handle token. trace:STORY-1843 | ai:claude
    crate::agent_handle::apply_launch_env(&mut command, &plan.project_root, &plan.name);
    // The `--bg` child is the bare binary (never os-wrapped), so is its probe.
    apply_harness_version(
        &mut command,
        harness_version_probe_program_and_args(binary, config, plan, false)?,
    );
    if let Some(spec) = &plan.current_spec {
        command.env("AIDA_SESSION_SCOPE", spec);
    }
    // The detached child names its seat too. trace:STORY-2745 | ai:claude
    command.env_remove(crate::agent_rotation::SEAT_ENV);
    if let Some(seat) = &plan.seat {
        command.env(crate::agent_rotation::SEAT_ENV, seat);
    }
    apply_agent_lease_identity(&mut command, plan.lease_id.as_deref());
    // trace:TASK-2902 | ai:codex
    if native_post_exit_spec(config, plan).is_some() {
        crate::native_publication::prepare(&plan.project_root, &plan.launch_cwd)?;
    }

    if let Some(ctx) = launch_context {
        command
            .env("AIDA_AGENT_CONTEXT_FILE", &ctx.path)
            .env("AIDA_AGENT_REGISTRY_TOKEN", &ctx.token);
    }
    // TASK-1482: same default strip as the foreground path — a `--bg`
    // dispatch must not silently hand its detached child the operator's
    // local output-format/agent-mode/glyph/quiet preferences either.
    // trace:TASK-1482 | ai:claude
    apply_presentation_env_policy(
        &mut command,
        &resolve_presentation_env_policy(&plan.project_root)?,
    );
    // BUG-1918: the backgrounded worker carries its lease id too.
    // trace:BUG-1918 | ai:claude
    if let Some(lease_id) = &plan.lease_id {
        crate::gate::review_authority::bind_worker_env(&mut command, lease_id);
    }
    if let Some(role) = &plan.role {
        crate::gate::seat_authority::bg_seat_refusal(role)?;
    }
    // The hand-off carries no seat, grant or purpose: the daemon-run session
    // takes its seat from its lane lease (a baseline seat needs no grant,
    // BUG-1934). trace:TASK-1752 STORY-2326 | ai:claude
    crate::launch::assign_seat(
        &mut command,
        ctx.kind(),
        crate::launch::SeatDecision::Lane {
            role: None,
            grant: None,
        },
    )?;
    Ok(command)
}

/// BUG-2169 S2: `claude --bg` hands the session to Claude Code's background
/// daemon and returns, so the session runs in a process the dispatcher never
/// parents. Wrapping the dispatcher in bubblewrap would confine only the
/// hand-off, not the session. When `[contained] os_wrap` asks for the OS
/// boundary, a contained `--bg` launch is refused instead of running the
/// session outside it.
// trace:BUG-2169 | ai:claude
pub(crate) fn refuse_bg_under_os_wrap(
    config: &AgentLaunchConfig,
    launch_cwd: &std::path::Path,
) -> Result<()> {
    if is_contained_launch(config) && session::os_wrap_enabled(launch_cwd) {
        anyhow::bail!(
            "`--bg` cannot run a contained session inside the `[contained] os_wrap` OS \
             boundary: Claude Code's background supervisor starts the session itself, outside \
             the bubblewrap sandbox around this launcher. Launch it in the foreground, or turn \
             os_wrap off for this host."
        );
    }
    Ok(())
}

/// TASK-2712: whether this launch's lane is a private seat clone: a contained
/// launch (BUG-2169), or a native Codex launch, which can commit only in a
/// clone the host recorded (Codex keeps every other `.git` read-only).
// trace:TASK-2712 | ai:claude
pub(crate) fn launch_wants_seat_clone(config: &AgentLaunchConfig) -> bool {
    is_contained_launch(config)
        || (config.agent_type == "codex"
            && crate::codex_native_sandbox::carries_native_posture(&config.default_args))
}

// trace:BUG-2006 | ai:antigravity
// trace:BUG-2124 | ai:antigravity
pub(crate) fn is_contained_launch(config: &AgentLaunchConfig) -> bool {
    let vendor = match session::HeadlessVendor::parse(config.agent_type) {
        Some(v) => v,
        None => return false,
    };
    session::containment_applied(vendor, config.contained, None)
}

/// TASK-1467: the `AIDA_*` environment variables `run_tracked_agent` sets on
/// the spawned child, mirrored here read-only for the `--no-exec` preview.
/// Keep in sync with `run_tracked_agent`'s `.env(...)` calls.
pub(crate) fn agent_launch_env_inputs(
    config: &AgentLaunchConfig,
    plan: &AgentLaunchPlan,
    context_path: Option<&std::path::Path>,
) -> Vec<(&'static str, String)> {
    let mut out = vec![
        ("AIDA_AGENT_TYPE", config.agent_type.to_string()),
        // trace:TASK-2631 | ai:codex
        (
            "AIDA_CONTAINMENT_POSTURE",
            agent_containment_posture(config).to_string(),
        ),
        ("AIDA_AGENT_NAME", plan.name.clone()),
        ("AIDA_USER", plan.name.clone()),
        ("AIDA_PROJECT_ROOT", plan.project_root.display().to_string()),
        (
            "AIDA_ROLE_INSTANCE",
            plan.role_instance.as_str().to_string(),
        ),
    ];
    // trace:BUG-2006 | ai:antigravity
    if is_contained_launch(config) {
        out.push(("AIDA_CONTAINED", "1".to_string()));
    }
    if let Some(role) = &plan.role {
        out.push(("AIDA_SESSION_ROLE", role.clone()));
    }
    if let Some(spec) = &plan.current_spec {
        out.push(("AIDA_SESSION_SCOPE", spec.clone()));
    }
    if let Some(path) = context_path {
        out.push(("AIDA_AGENT_CONTEXT_FILE", path.display().to_string()));
        out.push((
            "AIDA_AGENT_REGISTRY_TOKEN",
            "<generated at launch>".to_string(),
        ));
    }
    out
}

/// TASK-1467: repository guidance files the spawned child is expected to
/// read on startup, keyed off vendor (`CLAUDE.md` for claude, `AGENTS.md`
/// for codex/antigravity) plus the universal AIDA discipline pointer.
/// Returns (repo-relative path, exists-on-disk) pairs — existence is
/// read-only `Path::is_file`, never a write.
pub(crate) fn agent_guidance_files(
    agent_type: &str,
    project_root: &std::path::Path,
) -> Vec<(String, bool)> {
    let mut candidates: Vec<&str> = match agent_type {
        "claude" => vec!["CLAUDE.md"],
        "codex" => vec!["AGENTS.md"],
        "antigravity" => vec!["AGENTS.md"],
        _ => vec!["CLAUDE.md", "AGENTS.md"],
    };
    candidates.push(".aida/discipline/README.md");
    candidates
        .into_iter()
        .map(|rel| {
            let present = project_root.join(rel).is_file();
            (rel.to_string(), present)
        })
        .collect()
}

/// Bring the launch worktree's adoption projection up to the plane before
/// the context is rendered, returning the warning to report, if any. A
/// failure never blocks the launch: it is reported, and the context then
/// delivers no guidance, since the projection no longer matches the plane.
// trace:STORY-1741 | ai:claude
fn refresh_adoption_projection(worktree: &std::path::Path) -> Option<String> {
    match aida_core::adoption_projection::sync(worktree) {
        Err(e) => Some(format!(
            "warning: shared adoption guidance not refreshed, so none is delivered: {e:#}"
        )),
        Ok(Some(outcome)) => outcome
            .config_kept
            .map(|kept| format!("warning: {}", kept.note())),
        Ok(None) => None,
    }
}

/// The launch-context section carrying the plane's guidance, stamped with
/// the revision the projection manifest verifies. Empty when not adopted.
// trace:STORY-1741 | ai:claude
pub(crate) fn render_adoption_guidance_section(worktree: &std::path::Path) -> String {
    use aida_core::adoption_projection::{delivered_guidance, Delivery};
    match delivered_guidance(worktree) {
        Delivery::None => String::new(),
        Delivery::Withheld { reason } => format!(
            "## Project Guidance\n\n_No shared guidance was delivered: {reason}. Run a fresh \
             launch after fixing it._\n\n"
        ),
        Delivery::Verified {
            commit,
            docs,
            config_kept,
        } => {
            let mut out = format!(
                "## Project Guidance\n\nShared guidance from the adoption plane, revision \
                 {commit}.\n\n"
            );
            if let Some(kept) = config_kept {
                out.push_str(&format!("_Note: {}._\n\n", kept.note()));
            }
            for (name, body) in docs {
                out.push_str(&format!("### {name}\n\n{}\n\n", body.trim_end()));
            }
            out
        }
    }
}

/// One line for the launch preview: the projection's state and how the
/// child receives it. Read from the same `inspect` predicate that decides
/// what the launch delivers, so the two agree.
// trace:STORY-1741 | ai:claude
pub(crate) fn describe_adoption_state(worktree: &std::path::Path) -> String {
    use aida_core::adoption_projection::{inspect, State};
    const VIA: &str = "delivered in the launch context file; harnesses started outside \
                       `aida agent` do not receive shared guidance";
    let kept = |config_kept: Option<aida_core::adoption_projection::KeptConfig>| {
        config_kept
            .map(|kept| format!("; {}", kept.note()))
            .unwrap_or_default()
    };
    match inspect(worktree) {
        Ok(State::NotAdopted) => "not adopted".to_string(),
        Ok(State::NotProjected { plane }) => {
            format!("plane {plane}, not yet projected (a launch projects it; {VIA})")
        }
        Ok(State::Current {
            commit,
            config_kept,
        }) => format!("current at {commit} ({VIA}){}", kept(config_kept)),
        Ok(State::Stale {
            projected,
            plane,
            config_kept,
        }) => format!(
            "projected {projected}, plane at {plane} (a launch refreshes it, and delivers \
             nothing if that fails; {VIA}){}",
            kept(config_kept)
        ),
        Ok(State::Damaged { commit, paths }) => format!(
            "projection of {commit} damaged ({}); no shared guidance is delivered",
            paths.join(", ")
        ),
        Err(e) => format!("unavailable ({e:#}); no shared guidance is delivered"),
    }
}

// trace:TASK-1232 | ai:codex
pub(crate) fn resolved_flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter().enumerate().find_map(|(idx, arg)| {
        if arg == flag {
            return args.get(idx + 1).map(String::as_str);
        }
        arg.strip_prefix(flag)
            .and_then(|rest| rest.strip_prefix('='))
    })
}

// trace:TASK-1232 | ai:codex
pub(crate) fn resolved_agent_permission_summary(agent_type: &str, args: &[String]) -> String {
    match agent_type {
        "claude" => {
            if let Some(mode) = resolved_flag_value(args, "--permission-mode") {
                format!("claude --permission-mode {mode}")
            } else if args.iter().any(|arg| arg == "--settings") {
                "claude contained sandbox settings".to_string()
            } else {
                "claude native permission posture".to_string()
            }
        }
        "codex" => {
            if args
                .iter()
                .any(|arg| arg == "--dangerously-bypass-approvals-and-sandbox")
            {
                "codex approvals and sandbox bypassed".to_string()
            } else {
                let sandbox = resolved_flag_value(args, "--sandbox").unwrap_or("codex default");
                let approval =
                    resolved_flag_value(args, "--ask-for-approval").unwrap_or("codex default");
                // trace:TASK-2631 | ai:codex
                if sandbox == "workspace-write" && approval == "never" {
                    format!(
                        "codex sandbox={sandbox}, ask-for-approval={approval} ({})",
                        session::ContainmentPosture::Native.label()
                    )
                } else {
                    format!("codex sandbox={sandbox}, ask-for-approval={approval}")
                }
            }
        }
        "antigravity" => {
            if args
                .iter()
                .any(|arg| arg == "--dangerously-skip-permissions")
            {
                "antigravity permissions skipped".to_string()
            } else {
                "antigravity native permission posture".to_string()
            }
        }
        other => format!("{other} native permission posture"),
    }
}

// trace:STORY-HOME-096 trace:TASK-HOME-2146 | ai:codex
fn stamp_launch_mail_wake(
    project_root: &std::path::Path,
    entry: &agent_registry::AgentRegistryEntry,
    state: agent_registry::MailWake,
) {
    if let Err(why) = agent_registry::set_mail_wake_on_row(project_root, entry, state) {
        eprintln!(
            "  {} mail wake not recorded: {why:#}",
            "warning:".yellow().bold()
        );
    }
}

pub(crate) fn run_tracked_agent(
    binary: &std::path::Path,
    config: &AgentLaunchConfig,
    plan: &AgentLaunchPlan,
    launch_context: Option<&AgentLaunchContext>,
    prompt_args: &[String],
    description: Option<String>,
    title: bool,
    verbose: bool,
) -> Result<()> {
    run_tracked_agent_after_spawn(
        binary,
        config,
        plan,
        launch_context,
        prompt_args,
        description,
        title,
        verbose,
        None,
        false,
        || {},
    )
}

/// Whether a hangup guard caught a SIGHUP; never off unix. trace:TASK-4361 | ai:claude
fn hung_up() -> bool {
    #[cfg(unix)]
    let seen = crate::hangup::seen();
    #[cfg(not(unix))]
    let seen = false;
    seen
}

// trace:BUG-2996 | ai:codex
#[derive(Default)]
struct ForegroundLaunchOptions {
    mail_wake: Option<agent_registry::MailWake>,
    can_drop_bypass: bool,
}

// trace:BUG-2188 | ai:codex
// why: preserves the existing launch flags while handing ownership over at spawn.
#[allow(clippy::too_many_arguments)]
fn run_tracked_agent_after_spawn(
    binary: &std::path::Path,
    config: &AgentLaunchConfig,
    plan: &AgentLaunchPlan,
    launch_context: Option<&AgentLaunchContext>,
    prompt_args: &[String],
    description: Option<String>,
    title: bool,
    verbose: bool,
    options: Option<ForegroundLaunchOptions>,
    rotate: bool,
    on_spawn: impl FnOnce(),
) -> Result<()> {
    let ForegroundLaunchOptions {
        mail_wake,
        can_drop_bypass,
    } = options.unwrap_or_default();
    // Caught from before the first spawn on; not under --rotate yet. trace:TASK-4361 | ai:claude
    #[cfg(unix)]
    let hangup = native_post_exit_spec(config, plan).and_then(|_| {
        (!rotate)
            .then(crate::hangup::Guard::install)?
            .map_err(|e| eprintln!("{} cannot catch a hangup: {e}", "warning:".yellow().bold()))
            .ok()
    });
    // trace:STORY-B6B1278890774EF993D2EBC327862470-101 | ai:claude
    let status = if rotate {
        let mut no_probe = |_: u64| {};
        let supervision = crate::agent_rotation::Supervision {
            policy: crate::agent_rotation::RotationPolicy::default(),
            on_gap: &mut no_probe,
            tick: &mut || std::thread::sleep(std::time::Duration::from_secs(1)),
        };
        match run_rotating_agent(
            binary,
            config,
            plan,
            launch_context,
            prompt_args,
            description,
            title,
            verbose,
            mail_wake,
            supervision,
            can_drop_bypass,
            on_spawn,
        )? {
            crate::agent_rotation::RotationOutcome::Exited(status) => status,
            crate::agent_rotation::RotationOutcome::Cancelled => std::process::exit(130),
        }
    } else {
        run_agent_generation(
            binary,
            config,
            plan,
            launch_context,
            prompt_args,
            description,
            title,
            verbose,
            mail_wake,
            None,
            on_spawn,
        )?
        .status
    };
    // TASK-2712 (advisor ruling F1): the launcher's own post-exit step
    // commits what a native Codex implementer left pending in its seat
    // clone, whatever the child's exit status (its work is kept either way);
    // only a clean exit gets a completing trailer, the rest is `(Refs SPEC)`.
    // trace:TASK-2712 | ai:claude
    if let Some(spec) = native_post_exit_spec(config, plan) {
        let step = || {
            crate::ship_from_seat::post_exit_commit_reported(
                &plan.project_root,
                &plan.launch_cwd,
                spec,
                &plan.name,
                // Codex may exit 0 on a hangup. trace:TASK-4361 | ai:claude
                status.success() && !hung_up(),
            )
        };
        #[cfg(unix)]
        {
            use std::time::Duration;
            let (grace, after_kill) = (Duration::from_secs(300), Duration::from_secs(10));
            crate::exit_step::run(grace, after_kill, hangup, step);
        }
        #[cfg(not(unix))]
        step();
    }
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

/// TASK-2712: the spec whose seat a foreground launch's post-exit step
/// commits for: a native Codex implementer with a spec. `None` otherwise.
// trace:TASK-2712 | ai:claude
pub(crate) fn native_post_exit_spec<'a>(
    config: &AgentLaunchConfig,
    plan: &'a AgentLaunchPlan,
) -> Option<&'a str> {
    let native = config.agent_type == "codex"
        && crate::codex_native_sandbox::carries_native_posture(&config.default_args);
    let implementer = plan
        .role
        .as_deref()
        .is_some_and(|role| aida_core::team::canonical_role(role) == "implementer");
    if native && implementer {
        plan.current_spec.as_deref()
    } else {
        None
    }
}

/// The rotation generation a supervised child runs as, and the fresh
/// handoff it loads at SessionStart (generation 2 on).
// trace:STORY-B6B1278890774EF993D2EBC327862470-101 | ai:claude
#[derive(Debug, Clone, Copy)]
pub(crate) struct RotationEnv<'a> {
    generation: u64,
    // trace:STORY-4089 | ai:codex
    run: Option<uuid::Uuid>,
    seat: &'a str,
    /// The handoff file the supervisor matched, and its log stamp.
    handoff: Option<(&'a std::path::Path, &'a str)>,
    previous_session: Option<&'a str>,
}

#[cfg(test)]
impl RotationEnv<'_> {
    pub(crate) fn for_publication_test(generation: u64) -> Self {
        Self {
            generation,
            run: None,
            seat: "publication-test",
            handoff: None,
            previous_session: None,
        }
    }
}

/// The prompt a relaunched generation starts with: its handoff is already
/// in context from SessionStart.
// trace:STORY-B6B1278890774EF993D2EBC327862470-101 | ai:claude
fn relaunch_prompt_args(config: &AgentLaunchConfig, seat: &str) -> Vec<String> {
    let prompt = format!(
        "You were relaunched after a context rotation under the same handle, lease and \
         worktree. Your seat handoff was loaded at session start (re-read it with \
         `aida session handoff --seat {seat} --show --rotated`). Continue from it."
    );
    config.prompt_style.expand(prompt)
}

/// Replace the seeded `--session-id` in `args` with `native_session_id`.
// trace:STORY-B6B1278890774EF993D2EBC327862470-101 | ai:claude
pub(crate) fn reseed_session_args(
    agent_type: &str,
    args: &mut Vec<String>,
    native_session_id: Option<&str>,
) {
    if let Some(at) = args.iter().position(|a| a == "--session-id") {
        let end = (at + 2).min(args.len());
        args.drain(at..end);
    }
    args.extend(agent_seed_session_args(agent_type, native_session_id));
}

#[cfg(test)]
thread_local! {
    /// Runs once between the bind of a restore and its second proof.
    pub(crate) static AFTER_BIND: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

/// Generation 1 of a resuming rotation: the resume arguments first (a `--` among
/// the defaults cannot swallow them), then the defaults without `--session-id`.
// trace:STORY-HOME-1158 | ai:claude
fn resume_generation_args(agent: &str, id: &str, defaults: &[String]) -> Result<Vec<String>> {
    let mut rest = defaults.to_vec();
    reseed_session_args(agent, &mut rest, None);
    let mut args = agent_resume_args(agent, id, "")?;
    args.extend(rest);
    dedupe_codex_no_daemon(agent, &mut args);
    Ok(args)
}

/// `aida agent new --rotate`: run generations of the child until one exits
/// without a fresh handoff. The handle is held by a relay run bound before
/// the first spawn, and the lease names this launcher as its live process,
/// so neither lapses in the gap between generations.
// trace:STORY-B6B1278890774EF993D2EBC327862470-101 | ai:claude
#[allow(clippy::too_many_arguments)]
fn run_rotating_agent(
    binary: &std::path::Path,
    config: &AgentLaunchConfig,
    plan: &AgentLaunchPlan,
    launch_context: Option<&AgentLaunchContext>,
    prompt_args: &[String],
    description: Option<String>,
    title: bool,
    verbose: bool,
    mail_wake: Option<agent_registry::MailWake>,
    supervision: crate::agent_rotation::Supervision<'_>,
    can_drop_bypass: bool,
    on_spawn: impl FnOnce(),
) -> Result<crate::agent_rotation::RotationOutcome> {
    use crate::agent_rotation::{self, RotationDecision, RotationOutcome};
    use crate::gate::seat_authority::ChildGrantRefused;
    use crate::relay_mail::TerminalReason;
    let agent_rotation::Supervision {
        policy,
        on_gap,
        tick,
    } = supervision;
    // ONE seat for the supervisor, the child's handoff commands and its
    // SessionStart hook: the child gets it as AIDA_ROTATION_SEAT.
    // An explicit `--seat` names it; else the role (or vendor). trace:STORY-2745 | ai:claude
    let seat = plan.seat.clone().unwrap_or_else(|| {
        agent_rotation::supervisor_seat(plan.role.as_deref(), config.agent_type)
    });
    // Refused before the relay run is bound, so nothing is written.
    // trace:STORY-HOME-1158 | ai:claude
    if plan.resumed_from.is_some() {
        let vendor = config.agent_type;
        let agy = crate::vendors::agy_rotation::is_agy(vendor);
        if agy || agent_resume_args(vendor, "", "").is_err() {
            anyhow::bail!("a {vendor} session cannot be resumed under rotation");
        }
        if plan.native_session_id.is_none() {
            anyhow::bail!("the session to resume has no conversation id to resume");
        }
    }
    let mut run = agent_rotation::RotationRun::bind_restoring(
        &plan.project_root,
        &plan.name,
        plan.role.as_deref(),
        plan.resumed_from.is_some(),
    )?;
    if let Some(note) = &run.restore_note {
        eprintln!("  {note}");
    }
    // Proof 2: the rows read fresh now that the run is bound; a refusal
    // releases the run before anything spawns. trace:STORY-HOME-1158 | ai:claude
    if let Some(row) = plan.resumed_from.as_deref() {
        #[cfg(test)]
        AFTER_BIND.with(|hook| hook.take().map(|hook| hook()));
        let launched = &crate::agent_restore_proof::Launched {
            vendor: config.agent_type,
            conversation: plan.native_session_id.as_deref(),
            handle: &plan.name,
            role: plan.role.as_deref(),
        };
        if let Err(e) =
            crate::agent_restore_proof::prove_restorable(&plan.project_root, row, launched)
        {
            run.block(&e)?;
            return Err(e);
        }
    }
    // trace:STORY-4089 | ai:codex
    let agy = crate::vendors::agy_rotation::is_agy(config.agent_type);
    let run_id = agy.then(|| run.run_id.parse()).transpose()?;
    let mut state_root = plan.project_root.clone();
    if agy {
        state_root = main_worktree_root_from(&state_root);
    }
    if let Some(lease_id) = &plan.lease_id {
        session::stamp_lease_active_pid_at(&plan.project_root, lease_id, std::process::id())
            .context("cannot bind rotation supervisor ownership")?;
    }
    eprintln!(
        "  {}: on (exit after `aida session handoff --write` relaunches {})",
        "rotation".bold(),
        plan.name.cyan()
    );
    let mut config = config.clone();
    let mut plan = plan.clone();
    let mut on_spawn = Some(on_spawn);
    let mut relaunches = Vec::new();
    let mut handoff: Option<(std::path::PathBuf, String)> = None;
    let mut previous_session: Option<String> = None;
    let mut generation = 1u64;
    let relaunch_prompt = relaunch_prompt_args(&config, &seat);
    // trace:BUG-2996 | ai:codex
    let settings_role = plan.role.clone().filter(|_| plan.current_spec.is_none());
    let settings_root = plan.project_root.clone();
    let mut settings = crate::rotation_settings::SeatSettings::new(
        &settings_root,
        settings_role.as_deref(),
        can_drop_bypass
            && plan.current_spec.is_none()
            && config.agent_type == crate::vendors::claude_profile().launch_name,
    );
    loop {
        // trace:BUG-2996 | ai:claude
        let containment = generation_containment(&config, &plan.launch_cwd);
        if let Err(e) = run.bind_child(plan.native_session_id.as_deref(), containment) {
            // trace:BUG-2639 | ai:codex
            run.block(&e)?;
            if generation == 1 {
                return Err(e);
            }
            eprintln!(
                "{} not relaunching {}: {e:#}",
                "stopped:".yellow().bold(),
                plan.name
            );
            return Ok(RotationOutcome::Exited(std::process::ExitStatus::default()));
        }
        // A relay grant can still expire between the gate's last check and
        // the child grant's issuance: that refusal holds again (the child
        // never started) instead of ending the relay. trace:BUG-2585 | ai:claude
        let (exit, spawned_at) = loop {
            let mut attempt_config = config.clone();
            // Generation 1 of a resuming plan resumes its conversation; its
            // list stays out of `config`. trace:STORY-HOME-1158 | ai:claude
            let resuming = generation == 1 && plan.resumed_from.is_some();
            if let (true, Some(id)) = (resuming, plan.native_session_id.as_deref()) {
                attempt_config.default_args =
                    resume_generation_args(config.agent_type, id, &config.default_args)?;
            }
            let mut changed = None;
            if generation > 1 {
                if let Some((now, args)) = settings.refresh(&config, true) {
                    attempt_config.default_args = args;
                    changed = Some(now);
                }
            }
            let spawned_at = chrono::Utc::now();
            let first_spawn = on_spawn.take();
            let attempt = run_agent_generation(
                binary,
                &attempt_config,
                &plan,
                launch_context.filter(|_| generation == 1),
                if generation == 1 {
                    prompt_args
                } else {
                    &relaunch_prompt
                },
                description.clone(),
                title,
                verbose,
                mail_wake,
                Some(RotationEnv {
                    generation,
                    run: run_id,
                    seat: &seat,
                    handoff: handoff
                        .as_ref()
                        .map(|(path, stamp)| (path.as_path(), stamp.as_str())),
                    previous_session: previous_session.as_deref(),
                }),
                move || {
                    if let Some(f) = first_spawn {
                        f();
                    }
                },
            );
            match attempt {
                Ok(exit) => {
                    if !resuming {
                        config = attempt_config;
                    }
                    settings.child_started(changed);
                    break (exit, spawned_at);
                }
                // trace:BUG-2653 | ai:codex
                Err(error) if generation > 1 && ChildGrantRefused::is_parent_expired(&error) => {
                    eprintln!("rotation: the child grant was refused: {error:#}");
                    if !relaunch_gate(&plan, generation, policy.countdown_secs, tick)? {
                        return Ok(cancel_rotation(&mut run, &plan));
                    }
                }
                Err(error) => return Err(error),
            }
        };
        let status = exit.status;
        if exit.report_stop {
            run.end(TerminalReason::Exit);
            return Ok(RotationOutcome::Exited(status));
        }
        let exited_at = chrono::Utc::now();
        // Codex's thread id is known only once its SessionStart hook has
        // recorded it on the generation's row; until then (or if it never
        // does) freshness falls back to `ts >= spawn` plus the handle.
        // trace:STORY-B6B1278890774EF993D2EBC327862470-150 | ai:claude
        // trace:STORY-4089 | ai:codex
        let session_id = if let Some(run) = run_id {
            let bound = agent_rotation::bound_conversation(
                &state_root,
                &seat,
                &plan.name,
                generation,
                run_id,
            );
            agent_rotation::clear_binding(&state_root, &seat, &plan.name, generation, run);
            bound
        } else {
            agent_rotation::generation_session_id(
                plan.native_session_id.as_deref(),
                exit.native_session_id.as_deref(),
            )
        };
        let mut records = agent_rotation::read_handoff_log(&state_root, &seat);
        // An Antigravity relaunch needs this generation's own handoff, not
        // an earlier one that bound the same conversation. trace:STORY-4089 | ai:claude
        records.retain(|r| !agy || r.generation == Some(generation) && r.rotation_run == run_id);
        let decide = if agy {
            agent_rotation::bound_rotation_decision
        } else {
            agent_rotation::rotation_decision
        };
        let decision = decide(
            &agent_rotation::GenerationRun {
                seat: &seat,
                handle: &plan.name,
                native_session_id: session_id.as_deref(),
                spawned_at,
            },
            exited_at,
            &records,
            &relaunches,
            &policy,
        );
        let RotationDecision::Relaunch {
            handoff: next,
            stamp,
        } = &decision
        else {
            eprintln!(
                "{}",
                agent_rotation::stop_message(&plan.name, generation, &decision)
            );
            run.end(TerminalReason::Exit);
            return Ok(RotationOutcome::Exited(status));
        };
        // Before the countdown, so that it can be read. trace:BUG-2996 | ai:claude
        settings.refresh(&config, false);
        if !relaunch_gate(&plan, generation + 1, policy.countdown_secs, tick)? {
            return Ok(cancel_rotation(&mut run, &plan));
        }
        if let Some(lease_id) = &plan.lease_id {
            if let Err(error) =
                crate::ownership::reader::require_rotation_owner(&plan.project_root, lease_id)
            {
                eprintln!("stopped: not relaunching {}: {error:#}", plan.name);
                run.block(&error)?;
                return Ok(RotationOutcome::Exited(status));
            }
        }
        relaunches.push(exited_at);
        generation += 1;
        on_gap(generation);
        handoff = Some((state_root.join(next), stamp.to_rfc3339()));
        previous_session = session_id;
        plan.native_session_id = agent_native_session_id_for_new(config.agent_type);
        plan.resumed_from = None; // trace:STORY-HOME-1158 | ai:claude
        reseed_session_args(
            config.agent_type,
            &mut config.default_args,
            plan.native_session_id.as_deref(),
        );
    }
}

/// One generation's exit: its status, and the native session id its row
/// recorded by then (a Codex thread the SessionStart hook bound).
// trace:STORY-B6B1278890774EF993D2EBC327862470-150 | ai:claude
pub(crate) struct GenerationExit {
    pub(crate) status: std::process::ExitStatus,
    pub(crate) report_stop: bool,
    native_session_id: Option<String>,
}

/// The relaunch gate before generation `next`: hold while the relay grant
/// is expired, count down, and hold again if the grant expired during the
/// countdown. `false` when the operator stopped it.
// trace:BUG-2585 | ai:claude
fn relaunch_gate(
    plan: &AgentLaunchPlan,
    next: u64,
    countdown_secs: u64,
    tick: &mut dyn FnMut(),
) -> Result<bool> {
    let stop = crate::agent_rotation::StopFlag::install()?;
    let mut countdown = |flag: &std::sync::atomic::AtomicBool,
                         tick: &mut dyn FnMut(),
                         out: &mut dyn std::io::Write| {
        crate::agent_rotation::countdown(&plan.name, next, countdown_secs, flag, tick, out)
    };
    let proceed = match plan.role.as_deref() {
        Some(role) => crate::relay_grant::relaunch_gate(
            &plan.project_root,
            &plan.name,
            &canonical_role_name(role),
            &stop.flag,
            tick,
            &mut std::io::stderr(),
            &mut countdown,
        ),
        None => countdown(&stop.flag, tick, &mut std::io::stderr()),
    };
    drop(stop);
    Ok(proceed)
}

/// Sketch §6: an operator stop ends the relay run and releases the lease,
/// which would otherwise name this (exiting) launcher as its live process.
fn cancel_rotation(
    run: &mut crate::agent_rotation::RotationRun,
    plan: &AgentLaunchPlan,
) -> crate::agent_rotation::RotationOutcome {
    eprintln!(
        "stopped: rotation of {} cancelled by the operator",
        plan.name
    );
    run.end(crate::relay_mail::TerminalReason::Stop);
    if let Some(lease_id) = &plan.lease_id {
        crate::session_reap::release_lease_files(&plan.project_root, lease_id);
        eprintln!("  released lease {lease_id}");
    }
    crate::agent_rotation::RotationOutcome::Cancelled
}

/// Spawn one child, wait for it, and clean up its registry row.
// trace:BUG-2188 | ai:codex
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_agent_generation(
    binary: &std::path::Path,
    config: &AgentLaunchConfig,
    plan: &AgentLaunchPlan,
    launch_context: Option<&AgentLaunchContext>,
    prompt_args: &[String],
    description: Option<String>,
    title: bool,
    verbose: bool,
    mail_wake: Option<agent_registry::MailWake>,
    rotation: Option<RotationEnv<'_>>,
    on_spawn: impl FnOnce(),
) -> Result<GenerationExit> {
    run_agent_generation_with_io(
        binary,
        config,
        plan,
        launch_context,
        prompt_args,
        description,
        title,
        verbose,
        mail_wake,
        rotation,
        || {
            on_spawn();
            Ok(())
        },
        None,
    )
}

// A script with its own terminal can also be started in the foreground of a terminal.
// trace:BUG-2848 | ai:codex
pub(crate) fn build_generation_command(
    ctx: crate::launch::LaunchContext,
    binary: &std::path::Path,
    background: bool,
    role: Option<&str>,
    posture: &str,
    observe_terminal: impl FnOnce() -> (bool, bool, libc::pid_t, libc::pid_t),
) -> Result<std::process::Command> {
    let (stdin_tty, stdout_tty, terminal_group, process_group) = observe_terminal();
    let foreground = ctx.program() == binary.as_os_str()
        && stdin_tty
        && stdout_tty
        && terminal_group == process_group;
    let ctx = ctx.with_display_terminal(Some(foreground), background, role, Some(posture));
    // A contained Claude seat gets the display only through these checks.
    // trace:STORY-3597 | ai:claude
    use crate::launch::display_checks::{apply, own_sandbox, paste_images, Attended, Probe};
    let ctx = if posture == "aida" && own_sandbox(&ctx) {
        let how = Attended {
            binary,
            terminal: stdin_tty && stdout_tty && terminal_group == process_group,
            background,
            role,
            posture,
        };
        apply(ctx, &how, Probe::Unknown, paste_images)
    } else {
        ctx
    };
    crate::launch::spawn_agent(&ctx)
}

// trace:TASK-3219 | ai:codex
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_agent_generation_with_io(
    binary: &std::path::Path,
    config: &AgentLaunchConfig,
    plan: &AgentLaunchPlan,
    launch_context: Option<&AgentLaunchContext>,
    prompt_args: &[String],
    description: Option<String>,
    title: bool,
    verbose: bool,
    mail_wake: Option<agent_registry::MailWake>,
    rotation: Option<RotationEnv<'_>>,
    on_spawn: impl FnOnce() -> Result<()>,
    mut background_control: Option<&mut std::os::unix::net::UnixStream>,
) -> Result<GenerationExit> {
    let background = background_control.is_some();
    // trace:TASK-3219 | ai:codex
    let wrapper = config.agent_type == "claude"
        && config.contained
        && (session::composing_for_claude_wrapper()
            || session::claude_uses_contained_wrapper(&plan.launch_cwd)?);
    let _wrapper_composition = wrapper.then(session::ClaudeWrapperComposition::enter);
    let terminal_io = (wrapper && !background)
        .then(crate::launch::contained::pty::host_stdio)
        .transpose()?;
    let pty = (wrapper && !background)
        .then(crate::launch::contained::pty::PrivatePty::open)
        .transpose()?;
    if let (Some(pty), Some((input, _))) = (&pty, &terminal_io) {
        pty.resize_from(input)?;
    }
    // TASK-864: route the INTERACTIVE foreground launch through the same os_wrap
    // (bwrap) boundary the headless paths use. When `[contained] os_wrap` is on
    // (or the TASK-876 `AIDA_OS_WRAP` per-host override is set) and the agent is
    // claude, the resolved binary + all args are wrapped in `bwrap …` with the
    // SAME fail-closed contract (bwrap missing / userns blocked → error with
    // remediation, never a silent unconfined launch). When os_wrap is OFF this
    // returns the bare program + args, so a normal `aida agent new` is
    // byte-identical to today's behavior. Non-claude agents keep the bare path.
    // trace:TASK-864 | ai:claude
    let (program, exec_args) =
        resolved_agent_program_and_args(binary, config, plan, prompt_args, true)?;
    // trace:STORY-2326 TASK-2032 | ai:claude
    let ctx = agent_launch_context(
        crate::seat_clone::launcher_main().as_deref(),
        config,
        plan,
        aida_core::launch_policy::LaunchKind::Fresh,
        program,
        exec_args,
    )?
    .with_wrapper_environment(wrapper);
    let kind = ctx.kind();
    let vendor = aida_core::vendors::profile(ctx.vendor());
    let mut command = build_generation_command(
        ctx,
        binary,
        background,
        plan.role.as_deref(),
        agent_containment_posture(config),
        || {
            (
                std::io::stdin().is_terminal(),
                std::io::stdout().is_terminal(),
                unsafe { libc::tcgetpgrp(libc::STDIN_FILENO) },
                unsafe { libc::getpgrp() },
            )
        },
    )?;
    command
        .env("AIDA_AGENT_TYPE", config.agent_type)
        .env("AIDA_AGENT_NAME", &plan.name)
        // BUG-558: export AIDA_USER = the stable name so the spawned agent's
        // mailbox/queue identity is its own, not the launching human's shell
        // USER (see the bg-dispatch block above). trace:BUG-558 | ai:claude
        .env("AIDA_USER", &plan.name)
        .env("AIDA_PROJECT_ROOT", &plan.project_root);
    // trace:STORY-1843 | ai:claude
    crate::agent_handle::apply_launch_env(&mut command, &plan.project_root, &plan.name);
    // The child's SessionStart hook may write its row before this launcher
    // stamps it: it reads the launch's decision from here, and a value
    // inherited from a parent session never stands in for it.
    // trace:STORY-2256 | ai:claude
    match mail_wake {
        Some(state) => command.env(crate::mail_wake::LAUNCH_WAKE_ENV, state.as_str()),
        None => command.env_remove(crate::mail_wake::LAUNCH_WAKE_ENV),
    };
    if wrapper {
        // The lane queries the version after receipt acceptance. The legacy
        // host adapter cannot own a shared-wrapper receipt; never execute a
        // vendor here or pass inherited provenance into the lane.
        // trace:TASK-3219 | ai:codex
        command.env_remove("AIDA_HARNESS_VERSION");
    } else {
        apply_harness_version(
            &mut command,
            harness_version_probe_program_and_args(binary, config, plan, true)?,
        );
    }
    command.env("AIDA_ROLE_INSTANCE", plan.role_instance.as_str());
    if let Some(spec) = &plan.current_spec {
        command.env("AIDA_SESSION_SCOPE", spec);
    }
    apply_agent_lease_identity(&mut command, plan.lease_id.as_deref());
    // trace:TASK-2902 | ai:codex
    if native_post_exit_spec(config, plan).is_some() {
        crate::native_publication::prepare_generation(
            &plan.project_root,
            &plan.launch_cwd,
            rotation.map(|rotation| rotation.generation),
        )?;
    }

    // The seat the child holds: the rotation's, else the launch's `--seat`.
    // Its registry row records the same seat its env names.
    // trace:STORY-2745 | ai:claude
    let child_seat: Option<String> = rotation
        .as_ref()
        .map(|rotation| rotation.seat.to_string())
        .or_else(|| plan.seat.clone());
    // trace:STORY-B6B1278890774EF993D2EBC327862470-101 | ai:claude
    command
        .env_remove(crate::agent_rotation::REPORT_STOP_ENV) // trace:TASK-4359 | ai:codex
        .env_remove(crate::agent_rotation::GENERATION_ENV)
        .env_remove(crate::agent_rotation::RUN_ENV) // trace:STORY-4089 | ai:codex
        .env_remove(crate::agent_rotation::HANDOFF_ENV)
        .env_remove(crate::agent_rotation::PREVIOUS_SESSION_ENV)
        .env_remove(crate::agent_rotation::HANDOFF_STAMP_ENV)
        .env_remove(crate::agent_rotation::SEAT_ENV);
    if let Some(rotation) = rotation {
        command
            .env(
                crate::agent_rotation::GENERATION_ENV,
                rotation.generation.to_string(),
            )
            .env(crate::agent_rotation::SEAT_ENV, rotation.seat);
        if let Some(run) = rotation.run {
            command.env(crate::agent_rotation::RUN_ENV, run.to_string());
        }
        // The seat names the pid a renewed relay grant must be bound to.
        // trace:BUG-2585 | ai:claude
        let renew_pid = crate::gate::seat_authority::current_grant_id()
            .and_then(|id| crate::gate::seat_authority::read_grant(&id).ok())
            .filter(|grant| grant.parent_grant_id.is_none())
            .and_then(|grant| crate::relay_grant::bind_pid(Some(&grant)));
        match renew_pid {
            Some(pid) => command.env(crate::relay_grant::BIND_PID_ENV, pid.to_string()),
            None => command.env_remove(crate::relay_grant::BIND_PID_ENV),
        };
        if let Some((path, stamp)) = rotation.handoff {
            command
                .env(crate::agent_rotation::HANDOFF_ENV, path)
                .env(crate::agent_rotation::HANDOFF_STAMP_ENV, stamp);
        }
        if let Some(sid) = rotation.previous_session {
            command.env(crate::agent_rotation::PREVIOUS_SESSION_ENV, sid);
        }
    } else if let Some(seat) = &plan.seat {
        // An unsupervised launch still names its seat. trace:STORY-2745 | ai:claude
        command.env(crate::agent_rotation::SEAT_ENV, seat);
    }
    if let Some(ctx) = launch_context {
        command
            .env("AIDA_AGENT_CONTEXT_FILE", &ctx.path)
            .env("AIDA_AGENT_REGISTRY_TOKEN", &ctx.token);
    }
    // TASK-1482: strip operator-local presentation env (AIDA_OUTPUT_FORMAT,
    // AIDA_AGENT_OUTPUT, …) from the child unless `[agents] inherit_env`
    // explicitly opts it back in. `Command` otherwise inherits the full
    // parent env, so this is subtractive on top of that default. Covers the
    // direct foreground launch AND any shell-wrapped (bwrap) launch, since
    // both go through this one `Command` — bwrap execs the wrapped program
    // with this same env unless `--clearenv` is passed, which it isn't.
    // trace:TASK-1482 | ai:claude
    apply_presentation_env_policy(
        &mut command,
        &resolve_presentation_env_policy(&plan.project_root)?,
    );
    // BUG-1918: the worker carries its lease id, so it stays its lease's
    // author after it leaves the worktree or the lease is released.
    // trace:BUG-1918 | ai:claude
    if let Some(lease_id) = &plan.lease_id {
        crate::gate::review_authority::bind_worker_env(&mut command, lease_id);
    }

    // trace:TASK-1752 STORY-2326 | ai:claude
    if let Some(role) = &plan.role {
        // A contained role launch is sandboxed the same way a contained
        // reviewer is. trace:BUG-b6b1278890774ef993d2ebc327862470-045 | ai:claude
        let grant = crate::launch::issue_launch_child_with_delegation(
            &plan.project_root,
            &canonical_role_name(role),
            &plan.name,
            is_contained_launch(config),
            &config.delegate_seats,
        )?;
        crate::launch::assign_seat(
            &mut command,
            kind,
            crate::launch::SeatDecision::Lane {
                role: Some(role),
                grant: Some(&grant.id),
            },
        )?;
        // The fresh grant exists and is bound to this launcher before the
        // rotation relay asks the host to replace its prior service binding.
        // trace:STORY-2571 | ai:codex
        if canonical_role_name(role) == "advisor" {
            if let Err(error) =
                crate::review_watch::service::rebind_after_launch(&plan.project_root, &grant)
            {
                eprintln!("review-watch rotation rebind refused: {error:#}; from the operator host advisor terminal run `aida advisor loops rebind` (add --deputy NAME for a named deputy), then relaunch the advisor");
            }
        }
    } else if wrapper {
        // Make the existing implicit baseline explicit; never inherit a parent's selector.
        crate::launch::assign_seat(
            &mut command,
            kind,
            crate::launch::SeatDecision::Child {
                role: "implementer",
                grant: "",
            },
        )?;
    } else {
        crate::launch::assign_seat(
            &mut command,
            kind,
            crate::launch::SeatDecision::Lane {
                role: None,
                grant: None,
            },
        )?;
    }
    let mut grant_rollback = IssuedLaunchGrant::from_command(&command);
    if config.agent_type == "codex" {
        // trace:BUG-2398 | ai:codex — only the final child's seat metadata.
        if plan.role.is_none() {
            command.env(crate::gate::seat_authority::GRANT_ENV, "");
        }
        crate::vendors::profile::finalize_codex(&mut command)?;
    }
    command
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit());
    if background {
        anyhow::ensure!(
            wrapper,
            "background supervision requires the shared Claude wrapper"
        );
        crate::launch::control::background_print(&mut command, &plan.project_root);
    }
    // Keep the wrapper owner alive through registry binding, release and wait.
    // trace:TASK-3219 | ai:codex
    // Capture before spawn: a fast SessionStart hook may publish its notice immediately.
    let generation_started_at = chrono::Utc::now();
    let wake_started = std::time::Instant::now();
    let terminal_restore = crate::agent_terminal_restore::TerminalRestore::capture(
        !wrapper && !background && vendor.restore_terminal_on_signal,
        libc::STDIN_FILENO,
        libc::STDOUT_FILENO,
    );
    let mut contained = if wrapper {
        Some(if background {
            crate::containment::launch::PreparedLaunch::prepare(
                &mut command,
                &plan.launch_cwd,
                crate::seat_clone::launcher_main().as_deref(),
            )?
            .spawn(std::process::Stdio::inherit())?
        } else {
            crate::containment::launch::PreparedLaunch::prepare_interactive(
                &mut command,
                &plan.launch_cwd,
                crate::seat_clone::launcher_main().as_deref(),
            )?
            .spawn_interactive(pty.as_ref().expect("interactive PTY"))?
        })
    } else {
        None
    };
    // trace:TASK-4359 | ai:codex
    #[cfg(target_os = "linux")]
    let report_checkout = (!wrapper
        && !background
        && !config.contained
        && vendor.launch_name == crate::vendors::codex_profile().launch_name)
        .then(|| crate::find_project_root_from(&plan.launch_cwd).ok())
        .flatten();
    #[cfg(target_os = "linux")]
    let mut report = report_checkout
        .as_deref()
        .and_then(crate::launch_sequence::report_stop);
    let worktree_path = &plan.launch_cwd;
    #[cfg(target_os = "linux")]
    let worktree_path = report
        .as_ref()
        .and(report_checkout.as_ref())
        .unwrap_or(worktree_path);
    #[cfg(target_os = "linux")]
    let mut request = None;
    let mut native = if wrapper {
        None
    } else {
        Some(
            crate::process_retry::retrying_etxtbsy(|| {
                #[cfg(target_os = "linux")]
                if let Some(report) = report.as_mut() {
                    report.project(&mut command); // trace:TASK-4359 | ai:codex
                    #[cfg(test)]
                    #[rustfmt::skip]
                    let _ = crate::agent_rotation::REPORT_BEFORE_SPAWN.take().map(|publish| publish());
                    request =
                        crate::next_spec_request::RequestPresence::before_spawn(report.parent());
                }
                command.spawn()
            })
            .with_context(|| format!("failed to spawn {}", binary.display()))?,
        )
    };
    let mut on_spawn = Some(on_spawn);
    let child_pid = contained
        .as_ref()
        .map(|run| run.receipt().worker_pid())
        .unwrap_or_else(|| native.as_ref().expect("native child").id());
    if let Some(run) = contained.as_ref() {
        anyhow::ensure!(
            session::containment_applied(
                session::HeadlessVendor::Claude,
                true,
                Some(run.receipt())
            ),
            "missing applied receipt"
        );
        let grant = command
            .get_envs()
            .find(|(k, _)| *k == crate::gate::seat_authority::GRANT_ENV)
            .and_then(|(_, v)| v)
            .and_then(|v| v.to_str())
            .context("interactive wrapper requires explicit child grant")?;
        crate::gate::seat_authority::bind_contained_launch_worker(grant, run.receipt())?;
        #[cfg(test)]
        crate::launch::contained::pty::before_release(grant, run.receipt().worker_pid())?;
    } else {
        grant_rollback.disarm();
        on_spawn.take().expect("spawn callback")()?;
    }
    // BUG-1918: this launcher made the claim; record the worker it spawned.
    // trace:BUG-1918 | ai:claude
    if let Some(lease_id) = &plan.lease_id {
        crate::gate::review_authority::record_launched_worker(
            &plan.project_root,
            lease_id,
            child_pid,
        );
    }
    let terminal = agent_registry::current_terminal_identity();
    let title_enabled = title && agent_registry::terminal_title_enabled(&plan.project_root);
    let mut title_restore = None;
    if title_enabled {
        let session_id = plan
            .native_session_id
            .as_deref()
            .map(str::to_string)
            .unwrap_or_else(|| child_pid.to_string());
        let title = agent_registry::launch_title(
            plan.role.as_deref().unwrap_or(config.agent_type),
            plan.current_spec.as_deref(),
            &session_id,
        );
        title_restore = Some(agent_registry::apply_terminal_title(
            &title,
            terminal.as_ref(),
        ));
    }
    let binary = agent_registry::AgentBinaryIdentity::new(
        env!("CARGO_PKG_VERSION").to_string(),
        env!("AIDA_BUILD_GIT_SHA").to_string(),
    );
    let description = match (plan.role_instance, description) {
        (RoleInstanceKind::Companion, Some(text)) => Some(format!("companion: {text}")),
        (RoleInstanceKind::Companion, None) => Some(
            "companion: read/converse/draft only; no disposition or drain authority".to_string(),
        ),
        (RoleInstanceKind::Driver, text) => text,
    };
    // From here the child owns the terminal. A failed bookkeeping step must
    // not return early: the launcher would exit, the shell would take the
    // terminal back, and the agent would die mid-startup with the error
    // painted over by its UI. Collect warnings and print them after the
    // child exits, where they stay on screen.
    // trace:BUG-b6b1278890774ef993d2ebc327862470-030 | ai:claude
    let mut deferred_warnings = Vec::new();
    let _wrapper_signals = if wrapper {
        Some(crate::launch::contained::pty::WorkerSignals::install(
            child_pid,
        )?)
    } else {
        None
    };
    let signal_forwarder = if wrapper {
        None
    } else {
        post_spawn_step(
            install_child_signal_forwarder(child_pid),
            "could not forward Ctrl+C/SIGTERM to the agent",
            &mut deferred_warnings,
        )
    };
    let mut register = Some(|| {
        agent_registry::register_spawned_agent_with_row(
            &plan.project_root,
            config.agent_type,
            child_pid,
            agent_registry::SpawnedRow {
                role: plan.role.clone(),
                current_spec: plan.current_spec.clone(),
                worktree_path: worktree_path.clone(),
                binary: Some(&binary),
                name: Some(plan.name.clone()),
                native_session_id: plan.native_session_id.clone(),
                resumed_from: plan.resumed_from.clone(),
                description,
                delegate_seats: config.delegate_seats.clone(),
                // trace:STORY-2745 | ai:claude
                seat: child_seat.clone(),
            },
        )
        .map(|entry| {
            if let Some(state) = mail_wake {
                stamp_launch_mail_wake(&plan.project_root, &entry, state);
            }
            entry.id
        })
    });
    let mut _background_registry = None;
    let registered = if let Some(run) = contained.as_mut() {
        let id = register.take().expect("registry callback")()?;
        if background {
            _background_registry = Some(agent_claude_background::RegistryEnd {
                root: plan.project_root.clone(),
                pid: child_pid,
                armed: true,
            });
        }
        if let Some(control) = background_control.as_mut() {
            agent_claude_background::before_release(control)?;
        }
        run.release()?;
        on_spawn.take().expect("spawn callback")()?;
        if !background {
            grant_rollback.disarm();
        }
        Some(id)
    } else {
        None
    };
    // trace:STORY-2653 | ai:codex
    #[cfg(target_os = "linux")]
    let report = report.map(std::sync::Arc::new);
    #[cfg(target_os = "linux")]
    let report_turn = report.clone().zip(request);
    let monitor = rotation.is_some();
    #[cfg(target_os = "linux")]
    let monitor = monitor || report_turn.is_some();
    let mut turn_monitor = monitor.then(|| {
        crate::agent_rotation::TurnMonitor::start(
            plan.project_root.clone(),
            rotation.map(|rotation| (rotation.seat.to_owned(), rotation.generation)),
            plan.name.clone(),
            generation_started_at,
            child_pid,
            plan.native_session_id.clone(),
            // trace:BUG-2585 | ai:claude
            rotation.and(plan.role.as_deref()).map(canonical_role_name),
            #[cfg(target_os = "linux")]
            report_turn.map(|(stop, request)| crate::agent_rotation::ReportTurn {
                stop,
                request,
                checkout: worktree_path.clone(),
            }),
        )
    });
    // trace:STORY-4419 | ai:antigravity
    let registered_ok = std::cell::Cell::new(false);
    let mut host_hook_guard: Option<crate::host_hooks::AgentHookGuard> = None;
    let mut shutdown = None;
    let status = supervise_spawned_child(
        config.agent_type,
        child_pid,
        deferred_warnings,
        || {
            let res = match registered {
                Some(id) => Ok(id),
                None => register.take().expect("registry callback")(),
            };
            if res.is_ok() {
                registered_ok.set(true);
            }
            res
        },
        || {
            // Fire host agent-launch hooks only after the registry row was written.
            // trace:STORY-4419 | ai:antigravity
            if !background && registered_ok.get() {
                host_hook_guard = Some(crate::host_hooks::AgentHookGuard::enter(
                    &plan.project_root,
                    config.agent_type,
                    &plan.name,
                    plan.role.as_deref(),
                    child_seat.as_deref(),
                    plan.current_spec.as_deref(),
                    child_pid,
                ));
            }
            let pending = mail_wake == Some(agent_registry::MailWake::Pending);
            let root = &plan.project_root;
            let _wake_stop = (pending && !background).then(|| {
                crate::mail_wake_watch::start(root, config.agent_type, child_pid, wake_started)
            });
            if let Some(run) = contained.as_mut() {
                let status = if background {
                    run.child.wait().map_err(anyhow::Error::from)
                } else {
                    let (input, output) = terminal_io.expect("terminal endpoints");
                    pty.expect("private PTY")
                        .wait(&mut run.child, input, output)
                };
                // trace:STORY-4419 | ai:codex
                if let (Some(guard), Ok(status)) = (&mut host_hook_guard, &status) {
                    guard.record_exit_code(status.code());
                }
                status
                    .and_then(|status| run.vendor_exit(status))
                    .map_err(std::io::Error::other)
            } else {
                let child = native.as_mut().expect("native child");
                // The child gets the hangup that ended the session.
                // trace:TASK-4361 | ai:claude
                let status = match native_post_exit_spec(config, plan) {
                    #[cfg(unix)]
                    Some(_) => {
                        let limit = std::time::Duration::from_secs(10);
                        crate::hangup::wait(child, crate::hangup::seen, limit)
                    }
                    _ => child.wait(),
                };
                // trace:TASK-4359 | ai:codex
                shutdown = turn_monitor
                    .take()
                    .and_then(crate::agent_rotation::TurnMonitor::finish);
                if let (Some(terminal), Ok(status)) = (terminal_restore, &status) {
                    terminal.after_exit(*status, shutdown.is_some());
                }
                status
            }
        },
        verbose,
        &mut std::io::stderr(),
    );
    drop(turn_monitor);
    if let Some(forwarder) = signal_forwarder {
        forwarder.stop();
    }
    #[cfg(target_os = "linux")]
    drop(report);
    let status = status?;
    // TASK-1498: `--verbose` child exit/result diagnostics — reported clearly
    // without changing launch semantics (the exit-code propagation below is
    // unchanged). trace:TASK-1498 | ai:claude
    if verbose {
        eprintln!(
            "  {}: pid {} exited: success={} code={}",
            "diagnostics".bold(),
            child_pid,
            status.success(),
            status
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "signal".to_string())
        );
    }
    if let Some(restore) = title_restore {
        agent_registry::restore_terminal_title(restore);
    }
    // trace:STORY-4419 | ai:antigravity
    if let Some(guard) = host_hook_guard {
        guard.finish(status.code());
    }
    let native_session_id =
        match agent_registry::mark_agent_ended(&plan.project_root, config.agent_type, child_pid) {
            // The ended row keeps the session id the child's hook recorded.
            // trace:STORY-B6B1278890774EF993D2EBC327862470-150 | ai:claude
            Ok(row) => {
                // Normal teardown succeeded; retain the guard only on errors.
                // trace:TASK-3219 | ai:codex
                if let Some(guard) = _background_registry.as_mut() {
                    guard.armed = false;
                }
                row.and_then(|row| row.native_session_id.or(row.claude_session_id))
            }
            Err(err) => {
                eprintln!(
                    "{} failed to mark agent registry entry ended for {}#{}: {err}",
                    "warning:".yellow().bold(),
                    config.agent_type,
                    child_pid
                );
                None
            }
        };
    if let Some(ctx) = launch_context {
        if let Err(err) = std::fs::remove_file(&ctx.path) {
            if err.kind() != std::io::ErrorKind::NotFound {
                eprintln!(
                    "{} failed to remove agent context file {}: {err}",
                    "warning:".yellow().bold(),
                    ctx.path.display()
                );
            }
        }
    }
    Ok(GenerationExit {
        status,
        report_stop: shutdown == Some(crate::agent_rotation::Shutdown::ReportStop),
        native_session_id,
    })
}

/// Register a spawned child, wait for it, then print any deferred warnings.
/// A failed registration never returns early: the launcher keeps waiting so
/// the shell cannot take the terminal back while the agent runs. Warnings
/// print after the child exits, including when the wait itself fails.
// trace:BUG-b6b1278890774ef993d2ebc327862470-030 | ai:claude
pub(crate) fn supervise_spawned_child(
    agent_type: &str,
    child_pid: u32,
    mut deferred_warnings: Vec<String>,
    register: impl FnOnce() -> Result<String>,
    wait: impl FnOnce() -> std::io::Result<std::process::ExitStatus>,
    verbose: bool,
    warn_out: &mut dyn std::io::Write,
) -> Result<std::process::ExitStatus> {
    use std::io::Write as _;
    let registry_id = post_spawn_step(
        register(),
        "could not record this agent in the registry, so `aida agent list` will not list it",
        &mut deferred_warnings,
    );
    // TASK-1498: `--verbose` process-registration diagnostics — confirms the
    // spawned pid and the registry entry id it was recorded under, right
    // after the write that makes it visible to `aida agent list`.
    // trace:TASK-1498 | ai:claude
    if verbose {
        if let Some(id) = &registry_id {
            eprintln!(
                "  {}: spawned pid {} registered as {}",
                "diagnostics".bold(),
                child_pid,
                id
            );
        }
    }
    let status = wait().with_context(|| format!("failed to wait for {agent_type}"));
    for warning in &deferred_warnings {
        let _ = writeln!(warn_out, "{} {warning}", "warning:".yellow().bold());
    }
    status
}

/// Keep a post-spawn step's value, or record why it failed for printing
/// after the child exits.
// trace:BUG-b6b1278890774ef993d2ebc327862470-030 | ai:claude
pub(crate) fn post_spawn_step<T>(
    result: Result<T>,
    what: &str,
    deferred_warnings: &mut Vec<String>,
) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(err) => {
            deferred_warnings.push(format!("{what}: {err:#}"));
            None
        }
    }
}

// trace:BUG-2002 | ai:codex
#[cfg(test)]
#[path = "tests/bug_2002_launch_lease_tests.rs"]
mod bug_2002_launch_lease_tests;

// trace:BUG-b6b1278890774ef993d2ebc327862470-030 | ai:claude
#[cfg(test)]
#[path = "tests/bug_030_launch_registry_lock_tests.rs"]
mod bug_030_launch_registry_lock_tests;

// trace:TASK-4361 | ai:claude
#[cfg(all(test, target_os = "linux"))]
#[path = "tests/task_4361_hangup_tests.rs"]
mod task_4361_hangup_tests;

// trace:STORY-B6B1278890774EF993D2EBC327862470-101 | ai:claude
#[cfg(test)]
#[path = "tests/story_101_rotation_launch_tests.rs"]
mod story_101_rotation_launch_tests;

// trace:STORY-B6B1278890774EF993D2EBC327862470-150 | ai:claude
#[cfg(test)]
#[path = "tests/story_150_codex_rotation_tests.rs"]
mod story_150_codex_rotation_tests;

/// Inspect or resume past Claude Code sessions in this project,
/// enriched with the AIDA role + most-recent spec for each session
/// (extracted from the SessionStart hook output stored in each
/// session's `.jsonl`). Wrapper around `claude --resume` since
/// Claude Code's auto-generated subject can't be customized.
// trace:FR-1-043 | ai:claude
#[derive(clap::Parser, Debug)]
#[clap(name = "session")]
pub(crate) struct SessionArgs {
    #[clap(subcommand)]
    pub inner: crate::cli::SessionCommand,
}

// trace:FR-1-043 | ai:claude
fn run_session(
    matches: &clap::ArgMatches,
    _ctx: &crate::cmdkit::DispatchCtx,
) -> anyhow::Result<()> {
    let args = <SessionArgs as clap::FromArgMatches>::from_arg_matches(matches)?;
    let session_cmd = &args.inner;
    return handle_session_command(session_cmd);
}

// trace:STORY-1728 | ai:claude
pub(crate) static SESSION: crate::cmdkit::CommandReg = crate::cmdkit::CommandReg {
    name: "session",
    help_after: "role",
    command: <SessionArgs as clap::CommandFactory>::command,
    policy: session_cli_policy,
    run: crate::cmdkit::Handler::Early(run_session),
};

// The read-only verbs stay open to guest stakeholders; every other verb is
// gated as Session. An unparseable invocation is not treated as a read.
// `session leases --prune-stale` is not a read: it releases stale leases,
// including other clones' claims, so it takes the Session gate too.
// trace:STORY-1728 | ai:claude
// trace:TASK-1939 | ai:claude
fn session_cli_policy(matches: &clap::ArgMatches) -> crate::cmdkit::CmdPolicy {
    use crate::cli::SessionCommand;
    use crate::stakeholder_role::StakeholderAction;
    let args = <SessionArgs as clap::FromArgMatches>::from_arg_matches(matches);
    let read = args.as_ref().is_ok_and(|args| {
        matches!(
            &args.inner,
            SessionCommand::Leases {
                prune_stale: false,
                ..
            } | SessionCommand::Show { .. }
        )
    });
    crate::cmdkit::CmdPolicy {
        stakeholder: if read {
            StakeholderAction::Read
        } else {
            StakeholderAction::Session
        },
        // Conditional handoffs mutate the canonical spec and dequeue it.
        // trace:STORY-2402 | ai:codex
        per_write_auto_push: args.as_ref().is_ok_and(|args| {
            matches!(&args.inner, SessionCommand::Handoff { until: Some(_), .. })
        }),
        skip_role_restore_prompt: false,
        team_identity_write: true,
    }
}

/// Launch and track AI agent processes for this AIDA project.
// trace:STORY-432 | ai:codex
#[derive(clap::Parser, Debug)]
#[clap(name = "agent")]
pub(crate) struct AgentArgs {
    #[clap(subcommand)]
    pub inner: crate::cli::AgentCommand,
}

fn run_agent(
    matches: &clap::ArgMatches,
    ctx: &crate::cmdkit::DispatchCtx,
) -> anyhow::Result<crate::cmdkit::Flow> {
    let args = <AgentArgs as clap::FromArgMatches>::from_arg_matches(matches)?;
    match &ctx.store {
        None => {
            // EPIC-31 agent launchers supervise external CLIs and write process
            // registry state directly; no requirement store handle needed.
            // trace:STORY-432 | ai:codex
            if let AgentArgs { inner: agent_cmd } = &args {
                return crate::cmdkit::returned(handle_agent_command(agent_cmd));
            }
            Ok(crate::cmdkit::Flow::Continue)
        }
        Some(crate::cmdkit::StoreCtx::Distributed { .. }) => Ok(crate::cmdkit::Flow::Continue),
        Some(crate::cmdkit::StoreCtx::Git {
            store_path,
            backend,
        }) => {
            use crate::git_backend_cmd::*;
            let (store_path, backend) = (*store_path, *backend);
            match &args {
                AgentArgs { inner: agent_cmd } => {
                    return crate::cmdkit::returned(handle_agent_command(agent_cmd));
                }
            }
            Ok(crate::cmdkit::Flow::Continue)
        }
        Some(crate::cmdkit::StoreCtx::Legacy {
            storage,
            requirements_path,
        }) => {
            let (storage, requirements_path) = (*storage, *requirements_path);
            match &args {
                AgentArgs { inner: agent_cmd } => {
                    handle_agent_command(agent_cmd)?;
                }
            }
            Ok(crate::cmdkit::Flow::Continue)
        }
    }
}

// trace:STORY-1728 | ai:claude
pub(crate) static AGENT: crate::cmdkit::CommandReg = crate::cmdkit::CommandReg {
    name: "agent",
    help_after: "compete",
    command: <AgentArgs as clap::CommandFactory>::command,
    policy: agent_cli_policy,
    run: crate::cmdkit::Handler::Store(run_agent),
};

// Only an explicitly selected vendor's no-exec path is a read. Real launches,
// implicit vendor selection and malformed invocations retain the write gate.
// trace:STORY-1486 | ai:codex
fn agent_cli_policy(matches: &clap::ArgMatches) -> crate::cmdkit::CmdPolicy {
    let preview =
        <AgentArgs as clap::FromArgMatches>::from_arg_matches(matches).is_ok_and(|args| match args
            .inner
        {
            AgentCommand::New {
                command: Some(command),
                ..
            } => command.options().noexec,
            _ => false,
        });
    crate::cmdkit::CmdPolicy {
        stakeholder: if preview {
            crate::stakeholder_role::StakeholderAction::Read
        } else {
            crate::stakeholder_role::StakeholderAction::Write
        },
        per_write_auto_push: false,
        skip_role_restore_prompt: false,
        team_identity_write: false,
    }
}

// trace:TASK-1793 | ai:codex
#[cfg(test)]
#[path = "tests/task_1793_harness_version_tests.rs"]
mod harness_version_tests;

/// TASK-1806: the launch context every vendor (Antigravity included) gets
/// carries the MANDATE line while a mandate is active, and nothing when none.
// trace:TASK-1955 | ai:claude (TASK-1806)
#[cfg(test)]
mod task_1806_launch_mandate_tests {
    use super::*;

    fn plan_at(project: &std::path::Path) -> AgentLaunchPlan {
        AgentLaunchPlan {
            project_root: project.to_path_buf(),
            launch_cwd: project.to_path_buf(),
            role: Some("implementer".into()),
            role_instance: RoleInstanceKind::Driver,
            seat: None,
            current_spec: Some("TASK-2000".into()),
            name: "lane-2000".to_string(),
            lease_id: None,
            native_session_id: None,
            resumed_from: None,
        }
    }

    #[test]
    fn launch_context_limits_interactive_native_guidance_to_implementers() {
        // The guard's process-wide lock keeps another test's mandate out of
        // the renders compared below.
        // trace:TASK-4383 | ai:claude
        let tmp = tempfile::tempdir().unwrap();
        let _env = crate::test_env::EnvVarsGuard::apply(&[
            ("AIDA_HOME", Some(tmp.path().to_str().unwrap())),
            ("USER", Some("mandate-fixture")),
            ("AIDA_USER", Some("launch-fixture")),
        ]);
        let project = tempfile::tempdir().unwrap();
        let mut plan = plan_at(project.path());
        let mut config = agent_resume_launch_config("codex", project.path(), "test", "").unwrap();
        let native = crate::codex_native_sandbox::CODEX_NATIVE_POSTURE.map(String::from);
        config.default_args = native.to_vec();
        plan.current_spec = None;
        let (role, name) = (plan.role.clone(), Some(plan.name.clone()));
        let opts = AgentContextOptions::new(true, false);
        let ctx = prepare_agent_launch_context(&config, &plan, opts, false).unwrap();
        let real = std::fs::read_to_string(ctx.unwrap().path).unwrap();
        let preview =
            preview_context(project.path(), role, None, &config, name, None, false).unwrap();
        assert_eq!(
            preview.split("## Role Guidance").nth(1),
            real.split("## Role Guidance").nth(1)
        );
        assert!(!preview.contains("## Interactive Native Sandbox"));
        for (vendor, role, scoped, sandboxed, expected) in [
            ("codex", "implementer", true, true, true),
            ("codex", "implementer", false, true, true),
            ("claude", "implementer", false, true, false),
            ("codex", "reviewer", false, true, false),
            ("codex", "implementer", false, false, false),
        ] {
            config.agent_type = vendor;
            config.default_args = if sandboxed { native.to_vec() } else { vec![] };
            plan.role = Some(role.into());
            plan.current_spec = scoped.then(|| "TASK-2000".into());
            let context = render_agent_launch_context(&config, &plan, "t").unwrap();
            assert_eq!(context.contains("## Interactive Native Sandbox"), expected);
        }
    }

    /// PR-2809 r1: the body every vendor receives (Antigravity included)
    /// carries the `## Mandate` section while a mandate is active.
    // trace:TASK-1955 | ai:claude (TASK-1806)
    // trace:TASK-1955.ac81e033 | ai:claude
    // trace:TASK-1955.ace9d610 | ai:claude
    #[test]
    fn rendered_launch_context_carries_the_active_mandate() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        // The renderer reads the operator principal, not the application user.
        // trace:TASK-1955 BUG-2925 | ai:claude
        let _env = crate::test_env::EnvVarsGuard::apply(&[
            ("AIDA_HOME", Some(home.to_str().unwrap())),
            ("USER", Some("mandate-fixture")),
            ("AIDA_USER", Some("launch-fixture")),
        ]);
        let config = AgentLaunchConfig {
            delegate_seats: Vec::new(),
            agent_type: "antigravity",
            binary: "agy",
            default_args: Vec::new(),
            prompt_style: AgentPromptStyle::Positional,
            contained: false,
        };
        let plan = plan_at(&project);
        let before = render_agent_launch_context(&config, &plan, "t").unwrap();
        assert!(!before.contains("## Mandate"), "{before}");

        let dir = crate::gate::mandate::mandate_dir().unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        crate::gate::mandate::start_with(
            &dir,
            &|| Ok(()),
            &crate::gate::mandate::operator_principal(),
            chrono::Duration::hours(2),
            None,
            false,
            false,
            chrono::Utc::now(),
        )
        .unwrap();
        let after = render_agent_launch_context(&config, &plan, "t").unwrap();
        assert!(after.contains("## Mandate\n\nMANDATE ship-held"), "{after}");
    }

    /// PR-2809 r1 (BUG-2167): linking a `--bg` session saves the manifest
    /// before re-labelling, so the hook's own lease lookup and the launcher's
    /// correction both see the link.
    // trace:TASK-1955 | ai:claude (BUG-2167)
    #[test]
    fn linking_a_bg_session_saves_the_manifest_then_relabels_the_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().canonicalize().unwrap();
        let now = chrono::Utc::now();
        let stale = agent_registry::AgentRegistryEntry {
            id: "claude-4000123".into(),
            agent_type: "claude".into(),
            pid: 4_000_123,
            pid_start: None,
            // trace:STORY-1843 | ai:codex
            pid_namespace: None,
            name: Some("fix-task-1784".into()),
            description: None,
            tty: None,
            terminal: None,
            started_at: now,
            last_active_at: now,
            role: None,
            seat: None,
            current_spec: Some("TASK-1784".into()),
            worktree_path: project.clone(),
            source: "session-start-hook".into(),
            binary_version: None,
            build_sha: None,
            availability: agent_registry::Availability::Available,
            paused_since: None,
            paused_reason: None,
            expected_back: None,
            native_session_id: None,
            claude_session_id: Some("abcd1234-0000-4000-8000-000000000000".into()),
            ended_at: None,
            spec_status_at_end: None,
            mail_wake: None,
            grant_key: None,
            delegate_seats: Vec::new(),
            resumed_from: None,
        };
        agent_registry::write_entry(&project, &stale).unwrap();

        let plan = plan_at(&project);
        link_bg_session(&plan, "leaseb00000001", "abcd1234").unwrap();

        let manifest =
            session_manifest::load(&session_manifest::manifest_path(&project, "leaseb00000001"))
                .unwrap();
        assert_eq!(manifest.claude_session_id.as_deref(), Some("abcd1234"));
        let entries = agent_registry::load_entries(&project);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].1.name.as_deref(), Some("lane-2000"));
        assert_eq!(entries[0].1.current_spec.as_deref(), Some("TASK-2000"));
    }

    /// TASK-2102: the link records the launch name on the session manifest,
    /// which a SessionStart hook firing after the link names the row from
    /// (`bg_session_start_after_the_link_takes_the_launch_name` pins that
    /// read); a blank launch name records none rather than an empty one.
    // trace:TASK-1955 | ai:claude (TASK-2102)
    #[test]
    fn linking_a_bg_session_records_the_launch_name_on_the_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().canonicalize().unwrap();
        let load = |lease: &str| {
            session_manifest::load(&session_manifest::manifest_path(&project, lease)).unwrap()
        };

        link_bg_session(&plan_at(&project), "leaseb00000003", "feed5678").unwrap();
        let manifest = load("leaseb00000003");
        assert_eq!(manifest.agent_name.as_deref(), Some("lane-2000"));
        assert_eq!(manifest.claude_session_id.as_deref(), Some("feed5678"));

        let mut blank = plan_at(&project);
        blank.name = "  ".into();
        link_bg_session(&blank, "leaseb00000004", "feed9999").unwrap();
        assert_eq!(load("leaseb00000004").agent_name, None);
    }

    // trace:TASK-1955.ac81e033 | ai:claude
    // trace:TASK-1955.ace9d610 | ai:claude
    #[test]
    fn launch_context_shows_the_mandate_only_while_one_is_active() {
        // trace:TASK-1955 BUG-2925 | ai:claude
        let _env = crate::test_env::EnvVarsGuard::apply(&[
            ("USER", Some("mandate-fixture")),
            ("AIDA_USER", Some("launch-fixture")),
        ]);
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("mandates");
        std::fs::create_dir_all(&dir).unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let now = chrono::Utc::now();

        assert_eq!(
            render_launch_mandate_section(Some(&dir), &project, now),
            None
        );
        assert_eq!(render_launch_mandate_section(None, &project, now), None);

        crate::gate::mandate::start_with(
            &dir,
            &|| Ok(()),
            &crate::gate::mandate::operator_principal(),
            chrono::Duration::hours(2),
            Some("operator away".into()),
            false,
            false,
            now,
        )
        .unwrap();
        let section = render_launch_mandate_section(Some(&dir), &project, now)
            .expect("an active mandate is shown");
        assert!(
            section.starts_with("## Mandate\n\nMANDATE ship-held · "),
            "{section}"
        );
        assert!(section.contains("operator away"), "{section}");

        let later = now + chrono::Duration::hours(3);
        assert_eq!(
            render_launch_mandate_section(Some(&dir), &project, later),
            None,
            "an expired mandate is not shown"
        );
    }
}

// trace:STORY-1741 | ai:claude
#[cfg(test)]
#[path = "tests/story_1741_adoption_projection_tests.rs"]
mod story_1741_adoption_projection_tests;

/// What contains a foreground child: its posture, or the bubblewrap wrapper
/// that `[contained] os_wrap` puts around Claude, whatever the posture is.
// trace:BUG-2996 | ai:claude
fn generation_containment(config: &AgentLaunchConfig, cwd: &std::path::Path) -> &'static str {
    use aida_core::vendors::{SandboxSupport::LegacyAndShared, PROFILES};
    let wrapper = PROFILES
        .iter()
        .find(|p| p.launch_name == config.agent_type)
        .is_some_and(|vendor| matches!(vendor.sandbox, LegacyAndShared));
    match agent_containment_posture(config) {
        "none" if wrapper && session::os_wrap_enabled(cwd) => "aida",
        posture => posture,
    }
}

// trace:TASK-2631 | ai:codex
fn agent_containment_posture(config: &AgentLaunchConfig) -> &'static str {
    if is_contained_launch(config) {
        "aida"
    } else if config.agent_type == "codex"
        && resolved_flag_value(&config.default_args, "--sandbox") == Some("workspace-write")
        && resolved_flag_value(&config.default_args, "--ask-for-approval") == Some("never")
        && !config
            .default_args
            .iter()
            .any(|a| a == "--dangerously-bypass-approvals-and-sandbox")
    {
        "native"
    } else {
        "none"
    }
}

// trace:STORY-2215 | ai:claude
#[cfg(test)]
#[path = "tests/story_2215_inline_grant_env_tests.rs"]
mod story_2215_inline_grant_env_tests;
#[cfg(test)]
#[path = "tests/story_4486_entered_role_tests.rs"]
mod story_4486_entered_role_tests;

#[cfg(test)]
#[path = "tests/bug_2385_vendor_routing_tests.rs"]
mod bug_2385_vendor_routing_tests;

// trace:BUG-2467 | ai:codex
#[cfg(test)]
#[path = "tests/bug_2467_delegator_launch_tests.rs"]
mod bug_2467_delegator_launch_tests;

// trace:STORY-4551 | ai:claude
#[cfg(test)]
#[path = "tests/story_4551_agy_product_seat_tests.rs"]
mod story_4551_agy_product_seat_tests;
