//! `aida agent list/gc/stop/register`, registered-process validation and child signal forwarding (STORY-1488 slice 1)
// trace:STORY-1488 | ai:claude

#[cfg(test)]
use crate::{
    advisor, agent_guidance_files, agent_initial_prompt_args, agent_launch_env_inputs,
    agent_launch_should_prompt, agent_new_bg_dispatch, agent_new_command_for_type,
    agent_new_with_config, agent_resume_args, agent_resume_prompt_enabled, agent_seed_session_args,
    agent_type_picker_choices, alias, apply_agent_default_flags, apply_presentation_env_policy,
    brief, build_agent_new_bg_command, burndown, child_role_picker_default_highlight,
    classify_presentation_env, claude_args_request_dontask, cli, dedupe_codex_no_daemon,
    default_role_guidance, derisk_launch_request, describe_presentation_env,
    enabled_agent_type_picker_choices_for_project, enforce_agent_singleton,
    enforce_agent_singleton_preflight, enforce_agent_type_enabled,
    guard_interactive_claude_dontask, guided_review_launch_request, is_contained_launch, launch,
    launch_runs_scope_preflight, live_duplicate_allows_anyway_prompt, load_agents_bypass,
    load_agents_contained, load_agents_inherit_env, mail_wake, matching_ended_resume_views_from,
    matching_live_duplicate, maybe_prompt_agent_posture, merge_agent_flags_from_file,
    prepare_agent_launch, prepare_agent_launch_dry, read_agents_bool_from_file,
    read_agents_bypass_from_file, redact_launch_command_line, redact_prompt_arg_for_diagnostics,
    render_agent_launch_context, render_agent_launch_diagnostics, render_agent_launch_noexec,
    render_agent_show_prompt, resolve_interactive_launch_mode_for_root, resolve_launch_prompt,
    role, role_picker_launch_annotations, run, run_tracked_agent, session, ship,
    singleton_preflight_or_pick_spec_with, split_posture_flags, tool_bypass_flags,
    tool_contained_flags, write_global_agents_permission_posture, write_global_agents_posture,
    AgentCommand, AgentContextOptions, AgentDefaultFlagOptions, AgentLaunchConfig,
    AgentLaunchContext, AgentLaunchPlan, AgentNewCommand, AgentPermissionPosture,
    AgentPromptOptions, AgentResumeOptions, PresentationEnvPolicy, ResolvedClaudeLaunch,
    RoleInstanceKind, RoleState, SpecChoice, AGENT_ROLES, AGENT_ROLE_INFOS, CODEX_NO_DAEMON_FLAG,
};
use crate::{
    agent_registry, build_agent_classify_context, list_leases, looks_like_spec_id,
    main_worktree_root_from, merge_agent_views_with_lease_fallback, output_format_is_json,
    process_probe, status_sections, validate_registered_agent_role,
};
use agent_registry::AgentRegistryView;
#[cfg(test)]
use aida_core::vendors::PromptTransport as AgentPromptStyle;
#[cfg(test)]
use aida_core::{Requirement, RequirementStatus};
use anyhow::{Context, Result};
use colored::Colorize;
use serde_json::Value;

/// The HANDLE column: the agent's address, or `-` when it has none, so a
/// pid or lease id never reads as something mail can be sent to.
// trace:STORY-1843 | ai:claude
pub(crate) fn ls_handle_cell(name: Option<&str>) -> String {
    name.map(str::trim)
        .filter(|n| !n.is_empty())
        .unwrap_or("-")
        .to_string()
}

// trace:TASK-542 | ai:antigravity
// trace:TASK-1184 | ai:codex
pub(crate) fn agent_ls(show_all: bool, stale_only: bool, ended_only: bool) -> Result<()> {
    let project_root =
        main_worktree_root_from(&find_aida_project_root_from(&std::env::current_dir()?)?);
    agent_ls_in(&project_root, show_all, stale_only, ended_only)
}

// trace:TASK-4334 | ai:codex
#[derive(serde::Serialize)]
pub(crate) struct AgentMailRow {
    address: String,
    handle: String,
    role: String,
    host: String,
    status: &'static str,
    liveness: agent_registry::LivenessBasis,
}

// trace:TASK-4334 | ai:codex
pub(crate) fn agent_mail_rows(
    project: &std::path::Path,
    ctx: &agent_registry::AgentClassifyContext,
    directory: &crate::mailbox_resolver::RecipientDirectory,
    host: &str,
) -> Vec<AgentMailRow> {
    agent_registry::list_agent_views(project, ctx)
        .into_iter()
        .filter(|agent| {
            agent.status != agent_registry::AgentStatus::Stale && agent.source != "role-enter"
        })
        .map(|agent| {
            let handle = ls_handle_cell(agent.name.as_deref());
            // Inbox binding checks the recorded name as written. trace:TASK-4334 | ai:codex
            let readable_handle = agent
                .name
                .as_deref()
                .filter(|name| aida_core::mailbox_identity::valid_handle(name));
            let address = readable_handle
                .and(agent.seat.as_deref())
                .and_then(aida_core::mailbox_identity::seat_address)
                .filter(|seat| {
                    directory.resolve_send(seat, false).is_ok_and(|resolved| {
                        resolved.cohort.is_some_and(|cohort| {
                            directory.cohort_contains_agent(&cohort, &agent.id)
                        })
                    })
                })
                .or_else(|| {
                    let handle = readable_handle?;
                    // Resolve both spellings so a reserved alias or ambiguous handle
                    // cannot be advertised as this agent's private inbox.
                    [agent.id.as_str(), handle]
                        .into_iter()
                        .all(|target| {
                            directory.resolve_send(target, false).is_ok_and(|resolved| {
                                resolved.cohort.is_none() && resolved.address == handle
                            })
                        })
                        .then(|| handle.to_string())
                })
                .unwrap_or_else(|| "-".to_string());
            AgentMailRow {
                address,
                handle,
                role: agent.role.unwrap_or_else(|| "-".to_string()),
                host: host.to_string(),
                status: agent.status.as_str(),
                liveness: agent.liveness,
            }
        })
        .collect()
}

pub(crate) fn render_agent_mail_table(rows: &[AgentMailRow]) -> Result<String> {
    use std::fmt::Write;

    let mut table = String::from("ADDRESS is the value accepted by `aida mailbox send --to`.\n");
    let mut seat_counts = std::collections::BTreeMap::new();
    table.push_str("ADDRESS                  HANDLE                       ROLE           HOST             STATUS\n");
    for row in rows {
        let AgentMailRow {
            address,
            handle,
            role,
            host,
            status,
            liveness,
        } = row;
        let status_note = if liveness.is_process() {
            ""
        } else {
            " (unverified)"
        };
        writeln!(
            table,
            "{address:<24} {handle:<28} {role:<14} {host:<16} {status}{status_note}"
        )?;
        if address.starts_with("seat:") {
            *seat_counts.entry(address.as_str()).or_insert(0) += 1;
        }
    }
    for (seat, count) in seat_counts.into_iter().filter(|(_, count)| *count > 1) {
        writeln!(
            table,
            "Mail to {seat} reaches {count} holders shown with that address."
        )?;
    }
    table.push_str("Only agents on this host are listed.\n");
    Ok(table)
}

pub(crate) fn agent_ls_mail() -> Result<()> {
    let project = main_worktree_root_from(&find_aida_project_root_from(&std::env::current_dir()?)?);
    let ctx = build_agent_classify_context(&project, &list_leases(&project)).for_display();
    let directory =
        crate::mailbox_resolver::RecipientDirectory::load(&project, &project.join(".aida-store"))?;
    let host = sysinfo::System::host_name().unwrap_or_else(|| "-".to_string());
    let rows = agent_mail_rows(&project, &ctx, &directory, &host);
    if output_format_is_json() {
        println!("{}", serde_json::to_string_pretty(&rows)?);
    } else {
        print!("{}", render_agent_mail_table(&rows)?);
    }
    Ok(())
}

// trace:STORY-4483 | ai:codex
fn use_agent_table(
    ended_only: bool,
    pin: Option<aida_term::output_format::OutputFormat>,
    agent_env: Option<&str>,
    is_terminal: bool,
) -> bool {
    !ended_only && crate::human_table::use_table(pin, agent_env, is_terminal)
}

/// [`agent_ls`] for an explicit main-checkout root, so a test never resolves
/// it from the process cwd.
// trace:STORY-B6B1278890774EF993D2EBC327862470-100 | ai:claude
pub(crate) fn agent_ls_in(
    project_root: &std::path::Path,
    show_all: bool,
    stale_only: bool,
    ended_only: bool,
) -> Result<()> {
    let project_root = project_root.to_path_buf();
    let json = output_format_is_json();
    if !json && !show_all && !stale_only && !ended_only {
        // trace:BUG-2639 | ai:codex
        if let Err(error) = agent_registry::maintain_allocation_records(&project_root) {
            eprintln!("warning: automatic agent maintenance failed: {error:#}");
        }
    }
    // trace:BUG-2639 | ai:codex
    for fault in crate::relay_mail::rotation_faults(&project_root) {
        eprintln!("warning: {} — {}", fault.summary, fault.action);
    }
    let observer = agent_registry::PidObserver::current();
    let all = show_all && !stale_only && !ended_only;
    let (mut agents, errors, unobservable) =
        agent_list_inputs_for(&project_root, ended_only, json, observer, all);
    if !all {
        agents.retain(|agent| {
            let is_stale = agent.status == agent_registry::AgentStatus::Stale;
            if stale_only {
                is_stale
            } else if ended_only {
                agent.ended_at.is_some() && agent.native_session_id.is_some()
            } else {
                !is_stale
            }
        });
    }

    // Peer consumers need the same actionable block evidence as the terminal view.
    // trace:BUG-2631 | ai:codex
    let health = if ended_only {
        Default::default()
    } else {
        crate::seat_health::notes_by_id(&project_root)
    };
    if json {
        println!(
            "{}",
            agent_list_json(&project_root, &agents, errors, unobservable)
        );
        return Ok(());
    }

    if agents.is_empty() {
        if ended_only {
            println!("No ended resumable agents found.");
        } else if stale_only {
            println!("No stale agents found.");
        } else {
            println!("No active agents found.");
            for note in unobserved_liveness_notes(&agents, observer) {
                println!("{note}");
            }
        }
        return Ok(());
    }

    // trace:STORY-HOME-096 | ai:claude — WAKE: the session's mail-wake state.
    let table = use_agent_table(
        ended_only,
        aida_term::output_format::output_format_override(),
        aida_core::exec_context::Environment::capture()
            .var("AIDA_AGENT_OUTPUT")
            .ok(),
        crate::authority_stdout_is_terminal(),
    );
    let mut rows = Vec::new();
    let mut warnings = std::collections::BTreeMap::new();
    let mut missing_waits = Vec::new(); // trace:STORY-4551 | ai:codex
    if !table {
        println!("{}", pipe_row(&TITLES, ""));
    }
    let now = chrono::Utc::now();
    let notes = unobserved_liveness_notes(&agents, observer);
    // trace:STORY-B6B1278890774EF993D2EBC327862470-100 | ai:claude — an
    // agent whose advisor hello went unacked says so after its worktree.
    let handshake = (!ended_only).then(|| crate::advisor_handshake::Census::load(&project_root));
    // trace:STORY-B6B1278890774EF993D2EBC327862470-101 | ai:claude — a
    // rotated session shows its generation and when it last rotated.
    let rotations = if ended_only {
        Default::default()
    } else {
        crate::agent_rotation::rotation_census(&project_root)
    };
    for agent in agents {
        let elapsed = agent_registry::humanize_elapsed(agent_registry::elapsed_secs_clamped(
            now,
            agent.last_active_at,
        ));
        let rotation = agent.name.as_deref().and_then(|n| rotations.get(n.trim()));
        let identity = crate::agent_rotation::ls_handle_label(
            &ls_handle_cell(agent.name.as_deref()),
            rotation,
        );
        let pid_str = if agent.source == "lease" {
            "-".to_string()
        } else {
            agent.pid.to_string()
        };
        let scope = agent_registry::agent_scope(
            agent.role.as_deref(),
            agent.current_spec.as_deref(),
            &agent.worktree_path,
        );
        let desc = agent.description.as_deref().unwrap_or("(none)");
        let terminal = agent_registry::terminal_cell(agent.terminal.as_ref(), agent.tty.as_deref());
        // STORY-528: surface paused-availability inline after the worktree.
        let paused = agent_registry::paused_glyph(&agent).unwrap_or_default();
        // trace:BUG-2625 | ai:codex
        let seat = agent.seat.as_deref().unwrap_or("(none)");
        // trace:BUG-2996 | ai:codex
        let current = agent.ended_at.is_none()
            && rotation.is_some_and(|status| {
                match (&status.registry_id, &status.native_session_id) {
                    (Some(id), _) => &agent.id == id,
                    (None, Some(session)) => agent.native_session_id.as_ref() == Some(session),
                    (None, None) => false,
                }
            });
        let rotated = crate::agent_rotation::ls_rotation_note(rotation, current, now);
        let advisor = match &handshake {
            Some(c) => {
                crate::advisor_handshake::ls_note(c, agent.name.as_deref(), agent.started_at)
            }
            None => String::new(),
        };
        if ended_only {
            let ended = agent
                .ended_at
                .map(|at| {
                    agent_registry::humanize_elapsed(agent_registry::elapsed_secs_clamped(now, at))
                })
                .unwrap_or_else(|| "?".to_string());
            println!(
                "{:<30} {:<10} {:<20} {:<11} {:<12} {:<6} {:<8} {}  resume:{}{}",
                identity,
                pid_str,
                terminal,
                agent.role.as_deref().unwrap_or("(none)"),
                agent.current_spec.as_deref().unwrap_or("(none)"),
                "ended",
                format!("({ended})"),
                agent.worktree_path.display(),
                agent.native_session_id.as_deref().unwrap_or("(unknown)"),
                agent
                    .resumed_from
                    .as_deref()
                    .map(|id| format!("  from:{id}"))
                    .unwrap_or_default()
            );
        } else {
            // BUG-1701 AC5: CPU consumed is what separates a seat still working from one that
            // finished its turn and is idling at a prompt — 3-46 SECONDS across hours, for seats
            // the status column called `busy`. Process-backed rows only; a lease has no pid.
            // trace:BUG-1701 | ai:claude
            let heartbeat = agent.liveness == agent_registry::LivenessBasis::Heartbeat;
            let cpu = if agent.source == "lease" || heartbeat {
                "-".to_string()
            } else {
                agent_registry::process_cpu_secs(agent.pid)
                    .map(|secs| agent_registry::humanize_elapsed(secs))
                    .unwrap_or_else(|| "?".to_string())
            };
            let role = agent.role.as_deref().unwrap_or("(none)");
            let spec = agent.current_spec.as_deref().unwrap_or("(none)");
            let wait = crate::mail_wake::seat_wait_state(
                &project_root,
                &agent.agent_type,
                agent.seat.as_deref(),
                &agent.worktree_path,
            );
            let row = vec![
                identity,
                pid_str,
                terminal,
                agent_registry::view_kind(&agent).to_string(),
                role.to_string(),
                spec.to_string(),
                scope,
                // trace:BUG-2212 | ai:claude
                format!(
                    "{}{}",
                    agent.status.as_str(),
                    if heartbeat { "*" } else { "" }
                ),
                format!("({elapsed})"),
                cpu,
                // trace:STORY-4551 | ai:claude
                wait.unwrap_or_else(|| {
                    crate::mail_wake::wake_cell(&agent.agent_type, agent.mail_wake)
                })
                .to_string(),
                desc.to_string(),
                agent.worktree_path.display().to_string(),
            ];
            if table {
                let seat = if seat == role {
                    String::new()
                } else {
                    format!("seat:{seat}")
                };
                let handle = ls_handle_cell(agent.name.as_deref());
                if wait == Some(crate::mail_wake::NOT_WAITING) {
                    missing_waits.push(handle.clone());
                }
                let split = rotated.find("  rotated ").unwrap_or(rotated.len());
                let (containment, rotation) = rotated.split_at(split);
                for note in [paused.as_str(), &seat, containment, rotation, &advisor] {
                    add_note(&mut warnings, note, &handle);
                }
                rows.push(row);
            } else {
                let prefix = if paused.is_empty() { "" } else { "  " };
                let notes = format!("{prefix}{paused}  seat:{seat}{rotated}{advisor}");
                println!("{}", pipe_row(&row, &notes));
            }
        }
    }
    if table {
        for line in agent_table(
            &rows,
            warnings,
            &missing_waits,
            crate::markdown_render::terminal_width(),
        ) {
            println!("{line}");
        }
    }
    // trace:BUG-2631 | ai:codex
    for note in health.values() {
        println!("{note}");
    }
    for note in notes {
        println!("{note}");
    }
    Ok(())
}

// trace:STORY-4483 | ai:codex
const TITLES: [&str; 13] = [
    "HANDLE", "PID", "TTY", "KIND", "ROLE", "SPEC", "SCOPE", "STATUS", "AGE", "CPU", "WAKE",
    "DESC", "WORKTREE",
];

fn pipe_row(row: &[impl std::fmt::Display], notes: &str) -> String {
    let [handle, pid, tty, kind, role, spec, scope, status, age, cpu, wake, desc, tree] = row
    else {
        unreachable!()
    };
    format!("{handle:<30} {pid:<10} {tty:<20} {kind:<8} {role:<11} {spec:<12} {scope:<18} {status:<6} {age:<8} {cpu:<8} {wake:<14} {desc:<24} {tree}{notes}")
}

type Warnings = std::collections::BTreeMap<String, Vec<String>>;

fn add_note(notes: &mut Warnings, note: &str, handle: &str) {
    if !note.trim().is_empty() {
        notes
            .entry(crate::human_table::clean(note.trim()))
            .or_default()
            .push(crate::human_table::clean(handle));
    }
}

fn agent_table(
    rows: &[Vec<String>],
    mut notes: Warnings,
    missing_waits: &[String],
    width: usize,
) -> Vec<String> {
    let order = [0, 0, 1, 6, 0, 8, 4, 0, 9, 3, 7, 5, 2];
    let columns = TITLES.iter().enumerate().filter_map(|(i, &title)| {
        let rank = order[i];
        let hidden = rank != 0
            && ["-", "(none)", "process"].iter().any(|&empty| {
                (empty != "process" || title == "KIND") && rows.iter().all(|r| r[i] == empty)
            });
        (!hidden).then_some((i, title, (rank != 0).then_some(rank)))
    });
    let (mut lines, retained) = crate::human_table::render(columns, rows, width);
    // trace:STORY-4551 | ai:codex
    if !retained.iter().any(|&i| TITLES[i] == "WAKE") {
        for handle in missing_waits {
            add_note(&mut notes, crate::mail_wake::NOT_WAITING, handle);
        }
    }
    for (note, handles) in notes {
        lines.push(format!("{note}: {}", handles.join(", ")));
    }
    lines
}

#[cfg(test)]
fn agent_list_inputs(
    root: &std::path::Path,
    ended: bool,
    json: bool,
    observer: agent_registry::PidObserver,
) -> (Vec<AgentRegistryView>, usize, bool) {
    agent_list_inputs_for(root, ended, json, observer, false)
}

// trace:STORY-2860 | ai:codex
fn agent_list_inputs_for(
    root: &std::path::Path,
    ended: bool,
    json: bool,
    observer: agent_registry::PidObserver,
    show_all: bool,
) -> (Vec<AgentRegistryView>, usize, bool) {
    let listed = if json && !ended {
        crate::leases::list_leases_strict_all(root)
    } else {
        Ok(list_leases(root))
    };
    let lease_error = usize::from(listed.is_err());
    let leases = listed.unwrap_or_else(|_| list_leases(root));
    let ctx = build_agent_classify_context(root, &leases).for_display();
    let ctx = ctx.with_observer(observer);
    let (mut agents, errors) =
        agent_registry::agent_views_for_scope(root, &ctx, ended, json && !ended, show_all);
    let unobservable = observer.isolated
        || agents.iter().any(|agent| {
            !agent.liveness.is_process() && (agent.seat.is_some() || agent.role.is_some())
        });
    if !ended {
        // Retained history and unobservable rows cannot stand in for a live lease.
        let (covering, retained) = agents.into_iter().partition::<Vec<_>, _>(|agent| {
            !json
                || (agent.liveness.is_process()
                    && agent.status != agent_registry::AgentStatus::Stale)
        });
        agents = merge_agent_views_with_lease_fallback(root, &leases, covering, &ctx);
        agents.extend(retained);
    }
    (agents, errors + lease_error, unobservable)
}

fn agent_list_json(
    root: &std::path::Path,
    views: &[AgentRegistryView],
    errors: usize,
    unobservable: bool,
) -> Value {
    let reason = (errors > 0)
        .then_some("registry or lease listing missing or unreadable")
        .or_else(|| unobservable.then_some("processes are not observable from this shell"));
    let mut rows = Vec::with_capacity(views.len());
    for agent in views {
        let lease = agent.source == "lease";
        let mut row = serde_json::json!({
            "id": (!lease).then_some(&agent.id), // trace:BUG-3057 | ai:codex
            "handle": agent.name.as_deref().map(str::trim).filter(|name| !name.is_empty()),
            "seat": agent.seat,
            "role": agent.role,
            "pid": (!lease).then_some(agent.pid),
            "started_at": agent.started_at,
            "live": (!lease && agent.liveness.is_process()).then_some(agent.status != agent_registry::AgentStatus::Stale),
            "last_active_at": agent.last_active_at,
            "worktree": (!agent.worktree_path.as_os_str().is_empty()).then_some(&agent.worktree_path),
            "spec": agent.current_spec,
        });
        // Only a seat that waits by its own command has this field; other
        // rows stay as they were. trace:STORY-4551 | ai:claude
        if let Some(state) = crate::mail_wake::seat_wait_state(
            root,
            &agent.agent_type,
            agent.seat.as_deref(),
            &agent.worktree_path,
        ) {
            row["mail_wait"] = state.into();
        }
        rows.push(row);
    }
    serde_json::json!({"complete": reason.is_none(), "incomplete_reason": reason, "agents": rows})
}

/// Footnotes for `agent ls` when this shell cannot see agent processes, so a
/// sandboxed listing never passes off "no visible process" as "no agents".
// trace:BUG-2212 | ai:claude
pub(crate) fn unobserved_liveness_notes(
    agents: &[agent_registry::AgentRegistryView],
    observer: agent_registry::PidObserver,
) -> Vec<String> {
    let heartbeat_rows = agents
        .iter()
        .any(|a| a.liveness == agent_registry::LivenessBasis::Heartbeat);
    let mut notes = Vec::new();
    if heartbeat_rows {
        notes.push(format!(
            "* heartbeat-based: this shell cannot see that agent's process, so the row is \
             listed because its last heartbeat is under {}h old.",
            agent_registry::UNOBSERVED_HEARTBEAT_TTL_SECS / 3600
        ));
    } else if agents.is_empty() && observer.isolated {
        notes.push(
            "Note: this shell runs in an isolated process namespace and cannot observe agent \
             processes, so an empty list here does not mean no agents are running."
                .to_string(),
        );
    }
    if heartbeat_rows || observer.isolated {
        notes.push(
            "To check process liveness, run `aida agent list` from a terminal outside the sandbox."
                .to_string(),
        );
    }
    notes
}

// trace:TASK-1184 | ai:codex
pub(crate) fn agent_gc(dry_run: bool, older_than: Option<u64>) -> Result<()> {
    let project_root =
        main_worktree_root_from(&find_aida_project_root_from(&std::env::current_dir()?)?);
    let report = agent_registry::gc_dead_agents(&project_root, dry_run, older_than)?;
    // A relay run whose controller is provably gone is ended before its
    // label's reservation is considered for retirement. A relay failure
    // warns; the rest of maintenance still runs.
    // trace:STORY-1843 | ai:claude
    if !dry_run {
        match crate::relay_mail::reconcile_relay_runs(&project_root) {
            Ok(relays) if !relays.ended.is_empty() => println!(
                "Relay runs: recorded the end of {} run{} whose controller is gone.",
                relays.ended.len(),
                if relays.ended.len() == 1 { "" } else { "s" }
            ),
            Ok(_) => {}
            Err(e) => eprintln!("warning: relay run reconciliation skipped: {e:#}"),
        }
        match crate::relay_mail::outbox::settle_ended_runs(&project_root) {
            Ok(notices) => {
                if notices.delivered + notices.pending > 0 {
                    println!(
                        "Relay end notices: delivered {}, pending {}.",
                        notices.delivered, notices.pending
                    );
                }
                for skipped in &notices.skipped {
                    eprintln!("warning: {skipped}");
                }
            }
            Err(e) => eprintln!("warning: relay end notices stay pending: {e:#}"),
        }
    }
    // Retention work belongs to explicit maintenance, never a turn hook.
    // trace:STORY-1843 | ai:codex
    let archived = crate::agent_handle::collect_retired_reservations(&project_root, dry_run)?;
    let archived_rows = agent_registry::archive_ended_entries(&project_root, dry_run)?;
    // trace:TASK-b6b1278890774ef993d2ebc327862470-052 | ai:claude
    #[cfg(unix)]
    {
        // Only a provably dead owner's leftovers go, and `--older-than`
        // scopes them too. trace:BUG-2770 | ai:claude
        let leftovers = with_leftover_scope(&project_root, older_than, |scope| {
            leftovers::scan_scoped(&project_root, !dry_run, scope)
        });
        for line in gc_leftover_lines(&leftovers, dry_run) {
            println!("{line}");
        }
    }
    if archived_rows > 0 {
        println!(
            "Agent registry history: {} {archived_rows} ended records.",
            if dry_run { "would archive" } else { "archived" }
        );
    }
    if archived > 0 {
        println!(
            "Handle reservations: {} {archived} retired records.",
            if dry_run { "would archive" } else { "archived" }
        );
    }
    let verb = if dry_run { "would remove" } else { "removed" };
    println!(
        "Agent registry gc: {} {} dead entr{}{}.",
        verb,
        report.removed_count(),
        if report.removed_count() == 1 {
            "y"
        } else {
            "ies"
        },
        if report.retained.is_empty() {
            String::new()
        } else {
            format!(
                "; retained {} ended/resumable entr{}",
                report.retained.len(),
                if report.retained.len() == 1 {
                    "y"
                } else {
                    "ies"
                }
            )
        }
    );
    // trace:STORY-1843 | ai:claude
    if report.marked_ended > 0 {
        println!(
            "  {} {} retained entr{} ended (process gone; no longer a mail reader)",
            if dry_run { "would mark" } else { "marked" },
            report.marked_ended,
            if report.marked_ended == 1 { "y" } else { "ies" }
        );
    }
    for row in &report.removed {
        println!(
            "  {} {}#{} ({}) {}",
            if dry_run { "would remove" } else { "removed" },
            row.agent_type,
            row.pid,
            row.source,
            row.path.display()
        );
    }
    for row in &report.retained {
        println!(
            "  retained {}#{} ({}) — resume id {}",
            row.agent_type,
            row.pid,
            row.source,
            row.resumable_session_id.as_deref().unwrap_or("(unknown)")
        );
    }
    Ok(())
}

/// `aida agent gc`'s lines for mailbox leftovers: what it removed (or would)
/// and each tomb it keeps because it holds mail.
// trace:TASK-b6b1278890774ef993d2ebc327862470-052 | ai:claude
// trace:TASK-b6b1278890774ef993d2ebc327862470-059 | ai:claude
#[cfg(unix)]
pub(crate) fn gc_leftover_lines(leftovers: &leftovers::Leftovers, dry_run: bool) -> Vec<String> {
    let verb = if dry_run { "would remove" } else { "removed" };
    // trace:BUG-2770 | ai:claude
    let removed = leftovers
        .reapable
        .iter()
        .map(|path| format!("Mailbox leftover: {verb} {} (owner dead)", path.display()));
    let held = leftovers.held.iter().map(|held| match held.owner {
        leftovers::OwnerLiveness::Live => format!(
            "Mailbox leftover kept: {} (owner live: a session or lease still holds its checkout)",
            held.path.display()
        ),
        _ => format!(
            "Mailbox leftover kept: {} (owner unknown: cannot prove its session ended)",
            held.path.display()
        ),
    });
    let kept = leftovers.stranded_tombs.iter().map(|tomb| {
        format!(
            "Mailbox tomb kept: {} holds entries written after a retirement; move them out by \
             hand",
            tomb.display()
        )
    });
    // trace:TASK-b6b1278890774ef993d2ebc327862470-075 | ai:claude
    let damaged = leftovers.corrupt.iter().map(|aside| {
        format!(
            "Mailbox era-marker aside kept: {} could not be read as a marker; inspect it and \
             remove it by hand",
            aside.display()
        )
    });
    removed.chain(held).chain(kept).chain(damaged).collect()
}

#[cfg(unix)]
use aida_core::mailbox_lifecycle::leftovers;

/// Run `f` with the owner-scoped leftover scope `aida agent gc` uses: only a
/// provably dead owner's leftovers, at least `older_than_days` old, are
/// reapable. The retention dry run shares it so both report the same set.
// trace:BUG-2770 trace:TASK-3918 | ai:claude
#[cfg(unix)]
pub(crate) fn with_leftover_scope<T>(
    project_root: &std::path::Path,
    older_than_days: Option<u64>,
    f: impl FnOnce(&leftovers::Scope<'_>) -> T,
) -> T {
    let owners = LeftoverOwners::probe(project_root);
    let judge = |owner: &leftovers::Owner| owners.judge(owner);
    let scope = leftovers::Scope {
        min_age: older_than_days
            .map(|days| std::time::Duration::from_secs(days.saturating_mul(86_400))),
        owner: &judge,
    };
    f(&scope)
}

/// What `aida agent gc` knows about who holds which checkout: each session
/// lease's worktree and state, and the working directories of live agent
/// processes. `complete` is false when a lease could not be read or this
/// process cannot observe agent processes, so an absent holder proves nothing.
// trace:BUG-2770 | ai:claude
#[cfg(unix)]
pub(crate) struct LeftoverOwners {
    pub leases: Vec<(std::path::PathBuf, aida_core::liveness::LeaseState)>,
    pub session_cwds: Vec<std::path::PathBuf>,
    pub complete: bool,
}

#[cfg(unix)]
impl LeftoverOwners {
    fn probe(project_root: &std::path::Path) -> Self {
        // Any unreadable lease could hold the checkout being judged.
        let leases = crate::leases::list_leases_strict_all(project_root);
        let claude = std::cell::OnceCell::new();
        let now = chrono::Utc::now();
        Self {
            complete: leases.is_ok() && !agent_registry::PidObserver::current().isolated,
            leases: leases
                .unwrap_or_default()
                .iter()
                .map(|lease| {
                    let state =
                        crate::ownership::reader::doctor_lease_liveness(lease, &claude, now);
                    (canonical(&lease.worktree_path), state.0)
                })
                .collect(),
            session_cwds: aida_core::liveness::probe_live_agent_sessions()
                .into_iter()
                .map(|s| canonical(&s.cwd))
                .collect(),
        }
    }

    /// Live when a live or dormant lease, or a live agent process, holds the
    /// owner's checkout; Unknown when the owner is unattributed, a matching
    /// lease is unjudgeable or the view is incomplete; otherwise Dead.
    ///
    /// An owner known only by its worktree admin name is held by any path that
    /// could have produced that name: git names the entry after the checkout's
    /// basename and appends a counter on a collision, so `lane` covers `lane1`.
    /// Known limits: a worktree renamed with `git worktree move` keeps its old
    /// admin name, and a basename git had to sanitise into a valid refname
    /// differs from its admin name; neither is matched.
    // trace:TASK-3574 | ai:claude
    pub(crate) fn judge(&self, owner: &leftovers::Owner) -> leftovers::OwnerLiveness {
        use aida_core::liveness::LeaseState;
        use leftovers::{Owner, OwnerLiveness};
        let root = match owner {
            Owner::Checkout(root) => Some(canonical(root)),
            Owner::Worktree(_) => None,
            Owner::Unattributed => return OwnerLiveness::Unknown,
        };
        let named = |path: &std::path::Path| match owner {
            // trace:TASK-3574 | ai:claude
            Owner::Worktree(name) => path
                .file_name()
                .and_then(|base| base.to_str())
                .filter(|base| !base.is_empty())
                .and_then(|base| name.strip_prefix(base))
                .is_some_and(|counter| counter.bytes().all(|b| b.is_ascii_digit())),
            _ => false,
        };
        // A lease names its worktree root; a process may sit below it.
        let leased = |path: &std::path::Path| root.as_deref() == Some(path) || named(path);
        let held_by = |path: &std::path::Path| {
            root.as_deref().is_some_and(|r| path.starts_with(r)) || path.ancestors().any(named)
        };
        let mut unknown = !self.complete;
        for (worktree, state) in &self.leases {
            if worktree.as_os_str().is_empty() || !leased(worktree) {
                continue;
            }
            match state {
                LeaseState::Live | LeaseState::Dormant => return OwnerLiveness::Live,
                LeaseState::Unknown => unknown = true,
                LeaseState::Stale => {}
            }
        }
        if self.session_cwds.iter().any(|cwd| held_by(cwd)) {
            return OwnerLiveness::Live;
        }
        if unknown {
            OwnerLiveness::Unknown
        } else {
            OwnerLiveness::Dead
        }
    }
}

#[cfg(unix)]
fn canonical(path: &std::path::Path) -> std::path::PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

// trace:TASK-542 | ai:antigravity
// trace:BUG-2148 | ai:antigravity
pub(crate) fn agent_stop(name: &str) -> Result<()> {
    let name_trimmed = name.trim();
    if name_trimmed.is_empty() {
        anyhow::bail!("stop target name cannot be empty");
    }
    let project_root =
        main_worktree_root_from(&find_aida_project_root_from(&std::env::current_dir()?)?);
    agent_stop_in_project(&project_root, name_trimmed)
}

// trace:BUG-2148 trace:TASK-1782 | ai:antigravity
fn join_pids(pids: impl IntoIterator<Item = u32>, sep: &str) -> String {
    pids.into_iter()
        .map(|p| p.to_string())
        .collect::<Vec<_>>()
        .join(sep)
}

// trace:BUG-2148 | ai:antigravity
pub(crate) fn agent_stop_in_project(
    project_root: &std::path::Path,
    name_trimmed: &str,
) -> Result<()> {
    let leases = list_leases(project_root);
    let agent_ctx = build_agent_classify_context(project_root, &leases);
    let registry_agents = agent_registry::list_agent_views(project_root, &agent_ctx);

    // BUG-1703: the registry is PID-keyed, so relaunching a name leaves SEVERAL entries under it.
    // Taking only the first match signalled a stale pid, reaped that entry, and printed success
    // while the real seat kept running and kept its caller blocked — observed on 3 of 8 stops.
    // trace:BUG-1703 | ai:claude
    let matches: Vec<_> = registry_agents
        .into_iter()
        .filter(|agent| {
            if let Some(ref active_name) = agent.name {
                active_name.eq_ignore_ascii_case(name_trimmed)
            } else {
                let fallback_id = format!("{}#{}", agent.agent_type, agent.pid);
                let fallback_id_alt = format!("{}-{}", agent.agent_type, agent.pid);
                fallback_id.eq_ignore_ascii_case(name_trimmed)
                    || fallback_id_alt.eq_ignore_ascii_case(name_trimmed)
            }
        })
        .collect();

    if matches.is_empty() {
        anyhow::bail!("no active agent found with name '{}'", name_trimmed);
    }

    // BUG-2148: Partition matches into:
    // 1) genuinely gone from the OS -> reap stale entry.
    // 2) alive in OS, but start-time identity is unconfirmed:
    //    - Recycled (recorded start identity differs from live process): agent is gone; suggest `aida agent gc`.
    //    - Unknown (pid_start missing/unreadable): may be the agent; suggest `ps -p <pid>`, then manual kill.
    //    - Corrupt (pid <= 1): invalid PID in registry entry; remove manually.
    //    Neither is signalled, and registry entries are kept in place (TASK-1782).
    // 3) confirmed live matching process -> signal with grace.
    // trace:BUG-2148 trace:TASK-1782 | ai:antigravity
    let mut confirmed = Vec::new();
    let mut recycled = Vec::new();
    let mut unknown = Vec::new();
    let mut corrupt = Vec::new();
    for agent in &matches {
        if !aida_core::liveness::pid_is_alive(agent.pid) {
            println!(
                "  pid {} was already gone — reaping its stale registry entry",
                agent.pid
            );
            let _ = agent_registry::remove_agent(project_root, &agent.agent_type, agent.pid);
        } else if agent.pid <= 1 {
            eprintln!(
                "  pid {} was not signalled: registry entry has an invalid PID (<= 1). \
                 Remove the corrupt entry manually.",
                agent.pid
            );
            corrupt.push(agent);
        } else if agent.pid_start.as_deref().is_some_and(|start| {
            aida_core::liveness::process_identity_matches_strict(agent.pid, start)
        }) {
            confirmed.push(agent);
        } else if agent.pid_start.as_deref().is_some_and(|start| {
            !aida_core::liveness::process_identity_is_alive(agent.pid, Some(start))
        }) {
            eprintln!(
                "  pid {} was not signalled: the recorded agent process is gone and its PID has been \
                 recycled onto an unrelated process. Run `aida agent gc` to reap stale registry entries.",
                agent.pid
            );
            recycled.push(agent);
        } else {
            eprintln!(
                "  pid {} was not signalled: its process identity could not be confirmed, \
                 so it may be an unrelated process. Inspect with `ps -p {}`, then kill manually if it is the agent.",
                agent.pid, agent.pid
            );
            unknown.push(agent);
        }
    }

    if confirmed.is_empty() && recycled.is_empty() && unknown.is_empty() && corrupt.is_empty() {
        println!(
            "{} Agent '{}' was already stopped; {} stale registry entr{} reaped.",
            crate::glyph(crate::glyphs::Glyph::Check).green(),
            name_trimmed,
            matches.len(),
            if matches.len() == 1 { "y" } else { "ies" }
        );
        return Ok(());
    }

    if !confirmed.is_empty() {
        println!(
            "Stopping agent '{}' (PID{} {})...",
            name_trimmed,
            if confirmed.len() == 1 { "" } else { "s" },
            join_pids(confirmed.iter().map(|a| a.pid), ", ")
        );
        let targets: Vec<status_sections::TerminateTarget> = confirmed
            .iter()
            .map(|a| status_sections::TerminateTarget::new(a.pid, a.pid_start.clone()))
            .collect();
        let survivors = status_sections::terminate_pids_with_grace(&targets, 5);

        for agent in confirmed.iter().filter(|a| !survivors.contains(&a.pid)) {
            let _ = agent_registry::remove_agent(project_root, &agent.agent_type, agent.pid);
        }

        // AC1: never claim a stop that did not happen.
        if !survivors.is_empty() {
            anyhow::bail!(
                "agent `{}` is STILL ALIVE after SIGTERM and SIGKILL: pid(s) {}. Its registry entries \
                 were left in place. Check for a process that re-parents or respawns, and inspect the \
                 tree with `ps -o pid,ppid,time,args -p {}`.",
                name_trimmed,
                join_pids(survivors.iter().copied(), ", "),
                join_pids(survivors.iter().copied(), ",")
            );
        }
    }

    if !recycled.is_empty() || !unknown.is_empty() || !corrupt.is_empty() {
        let mut msg = format!("agent `{}` was not stopped:", name_trimmed);
        if !recycled.is_empty() {
            msg.push_str(&format!(
                "\n  recycled PID(s) {}: the recorded agent process is gone. Run `aida agent gc` to clean up.",
                join_pids(recycled.iter().map(|a| a.pid), ", ")
            ));
        }
        if !unknown.is_empty() {
            let pids = join_pids(unknown.iter().map(|a| a.pid), ", ");
            let pids_comma = join_pids(unknown.iter().map(|a| a.pid), ",");
            msg.push_str(&format!(
                "\n  unknown identity for live PID(s) {}: inspect with `ps -p {}`, then kill manually if it is the agent.",
                pids, pids_comma
            ));
        }
        if !corrupt.is_empty() {
            msg.push_str(&format!(
                "\n  corrupt registry entry with invalid PID(s) {}: remove manually.",
                join_pids(corrupt.iter().map(|a| a.pid), ", ")
            ));
        }
        msg.push_str("\nIts registry entries were left in place.");
        anyhow::bail!("{msg}");
    }

    println!(
        "{} Agent '{}' stopped (pid{} {}).",
        crate::glyph(crate::glyphs::Glyph::Check).green(),
        name_trimmed,
        if confirmed.len() == 1 { "" } else { "s" },
        join_pids(confirmed.iter().map(|a| a.pid), ", ")
    );
    Ok(())
}

// trace:TASK-543 | ai:codex
pub(crate) fn agent_register(
    pid: u32,
    agent_type: &str,
    role: &str,
    spec: Option<&str>,
    name: Option<&str>,
    description: Option<&str>,
) -> Result<()> {
    let project_root =
        main_worktree_root_from(&find_aida_project_root_from(&std::env::current_dir()?)?);
    let agent_type = validate_registered_agent_type(agent_type)?;
    let role = validate_registered_agent_role(role)?;
    let spec = match spec {
        Some(spec) => {
            let spec = spec.trim().to_string();
            if !looks_like_spec_id(&spec) {
                anyhow::bail!("--spec must be a SPEC-ID like TASK-543, got `{spec}`");
            }
            Some(spec)
        }
        None => None,
    };
    let name = match name {
        Some(name) => {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                anyhow::bail!("--name cannot be empty");
            }
            Some(trimmed.to_string())
        }
        None => None,
    };
    let description =
        agent_registry::normalize_description(description.map(std::string::ToString::to_string));

    validate_register_pid(pid)?;
    // A registered agent is addressable like a launched one: its handle is
    // the given name, else a generated `<vendor>-<role>-NN`.
    // trace:STORY-1843 | ai:claude
    let registry_id = format!("{agent_type}-{pid}");
    let reservation = crate::agent_handle::reserve_handle(
        &project_root,
        &crate::agent_handle::HandleRequest {
            agent_type: &agent_type,
            role: Some(role.as_str()),
            explicit: name.as_deref(),
            native_session_id: None,
            registry_id: Some(&registry_id),
            launch_token: None,
            launcher: false,
            ended_relay_cleared: None,
        },
    )?;
    let name = Some(reservation.handle.clone());
    let worktree_path = registered_process_cwd(pid).unwrap_or_else(|| project_root.clone());
    let registered = agent_registry::register_existing_agent(
        &project_root,
        &agent_type,
        pid,
        role,
        spec,
        worktree_path,
        name,
        description,
    );
    // A failed register must not hold the name for the reservation TTL.
    // trace:STORY-1843 | ai:claude
    let entry = match registered {
        Ok(entry) => entry,
        Err(err) => {
            let _ = crate::agent_handle::release_unbound(&project_root, &reservation);
            return Err(err);
        }
    };
    println!(
        "{} registered {} as {}#{} ({}) at {}",
        crate::glyph(crate::glyphs::Glyph::Check).green(),
        entry.name.as_deref().unwrap_or("(unnamed)"),
        entry.agent_type,
        entry.pid,
        entry.role.as_deref().unwrap_or("(none)"),
        entry.worktree_path.display()
    );
    Ok(())
}

// trace:STORY-791 | ai:codex
pub(crate) fn agent_describe(agent: &str, description: &str) -> Result<()> {
    let project_root =
        main_worktree_root_from(&find_aida_project_root_from(&std::env::current_dir()?)?);
    let entry = agent_registry::describe_agent(&project_root, agent, description.to_string())?;
    let identity = entry
        .name
        .clone()
        .unwrap_or_else(|| format!("{}#{}", entry.agent_type, entry.pid));
    println!(
        "{} {} described.",
        crate::glyph(crate::glyphs::Glyph::Check).green(),
        identity.cyan()
    );
    Ok(())
}

// trace:TASK-543 | ai:codex
pub(crate) fn validate_registered_agent_type(raw: &str) -> Result<String> {
    let normalized = agent_registry::normalize_agent_type(raw.to_string());
    match normalized.as_str() {
        "claude" | "codex" | "antigravity" | "web" => Ok(normalized),
        _ => anyhow::bail!(
            "--type must be one of: codex, claude, antigravity, web (got `{}`)",
            raw
        ),
    }
}

// trace:TASK-543 | ai:codex
pub(crate) fn validate_register_pid(pid: u32) -> Result<()> {
    if pid == 0 {
        anyhow::bail!("pid must be a positive process id");
    }
    if !process_probe::pid_is_alive(pid) {
        anyhow::bail!("pid {pid} is not alive");
    }
    validate_register_pid_owner(pid)
}

#[cfg(unix)]
// trace:TASK-543 | ai:codex
pub(crate) fn validate_register_pid_owner(pid: u32) -> Result<()> {
    let uid = proc_status_uid(pid)
        .with_context(|| format!("reading /proc/{pid}/status to verify process owner"))?;
    let current = unsafe { libc::geteuid() } as u32;
    if uid != current {
        anyhow::bail!("pid {pid} is owned by uid {uid}, not current uid {current}");
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn validate_register_pid_owner(_pid: u32) -> Result<()> {
    // Non-Unix process-owner APIs differ by platform. `pid_is_alive` still
    // prevents stale registrations; Windows owner enforcement can be tightened
    // when a native user-token helper lands.
    Ok(())
}

#[cfg(unix)]
// trace:TASK-543 | ai:codex
pub(crate) fn proc_status_uid(pid: u32) -> Result<u32> {
    let body = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
    parse_proc_status_uid(&body).ok_or_else(|| anyhow::anyhow!("Uid line missing"))
}

#[cfg(unix)]
// trace:TASK-543 | ai:codex
pub(crate) fn parse_proc_status_uid(body: &str) -> Option<u32> {
    body.lines().find_map(|line| {
        let rest = line.strip_prefix("Uid:")?;
        rest.split_whitespace().next()?.parse().ok()
    })
}

#[cfg(unix)]
// trace:TASK-543 | ai:codex
pub(crate) fn registered_process_cwd(pid: u32) -> Option<std::path::PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

#[cfg(not(unix))]
pub(crate) fn registered_process_cwd(_pid: u32) -> Option<std::path::PathBuf> {
    None
}

pub(crate) struct ChildSignalForwarder {
    pub(crate) stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl ChildSignalForwarder {
    pub(crate) fn stop(self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(unix)]
pub(crate) fn install_child_signal_forwarder(child_pid: u32) -> Result<ChildSignalForwarder> {
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_for_thread = std::sync::Arc::clone(&stop);
    let mut signals = signal_hook::iterator::Signals::new([
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGTERM,
    ])
    .context("installing agent launcher signal handlers")?;
    std::thread::spawn(move || {
        for signal in signals.forever() {
            if stop_for_thread.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            forward_signal_to_child(child_pid, signal);
        }
    });
    Ok(ChildSignalForwarder { stop })
}

#[cfg(not(unix))]
pub(crate) fn install_child_signal_forwarder(_child_pid: u32) -> Result<ChildSignalForwarder> {
    // Windows delivers console control events to foreground console processes
    // differently from Unix signals; the launcher still waits for Claude and
    // performs registry cleanup when the child exits.
    Ok(ChildSignalForwarder {
        stop: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    })
}

#[cfg(unix)]
pub(crate) fn forward_signal_to_child(child_pid: u32, signal: i32) {
    unsafe {
        libc::kill(child_pid as libc::pid_t, signal);
    }
}

#[cfg(not(unix))]
pub(crate) fn forward_signal_to_child(_child_pid: u32, _signal: i32) {
    // On Windows, console control events are delivered to the foreground
    // process group; the launcher still waits and deregisters the child.
}

pub(crate) fn find_aida_project_root_from(start: &std::path::Path) -> Result<std::path::PathBuf> {
    let mut current = if start.is_file() {
        start.parent().unwrap_or(start).to_path_buf()
    } else {
        start.to_path_buf()
    };
    current = current
        .canonicalize()
        .with_context(|| format!("failed to resolve {}", start.display()))?;
    loop {
        // BUG-1598: never adopt a temp root itself as the project root —
        // see `aida_core::store_locate` for the shared rationale.
        // trace:BUG-1598 | ai:claude
        if aida_core::store_locate::is_system_temp_dir(&current) {
            anyhow::bail!(
                "not inside an AIDA project (no .aida/config.toml found from {})",
                start.display()
            );
        }
        if current.join(".aida").join("config.toml").exists() {
            return Ok(current);
        }
        match current.parent() {
            Some(parent) => current = parent.to_path_buf(),
            None => {
                anyhow::bail!(
                    "not inside an AIDA project (no .aida/config.toml found from {})",
                    start.display()
                )
            }
        }
    }
}

// trace:BUG-1093 | ai:codex
pub(crate) fn agent_launch_project_root_from(
    discovered_root: &std::path::Path,
) -> std::path::PathBuf {
    let main_root = main_worktree_root_from(discovered_root);
    if is_git_metadata_path(&main_root) || !main_root.join(".aida").join("config.toml").exists() {
        return discovered_root.to_path_buf();
    }
    main_root
}

// trace:BUG-1093 | ai:codex
pub(crate) fn ensure_agent_launch_cwd_not_git_metadata(path: &std::path::Path) -> Result<()> {
    if is_git_metadata_path(path) {
        anyhow::bail!(
            "refusing to launch agent from Git metadata directory {}; \
             run `aida agent new` from the repository working tree instead",
            path.display()
        );
    }
    Ok(())
}

// trace:BUG-1093 | ai:codex
pub(crate) fn is_git_metadata_path(path: &std::path::Path) -> bool {
    path.components()
        .any(|component| component.as_os_str() == std::ffi::OsStr::new(".git"))
}

pub(crate) fn find_executable_on_path(name: &str) -> Option<std::path::PathBuf> {
    let candidate = std::path::Path::new(name);
    if candidate.components().count() > 1 {
        return is_executable_file(candidate).then(|| candidate.to_path_buf());
    }

    let path = std::env::var_os("PATH")?;
    let extensions = executable_extensions();
    for dir in std::env::split_paths(&path) {
        for ext in &extensions {
            let path = dir.join(format!("{name}{ext}"));
            if is_executable_file(&path) {
                return Some(path);
            }
        }
    }
    None
}

#[cfg(windows)]
pub(crate) fn executable_extensions() -> Vec<String> {
    let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.BAT;.CMD".to_string());
    let mut exts = vec![String::new()];
    exts.extend(pathext.split(';').map(|ext| ext.to_string()));
    exts
}

#[cfg(not(windows))]
pub(crate) fn executable_extensions() -> Vec<String> {
    vec![String::new()]
}

pub(crate) fn is_executable_file(path: &std::path::Path) -> bool {
    path.is_file()
}

#[cfg(test)]
#[path = "tests/agent_launcher_tests.rs"]
mod agent_launcher_tests;

// trace:TASK-1482 | ai:claude
#[cfg(test)]
#[path = "tests/presentation_env_tests.rs"]
mod presentation_env_tests;

// trace:BUG-2212 | ai:claude
#[cfg(test)]
#[path = "tests/bug_2212_agent_ls_namespace_tests.rs"]
mod bug_2212_agent_ls_namespace_tests;

// trace:STORY-4551 | ai:claude
#[cfg(test)]
#[path = "tests/story_4551_agent_list_wait_tests.rs"]
mod story_4551_agent_list_wait_tests;

#[cfg(test)]
#[cfg(unix)]
mod bug_3059 {
    use super::*;

    #[test]
    fn dead_launches_in_json_list() {
        use std::fs;
        let project = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let root = project.path();
        let dir = agent_registry::agents_dir(root);
        fs::create_dir_all(&dir).unwrap();
        fs::write(root.join(".aida/config.toml"), "").unwrap();
        let namespace = agent_registry::current_pid_namespace().unwrap();
        let write_row = |id: &str, source: &str, index: u32, extra: &str| {
            let stamp = format!("2026-01-{:02}T00:00:00Z", index.min(4) + 1);
            let pid = 4194305 + index;
            let record = format!(
            "id='{id}'\nagent_type='codex'\npid={pid}\npid_namespace={namespace}\n\
             started_at='{stamp}'\nlast_active_at='{stamp}'\nworktree_path=''\nsource='{source}'\nname='{id}'\n{extra}"
        );
            fs::write(dir.join(format!("{id}.toml")), record).unwrap();
        };
        let snapshot = || {
            fs::read_dir(&dir)
                .unwrap()
                .map(|entry| {
                    let path = entry.unwrap().path();
                    (path.clone(), fs::read(path).unwrap())
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let list = |args: &[&str]| {
            let before = snapshot();
            let result = std::process::Command::new(crate::test_exec::matching_aida_cli())
                .current_dir(root)
                .env_clear()
                .env("HOME", home.path())
                .env("PATH", "/usr/bin:/bin")
                .args(["agent", "list"])
                .args(args)
                .output()
                .unwrap();
            assert_eq!(snapshot(), before, "{args:?}");
            assert!(result.status.success(), "{result:?}");
            result.stdout
        };

        // Exact stdout from the unchanged program, including the final newline.
        let empty = br#"{"agents":[],"complete":true,"incomplete_reason":null}
"#;
        let older = br#"{"agents":[{"handle":"older","id":"older","last_active_at":"2026-01-01T00:00:00Z","live":false,"pid":4194305,"role":null,"seat":null,"spec":null,"started_at":"2026-01-01T00:00:00Z","worktree":null}],"complete":true,"incomplete_reason":null}
"#;
        let all = ["--all", "--format", "json"];
        assert_eq!(list(&all), empty);
        write_row(
            "older",
            "agent-launcher",
            0,
            "native_session_id='session'\nended_at='2026-01-01T01:00:00Z'\n",
        );
        write_row("newer", "agent-launcher", 1, "");
        write_row("helper", "mcp", 2, "");
        write_row("hook", "session-start-hook", 3, "");
        assert_eq!(list(&["--format", "json"]), empty);
        assert_eq!(list(&["--stale", "--format", "json"]), older);
        assert_eq!(list(&["--ended", "--format", "json"]), older);
        let text = String::from_utf8(list(&["--all", "--format", "human"])).unwrap();
        assert!(
            text.lines()
                .any(|line| line.contains("newer") && line.contains("stale")),
            "{text}"
        );

        let json: Value = serde_json::from_slice(&list(&all)).unwrap();
        assert_eq!(json["complete"], true);
        let rows = json["agents"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "{json}");
        assert_eq!(rows[0]["id"], "older");
        assert_eq!(rows[1]["id"], "newer");
        assert_eq!(rows[1]["live"], false);
        assert_eq!(rows[1].as_object().unwrap().len(), 10);

        let name = "release(v2)";
        assert_eq!(aida_core::work_binding::shell_quote(name), "'release(v2)'");
        write_row(name, "agent-launcher", 4, "");
        let json: Value = serde_json::from_slice(&list(&all)).unwrap();
        assert_eq!(json["agents"].as_array().unwrap().len(), 3);
        assert_eq!(json["agents"][2]["id"], name);
        for index in 5..1003 {
            write_row(&format!("launch-{index}"), "agent-launcher", index, "");
        }
        let json: Value = serde_json::from_slice(&list(&all)).unwrap();
        let rows = json["agents"].as_array().unwrap();
        assert_eq!(rows.len(), 1001);
        assert!(rows.iter().all(|row| row["live"] == false));
    }
}

#[test]
fn story_4483_agent_ls_dispatch() {
    use aida_term::output_format::OutputFormat::{Human, Toon};

    for (ended, pin, env, terminal, expected) in [
        (false, None, None, true, true),
        (false, Some(Toon), None, true, false),
        (false, None, Some("1"), true, false),
        (false, Some(Human), None, true, true),
        (false, None, None, false, false),
        (false, Some(Human), None, false, false),
        (true, None, None, true, false),
    ] {
        assert_eq!(
            use_agent_table(ended, pin, env, terminal),
            expected,
            "ended={ended} pin={pin:?} env={env:?} terminal={terminal}"
        );
    }
}

#[test]
fn story_4483_agent_table() {
    use unicode_width::UnicodeWidthStr;
    let rows = [
        "Ada 101 pts/1 process advisor (none) repo busy (1m) 4s - Planning demo-alpha",
        "Bo 102 pts/2 process product (none) repo idle (2m) 3s - Review demo-beta",
        "Cy 103 pts/3 process advisor (none) repo busy (4m) 2s - Testing demo-gamma",
    ]
    .map(|s| s.split_whitespace().map(String::from).collect());
    let table = |w| agent_table(&rows, Warnings::new(), &[], w);
    assert_eq!(
        table(160).join("\n"),
        "╭────────┬─────┬───────┬─────────┬───────┬────────┬──────┬─────┬──────────┬────────────╮
│ HANDLE │ PID │ TTY   │ ROLE    │ SCOPE │ STATUS │ AGE  │ CPU │ DESC     │ WORKTREE   │
├────────┼─────┼───────┼─────────┼───────┼────────┼──────┼─────┼──────────┼────────────┤
│ Ada    │ 101 │ pts/1 │ advisor │ repo  │ busy   │ (1m) │ 4s  │ Planning │ demo-alpha │
│ Bo     │ 102 │ pts/2 │ product │ repo  │ idle   │ (2m) │ 3s  │ Review   │ demo-beta  │
│ Cy     │ 103 │ pts/3 │ advisor │ repo  │ busy   │ (4m) │ 2s  │ Testing  │ demo-gamma │
╰────────┴─────┴───────┴─────────┴───────┴────────┴──────┴─────┴──────────┴────────────╯"
    );
    assert_eq!(
        table(80).join("\n"),
        "╭────────┬─────┬─────────┬───────┬────────┬──────┬─────┬──────────┬────────────╮
│ HANDLE │ PID │ ROLE    │ SCOPE │ STATUS │ AGE  │ CPU │ DESC     │ WORKTREE   │
├────────┼─────┼─────────┼───────┼────────┼──────┼─────┼──────────┼────────────┤
│ Ada    │ 101 │ advisor │ repo  │ busy   │ (1m) │ 4s  │ Planning │ demo-alpha │
│ Bo     │ 102 │ product │ repo  │ idle   │ (2m) │ 3s  │ Review   │ demo-beta  │
│ Cy     │ 103 │ advisor │ repo  │ busy   │ (4m) │ 2s  │ Testing  │ demo-gamma │
╰────────┴─────┴─────────┴───────┴────────┴──────┴─────┴──────────┴────────────╯"
    );
    for width in 0..=200 {
        let lines = table(width);
        assert!(lines.iter().all(|line| line.width() <= width));
        assert_eq!(lines[0].starts_with('╭'), width >= 28, "width {width}");
    }
    let full = [vec!["abcdefgh".to_string(); 13]];
    let drops = "TTY WORKTREE CPU SCOPE DESC KIND WAKE SPEC AGE";
    for (i, title) in drops.split_whitespace().enumerate() {
        let lines = agent_table(&full, Warnings::new(), &[], 1 + (12 - i) * 11);
        assert!(!lines[1].contains(title));
        assert_eq!(lines[1].matches('│').count(), 13 - i);
    }
    let mut notes = Warnings::new();
    for handle in ["Ada", "Bo"] {
        add_note(&mut notes, "  ⚠ advisor unreachable: timeout", handle);
    }
    let lines = agent_table(&rows, notes, &[], 100);
    assert_eq!(lines[..7], table(160));
    assert_eq!(table(27)[0], "HANDLE: Ada");
    assert_eq!(lines[7..], ["⚠ advisor unreachable: timeout: Ada, Bo"]);
    assert_eq!(pipe_row(&TITLES, ""), "HANDLE                         PID        TTY                  KIND     ROLE        SPEC         SCOPE              STATUS AGE      CPU      WAKE           DESC                     WORKTREE");
    assert_eq!(pipe_row(&rows[0], "  seat:advisor"), "Ada                            101        pts/1                process  advisor     (none)       repo               busy   (1m)     4s       -              Planning                 demo-alpha  seat:advisor");
}
