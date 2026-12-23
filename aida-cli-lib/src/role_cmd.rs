//! `aida role` command cluster — the role show/enter/end/list/add/repair/
//! delete/scaffold/scope/prompt handlers plus their role-command-exclusive
//! helpers (interactive picker entry, the eval-payload emitter).
//!
//! Extracted verbatim from main.rs (SPIKE-78 — pure movement, no behavior
//! change). Shared role machinery — the role-file layer (`load_role`,
//! `save_role_at`, `role_save_path`, `list_roles`, `parse_role_lenient`),
//! `resolve_role_name`, `active_role_scope`, `canonical_role_name`,
//! `record_role_activity`, the shared picker (`pick_role_with_header`,
//! `format_role_picker_option`, `RolePickerRow`), and `sh_single_quote` /
//! `eval_subcommand_hint` — stay in main.rs and are reached via `crate::`.

use crate::{
    build_display_id_lookup, canonical_role_name, current_user_id, eval_subcommand_hint,
    global_role_file, human_audit, humanize_relative, list_roles, load_role,
    load_role_with_warnings, non_interactive_confirm, parse_role_lenient, pick_role_with_header,
    project_role_file, resolve_role_name, role_save_path, save_role_at, scaffold_starter_roles,
    session, sh_single_quote, statusline_project_root, truncate, RoleCommand, RolePromptCommand,
    RoleScopeCommand, RoleState, StakeholderAction, STARTER_ROLES,
};
use aida_core::Storage;
use anyhow::Context;
use anyhow::Result;
use colored::Colorize;
use std::io::IsTerminal;

// trace:STORY-1728 | ai:claude
#[path = "role_cmd_args.rs"]
pub(crate) mod role_cmd_args;
pub(crate) use role_cmd_args::*;

pub(crate) fn handle_role_command(cmd: &RoleCommand) -> Result<()> {
    // The hook path must not initialize storage or statusline/cache context.
    // trace:BUG-2014 | ai:codex
    // trace:TASK-1744 | ai:antigravity
    if let RoleCommand::ExpiryNotice { client } = cmd {
        return crate::grant_expiry_notice::handle(client);
    }
    let project_root = statusline_project_root();
    match cmd {
        RoleCommand::Enter {
            name,
            cd,
            no_resume,
            no_title,
            delegate_seats,
            no_delegate,
            ttl,
            bind_pid,
        } => handle_role_enter(
            &project_root,
            name.as_deref(),
            *cd,
            *no_resume,
            *no_title,
            delegate_seats,
            *no_delegate,
            ttl.as_deref(),
            *bind_pid,
        ),
        RoleCommand::Add {
            name,
            purpose,
            global,
        } => handle_role_add(&project_root, name, purpose.as_deref(), *global),
        RoleCommand::List => handle_role_list(&project_root),
        RoleCommand::Show { name } => handle_role_show(&project_root, name.as_deref()),
        RoleCommand::Repair { name } => handle_role_repair(&project_root, name.as_deref()),
        RoleCommand::Active => handle_role_active(),
        RoleCommand::Current {
            check,
            probe_seat,
            expect,
            expect_role_instance,
            expect_context_sha256,
        } => {
            if *probe_seat {
                handle_role_seat_probe(
                    expect.as_deref().unwrap_or_default(),
                    expect_role_instance.as_deref(),
                    expect_context_sha256.as_deref(),
                )
            } else {
                handle_role_current(*check)
            }
        }
        RoleCommand::RenewParent(args) => crate::role_renew_parent::handle(&project_root, args),
        RoleCommand::Expiry {
            warn_within,
            refuse_within,
        } => handle_role_expiry(&project_root, warn_within, refuse_within.as_deref()),
        RoleCommand::Status { json } => handle_role_status(&project_root, *json),
        RoleCommand::AdoptKey { id } => handle_role_adopt_key(id),
        RoleCommand::ExpiryNotice { .. } => unreachable!("notice dispatches before role setup"),
        RoleCommand::End => handle_role_end(),
        RoleCommand::Delete { name, yes } => handle_role_delete(&project_root, name, *yes),
        RoleCommand::Scaffold => handle_role_scaffold(),
        RoleCommand::Scope(scope_cmd) => handle_role_scope(&project_root, scope_cmd),
        RoleCommand::Prompt(prompt_cmd) => handle_role_prompt(&project_root, prompt_cmd),
    }
}

// trace:TASK-1-022 | ai:claude
fn handle_role_prompt(project_root: &std::path::Path, cmd: &RolePromptCommand) -> Result<()> {
    match cmd {
        RolePromptCommand::Set {
            name,
            content,
            content_flag,
            stdin,
        } => {
            let role_name = resolve_role_name(name.as_deref())?;
            let (mut state, path) = load_role(project_root, &role_name)?;

            let text = if *stdin {
                use std::io::Read;
                let mut buf = String::new();
                std::io::stdin().read_to_string(&mut buf)?;
                buf.trim_end().to_string()
            } else if let Some(c) = content_flag.as_deref().or(content.as_deref()) {
                c.to_string()
            } else {
                anyhow::bail!(
                    "No content given. Pass it as a positional argument, via --content, \
                     or pipe with --stdin."
                );
            };

            if text.trim().is_empty() {
                anyhow::bail!(
                    "Empty addendum. Use `aida role prompt clear` to remove an existing one."
                );
            }
            state.system_prompt = Some(text);
            save_role_at(&state, &path)?;
            print_role_prompt(&state);
        }
        RolePromptCommand::Show { name } => {
            let role_name = resolve_role_name(name.as_deref())?;
            let (state, _) = load_role(project_root, &role_name)?;
            print_role_prompt(&state);
        }
        RolePromptCommand::Clear { name } => {
            let role_name = resolve_role_name(name.as_deref())?;
            let (mut state, path) = load_role(project_root, &role_name)?;
            state.system_prompt = None;
            save_role_at(&state, &path)?;
            println!("Role: {}", state.name.cyan());
            println!("  {}", "Addendum cleared.".dimmed());
        }
    }
    Ok(())
}

fn print_role_prompt(state: &RoleState) {
    println!("Role: {}", state.name.cyan());
    match &state.system_prompt {
        None => println!("  {}", "No system-prompt addendum set.".dimmed()),
        Some(text) => {
            println!("  {} ({} chars):", "Addendum".bold(), text.len());
            for line in text.lines() {
                println!("    {}", line);
            }
        }
    }
}

fn handle_role_scope(project_root: &std::path::Path, cmd: &RoleScopeCommand) -> Result<()> {
    match cmd {
        RoleScopeCommand::Set { name, tags, status } => {
            if tags.is_none() && status.is_none() {
                anyhow::bail!(
                    "At least one of --tags or --status is required.\n\
                     Use `aida role scope clear` to remove an existing scope."
                );
            }
            let role_name = resolve_role_name(name.as_deref())?;
            let (mut state, path) = load_role(project_root, &role_name)?;
            if let Some(t) = tags {
                state.scope_tags = t
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
            if let Some(s) = status {
                state.scope_status = Some(s.clone());
            }
            save_role_at(&state, &path)?;
            print_role_scope(&state);
        }
        RoleScopeCommand::Show { name } => {
            let role_name = resolve_role_name(name.as_deref())?;
            let (state, _) = load_role(project_root, &role_name)?;
            print_role_scope(&state);
        }
        RoleScopeCommand::Clear { name, tags, status } => {
            let role_name = resolve_role_name(name.as_deref())?;
            let (mut state, path) = load_role(project_root, &role_name)?;
            // No flags = clear everything; otherwise clear only the specified field(s).
            let clear_all = !*tags && !*status;
            if clear_all || *tags {
                state.scope_tags.clear();
            }
            if clear_all || *status {
                state.scope_status = None;
            }
            save_role_at(&state, &path)?;
            print_role_scope(&state);
        }
    }
    Ok(())
}

fn print_role_scope(state: &RoleState) {
    println!("{} {}", "Role:".bold(), state.name.cyan());
    if state.scope_tags.is_empty() && state.scope_status.is_none() {
        println!("  {}", "No scope filters set.".dimmed());
        return;
    }
    if !state.scope_tags.is_empty() {
        println!("  {}: {}", "tags".bold(), state.scope_tags.join(", "));
    }
    if let Some(s) = &state.scope_status {
        println!("  {}: {}", "status".bold(), s);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DelegationOrigin {
    Explicit,
    ExplicitNone,
    Default(crate::gate::seat_authority::CapSource),
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-1112 | ai:antigravity
fn resolve_role_enter_delegations(
    project_root: &std::path::Path,
    seat: &str,
    explicit_seats: &[String],
    no_delegate: bool,
) -> (Vec<String>, DelegationOrigin) {
    if no_delegate {
        return (Vec::new(), DelegationOrigin::ExplicitNone);
    }
    if !explicit_seats.is_empty() {
        return (explicit_seats.to_vec(), DelegationOrigin::Explicit);
    }
    let resolved =
        crate::gate::seat_authority::resolve_default_delegations_for_user(project_root, seat);
    (resolved.seats, DelegationOrigin::Default(resolved.source))
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-1112 | ai:antigravity
fn format_grant_summary(
    grant: &crate::gate::seat_authority::SeatGrant,
    origin: DelegationOrigin,
) -> String {
    let dur_str = crate::gate::seat_authority::format_ttl(grant.expires_at - grant.issued_at);
    let expires = grant.expires_at.format("%Y-%m-%d %H:%M UTC");
    let delegating = if grant.delegable_seats.is_empty() {
        "none".to_string()
    } else {
        let joined = grant.delegable_seats.join(", ");
        match origin {
            DelegationOrigin::Explicit => joined,
            DelegationOrigin::ExplicitNone => "none".to_string(),
            DelegationOrigin::Default(crate::gate::seat_authority::CapSource::Default) => {
                format!("{joined} (default)")
            }
            DelegationOrigin::Default(crate::gate::seat_authority::CapSource::Global) => {
                format!("{joined} (global config)")
            }
            DelegationOrigin::Default(crate::gate::seat_authority::CapSource::Project) => {
                format!("{joined} (project config)")
            }
        }
    };
    format!("grant expires {expires} ({dur_str}) · delegating: {delegating}")
}

#[allow(clippy::too_many_arguments)]
fn handle_role_enter(
    project_root: &std::path::Path,
    name: Option<&str>,
    cd: bool,
    no_resume: bool,
    no_title: bool,
    delegate_seats: &[String],
    no_delegate: bool,
    ttl: Option<&str>,
    bind_pid: Option<u32>,
) -> Result<()> {
    // trace:TASK-1787 | ai:antigravity
    let requested_ttl = crate::gate::seat_authority::parse_ttl(project_root, ttl)?;

    // BUG-1196: stakeholder personas are shell identities, not persisted role
    // files or build seats.  Handle an explicit persona before role lookup so
    // it has the same outcome as choosing that tagged row in the picker.
    // trace:BUG-1196 | ai:codex
    if let Some(persona) = name.and_then(stakeholder_persona_name) {
        let (final_delegate_seats, delegation_origin) =
            resolve_role_enter_delegations(project_root, persona, delegate_seats, no_delegate);
        let grant = crate::gate::seat_authority::issue_direct(
            project_root,
            persona,
            final_delegate_seats,
            requested_ttl,
            bind_pid,
        )?;
        eprintln!("{}", format_grant_summary(&grant, delegation_origin));
        if bind_pid.is_some() {
            emit_bound_grant_eval(&grant);
            return Ok(());
        }
        crate::gate::seat_authority::revoke_current()?;
        emit_persona_enter_eval(
            project_root,
            persona,
            &grant.id,
            grant.key_secret.as_deref(),
        );
        return Ok(());
    }

    // TASK-644: resolve the role name. When the name is omitted, or names a
    // role that doesn't exist, fall back to an interactive picker — but ONLY
    // when stdin is a TTY. The primary caller is `eval "$(aida role enter)"`,
    // so stdout is a captured pipe; gate on stdin, draw to /dev/tty (stderr
    // fallback), and keep stdout carrying nothing but the eval payload.
    let resolved = match name {
        Some(n) if load_role(project_root, n).is_ok() => n.to_string(),
        explicit => {
            if std::io::stdin().is_terminal() {
                match pick_role_interactively(project_root, explicit)? {
                    Some(chosen) => {
                        if let Some(persona) = stakeholder_persona_name(&chosen) {
                            let (final_delegate_seats, delegation_origin) =
                                resolve_role_enter_delegations(
                                    project_root,
                                    persona,
                                    delegate_seats,
                                    no_delegate,
                                );
                            let grant = crate::gate::seat_authority::issue_direct(
                                project_root,
                                persona,
                                final_delegate_seats,
                                requested_ttl,
                                bind_pid,
                            )?;
                            eprintln!("{}", format_grant_summary(&grant, delegation_origin));
                            if bind_pid.is_some() {
                                emit_bound_grant_eval(&grant);
                                return Ok(());
                            }
                            crate::gate::seat_authority::revoke_current()?;
                            emit_persona_enter_eval(
                                project_root,
                                persona,
                                &grant.id,
                                grant.key_secret.as_deref(),
                            );
                            return Ok(());
                        }
                        chosen
                    }
                    None => return Ok(()), // cancelled — stdout stays empty, eval is a no-op
                }
            } else {
                // Non-interactive: preserve the deterministic error + exit code.
                let n = explicit.unwrap_or("");
                if n.is_empty() {
                    anyhow::bail!(
                        "No role name given and stdin is not a terminal.\n\
                         Pass a name (`aida role enter <name>`) or run interactively.\n\
                         See available roles with: `aida role list`"
                    );
                }
                anyhow::bail!(
                    "No such role: {}\n\
                     Create it with: `aida role add {}`\n\
                     See available roles with: `aida role list`",
                    n,
                    n
                );
            }
        }
    };
    // trace:TASK-1594 | ai:claude
    let (mut state, _) = load_role(project_root, &resolved).map_err(|_| {
        anyhow::anyhow!(
            "No such role: {}
\
             Create it with: `aida role add {}`
\
             See available roles with: `aida role list`",
            resolved,
            resolved
        )
    })?;

    let seat_name = canonical_role_name(&resolved);
    let (final_delegate_seats, delegation_origin) =
        resolve_role_enter_delegations(project_root, &seat_name, delegate_seats, no_delegate);

    let grant = crate::gate::seat_authority::issue_direct(
        project_root,
        &seat_name,
        final_delegate_seats,
        requested_ttl,
        bind_pid,
    )?;
    eprintln!("{}", format_grant_summary(&grant, delegation_origin));
    // BUG-1934: a grant bound to another session leaves this shell's role
    // and grant untouched. trace:BUG-1934 | ai:claude
    if bind_pid.is_some() {
        emit_bound_grant_eval(&grant);
        return Ok(());
    }
    crate::gate::seat_authority::revoke_current()?;
    state.last_active_at = chrono::Utc::now();
    state.working_directory = std::env::current_dir().ok();
    let save_path = role_save_path(project_root, &state)?;
    save_role_at(&state, &save_path)?;
    let registry_entry = crate::agent_registry::register_role_enter_agent(
        project_root,
        &state.name,
        state
            .working_directory
            .clone()
            .unwrap_or_else(|| project_root.to_path_buf()),
    )?;
    // STORY-768: entering the advisor seat under tmux registers this pane so
    // `aida human audit --inject` can send-keys the reconcile pass here even
    // when the advisor is idle. Idempotent; a no-op (and never an error) when
    // TMUX_PANE is unset, so a non-tmux `role enter advisor` is unaffected.
    // trace:STORY-768 | ai:claude
    if canonical_role_name(&resolved) == "advisor" {
        let _ = human_audit::register_pane_from_env(project_root);
    }
    let resume = pick_recent_session_for_role(project_root, &state.name, no_resume)?;
    emit_role_enter_eval(
        project_root,
        &state,
        cd,
        /* was_existing */ true,
        resume,
        no_title,
        Some(&registry_entry),
        Some(&grant.id),
        grant.key_secret.as_deref(),
    );
    Ok(())
}

/// BUG-1934: `role enter --bind-pid` output. Eval'd like every enter, but it
/// changes nothing in this shell: it only says which process the grant is
/// bound to and the id that session exports.
// trace:BUG-1934 | ai:claude
fn emit_bound_grant_eval(grant: &crate::gate::seat_authority::SeatGrant) {
    let _eval = crate::shell_eval::EvalBlock::open();
    let bound_to = crate::gate::seat_authority::describe_binding(&grant.binding);
    println!(
        "# aida role enter --bind-pid — {} grant bound to {}; this shell is unchanged",
        eval_comment_text(&grant.seat),
        eval_comment_text(&bound_to)
    );
    println!(
        "echo '{} Issued a {} grant bound to {}. In that session: export {}={}'",
        crate::glyph(crate::glyphs::Glyph::Check),
        sh_single_quote(&grant.seat),
        sh_single_quote(&bound_to),
        crate::gate::seat_authority::GRANT_ENV,
        sh_single_quote(&grant.id)
    );
}

fn stakeholder_persona_name(name: &str) -> Option<&'static str> {
    if name.eq_ignore_ascii_case("guest") {
        Some("guest")
    } else if name.eq_ignore_ascii_case("requester") {
        Some("requester")
    } else {
        None
    }
}

/// Activate a least-privilege stakeholder persona in the calling shell without
/// creating/loading a role file, registering a build seat, or acquiring a
/// lease. The informational line remains shell code for compatibility with
/// wrappers that predate the dedicated eval channel.
/// Keep a free-text value on one line inside an eval'd `# …` comment: a
/// newline would end the comment and turn the rest into shell code.
// trace:BUG-1624 | ai:claude
fn eval_comment_text(value: &str) -> String {
    value.replace(['\n', '\r'], " ")
}

fn emit_persona_enter_eval(
    project_root: &std::path::Path,
    persona: &str,
    grant_id: &str,
    key_secret: Option<&str>,
) {
    let _eval = crate::shell_eval::EvalBlock::open();
    // Every value is quoted: this block is eval'd by the caller's shell.
    // trace:BUG-1624 | ai:claude
    println!(
        "# aida role enter — {} (stakeholder persona)",
        eval_comment_text(persona)
    );
    println!("export AIDA_SESSION_ROLE='{}'", sh_single_quote(persona));
    // trace:TASK-1752 | ai:claude
    println!(
        "export {}='{}'",
        crate::gate::seat_authority::GRANT_ENV,
        sh_single_quote(grant_id)
    );
    // trace:BUG-1934 | ai:claude
    for line in adopt_key_eval_lines(grant_id, key_secret) {
        println!("{line}");
    }
    println!("unset AIDA_SESSION_PURPOSE");
    println!(
        "export AIDA_SESSION_PROJECT='{}'",
        sh_single_quote(&project_root.display().to_string())
    );
    println!(
        "echo '{} Entered stakeholder persona: {} — least-privilege; not a build seat'",
        crate::glyph(crate::glyphs::Glyph::Check),
        sh_single_quote(persona)
    );
}

/// STORY-821: after a successful interactive role-enter, offer to resume a
/// recent Claude or Codex conversation whose parsed AIDA role matches the
/// entered role. The picker writes to stderr, leaving stdout as eval-only
/// shell payload. Returns the resume command line to emit
/// ([`role_resume_shell_line`]).
// trace:STORY-821 | ai:codex
// trace:BUG-2386 | ai:claude
fn pick_recent_session_for_role(
    project_root: &std::path::Path,
    role: &str,
    no_resume: bool,
) -> Result<Option<String>> {
    if no_resume || !role_resume_prompt_enabled(project_root) {
        return Ok(None);
    }
    if std::env::var("AIDA_HEADLESS").as_deref() == Ok("1") {
        return Ok(None);
    }
    if !(std::io::stdin().is_terminal() && std::io::stderr().is_terminal()) {
        return Ok(None);
    }

    let mut sessions = session::list_role_sessions(role, 8).unwrap_or_default();
    sessions.retain(|s| role_resume_shell_line(&s.agent, &s.id).is_some());
    // STORY-2254: never offer to resume into a scope a detached launch
    // attempt holds; the check runs inside the admission lock.
    // trace:STORY-2254 | ai:claude
    sessions.retain(|s| {
        let Some(spec) = s.spec.as_deref().filter(|spec| !spec.trim().is_empty()) else {
            return true;
        };
        match crate::agent_launch::codex_bg_receipt::scope_entry_blocker(project_root, role, spec) {
            Some(blocker) => {
                eprintln!("  not offering session {}: {blocker}", s.id);
                false
            }
            None => true,
        }
    });
    if sessions.is_empty() {
        return Ok(None);
    }

    let fresh_label = "○  start fresh / do nothing".to_string();
    let mut labels = vec![fresh_label.clone()];
    labels.extend(
        sessions
            .iter()
            .map(session::format_role_resume_session_line),
    );
    let prompt = format!(
        "{} recent session(s) for role `{}` — resume one?",
        sessions.len(),
        role
    );
    let pick = match crate::prompt_select::select(&prompt, labels.clone())
        .with_help_message("arrows to move, type to filter, Enter to choose, Esc to skip")
        .prompt()
    {
        Ok(pick) => pick,
        Err(inquire::InquireError::OperationCanceled)
        | Err(inquire::InquireError::OperationInterrupted) => return Ok(None),
        Err(e) => return Err(anyhow::anyhow!("role resume picker failed: {e}")),
    };
    if pick == fresh_label {
        return Ok(None);
    }
    let idx = labels
        .iter()
        .position(|l| l == &pick)
        .map(|p| p.saturating_sub(1))
        .unwrap_or(0);
    Ok(role_resume_shell_line(
        &sessions[idx].agent,
        &sessions[idx].id,
    ))
}

/// BUG-2386: the eval line that resumes a picked role session on the vendor
/// that recorded it: `claude --resume '<id>'`, or for Codex `aida session
/// resume '<id>'`, which resolves the seat's posture and containment (and
/// refuses under a contained parent that has not opted Codex in) instead of
/// running bare `codex resume` on Codex's default posture. A vendor with no
/// resume command (agy) offers nothing.
// trace:BUG-2386 | ai:claude
pub(crate) fn role_resume_shell_line(agent: &str, id: &str) -> Option<String> {
    let id = sh_single_quote(id);
    match agent {
        "claude" => Some(format!("claude --resume '{id}'")),
        "codex" => Some(format!("aida session resume '{id}'")),
        _ => None,
    }
}

fn role_resume_prompt_enabled(project_root: &std::path::Path) -> bool {
    role_resume_prompt_enabled_from(
        &std::fs::read_to_string(project_root.join(".aida").join("config.toml"))
            .unwrap_or_default(),
    )
}

fn role_resume_prompt_enabled_from(content: &str) -> bool {
    let Ok(value) = content.parse::<toml::Value>() else {
        return true;
    };
    value
        .get("role")
        .and_then(|role| role.get("resume_prompt"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

/// TASK-644: interactive role picker for `aida role enter` (no name / unknown
/// name on a TTY). Renders the list and reads the selection over `/dev/tty`
/// (falling back to stderr+stdin) so stdout stays clean for the eval payload.
/// Returns `Ok(Some(name))` on selection, `Ok(None)` if the user cancels.
fn pick_role_interactively(
    project_root: &std::path::Path,
    unknown: Option<&str>,
) -> Result<Option<String>> {
    let header = match unknown.filter(|u| !u.is_empty()) {
        Some(u) => format!("No such role: {} — pick one of the existing roles:", u),
        None => "Select a role to enter:".to_string(),
    };
    // role-enter marks the *active* shell role; no spawn-default to highlight.
    pick_role_with_header(project_root, &header, None, None)
}

pub(crate) fn handle_role_add(
    project_root: &std::path::Path,
    name: &str,
    purpose: Option<&str>,
    global: bool,
) -> Result<()> {
    // trace:BUG-2839 | ai:claude
    if aida_core::mailbox::is_session_key(name) {
        anyhow::bail!("role name '{name}' is reserved: `session:` followed by 64 hex digits is a session's private mail address");
    }
    if let Ok((existing, path)) = load_role(project_root, name) {
        // trace:TASK-667 — emit the wrapper-correct enter form.
        anyhow::bail!(
            "Role '{}' already exists at {}.\n\
             Resume it with: `{}`\n\
             See its details with: `aida role show {}`\n\
             ({})",
            name,
            path.display(),
            eval_subcommand_hint(&format!("role enter {name}")),
            name,
            if existing.global {
                "currently a global role"
            } else {
                "currently a project role"
            }
        );
    }
    let state = RoleState {
        name: name.to_string(),
        purpose: purpose.map(String::from),
        created_at: chrono::Utc::now(),
        last_active_at: chrono::Utc::now(),
        working_directory: std::env::current_dir().ok(),
        notes: None,
        global,
        activity: Vec::new(),
        scope_tags: Vec::new(),
        scope_status: None,
        system_prompt: None,
        launch_prompt: None,
        launch_prompt_spec: None,
    };
    // ADR-66: a role record is a label; only the seat GRANT carries
    // authority, and minting one requires a controlling TTY plus a roster
    // ceiling that allows the seat. When issuance is unavailable (headless
    // caller, or a custom label outside the roster), still create the record
    // and enter it label-only — the emitted hint confers no authority, and
    // `aida role enter <seat>` at a human TTY remains the issuance path.
    // trace:STORY-1473 | ai:claude
    let grant_id = match crate::gate::seat_authority::issue_direct(
        project_root,
        &canonical_role_name(name),
        Vec::new(),
        None,
        None,
    ) {
        Ok(issued) => {
            crate::gate::seat_authority::revoke_current()?;
            Some(issued)
        }
        Err(reason) => {
            eprintln!("note: no seat grant issued ({reason}); the role is a label without authority. Enter it at an interactive TTY to establish the seat.");
            None
        }
    };
    let save_path = role_save_path(project_root, &state)?;
    save_role_at(&state, &save_path)?;
    emit_role_enter_eval(
        project_root,
        &state,
        /* cd */ false,
        /* was_existing */ false,
        None,
        /* no_title */ false,
        None,
        grant_id.as_ref().map(|g| g.id.as_str()),
        grant_id.as_ref().and_then(|g| g.key_secret.as_deref()),
    );
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RoleRequirementDisplay {
    display_id: String,
    title: String,
}

fn open_role_enter_cache(project_root: &std::path::Path) -> Option<rusqlite::Connection> {
    let cache_path = aida_core::db::migrated_project_cache_path(project_root);
    if !cache_path.exists() {
        return None;
    }
    rusqlite::Connection::open_with_flags(cache_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .ok()
}

// BUG-840: role-enter decoration must use targeted cache reads only. The cache
// is rebuildable/best-effort, so schema/read errors intentionally collapse to
// None instead of rebuilding or scanning the YAML store.
// trace:BUG-840 | ai:codex
fn lookup_role_requirement_by_uuid(
    conn: &rusqlite::Connection,
    uuid: uuid::Uuid,
) -> Option<RoleRequirementDisplay> {
    conn.query_row(
        "SELECT COALESCE(agreed_id, spec_id, ''), title \
         FROM requirements_cache WHERE id = ?1",
        [uuid.to_string()],
        |row| {
            Ok(RoleRequirementDisplay {
                display_id: row.get::<_, String>(0)?,
                title: row.get::<_, String>(1)?,
            })
        },
    )
    .ok()
    .filter(|r| !r.display_id.is_empty())
}

fn lookup_role_requirement_by_key(
    conn: &rusqlite::Connection,
    key: &str,
) -> Option<RoleRequirementDisplay> {
    conn.query_row(
        "SELECT COALESCE(agreed_id, spec_id, ''), title \
         FROM requirements_cache \
         WHERE spec_id = ?1 COLLATE NOCASE OR agreed_id = ?1 COLLATE NOCASE \
         LIMIT 1",
        [key],
        |row| {
            Ok(RoleRequirementDisplay {
                display_id: row.get::<_, String>(0)?,
                title: row.get::<_, String>(1)?,
            })
        },
    )
    .ok()
    .filter(|r| !r.display_id.is_empty())
}

fn emit_role_enter_eval(
    project_root: &std::path::Path,
    state: &RoleState,
    cd: bool,
    was_existing: bool,
    resume_command: Option<String>,
    no_title: bool,
    registry_entry: Option<&crate::agent_registry::AgentRegistryEntry>,
    grant_id: Option<&str>,
    key_secret: Option<&str>,
) {
    // Emit shell code for eval. The `aida()` shell wrapper installed by
    // `aida dev shell-init --install` automatically eval's our stdout for
    // role enter / dev activate / etc., so direct invocation Just Works in
    // an interactive shell. Scripts can still pipe to `eval "$(...)"`.
    //
    // TASK-1171: everything this function prints is SHELL, so the whole body
    // sits inside one marked block. (The human lines below are deliberately
    // still `echo '…'` INSIDE the payload rather than plain stdout — a wrapper
    // that predates the dedicated channel evals whole stdout, so moving them
    // out would break on exactly the shells this negotiation protects.)
    // trace:TASK-1171 | ai:claude
    let _eval = crate::shell_eval::EvalBlock::open();
    let cwd = state
        .working_directory
        .as_deref()
        .unwrap_or(project_root)
        .display()
        .to_string();
    // Role names, paths and purpose come from role config and the CLI;
    // every value in this eval'd block is single-quoted (or kept to one
    // comment line). trace:BUG-1624 | ai:claude
    println!("# aida role enter — {}", eval_comment_text(&state.name));
    // Strip ALL `(role:NAME) ` prefixes from PS1, regardless of which role
    // is currently in AIDA_SESSION_ROLE. The earlier single-pattern strip
    // (keyed off AIDA_SESSION_ROLE) leaked prefixes whenever the env var
    // went stale: a subshell that didn't inherit the var, a manual unset,
    // or a `role end` that fired without `role enter` having matched —
    // each leaves an orphan `(role:foo) ` in PS1 that the next `role enter`
    // wouldn't see. The loop walks PS1, extracts each `(role:NAME)` token,
    // and strips it globally. trace:BUG-60 | ai:claude
    println!("if [ -n \"${{PS1+x}}\" ]; then");
    println!("    while case \"$PS1\" in *'(role:'*') '*) true;; *) false;; esac; do");
    println!("        _aida_old_ps1=\"$PS1\"");
    println!("        _aida_after=\"${{PS1#*'(role:'}}\"");
    println!("        _aida_name=\"${{_aida_after%%') '*}}\"");
    println!("        PS1=\"${{PS1//'(role:'$_aida_name') '/}}\"");
    println!("        [ \"$PS1\" = \"$_aida_old_ps1\" ] && break");
    println!("    done");
    println!("    unset _aida_old_ps1 _aida_after _aida_name");
    println!("fi");
    println!(
        "export AIDA_SESSION_ROLE='{}'",
        sh_single_quote(&state.name)
    );
    // ADR-66: the grant handle is the seat; the role env above is only a
    // display/routing hint. A label-only enter (no grant) must also shed any
    // stale grant so the shell cannot keep a previous seat's authority under
    // the new label. trace:STORY-1473 | ai:claude
    match grant_id {
        // trace:TASK-1752 | ai:claude
        Some(grant_id) => {
            println!(
                "export {}='{}'",
                crate::gate::seat_authority::GRANT_ENV,
                sh_single_quote(grant_id)
            );
            // trace:BUG-1934 | ai:claude
            for line in adopt_key_eval_lines(grant_id, key_secret) {
                println!("{line}");
            }
        }
        None => println!("unset {}", crate::gate::seat_authority::GRANT_ENV),
    }
    if let Some(p) = &state.purpose {
        println!("export AIDA_SESSION_PURPOSE='{}'", sh_single_quote(p));
    } else {
        println!("unset AIDA_SESSION_PURPOSE");
    }
    println!(
        "export AIDA_SESSION_PROJECT='{}'",
        sh_single_quote(&project_root.display().to_string())
    );
    if let Some(title) = role_enter_launch_title(project_root, state, no_title, registry_entry) {
        println!("printf '\\033]2;%s\\007' '{}'", sh_single_quote(&title));
    }
    println!("if [ -n \"${{PS1+x}}\" ]; then");
    println!(
        "    export PS1='(role:{}) '\"$PS1\"",
        sh_single_quote(&state.name)
    );
    println!("fi");
    if cd {
        println!("cd '{}'", sh_single_quote(&cwd));
    }
    let verb = if was_existing {
        "Resumed"
    } else {
        "Created and entered"
    };
    let scope = if state.global { " [global]" } else { "" };
    // Escape name + purpose: both are free-text and the echo is eval'd.
    // verb + scope are fixed literals. trace:BUG-427 | ai:claude
    let purpose_suffix = state
        .purpose
        .as_ref()
        .map(|p| format!(" — {}", p))
        .unwrap_or_default();
    println!(
        "echo '{} {} role: {}{}{}'",
        crate::glyph(crate::glyphs::Glyph::Check),
        verb,
        sh_single_quote(&state.name),
        scope,
        sh_single_quote(&purpose_suffix)
    );
    // TASK-48 / TASK-49: read the queue YAML (cheap) and resolve the handful of
    // decorative titles/display ids through the read-only cache. Failures are
    // silent — falls back to bare ids so entering a role never blocks on a full
    // orphan-store scan or cache rebuild. trace:TASK-48 trace:BUG-840 | ai:codex
    let store_path = project_root.join(".aida-store");
    let queue_for_role: Vec<aida_core::QueueEntry> = if store_path.exists() {
        let storage = Storage::new(store_path);
        // BUG-89: route through the canonical helper so the role-show
        // queue head matches what `aida queue list` would show in the
        // same shell (previously this path skipped the USERNAME
        // fallback). trace:BUG-89 | ai:claude
        let user_id = current_user_id(None);
        let queue_for_role = storage
            .queue_list(&user_id, /* include_completed */ false)
            .map(|entries| {
                entries
                    .into_iter()
                    // TASK-586: a `dialog`-routed item matches the advisor role.
                    .filter(|e| {
                        e.for_role.as_deref().map(canonical_role_name).as_deref()
                            == Some(state.name.as_str())
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        queue_for_role
    } else {
        Vec::new()
    };
    let role_cache = open_role_enter_cache(project_root);

    // TASK-48: queue head, capped at 5, with a "+N more" hint when the
    // role queue is deeper. Empty case still renders so the absence
    // itself is signal. trace:TASK-48 | ai:claude
    if was_existing {
        let total = queue_for_role.len();
        let show_n = total.min(5);
        if total == 0 {
            println!("echo ''");
            println!("echo '  Queued for this role: (empty)'");
        } else {
            println!("echo ''");
            println!("echo '  Queued for this role ({}):'", total);
            for entry in queue_for_role.iter().take(show_n) {
                // BUG-83: prefer agreed_id (short merge-gated id) over
                // spec_id so this section stops drifting from `aida queue
                // list` / `aida queue next`. trace:BUG-83 | ai:claude
                let (display_id, title) = role_cache
                    .as_ref()
                    .and_then(|c| lookup_role_requirement_by_uuid(c, entry.requirement_id))
                    .map(|r| (r.display_id, truncate(&r.title, 60).to_string()))
                    .unwrap_or_else(|| (entry.requirement_id.to_string(), String::new()));
                println!("echo '    {:<12} {}'", display_id, sh_single_quote(&title));
            }
            if total > show_n {
                let remaining = total - show_n;
                println!(
                    "echo '    … and {} more (run `aida queue list`)'",
                    remaining
                );
            }
        }
    }

    // Surface what the user was last working on under this role —
    // makes "resume" feel like a real session, not just a label switch.
    // TASK-49: add titles alongside spec_ids in the activity rows.
    // trace:TASK-49 | ai:claude
    if was_existing && !state.activity.is_empty() {
        println!("echo ''");
        println!("echo '  Last touched while in this role:'");
        for entry in state.activity.iter().take(5) {
            let when = humanize_relative(entry.at);
            // BUG-83: resolve the activity-log key (recorded as either
            // spec_id or agreed_id form depending on what the user typed
            // when the event fired) to the requirement's current preferred
            // display id, so merge-gated rows show as the short form here
            // too. Falls back to the raw stored id if the requirement is
            // gone from the store. trace:BUG-83 | ai:claude
            let (title, display_id) = role_cache
                .as_ref()
                .and_then(|c| lookup_role_requirement_by_key(c, &entry.spec_id))
                .map(|r| (truncate(&r.title, 60).to_string(), r.display_id))
                .unwrap_or_else(|| (String::new(), entry.spec_id.clone()));
            // Match the queue-head column widths so the two sections
            // line up: 12-wide id, then title, then action+time.
            if title.is_empty() {
                println!("echo '    {:<12} {} ({})'", display_id, entry.action, when);
            } else {
                println!(
                    "echo '    {:<12} {:<60} {} ({})'",
                    display_id,
                    sh_single_quote(&title),
                    entry.action,
                    when
                );
            }
        }
    }
    if let Some(line) = resume_command {
        println!("{line}");
    }
}

// trace:STORY-994 | ai:codex
fn role_enter_launch_title(
    project_root: &std::path::Path,
    state: &RoleState,
    no_title: bool,
    registry_entry: Option<&crate::agent_registry::AgentRegistryEntry>,
) -> Option<String> {
    if no_title || !crate::agent_registry::terminal_title_enabled(project_root) {
        return None;
    }
    let session_id = registry_entry
        .map(|entry| entry.id.as_str())
        .unwrap_or(state.name.as_str());
    Some(crate::agent_registry::launch_title(
        &state.name,
        registry_entry.and_then(|entry| entry.current_spec.as_deref()),
        session_id,
    ))
}

/// `aida role active` — one-line stub that prints just the active role
/// name, scriptable counterpart to `git branch --show-current` and
/// `git config --get user.email`. Pure read of `$AIDA_SESSION_ROLE` so
/// it never loads the project store; exits 1 with empty stdout when no
/// role is active so shell guards like `[ -n "$(aida role active)" ]`
// work without parsing. trace:TASK-42 | ai:claude
fn handle_role_active() -> Result<()> {
    let project_root = statusline_project_root();
    match crate::gate::seat_authority::current_seat(&project_root) {
        Some(role) if !role.is_empty() => {
            println!("{}", role);
            Ok(())
        }
        _ => std::process::exit(1),
    }
}

// `aida role current` — print the active role's name (empty line when no
// role is active) and exit 0 either way. `--check` exits 1 instead when no
// role is active. Pure read of `$AIDA_SESSION_ROLE`, no project-store load.
// Distinct from `role active` (TASK-42), which exits 1 on no-role with no
// trailing newline — `current` always prints a line so a scripting caller
// can capture the value and branch on exit code separately.
// trace:STORY-64 | ai:claude
// trace:BUG-2398 | ai:codex
fn handle_role_seat_probe(
    expected: &str,
    expected_instance: Option<&str>,
    expected_context: Option<&str>,
) -> Result<()> {
    if let Some(expected_context) = expected_context {
        anyhow::ensure!(
            expected_context
                == crate::codex_tool_env::context_digest(|key| {
                    if key == crate::gate::seat_authority::GRANT_ENV {
                        crate::gate::seat_authority::current_grant_id().map(Into::into)
                    } else {
                        std::env::var_os(key)
                    }
                }),
            "seat_grant_valid=false cause=ChildContextMismatch"
        );
    }
    if let Some(instance) = expected_instance {
        anyhow::ensure!(
            matches!(instance, "driver" | "companion")
                && std::env::var("AIDA_ROLE_INSTANCE").as_deref() == Ok(instance),
            "seat_grant_valid=false cause=RoleInstanceMismatch"
        );
    }
    use crate::gate::seat_authority::{grant_check, seat_probe_refusal, GrantCheck};
    match grant_check(&statusline_project_root()) {
        GrantCheck::Valid(grant)
            if grant.seat == expected
                && std::env::var("AIDA_SESSION_ROLE").as_deref() == Ok(expected) =>
        {
            println!("seat_grant_valid=true expected_seat=true");
            Ok(())
        }
        GrantCheck::Valid(_) => anyhow::bail!("seat_grant_valid=true expected_seat=false"),
        GrantCheck::Absent => anyhow::bail!("seat_grant_valid=false cause=Absent"),
        GrantCheck::Rejected { reason, .. } => Err(seat_probe_refusal(
            &reason,
            &aida_core::exec_context::Environment::capture(),
            &mut std::io::stderr(),
        )),
    }
}

fn handle_role_current(check: bool) -> Result<()> {
    let role =
        crate::gate::seat_authority::current_seat(&statusline_project_root()).unwrap_or_default();
    println!("{}", role);
    if check && role.is_empty() {
        std::process::exit(1);
    }
    Ok(())
}

// `aida role expiry`: warn (stdout, exit 0) or refuse (stderr, exit 3) when
// the session's seat grant is near expiry. Local file reads only, so the
// SessionStart hook and a relay launcher can call it cheaply.
// trace:TASK-1736 | ai:claude
fn handle_role_expiry(
    project_root: &std::path::Path,
    warn_within: &str,
    refuse_within: Option<&str>,
) -> Result<()> {
    let span = |raw: &str| -> Result<chrono::Duration> {
        let std = crate::drain_caps::parse_duration(raw).ok_or_else(|| {
            anyhow::anyhow!("invalid duration `{raw}`: use a form like 90m, 2h or 1h30m")
        })?;
        Ok(chrono::Duration::from_std(std)?)
    };
    let warn_within = span(warn_within)?;
    let refuse_within = refuse_within.map(span).transpose()?;
    // A supervised (`--rotate`) seat also shows the grant its relay
    // relaunches under, whatever its own seat: the relay cannot rotate once
    // that grant expires. Shown beside the mandate line at session start.
    // trace:BUG-2585 | ai:claude
    if refuse_within.is_none() {
        let now = chrono::Utc::now();
        let env = aida_core::exec_context::Environment::capture();
        if let Some(life) = crate::relay_grant::seat_life(project_root, &env, now) {
            println!("{}", life.line(now));
        }
    }
    // In refuse mode a grant handle that resolves to nothing fails closed: a
    // relay would otherwise launch a session that meets refusals mid-run. No
    // handle at all stays silent; every valid exported grant supplies expiry.
    // trace:TASK-1736 | ai:claude
    // Warning-only callers retain informational timestamps, including expired
    // records. Only launch refusal consumes the strict authority verdict.
    // trace:BUG-2011 | ai:codex
    let lookup = if refuse_within.is_some() {
        crate::gate::seat_authority::session_grant_lookup()
    } else {
        match crate::gate::seat_authority::session_grant_expiry() {
            Some(expiry) => crate::gate::seat_authority::GrantLookup::Expiry(expiry),
            None => crate::gate::seat_authority::GrantLookup::NoGrant,
        }
    };
    let expiry = match lookup {
        crate::gate::seat_authority::GrantLookup::Expiry(expiry) => expiry,
        crate::gate::seat_authority::GrantLookup::Unresolved(reason) if refuse_within.is_some() => {
            let label = std::env::var("AIDA_SESSION_ROLE").ok();
            eprintln!(
                "{}",
                crate::gate::seat_authority::unresolved_launch_refusal(&reason, label.as_deref())
            );
            eprintln!("{}", crate::role_renew_parent::expiry_hint());
            std::process::exit(3);
        }
        _ => return Ok(()),
    };
    let now = chrono::Utc::now();
    if let Some(within) = refuse_within {
        if let Some(refusal) = crate::gate::seat_authority::launch_refusal(&expiry, now, within) {
            eprintln!("{refusal}");
            eprintln!("{}", crate::role_renew_parent::expiry_hint());
            std::process::exit(3);
        }
        return Ok(());
    }
    if let Some(warning) = crate::gate::seat_authority::expiry_warning(&expiry, now, warn_within) {
        println!("{warning}");
    }
    Ok(())
}

/// BUG-1934 (SKETCH v2): `aida role adopt-key <id>` with the secret on stdin.
// trace:BUG-1934 | ai:claude
fn handle_role_adopt_key(id: &str) -> Result<()> {
    let mut secret = String::new();
    let mut input = std::io::Read::take(std::io::stdin(), 4096);
    std::io::Read::read_to_string(&mut input, &mut secret)?;
    crate::gate::seat_authority::adopt_key(id, &secret).map_err(|why| {
        anyhow::anyhow!(
            "the grant was entered, but its session key was not installed ({why:#}); sandboxed tool calls from this terminal will be refused"
        )
    })
}

/// BUG-1934 (SKETCH v2): the eval lines that hand a new grant's secret to
/// `aida role adopt-key`, run by the eval'ing shell itself so the key lands
/// in THAT shell's session keyring. xtrace is switched off first and the
/// secret travels only in a quoted heredoc: never argv, env, a file or
/// history (eval'd text is not recorded). v2 C3. The shell's own xtrace
/// state is saved first and restored after. Empty without a secret.
// trace:BUG-1934 | ai:claude
pub(crate) fn adopt_key_eval_lines(grant_id: &str, secret: Option<&str>) -> Vec<String> {
    let Some(secret) = secret else {
        return Vec::new();
    };
    let exe = crate::resolve_aida_exe()
        .to_str()
        .map_or_else(|| "aida".to_string(), str::to_string);
    vec![
        "case $- in *x*) _aida_xtrace=1 ;; *) _aida_xtrace= ;; esac; { set +x; } 2>/dev/null"
            .to_string(),
        format!(
            "'{}' role adopt-key '{}' <<'AIDA_GRANT_KEY'",
            sh_single_quote(&exe),
            sh_single_quote(grant_id)
        ),
        secret.to_string(),
        "AIDA_GRANT_KEY".to_string(),
        "[ -n \"$_aida_xtrace\" ] && set -x; unset _aida_xtrace".to_string(),
    ]
}

/// BUG-1934: `aida role status [--json]`.
// trace:BUG-1934 | ai:claude
fn handle_role_status(project_root: &std::path::Path, json: bool) -> Result<()> {
    let status = crate::gate::seat_authority::grant_status(project_root);
    if json {
        println!("{}", serde_json::to_string_pretty(&status)?);
        return Ok(());
    }
    match &status.grant {
        None => println!("grant: none exported"),
        Some(g) => {
            println!(
                "grant: {}… seat {} — {}",
                g.id_prefix,
                g.seat.as_deref().unwrap_or("unknown"),
                if g.valid { "valid" } else { "REFUSED" }
            );
            if let Some(at) = g.expires_at {
                println!("  expires: {}", at.format("%Y-%m-%d %H:%M UTC"));
            }
            println!("  bound to: {}", g.bound_to);
            if let Some(why) = &g.rejection {
                println!("  {why}");
            }
        }
    }
    println!("{}", role_status_session_guidance(status.harness_pid));
    Ok(())
}

// A PID binding does not change the issuing subject or replace a managed
// child's grant. Offer the supported recovery instead of an unusable renewal.
// trace:BUG-2503 | ai:codex
fn role_status_session_guidance(harness_pid: Option<u32>) -> String {
    let session = match harness_pid {
        Some(pid) => format!("this session: harness pid {pid} (informational only)"),
        None => "this session: no stable harness pid (no agent harness above this command, or it runs in a sandbox)".to_string(),
    };
    format!("{session}\nmanaged agent renewal: save a handoff; at the operator's terminal, re-enter the parent role with the required --delegate-seat options, then relaunch the agent through its launcher. In-place grant renewal is not supported for managed agents.")
}

fn handle_role_end() -> Result<()> {
    crate::gate::seat_authority::revoke_current()?;
    // Use a uniquely-named env var rather than `local` so the eval works
    // both at the shell top level and inside a wrapper function.
    // trace:TASK-1171 | ai:claude
    let _eval = crate::shell_eval::EvalBlock::open();
    println!("# aida role end");
    println!("__AIDA_ROLE_END_PREV=\"${{AIDA_SESSION_ROLE:-}}\"");
    // Strip ALL `(role:NAME) ` prefixes from PS1 — same rationale as the
    // entry path: stale env state can leave orphan prefixes that a single
    // pattern strip misses. trace:BUG-60 | ai:claude
    println!("if [ -n \"${{PS1+x}}\" ]; then");
    println!("    while case \"$PS1\" in *'(role:'*') '*) true;; *) false;; esac; do");
    println!("        _aida_old_ps1=\"$PS1\"");
    println!("        _aida_after=\"${{PS1#*'(role:'}}\"");
    println!("        _aida_name=\"${{_aida_after%%') '*}}\"");
    println!("        PS1=\"${{PS1//'(role:'$_aida_name') '/}}\"");
    println!("        [ \"$PS1\" = \"$_aida_old_ps1\" ] && break");
    println!("    done");
    println!("    unset _aida_old_ps1 _aida_after _aida_name");
    println!("fi");
    // trace:TASK-1752 | ai:claude
    println!(
        "unset AIDA_SESSION_ROLE {} AIDA_SESSION_PURPOSE AIDA_SESSION_PROJECT",
        crate::gate::seat_authority::GRANT_ENV
    );
    println!("if [ -n \"$__AIDA_ROLE_END_PREV\" ]; then");
    println!(
        "    echo \"{} Deactivated role: $__AIDA_ROLE_END_PREV\"",
        crate::glyph(crate::glyphs::Glyph::Check)
    );
    println!("else");
    println!("    echo 'No role active.'");
    println!("fi");
    println!("unset __AIDA_ROLE_END_PREV");
    Ok(())
}

fn handle_role_list(project_root: &std::path::Path) -> Result<()> {
    let roles = list_roles(project_root)?;
    let active = crate::gate::seat_authority::current_seat(project_root);
    if roles.is_empty() {
        println!("(no roles defined for {})", project_root.display());
        println!(
            "Create one with: {} {}",
            "aida role add".cyan(),
            "<name>".dimmed()
        );
        println!("Or install a starter set: {}", "aida role scaffold".cyan());
    } else {
        println!("Roles for {}:", project_root.display());
        for role in &roles {
            let marker = if active.as_deref() == Some(&role.name) {
                "*".green().to_string()
            } else {
                " ".to_string()
            };
            let scope = if role.global {
                " [global]".dimmed().to_string()
            } else {
                String::new()
            };
            let last = humanize_relative(role.last_active_at);
            let purpose = role
                .purpose
                .as_deref()
                .map(|p| format!(" — {}", p))
                .unwrap_or_default();
            // TASK-586: `advisor` is the canonical name now (roles are
            // canonicalized on load), so the bare name is the identity.
            let display_name = role.name.clone();
            println!(
                "  {} {:<16}{} last active {}{}",
                marker,
                display_name.bold(),
                scope,
                last,
                purpose
            );
        }
    }
    print_stakeholder_personas(active.as_deref());
    Ok(())
}

fn print_stakeholder_personas(active: Option<&str>) {
    // trace:TASK-1237 | ai:codex
    // Stakeholder personas are programmatic AIDA_SESSION_ROLE gates, not role
    // files or build-loop seats, so append them to role-list discovery without
    // making them scaffolded/routable roles.
    println!();
    println!("Stakeholder personas:");
    for (name, label) in [
        ("guest", "least-privilege read-only; not a build seat"),
        ("requester", "least-privilege read/intake; not a build seat"),
    ] {
        let marker = if active == Some(name) {
            "*".green().to_string()
        } else {
            " ".to_string()
        };
        println!(
            "  {} {:<16} {} · become it via {}",
            marker,
            name.bold(),
            label,
            format!("aida role enter {name}").cyan()
        );
    }
}

fn handle_role_show(project_root: &std::path::Path, name: Option<&str>) -> Result<()> {
    let resolved = match name {
        Some(n) => n.to_string(),
        None => crate::gate::seat_authority::current_seat(project_root).ok_or_else(|| {
            anyhow::anyhow!(
                "No role active and no name given. Use `aida role list` to see options."
            )
        })?,
    };
    // BUG-228: lenient load — a corrupted activity entry is reported as a
    // warning and the rest of the role still renders, rather than the whole
    // command fail-stopping on an unparseable file.
    let (state, path, warnings) = load_role_with_warnings(project_root, &resolved)?;
    println!(
        "Role:        {}{}",
        state.name.bold(),
        if state.global {
            " [global]".dimmed().to_string()
        } else {
            String::new()
        }
    );
    // TASK-586: `state.name` is canonicalized on load, so the role's name
    // is its identity now — no separate user-facing-identity line needed.
    println!("Stored at:   {}", path.display());
    println!(
        "Purpose:     {}",
        state.purpose.as_deref().unwrap_or("(none)")
    );
    println!("Created:     {}", state.created_at.to_rfc3339());
    println!(
        "Last active: {} ({})",
        state.last_active_at.to_rfc3339(),
        humanize_relative(state.last_active_at)
    );
    if let Some(d) = &state.working_directory {
        println!("Last cwd:    {}", d.display());
    }
    if let Some(n) = &state.notes {
        println!("Notes:       {}", n);
    }
    // trace:TASK-1-021 | ai:claude
    if !state.scope_tags.is_empty() || state.scope_status.is_some() {
        let mut parts: Vec<String> = Vec::new();
        if !state.scope_tags.is_empty() {
            parts.push(format!("tags={}", state.scope_tags.join(",")));
        }
        if let Some(s) = &state.scope_status {
            parts.push(format!("status={}", s));
        }
        println!("Scope:       {}", parts.join(" "));
    }
    // trace:TASK-1-022 | ai:claude
    if let Some(text) = &state.system_prompt {
        let preview: String = text.lines().next().unwrap_or("").chars().take(80).collect();
        let suffix = if text.len() > preview.len() {
            "…"
        } else {
            ""
        };
        println!("Addendum:    {} chars — {}{}", text.len(), preview, suffix);
    }
    if !state.activity.is_empty() {
        println!();
        println!("Recent activity (newest first):");
        // BUG-83: resolve each log entry's stored id to the requirement's
        // preferred display id (agreed_id when assigned) so this section
        // matches `aida role enter`'s "Last touched" view.
        // trace:BUG-83 | ai:claude
        let display_lookup = build_display_id_lookup(project_root);
        for entry in &state.activity {
            let display_id = display_lookup
                .get(&entry.spec_id)
                .cloned()
                .unwrap_or_else(|| entry.spec_id.clone());
            println!(
                "  {:<14} {:<10} {}",
                display_id,
                entry.action,
                humanize_relative(entry.at)
            );
        }
    }
    // BUG-228: surface any salvaged corruption instead of fail-stopping.
    if !warnings.is_empty() {
        eprintln!();
        for w in &warnings {
            eprintln!("{}: role activity log — {}", "Warning".yellow(), w);
        }
        eprintln!(
            "Run `{}` to quarantine the corrupted fragment(s) and rewrite the file cleanly.",
            format!("aida role repair {}", resolved).cyan()
        );
    }
    Ok(())
}

/// Repair a corrupted role file (BUG-228). Quarantines any unparseable
/// activity-log entries, preserves the header and every well-formed entry,
/// backs the original up, and rewrites the file cleanly. A healthy file is
// left untouched. trace:BUG-228 | ai:claude
fn handle_role_repair(project_root: &std::path::Path, name: Option<&str>) -> Result<()> {
    let resolved = resolve_role_name(name)?;
    // Resolve the on-disk path the way load_role does, but read the raw
    // bytes so we can salvage a file the strict parser rejects outright.
    let path = {
        let project_path = project_role_file(project_root, &resolved);
        if project_path.exists() {
            project_path
        } else {
            global_role_file(&resolved)
                .filter(|g| g.exists())
                .ok_or_else(|| anyhow::anyhow!("No such role: {}", resolved))?
        }
    };
    let content = std::fs::read_to_string(&path)
        .with_context(|| format!("Failed to read role file {}", path.display()))?;

    if toml::from_str::<RoleState>(&content).is_ok() {
        println!(
            "{}: role file {} is healthy — nothing to repair.",
            "OK".green(),
            path.display()
        );
        return Ok(());
    }

    let (state, warnings) = parse_role_lenient(&content).with_context(|| {
        format!(
            "role file {} is corrupted in its header, beyond the activity log — \
             auto-repair can't recover it; inspect the file by hand",
            path.display()
        )
    })?;

    // Back the original up before rewriting so nothing is lost.
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
    let backup = path.with_extension(format!("toml.corrupt-{}", stamp));
    std::fs::copy(&path, &backup)
        .with_context(|| format!("Failed to back up to {}", backup.display()))?;

    save_role_at(&state, &path)?;

    println!("{}: repaired {}", "OK".green(), path.display());
    println!("  Original backed up to {}", backup.display());
    if warnings.is_empty() {
        println!("  No activity entries needed quarantining (corruption was structural).");
    } else {
        println!("  Quarantined {} corrupt fragment(s):", warnings.len());
        for w in &warnings {
            println!("    - {}", w);
        }
    }
    println!(
        "  Kept {} valid activity entr{}.",
        state.activity.len(),
        if state.activity.len() == 1 {
            "y"
        } else {
            "ies"
        }
    );
    Ok(())
}

fn handle_role_delete(project_root: &std::path::Path, name: &str, yes: bool) -> Result<()> {
    let (state, path) = load_role(project_root, name)?;
    let scope = if state.global { " [global]" } else { "" };
    if !yes {
        // BUG-671: deleting a role removes the file — genuinely destructive, so
        // (unlike the reversible `queue done`) we DON'T auto-confirm. But never
        // silently cancel a non-interactive write either: with no human to
        // answer the prompt, FAIL LOUDLY with a machine-actionable error naming
        // the override flag so an agent can self-correct instead of believing
        // the delete happened. trace:BUG-671 | ai:claude
        if non_interactive_confirm() {
            anyhow::bail!(
                "role delete needs confirmation in non-interactive mode — re-run with -y to \
                 delete role '{}'.",
                name
            );
        }
        eprintln!(
            "Delete role '{}{}'? (purpose: {}, last active: {})",
            name,
            scope,
            state.purpose.as_deref().unwrap_or("(none)"),
            humanize_relative(state.last_active_at)
        );
        eprint!("{}", crate::output_policy::type_to_confirm("confirm", "y"));
        let mut answer = String::new();
        if std::io::BufRead::read_line(&mut std::io::stdin().lock(), &mut answer).is_err() {
            eprintln!("Cancelled.");
            return Ok(());
        }
        if !matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
            eprintln!("Cancelled.");
            return Ok(());
        }
    }
    std::fs::remove_file(&path)?;
    println!(
        "{}: deleted role '{}' ({})",
        "OK".green(),
        name,
        path.display()
    );
    Ok(())
}

fn handle_role_scaffold() -> Result<()> {
    let project_root = statusline_project_root();
    println!("Installing starter global roles at ~/.aida/roles/");
    println!();
    let (created, skipped) = scaffold_starter_roles(&project_root)?;
    // Report per role in STARTER_ROLES order (created vs already-present).
    for (name, purpose, _) in STARTER_ROLES {
        if created.contains(name) {
            println!("  {} {} — {}", "+".green(), name, purpose);
        } else {
            println!("  {} {} (already exists, skipped)", "~".yellow(), name);
        }
    }
    println!();
    if created.is_empty() {
        println!(
            "{}: all {} starter role(s) already exist — nothing to do.",
            "OK".green(),
            skipped.len()
        );
    } else {
        println!(
            "{}: scaffolded {} role(s){}.",
            "OK".green(),
            created.len(),
            if !skipped.is_empty() {
                format!(" ({} already existed)", skipped.len())
            } else {
                String::new()
            }
        );
        println!();
        // trace:TASK-667 — wrapper-correct enter form.
        println!(
            "Try them: {}",
            eval_subcommand_hint("role enter implementer").cyan()
        );
        println!("List all: {}", "aida role list".cyan());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    /// AC1 on the probe surface: a SubjectMismatch refusal writes the
    /// redacted expected/presented line, never a raw subject or grant id,
    /// and still ends with the exact machine-matched cause line.
    // trace:TASK-3933 | ai:claude
    #[test]
    fn task_3933_seat_probe_subject_mismatch_names_redacted_subjects() {
        use crate::gate::seat_authority::{grant_check_for, GrantCheck, GrantRejection};
        use crate::test_env::{AmbientGuard, HERMETIC_TEST_USER};
        let root = tempfile::tempdir().unwrap();
        let _ambient = AmbientGuard::hermetic_with_seat_and(
            root.path(),
            "advisor",
            &["implementer"],
            &[
                ("AIDA_USER", None),
                ("USER", Some(HERMETIC_TEST_USER)),
                ("USERNAME", None),
            ],
        );
        let grant = crate::launch::issue_launch_child(
            root.path(),
            "implementer",
            HERMETIC_TEST_USER,
            false,
        )
        .unwrap();
        let GrantCheck::Rejected { reason, .. } =
            grant_check_for(root.path(), &grant.id, "default")
        else {
            panic!("a child presenting the fallback subject must be refused");
        };
        assert!(
            matches!(reason, GrantRejection::SubjectMismatch { .. }),
            "{reason:?}"
        );
        let mut stderr = Vec::new();
        let error = crate::gate::seat_authority::seat_probe_refusal(
            &reason,
            &aida_core::exec_context::Environment::from_pairs([]),
            &mut stderr,
        );
        let stderr = String::from_utf8(stderr).unwrap();
        let line = stderr.strip_suffix('\n').expect("one diagnostic line");
        assert!(!line.contains('\n'), "{stderr}");
        assert!(
            line.starts_with("subject_mismatch expected=[kind=named sha256="),
            "{line}"
        );
        assert!(line.contains("presented=[kind=fallback sha256="), "{line}");
        assert!(line.ends_with("source=fallback]"), "{line}");
        assert!(!line.contains(HERMETIC_TEST_USER), "{line}");
        assert!(!line.contains(&grant.id), "{line}");
        assert_eq!(
            error.to_string(),
            "seat_grant_valid=false cause=SubjectMismatch"
        );

        // A non-subject rejection keeps only the cause line.
        let mut stderr = Vec::new();
        let error = crate::gate::seat_authority::seat_probe_refusal(
            &GrantRejection::Parent(Box::new(reason)),
            &aida_core::exec_context::Environment::from_pairs([]),
            &mut stderr,
        );
        assert!(stderr.is_empty());
        assert_eq!(error.to_string(), "seat_grant_valid=false cause=Parent");
        crate::session::revoke_headless_child_grant(&grant.id);
    }

    // trace:BUG-2503 | ai:codex
    #[test]
    fn role_status_guides_managed_renewal_with_or_without_visible_harness() {
        for pid in [Some(2907980), None] {
            let text = super::role_status_session_guidance(pid);
            assert!(!text.contains("--bind-pid"));
            assert!(text.contains("save a handoff"));
            assert!(text.contains("operator's terminal"));
            assert!(text.contains("--delegate-seat"));
            assert!(text.contains("relaunch the agent through its launcher"));
            assert!(text.contains("In-place grant renewal is not supported"));
            if pid.is_some() {
                assert!(text.contains("harness pid 2907980 (informational only)"));
            } else {
                assert!(text.contains("no stable harness pid"));
            }
        }
    }

    // trace:BUG-2386 | ai:claude
    #[test]
    fn role_resume_line_names_the_recording_vendor() {
        assert_eq!(
            super::role_resume_shell_line("claude", "abc-1").as_deref(),
            Some("claude --resume 'abc-1'")
        );
        assert_eq!(
            super::role_resume_shell_line("codex", "019a-thread").as_deref(),
            Some("aida session resume '019a-thread'"),
            "a Codex resume goes through the posture/containment-resolving verb"
        );
        assert_eq!(super::role_resume_shell_line("antigravity", "x"), None);
    }

    use super::*;

    // trace:BUG-1196 | ai:codex
    #[test]
    fn stakeholder_persona_names_bypass_role_file_lookup() {
        assert_eq!(stakeholder_persona_name("guest"), Some("guest"));
        assert_eq!(stakeholder_persona_name("REQUESTER"), Some("requester"));
        assert_eq!(stakeholder_persona_name("implementer"), None);
        assert_eq!(stakeholder_persona_name("unknown"), None);
    }
    use clap::Parser;

    fn role_cache_fixture() -> (tempfile::TempDir, uuid::Uuid) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".aida")).unwrap();
        let id = uuid::Uuid::new_v4();
        let cache_path = aida_core::db::project_cache_path(&dir.path());
        std::fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        let conn = rusqlite::Connection::open(&cache_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE requirements_cache (
                id TEXT PRIMARY KEY NOT NULL,
                spec_id TEXT,
                agreed_id TEXT,
                title TEXT NOT NULL
             );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO requirements_cache (id, spec_id, agreed_id, title)
             VALUES (?1, 'BUG-840', 'BUG-840A', 'Fast role enter')",
            [id.to_string()],
        )
        .unwrap();
        drop(conn);
        (dir, id)
    }

    fn role_state_fixture(name: &str) -> RoleState {
        RoleState {
            name: name.to_string(),
            purpose: None,
            created_at: chrono::Utc::now(),
            last_active_at: chrono::Utc::now(),
            working_directory: None,
            notes: None,
            global: false,
            activity: Vec::new(),
            scope_tags: Vec::new(),
            scope_status: None,
            system_prompt: None,
            launch_prompt: None,
            launch_prompt_spec: None,
        }
    }

    // trace:STORY-994 | ai:codex
    #[test]
    fn parses_role_enter_no_title_flag() {
        let cli = crate::TEST_CLI
            .try_parse_from(["aida", "role", "enter", "advisor", "--no-title"])
            .expect("parse role enter");
        let crate::role_cmd::RoleArgs {
            inner:
                RoleCommand::Enter {
                    name,
                    cd: false,
                    no_resume: false,
                    no_title,
                    ..
                },
        } = cli.command.registered::<crate::role_cmd::RoleArgs>()
        else {
            panic!("expected role enter command");
        };

        assert_eq!(name.as_deref(), Some("advisor"));
        assert!(no_title);
    }

    // trace:TASK-1592 | ai:antigravity
    #[test]
    fn parses_role_enter_delegate_seat() {
        let cli = crate::TEST_CLI
            .try_parse_from([
                "aida",
                "role",
                "enter",
                "advisor",
                "--delegate-seat",
                "implementer",
                "--delegate-seat",
                "reviewer",
            ])
            .expect("parse role enter");
        let crate::role_cmd::RoleArgs {
            inner:
                RoleCommand::Enter {
                    name,
                    delegate_seats,
                    ..
                },
        } = cli.command.registered::<crate::role_cmd::RoleArgs>()
        else {
            panic!("expected role enter command");
        };

        assert_eq!(name.as_deref(), Some("advisor"));
        assert_eq!(
            delegate_seats,
            vec!["implementer".to_string(), "reviewer".to_string()]
        );
    }

    // trace:STORY-b6b1278890774ef993d2ebc327862470-1112 | ai:antigravity
    #[test]
    fn parses_role_enter_no_delegate_and_rejects_conflict() {
        let cli = crate::TEST_CLI
            .try_parse_from(["aida", "role", "enter", "advisor", "--no-delegate"])
            .expect("parse role enter --no-delegate");
        let crate::role_cmd::RoleArgs {
            inner:
                RoleCommand::Enter {
                    name,
                    no_delegate,
                    delegate_seats,
                    ..
                },
        } = cli.command.registered::<crate::role_cmd::RoleArgs>()
        else {
            panic!("expected role enter command");
        };
        assert_eq!(name.as_deref(), Some("advisor"));
        assert!(no_delegate);
        assert!(delegate_seats.is_empty());

        let conflict = crate::TEST_CLI.try_parse_from([
            "aida",
            "role",
            "enter",
            "advisor",
            "--no-delegate",
            "--delegate-seat",
            "reviewer",
        ]);
        assert!(
            conflict.is_err(),
            "--no-delegate must conflict with --delegate-seat"
        );
    }

    // trace:TASK-1787 | ai:antigravity
    #[test]
    fn parses_role_enter_ttl() {
        let cli = crate::TEST_CLI
            .try_parse_from(["aida", "role", "enter", "advisor", "--ttl", "72h"])
            .expect("parse role enter --ttl");
        let crate::role_cmd::RoleArgs {
            inner: RoleCommand::Enter { name, ttl, .. },
        } = cli.command.registered::<crate::role_cmd::RoleArgs>()
        else {
            panic!("expected role enter command");
        };

        assert_eq!(name.as_deref(), Some("advisor"));
        assert_eq!(ttl.as_deref(), Some("72h"));
    }

    // trace:STORY-994 | ai:codex
    #[test]
    fn role_enter_launch_title_honors_per_invocation_opt_out() {
        let dir = tempfile::tempdir().unwrap();
        let state = role_state_fixture("advisor");

        assert!(role_enter_launch_title(dir.path(), &state, false, None).is_some());
        assert!(role_enter_launch_title(dir.path(), &state, true, None).is_none());
    }

    // trace:STORY-994 | ai:codex
    #[test]
    fn role_enter_launch_title_honors_terminal_config_opt_out() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".aida")).unwrap();
        std::fs::write(
            dir.path().join(".aida").join("config.toml"),
            "[terminal]\ntitle = false\n",
        )
        .unwrap();
        let state = role_state_fixture("advisor");

        assert!(role_enter_launch_title(dir.path(), &state, false, None).is_none());
    }

    // trace:STORY-994 | ai:codex
    #[test]
    fn role_enter_launch_title_uses_registry_identity() {
        let dir = tempfile::tempdir().unwrap();
        let state = role_state_fixture("advisor");
        let _env = crate::test_env::EnvVarsGuard::set(&[("AIDA_SESSION_SCOPE", "STORY-994")]);

        let entry = crate::agent_registry::register_role_enter_agent(
            dir.path(),
            "advisor",
            dir.path().into(),
        )
        .expect("role enter registry entry");
        let title =
            role_enter_launch_title(dir.path(), &state, false, Some(&entry)).expect("title");

        assert!(title.starts_with("aida · advisor · STORY-994 · shell-"));
    }

    // trace:STORY-994 | ai:codex
    #[test]
    fn role_enter_refuses_to_issue_a_grant_without_a_tty() {
        let dir = tempfile::tempdir().unwrap();
        let state = role_state_fixture("advisor");
        let save_path = role_save_path(dir.path(), &state).expect("role path");
        save_role_at(&state, &save_path).expect("save role");
        let _env = crate::test_env::EnvVarsGuard::set(&[
            ("AIDA_SESSION_SCOPE", "STORY-994"),
            ("TERMINATOR_UUID", "role-handler-term-994"),
        ]);

        let error = handle_role_enter(
            dir.path(),
            Some("advisor"),
            /* cd */ false,
            /* no_resume */ true,
            /* no_title */ true,
            &[],
            /* no_delegate */ false,
            None,
            None,
        )
        .expect_err("non-TTY role entry must not issue authority");
        assert!(error.to_string().contains("interactive TTY"));
    }

    // trace:BUG-840 | ai:codex
    #[test]
    fn role_enter_uuid_lookup_reads_display_from_cache() {
        let (dir, id) = role_cache_fixture();
        let conn = open_role_enter_cache(dir.path()).expect("cache opens read-only");

        let row = lookup_role_requirement_by_uuid(&conn, id).expect("row resolves");

        assert_eq!(
            row,
            RoleRequirementDisplay {
                display_id: "BUG-840A".to_string(),
                title: "Fast role enter".to_string(),
            }
        );
    }

    // trace:BUG-840 | ai:codex
    #[test]
    fn role_enter_activity_lookup_accepts_spec_or_agreed_id() {
        let (dir, _) = role_cache_fixture();
        let conn = open_role_enter_cache(dir.path()).expect("cache opens read-only");

        let by_spec = lookup_role_requirement_by_key(&conn, "bug-840").expect("spec resolves");
        let by_agreed =
            lookup_role_requirement_by_key(&conn, "bug-840a").expect("agreed id resolves");

        assert_eq!(by_spec, by_agreed);
        assert_eq!(by_spec.display_id, "BUG-840A");
        assert_eq!(by_spec.title, "Fast role enter");
    }

    // trace:BUG-840 | ai:codex
    #[test]
    fn role_enter_cache_lookup_fails_closed_on_stale_schema() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".aida")).unwrap();
        let cache_path = aida_core::db::project_cache_path(&dir.path());
        std::fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        let conn = rusqlite::Connection::open(&cache_path).unwrap();
        conn.execute_batch("CREATE TABLE something_else (id TEXT);")
            .unwrap();
        drop(conn);
        let conn = open_role_enter_cache(dir.path()).expect("sqlite file opens");

        assert!(lookup_role_requirement_by_key(&conn, "BUG-840").is_none());
        assert!(lookup_role_requirement_by_uuid(&conn, uuid::Uuid::new_v4()).is_none());
    }

    // trace:STORY-821 | ai:codex
    #[test]
    fn role_resume_prompt_config_defaults_to_enabled() {
        assert!(role_resume_prompt_enabled_from(""));
        assert!(role_resume_prompt_enabled_from("[role]\n"));
    }

    // trace:STORY-821 | ai:codex
    #[test]
    fn role_resume_prompt_config_can_disable_prompt() {
        assert!(!role_resume_prompt_enabled_from(
            "[role]\nresume_prompt = false\n"
        ));
    }
}

/// Manage personas / hats — persistent named contexts that resume
/// across shells. `aida role enter <name>` switches; `aida role list`
/// shows what's defined for this project. State at `.aida/roles/`.
#[derive(clap::Parser, Debug)]
#[clap(name = "role")]
pub(crate) struct RoleArgs {
    #[clap(subcommand)]
    pub inner: crate::cli::RoleCommand,
}

// Roles + statusline dispatch before storage init — roles are TOML
// files at .aida/roles/, statusline reads the cache directly.
fn run_role(matches: &clap::ArgMatches, _ctx: &crate::cmdkit::DispatchCtx) -> anyhow::Result<()> {
    let args = <RoleArgs as clap::FromArgMatches>::from_arg_matches(matches)?;
    let role_cmd = &args.inner;
    return self::handle_role_command(role_cmd);
}

// trace:STORY-1728 | ai:claude
pub(crate) static ROLE: crate::cmdkit::CommandReg = crate::cmdkit::CommandReg {
    name: "role",
    help_after: "schedule",
    command: <RoleArgs as clap::CommandFactory>::command,
    policy: role_cli_policy,
    run: crate::cmdkit::Handler::Early(run_role),
};

// The read-only verbs stay open to guest stakeholders; every other verb is
// gated as Role. An unparseable invocation is not treated as a read.
// trace:STORY-1728 | ai:claude
fn role_cli_policy(matches: &clap::ArgMatches) -> crate::cmdkit::CmdPolicy {
    use crate::cli::RoleCommand;
    use crate::stakeholder_role::StakeholderAction;
    let read = <RoleArgs as clap::FromArgMatches>::from_arg_matches(matches).is_ok_and(|args| {
        matches!(
            args.inner,
            RoleCommand::List
                | RoleCommand::Show { .. }
                | RoleCommand::Active
                | RoleCommand::Current { .. }
        )
    });
    crate::cmdkit::CmdPolicy {
        stakeholder: if read {
            StakeholderAction::Read
        } else {
            StakeholderAction::Role
        },
        per_write_auto_push: false,
        skip_role_restore_prompt: true,
        team_identity_write: false,
    }
}
