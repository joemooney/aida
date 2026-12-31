//! `aida statusline` command cluster (FR-1-041 / TASK-0414 / TASK-306 /
//! TASK-60 / TASK-282 / TASK-896 / STORY-78 / STORY-79).
//!
//! The interactive statusline surface: `handle_statusline_command` renders the
//! POSIX-safe one-liner (role / branch / queue-depth / freshness / session
//! anchor segments) that Claude Code and the shell `PROMPT_COMMAND` invoke, and
//! `handle_statusline_setup_command` drives the opt-in `aida statusline setup`
//! bootstrap (prints or installs client-appropriate statusline config). The
//! private helpers assemble the individual segments and the setup snippets.
//! Extracted verbatim from `main.rs` (SPIKE-78); no behavior change.

use anyhow::{Context, Result};
use colored::Colorize;
// trace:BUG-3108 | ai:codex
#[path = "statusline_kept.rs"]
pub(crate) mod kept;

// trace:STORY-1728 | ai:claude
#[path = "statusline_cmd_args.rs"]
pub(crate) mod statusline_cmd_args;
pub(crate) use statusline_cmd_args::*;

use crate::{
    active_lease_for_cwd, apply_color_mode, base_behind_indicator, cache_freshness_threshold_secs,
    classify_cache_freshness, cli, commits_behind_origin_main, load_role, load_session_activity,
    local_lags_origin, maybe_spawn_bg_fetch, orchestrator, presence, read_draft_backlog_depth,
    read_last_fetch_age_secs, read_queue_depth, resolve_effective_role,
    rev_parse_origin_aida_store, role_segment_text, session, slugify, statusline_agy_adapter,
    statusline_base_freshness_config, statusline_claude_adapter, statusline_contract,
    statusline_project_root, statusline_role_mismatch_enabled, truncate, CacheFreshness,
    OrchestratorBadge, RoleActivity, SessionLease, SCOPE_LABEL_MAX, SESS_LABEL_MAX,
};

// A folder `.git` makes the checkout its own main checkout, list or no list.
// trace:BUG-3108 | ai:claude
fn own_main(start: &std::path::Path) -> Option<std::path::PathBuf> {
    let found = start.join(".git").symlink_metadata();
    found.is_ok_and(|m| m.is_dir()).then(|| start.into())
}

// trace:BUG-3108 | ai:codex
fn observe_checkout(
    start: &std::path::Path,
    project: Option<&std::path::Path>,
    kept: &mut kept::Kept,
) -> (
    Option<std::path::PathBuf>,
    Option<aida_core::mailbox_logical::WorktreeList>,
) {
    let mut list = None;
    let main = crate::worktree_gc::observed_main(start, || {
        *kept = kept::Kept::open(start, project).unwrap_or_default();
        if kept.fresh(kept.listing.map(|t| (t, ()))).is_some() {
            return Some(kept.root.clone());
        }
        let limits = crate::mailbox_view::passive_limits();
        let asked = kept::now();
        let found = aida_core::mailbox_logical::WorktreeList::read(start, &limits);
        let list = list.insert(found);
        if list.main(start).as_ref() == Some(&kept.root) && list.complete() {
            kept.listing = Some(kept.stamp(asked, ()).0);
        }
        own_main(start).or_else(|| list.main(start))
    });
    (main, list)
}

pub(crate) fn handle_statusline_command(
    color: &str,
    title: bool,
    client: Option<&str>,
    tmux_pane_pid: Option<u32>,
    usage_root: &mut Option<std::path::PathBuf>,
) -> Result<()> {
    // trace:FR-1-041 | ai:claude
    // trace:TASK-896 — an OSC terminal-title string carries no ANSI, so
    // `--title` forces color off no matter what `--color` requested.
    apply_color_mode(if title { "never" } else { color });

    let project_root = statusline_project_root();
    let project_name = project_root
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "?".into());

    // Try to read project name from store metadata (fall back to dir name).
    let store_name = std::fs::read_to_string(project_root.join("aida-store/metadata.yaml"))
        .or_else(|_| std::fs::read_to_string(project_root.join(".aida-store/metadata.yaml")))
        .ok()
        .and_then(|content| {
            content
                .lines()
                .find_map(|l| {
                    l.strip_prefix("name:")
                        .map(|v| v.trim().trim_matches('"').trim_matches('\'').to_string())
                })
                .filter(|s| !s.is_empty())
        });
    let project_label = store_name.unwrap_or(project_name);

    // TASK-645: resolve through the one role resolver. An unset/blank
    // env var becomes the implementer default (marked below) so the
    // statusline never shows a roleless `(none)`/blank segment.
    let raw_role = std::env::var("AIDA_SESSION_ROLE")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let (effective_role_name, role_is_default) = resolve_effective_role(raw_role.as_deref());
    // BUG-1924: the label above stays the routing key (queue depth, @SPEC),
    // but the *displayed* role comes from the validated seat grant, so a
    // shell that only carries the label can see it lacks the authority. With
    // no label but a valid grant, the granted seat routes too.
    // trace:BUG-1924 | ai:claude
    let role_display =
        crate::gate::seat_authority::role_display(&project_root, raw_role.as_deref());
    let (effective_role_name, role_is_default) = routing_role(
        &role_display,
        raw_role.as_deref(),
        (effective_role_name, role_is_default),
    );

    // trace:BUG-3108 | ai:codex
    let checkout = crate::find_project_root().ok();
    let start = checkout.as_deref().unwrap_or(&project_root);
    let project_checkout = crate::find_project_root_from(&project_root).ok();
    let mut kept = kept::Kept::default();
    let project = (project_checkout.as_deref() == Some(start)).then_some(project_root.as_path());
    let (checkout_main, list) = observe_checkout(start, project, &mut kept);
    let (main, list) = match project_checkout.as_deref() {
        Some(root) if root != start && !list.as_ref().is_some_and(|l| l.covers(root)) => {
            observe_checkout(root, None, &mut kept)
        }
        // The one list failed: the project is looked at itself.
        Some(root) if root != start && checkout_main.is_none() => {
            let main = crate::worktree_gc::observed_main(root, || own_main(root));
            (main, list)
        }
        Some(_) => (checkout_main.clone(), list),
        None => (Some(project_root.clone()), None),
    };
    // STORY-79: opportunistic background fetch. Fire-and-forget; uses
    // current state for this render, refreshed state next render.
    // trace:STORY-79 | ai:claude
    if main.is_some() {
        let store_path = if project_root.join(".aida-store").exists() {
            project_root.join(".aida-store")
        } else {
            project_root.join("aida-store")
        };
        if store_path.exists() {
            maybe_spawn_bg_fetch(&project_root, &store_path);
        }
    }

    // Cache freshness state. Folds two axes (cache vs local, local vs
    // origin) into one severity-ordered label. None when there's no
    // cache.db yet (fresh `aida init` with no reads). Render contract
    // below: skip `Fresh`, surface everything else.
    // trace:STORY-78 | ai:claude
    let cache_path = if main.is_some() {
        aida_core::db::migrated_project_cache_path(&project_root)
    } else {
        aida_core::db::project_cache_path(&project_root)
    };
    let cache_freshness = if cache_path.exists() {
        match rusqlite::Connection::open_with_flags(
            &cache_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        ) {
            Ok(conn) => {
                let recorded_sha = aida_core::db::Cache::recorded_source_head(&cache_path, &conn);
                let local_sha = aida_core::git_ops::head_sha(&project_root.join(".aida-store"))
                    .ok()
                    .or_else(|| aida_core::git_ops::head_sha(&project_root.join("aida-store")).ok())
                    .unwrap_or_default();
                let origin_sha = rev_parse_origin_aida_store(&project_root);
                let last_fetch_age = read_last_fetch_age_secs(&project_root);
                // Resolve direction (local behind / equal / ahead /
                // unknown) before passing to the pure classifier, so
                // unpushed-local-commits don't false-positive as
                // "behind". trace:STORY-78 | ai:claude
                let store_path = if project_root.join(".aida-store").exists() {
                    project_root.join(".aida-store")
                } else {
                    project_root.join("aida-store")
                };
                let local_behind = match (&local_sha, origin_sha.as_deref()) {
                    (l, Some(o)) if !l.is_empty() => local_lags_origin(&store_path, l, o),
                    _ => None,
                };
                Some(classify_cache_freshness(
                    recorded_sha.as_deref(),
                    &local_sha,
                    local_behind,
                    last_fetch_age,
                    cache_freshness_threshold_secs(),
                ))
            }
            Err(_) => None,
        }
    } else {
        None
    };

    // Queue depth — count entries in the user's queue routed to the
    // active role (or all entries when no role is set). Reads the orphan
    // store's queues/<user>.yaml file directly to keep this off the
    // backend's heavier load() path.
    // TASK-645: depth for the effective role (implementer when unset), so
    // the default sees its own queue rather than the all-entries view.
    let queue_depth =
        read_queue_depth(&project_root, Some(effective_role_name.as_str())).unwrap_or(0);

    let separator = " · ".dimmed().to_string();
    // Brand anchor: Greek transliteration of "AIDA". Same 4-column
    // footprint as the prior literal "aida"; the δ is the only
    // unmistakably-Greek glyph, so the prefix carries a quiet identity
    // marker without looking foreign. trace:TASK-1-048 | ai:claude
    let mut parts: Vec<String> = vec![
        "αιδα".dimmed().to_string(),
        project_label.green().bold().to_string(),
    ];
    // STORY-1843: the session's handle, the name an operator reads off and
    // relays (`aida mailbox send --to <handle>`). Read the client payload
    // up front: it names the session (Claude `session_id`, Agy
    // `conversationId`); Codex and plain renders fall back to the client's
    // per-session env. trace:STORY-1843 | ai:claude
    let raw_payload = client.and_then(|_| statusline_contract::read_stdin_payload());
    let refused = std::path::Path::new(crate::seat_clone::UNVERIFIED_MAIN_SENTINEL);
    let drain_root = checkout_main.as_deref().filter(|p| *p != refused);
    *usage_root = checkout
        .as_ref()
        .and(drain_root)
        .map(std::path::Path::to_path_buf);
    if let Some(handle) = main.as_deref().and_then(|root| {
        statusline_session_handle(root, client, raw_payload.as_deref(), tmux_pane_pid)
    }) {
        parts.push(handle.blue().bold().to_string());
    }
    if let Some(segment) = drain_root.and_then(crate::drain_state::status_segment) {
        parts.push(segment.cyan().bold().to_string());
    }
    // TASK-306: orchestrator-context badge. When this interactive session is
    // a corroborated phase of an `--auto-complete` run, surface the phase
    // index, the `--no-human` scope, and a loud `pause-here` cue — so a user
    // who kicked off `--no-human` expecting to walk away sees that phase 1
    // still needs them. Placed right after the project label so it reads
    // before the role/queue segments. The orchestrator's `.aida/` lives in
    // the main worktree (a phase child runs in a sibling worktree), so
    // corroboration resolves the main root. trace:TASK-306 | ai:claude
    {
        if drain_root.is_some_and(|root| orchestrator::detect(root).is_orchestrated()) {
            let phase = std::env::var(orchestrator::PHASE_ENV)
                .ok()
                .and_then(|v| v.trim().parse::<u8>().ok());
            let no_human = std::env::var(orchestrator::NO_HUMAN_MODE_ENV)
                .ok()
                .filter(|v| !v.is_empty());
            let badge = OrchestratorBadge::build(phase, no_human.as_deref());
            parts.push(badge.phase.cyan().bold().to_string());
            if let Some(nh) = &badge.no_human {
                parts.push(nh.clone().yellow().bold().to_string());
            }
            parts.push(badge.pause.red().bold().to_string());
        }
    }
    // STORY-706: surface the active focus loudly on every prompt — a
    // persistent focus silently scoping reads is the kubectl-namespace
    // footgun, so the statusline is the always-on reminder. Reads
    // `AIDA_FOCUS` env > `.aida/focus` marker; absent → no segment.
    //
    if let Some(focus) = crate::focus::resolve_focus(&project_root) {
        parts.push(
            format!("focus:{}", truncate(&focus, SCOPE_LABEL_MAX))
                .magenta()
                .bold()
                .to_string(),
        );
    }

    // Resolve the active session lease once: both the @SPEC fallback and
    // the dedicated sess: segment use it, and we want a single canonicalize
    // + read-dir per render. trace:STORY-53 | ai:claude
    let lease = std::env::current_dir()
        .ok()
        .and_then(|cwd| active_lease_for_cwd(&project_root, &cwd));

    {
        let r = &effective_role_name;
        // TASK-244: surface a shell-role vs active-session-role mismatch
        // (e.g. shell persists `implementer` while the only active
        // session is `reviewer`). trace:TASK-244 | ai:claude
        // TASK-645: a *defaulted* (unset) role can't meaningfully mismatch a
        // session lease — suppress the warning and tag the segment
        // `(default)` so the implicit role is visible but unalarming.
        let session_role = lease.as_ref().and_then(|l| l.role.as_deref());
        let warn_enabled = !role_is_default && statusline_role_mismatch_enabled(&project_root);
        let (role_text, role_warning) =
            role_display_segment_text(&role_display, r, session_role, warn_enabled);
        // TASK-1736: a held seat close to expiry says so, in the warning
        // colour, before gated commands start refusing.
        // trace:TASK-1736 | ai:claude
        let (role_text, role_warning) = match (
            &role_display,
            crate::gate::seat_authority::session_grant_expiry(),
        ) {
            (crate::gate::seat_authority::RoleDisplay::Held(_), Some(expiry)) => {
                match crate::gate::seat_authority::expiry_suffix(
                    &expiry,
                    chrono::Utc::now(),
                    crate::gate::seat_authority::EXPIRY_WARN_WITHIN,
                ) {
                    Some(suffix) => (format!("{role_text} ({suffix})"), true),
                    None => (role_text, role_warning),
                }
            }
            _ => (role_text, role_warning),
        };
        // BUG-2585: a supervised seat says when the grant its relay
        // relaunches under is close to expiry (any seat, the baseline too).
        // trace:BUG-2585 | ai:claude
        let (role_text, role_warning) = {
            let now = chrono::Utc::now();
            let env = aida_core::exec_context::Environment::capture();
            match crate::relay_grant::seat_life(&project_root, &env, now)
                .and_then(|life| life.suffix(now))
            {
                Some(suffix) if !role_text.contains("expire") => {
                    (format!("{role_text} ({suffix})"), true)
                }
                _ => (role_text, role_warning),
            }
        };
        let role_segment = if role_warning {
            role_text.red().bold().to_string()
        } else {
            role_text.yellow().bold().to_string()
        };
        parts.push(role_segment);
        // @SPEC segment. Default: newest activity entry the active role
        // touched. Source preference: the session-local activity log when
        // cwd is inside an active session lease (STORY-56), else the
        // project-level role's activity stream. Override: with a session
        // active but no role activity yet inside it, fall back to
        // `@<scope>` so the prompt advertises the session anchor instead
        // of a pre-session spec. trace:STORY-55 | ai:claude
        let session_latest: Option<RoleActivity> = lease.as_ref().and_then(|l| {
            load_session_activity(&project_root, &l.id)
                .entries
                .into_iter()
                .find(|e| e.role == *r)
                .map(|e| RoleActivity {
                    spec_id: e.spec_id,
                    action: e.action,
                    at: e.at,
                })
        });
        let role_state = load_role(&project_root, r).ok().map(|(s, _)| s);
        let project_latest = role_state
            .as_ref()
            .and_then(|s| s.activity.first())
            .cloned();
        let latest: Option<RoleActivity> = match (lease.as_ref(), session_latest, project_latest) {
            // In-session: prefer session log; only consider project-level
            // entries that are newer than the lease (i.e. a freshly
            // promoted entry from a prior `session end`).
            (Some(l), Some(s), _) => Some(s).filter(|s| s.at >= l.started_at),
            (Some(l), None, p) => p.filter(|p| p.at >= l.started_at),
            (None, _, p) => p,
        };
        // Raw (untruncated) @SPEC value — the scope/spec the active role
        // is anchored to. Kept raw so the TASK-282 redundancy check
        // compares scopes, not their truncated display forms (a long
        // scope truncated to SCOPE_LABEL_MAX vs SESS_LABEL_MAX would
        // otherwise false-positive as divergence). trace:STORY-55 | ai:claude
        let at_spec: Option<String> = match (latest, lease.as_ref()) {
            (Some(act), Some(l)) if act.at >= l.started_at => Some(act.spec_id.clone()),
            (_, Some(l)) => Some(l.scope.clone()),
            (Some(act), None) => Some(act.spec_id.clone()),
            (None, None) => None,
        };
        if let Some(at_spec) = &at_spec {
            let mut segment = format!("@{}", truncate(at_spec, SCOPE_LABEL_MAX))
                .cyan()
                .bold()
                .to_string();
            // TASK-282: fold the session anchor into the @SPEC segment.
            // When the anchor is redundant with @<scope> — same scope and
            // no batch suffix, the common case — nothing is appended; on
            // divergence it appends ` [sess:<anchor>]` so the prompt still
            // names the owning session. trace:TASK-282 | ai:claude
            if let Some(l) = lease.as_ref() {
                let suffix = derive_session_branch_suffix(&l.scope, &l.branch);
                if let Some(anno) = sess_anchor_annotation(at_spec, &l.scope, &suffix) {
                    segment.push(' ');
                    segment.push_str(&anno.yellow().bold().to_string());
                }
            }
            parts.push(segment);
        }
    }
    if queue_depth > 0 {
        parts.push(format!("q:{}", queue_depth));
    }
    // TASK-648 (ADR-3): the advisor seat owns intake triage, so its statusline
    // surfaces the active draft backlog (untriaged drafts to disposition). Only
    // for the advisor — other roles don't clear this queue — and only when
    // non-empty, so a clear backlog stays quiet.
    // trace:TASK-648 | ai:claude
    // trace:BUG-1171 | ai:codex
    if effective_role_name == "advisor" {
        let draft_backlog_depth = read_draft_backlog_depth(&cache_path);
        if let Some(segment) = draft_backlog_statusline_segment(draft_backlog_depth) {
            parts.push(segment.cyan().to_string());
        }
    }
    // STORY-1698: an active fire-fighting mandate is loud on every seat's
    // statusline — the advisor is shipping held PRs until it lapses.
    // trace:STORY-1698 | ai:claude
    // trace:STORY-2346 | ai:codex
    let mandate_state = crate::gate::mandate::current_state();
    let mandate_now = chrono::Utc::now();
    if let Some(segment) = crate::mandate::statusline_segment(&mandate_state, mandate_now) {
        parts.push(segment.red().bold().to_string());
        if let (Some(_), Ok(dir)) = (&main, crate::gate::mandate::mandate_dir()) {
            crate::mandate::notify_expiry(&dir, &project_root, &mandate_state, mandate_now);
        }
    }
    // STORY-539: surface URGENT unread mailbox messages so an out-of-band
    // escalation/"stop" doesn't sit unseen. Only urgent-unread is loud — a
    // normal informational message stays quiet (the mailbox is a deliberately
    // lightweight channel). Identity is this shell's user id (BUG-89), matching
    // `aida mailbox inbox`. trace:STORY-539 | ai:claude
    let identity_root = std::env::current_dir()
        .ok()
        .and_then(|cwd| crate::find_aida_project_root_from(&cwd).ok());
    let facts = match identity_root.as_deref() {
        Some(root) if root != project_root => crate::collect_mail_identity_facts_in(Some(root)),
        root => crate::mailbox_root::mail_identity_at(root.and(main.as_deref())),
    };
    use sha2::{Digest, Sha256};
    let key = format!("{:x}", Sha256::digest(format!("{facts:?}")));
    let urgent = kept.fresh(kept.mail.get(&key).copied()).or_else(|| {
        let asked = kept::now();
        let (_, mail) = crate::mailbox_view::snapshot_view_with_list(
            &project_root,
            &project_root.join(".aida-store"),
            &aida_core::mailbox_logical::ResolvedAudience::from_facts(&facts),
            &aida_core::mailbox_logical::Query::Inbox,
            &crate::mailbox_view::passive_limits(),
            list,
        );
        let count = crate::statusline_counts::urgent_count(&mail);
        if !mail.is_partial() {
            let stamped = kept.stamp(asked, count.unwrap_or(0));
            kept.mail.insert(key, stamped);
        }
        count
    });
    if let Some(urgent) = urgent {
        if urgent > 0 {
            parts.push(
                format!(
                    "{} mail:{}",
                    crate::glyph(crate::glyphs::Glyph::Warning),
                    urgent
                )
                .red()
                .bold()
                .to_string(),
            );
        }
    }
    // Cache freshness: only surface non-fresh states. Fresh is the boring
    // default; rendering it on every prompt is noise.
    //   stale  → red    (cache lags local; next read rebuilds — slow)
    //   behind → red    (local lags origin; run `aida db sync --pull`)
    //   ?      → yellow (origin freshness unknown — STORY-79 not run lately
    //                    or no origin/aida-store ref; informational, not red)
    // trace:STORY-78 | ai:claude
    if let Some(f) = cache_freshness {
        if let Some(label) = f.label() {
            let colored = match f {
                CacheFreshness::Unknown => format!("cache:{}", label).yellow().to_string(),
                _ => format!("cache:{}", label).red().to_string(),
            };
            parts.push(colored);
        }
    }
    // TASK-101: base-freshness — surface when the active lease's branch has
    // fallen behind `origin/main` by N >= threshold commits, so an in-flight
    // session sees it's working on a stale base *during* the session, not just
    // at the queue-work/queue-done gates. Threshold-gated (default 5) + on/off
    // via `[statusline] base_freshness_check`. Cheap + best-effort: only
    // sessions with a live lease on a non-default branch pay the local
    // `git rev-list --count` (NO fetch — reads whatever `origin/main` is locally
    // known), and any git failure stays silent. Loud (red) past 4× threshold.
    // trace:TASK-101 | ai:claude
    if let Some(l) = lease.as_ref() {
        let (bf_enabled, bf_threshold) = statusline_base_freshness_config(&project_root);
        if bf_enabled && !l.branch.is_empty() && l.branch != "main" {
            if let Some(behind) = commits_behind_origin_main(&project_root, &l.branch) {
                if let Some(text) = base_behind_indicator(behind, bf_threshold) {
                    let loud = behind >= bf_threshold.saturating_mul(4);
                    let seg = if loud {
                        text.red().bold().to_string()
                    } else {
                        text.yellow().to_string()
                    };
                    parts.push(seg);
                }
            }
        }
    }
    // STORY-1648: compact marker while the primary checkout has drifted
    // (uncommitted edits, untracked files, off main, or diverged from its
    // upstream). One `git status` that takes no index lock; a clean checkout
    // or any git failure renders nothing. Read-only.
    // trace:TASK-1727 | ai:antigravity
    // The colour decision is read once from the real setting (already forced
    // by `apply_color_mode`) and passed in, so the segment builder never
    // consults or toggles the process-wide override itself.
    // trace:TASK-1727 | ai:claude
    let drift_color = colored::control::SHOULD_COLORIZE.should_colorize();
    let mut marker = kept.fresh(kept.drift.as_ref().map(|(t, d)| (*t, d.4)));
    let probe = drain_root.filter(|_| marker.is_none());
    let asked = kept::now();
    if let Some(d) = probe.and_then(crate::main_checkout_drift::probe) {
        let changed = d.is_drifted();
        marker = Some(changed);
        let counts = (d.tracked.len(), d.untracked.len());
        let drift = (d.branch, d.ahead, d.behind, counts, changed);
        kept.drift = Some(kept.stamp(asked, drift));
    }
    if drain_root.is_some() && marker == Some(true) {
        parts.push(format_drift(drift_color));
    }
    // sess:<scope> segment — emitted when cwd resolves into an active
    // session lease's worktree. TASK-282: this standalone segment now
    // renders only when there is NO @SPEC segment to fold into (no active
    // role). With a role active, the session anchor lives inside
    // `@<scope> [sess:…]` (rendered above) and a separate `sess:` segment
    // would just repeat it. The TASK-60 batch/branch suffix is preserved
    // either way — without it, three sessions on EPIC-20 (batch3, batch4,
    // batch5) would all render `sess:EPIC-20`, losing the only thing
    // distinguishing them. trace:STORY-53 trace:TASK-60 trace:TASK-282 | ai:claude
    // TASK-645: `role_is_default` is the old `role.is_none()` — no explicit
    // role entered, so the @<scope> role segment carried no session anchor
    // and the standalone `sess:` segment still earns its place.
    if role_is_default {
        if let Some(l) = lease.as_ref() {
            let suffix = derive_session_branch_suffix(&l.scope, &l.branch);
            let label = sess_label_with_suffix(&l.scope, &suffix, SESS_LABEL_MAX);
            parts.push(format!("sess:{}", label).yellow().bold().to_string());
        }
    }
    // STORY-1843 C2: this session's end was refused to keep its tree's mail
    // (lease stamped `ending_retained_at`): it is not active work, so say so.
    // trace:STORY-1843 | ai:claude
    if let Some(segment) = lease.as_ref().and_then(ending_retained_segment) {
        parts.push(segment.red().bold().to_string());
    }
    // wt:<name> segment — emitted only when the session worktree's
    // directory name diverges from the scope-derived slug. `aida session
    // start` auto-names worktrees `<repo>-<slug>`, so the common case
    // renders nothing rather than echoing @<scope>; an explicit `--path`
    // that names the worktree something else is the divergence this
    // segment exists to surface. trace:TASK-282 | ai:claude
    if let Some(l) = lease.as_ref() {
        if let Some(seg) = wt_divergence_segment(&l.worktree_path, &l.slug) {
            parts.push(seg.yellow().bold().to_string());
        }
    }
    // TASK-756/TASK-783: operator-presence segment. Only the effective `away`
    // state is surfaced (a short glyph + word + compact TTL-remaining, e.g.
    // `away 2h`) — `home` is the boring default and stays quiet, matching
    // the cache/freshness "only the non-default is noise-worthy" contract.
    // READ-ONLY: this goes through the non-flipping `statusline_away_remaining`
    // (→ `current_presence`/`effective_presence`), NEVER
    // `auto_flip_if_interactive` — else rendering the statusline on every
    // prompt would itself flip the operator home and `away` could never show.
    // trace:TASK-756 trace:TASK-783
    if let Some(remaining) = presence::statusline_away_remaining(chrono::Utc::now()) {
        parts.push(
            format!(
                "{} away {}",
                crate::glyph(crate::glyphs::Glyph::Away),
                remaining
            )
            .yellow()
            .bold()
            .to_string(),
        );
    }
    // STORY-624: solo-mode segment — surfaced only while active (off is the
    // quiet default, matching the away segment). trace:STORY-624 | ai:claude
    if let Some(marker) = presence::statusline_solo_marker(chrono::Utc::now()) {
        parts.push(marker.magenta().bold().to_string());
    }
    // trace:STORY-2336 | ai:codex — local cache only, no forge probe.
    let mut idle = kept.fresh(kept.idle);
    if let Some(root) = main.as_deref().filter(|_| idle.is_none()) {
        let asked = kept::now();
        idle = crate::idle_eligible::statusline_count(root);
        kept.idle = idle.map(|n| kept.stamp(asked, n));
    }
    let idle = main.and(idle).unwrap_or(0);
    kept.save();
    if idle > 0 {
        parts.push(format!("idle eligible:{idle}"));
    }
    // trace:TASK-2631 | ai:codex
    if let Some(segment) = native_containment_statusline_segment(&project_root, client) {
        parts.push(segment);
    }
    let aida_segment = parts.join(&separator);
    // trace:TASK-1479 | ai:claude — opt-in client-live merge. Only reads
    // stdin when a client was named; plain `aida statusline` (client: None)
    // is byte-for-byte unchanged from before this task. `read_stdin_payload`
    // skips the read entirely on a TTY, and bounds any piped read to a
    // ~200ms deadline (STDIN_READ_DEADLINE) so an open pipe/FIFO that never
    // sends EOF can't wedge this hot path — both cases degrade to the
    // AIDA-only segment, and the raw payload is never logged.
    let line = match client {
        Some(name) => {
            let live = raw_payload.map(|raw| match name {
                "claude" => statusline_claude_adapter::parse_claude_payload(&raw),
                "antigravity" | "agy" => statusline_agy_adapter::parse_agy_payload(&raw),
                _ => Default::default(),
            });
            let columns = statusline_contract::statusline_terminal_width();
            statusline_contract::format_combined(&aida_segment, live.as_ref(), columns)
        }
        None => aida_segment,
    };
    if title {
        // trace:TASK-896 — emit the (plain) one-liner as an OSC 2 set-window-title
        // escape. No trailing newline / body text: a prompt that runs
        // `aida statusline title` updates only the terminal title bar / tmux
        // window name, giving a Codex (or any non-command-footer) session the same
        // AIDA role/queue/inbox context Claude Code shows in its statusLine footer.
        print!("{}", osc_terminal_title(&line));
    } else {
        println!("{line}");
    }
    Ok(())
}

/// The role that routes queue depth and @SPEC, plus whether it is the
/// implicit default. The label (`label_role`, already resolved) routes when
/// set; with no label, a validated grant's seat routes instead.
// trace:BUG-1924 | ai:claude
pub(crate) fn routing_role(
    display: &crate::gate::seat_authority::RoleDisplay,
    raw_label: Option<&str>,
    label_role: (String, bool),
) -> (String, bool) {
    match (display, raw_label) {
        (crate::gate::seat_authority::RoleDisplay::Held(seat), None) => (seat.clone(), false),
        _ => label_role,
    }
}

/// Plain text of the statusline role segment, plus whether it warrants the
/// warning colour. The displayed name comes from the validated seat grant
/// (`display`); `routing_role` is the label-derived role used only when no
/// label or grant exists (the implicit default). A label without a valid
/// grant renders `role:<label> (no grant)` in the warning colour.
// trace:BUG-1924 | ai:claude
pub(crate) fn role_display_segment_text(
    display: &crate::gate::seat_authority::RoleDisplay,
    routing_role: &str,
    session_role: Option<&str>,
    warn_enabled: bool,
) -> (String, bool) {
    use crate::gate::seat_authority::RoleDisplay;
    match display {
        RoleDisplay::Held(seat) => role_segment_text(seat, session_role, warn_enabled),
        RoleDisplay::Ungranted(label) => {
            // Tag the role itself, ahead of any session-mismatch suffix.
            let (text, _) = role_segment_text(label, session_role, warn_enabled);
            let head = format!("role:{label}");
            (text.replacen(&head, &format!("{head} (no grant)"), 1), true)
        }
        RoleDisplay::Default => {
            let (text, mismatch) = role_segment_text(routing_role, session_role, warn_enabled);
            (format!("{text} (default)"), mismatch)
        }
    }
}

pub(crate) fn draft_backlog_statusline_segment(depth: usize) -> Option<String> {
    (depth > 0).then(|| format!("drafts:{}", depth))
}

/// Compact marker segment rendered in the status line when the primary
/// checkout has drifted (uncommitted edits, untracked files, off main, or
/// diverged from its upstream). One `git status` that takes no index lock;
/// returns `None` for a clean checkout, non-repository, or any git failure.
/// `color` selects the bold-red rendering; the caller derives it from the
/// effective colour setting.
// trace:STORY-1648 | ai:claude
// trace:TASK-1727 | ai:antigravity
// trace:TASK-1727 | ai:claude
#[cfg(test)]
pub(crate) fn primary_checkout_drift_statusline_segment(
    drain_root: &std::path::Path,
    color: bool,
) -> Option<String> {
    drift_statusline_segment(
        crate::main_checkout_drift::probe(drain_root).as_ref(),
        color,
    )
}

/// Pure rendering of the drift segment from an already-probed state. The
/// bold-red form is written as literal ANSI (`ESC[1;31m … ESC[0m`, the same
/// bytes `colored` emits for `.red().bold()`) so rendering never depends on
/// the process-wide `colored` override.
// trace:TASK-1727 | ai:claude
#[cfg(test)]
pub(crate) fn drift_statusline_segment(
    drift: Option<&crate::main_checkout_drift::CheckoutDrift>,
    color: bool,
) -> Option<String> {
    crate::main_checkout_drift::statusline_marker(drift).map(|_| format_drift(color))
}

fn format_drift(color: bool) -> String {
    let marker = crate::main_checkout_drift::STATUSLINE_MARKER;
    if color {
        format!("\u{1b}[1;31m{marker}\u{1b}[0m")
    } else {
        marker.to_string()
    }
}

/// Wrap a status line in an OSC 2 set-window-title escape sequence
/// (`ESC ] 2 ; <text> BEL`). Control chars are stripped — they would
/// prematurely terminate the OSC string or corrupt the terminal — so the
/// title carries only the printable AIDA segment. This is the in-agent
/// parity surface for clients whose footer cannot run `aida statusline`
/// directly (e.g. Codex CLI): the AIDA segment rides the terminal title.
// trace:TASK-896
pub(crate) fn osc_terminal_title(line: &str) -> String {
    let safe: String = line.chars().filter(|c| !c.is_control()).collect();
    format!("\x1b]2;{safe}\x07")
}

// ----------------------------------------------------------------------------
// `aida statusline setup` — opt-in AIDA-aware statusline bootstrap.
//
// AIDA's bootstrap goal is to make other projects agent-ready without
// forcing a house style, so enabling the AIDA-aware statusline is a
// deliberate, opt-in step. `aida statusline` (no subcommand) renders the
// one-liner — the quiet default; `aida statusline setup` prints (or, for
// Claude Code, installs) client-appropriate statusline configuration.
// trace:TASK-0414
// ----------------------------------------------------------------------------

// trace:TASK-0414
/// The command Claude Code runs for its `statusLine`. Renders the AIDA
/// one-liner with color forced on (Claude Code pipes the command with no
/// TTY, so `--color=auto` would emit plain text); falls back to the cwd
/// when `aida` is not on PATH or the cwd is outside an AIDA project. Kept
/// in sync with the scaffolder's STATUSLINE_COMMAND so init-scaffolded and
/// setup-installed config agree. No bashisms — runs under /bin/sh (dash).
pub(crate) const STATUSLINE_SETUP_COMMAND: &str =
    "aida statusline --color=always 2>/dev/null || printf '%s' \"$(pwd)\"";

/// Render the Claude Code `settings.json` `statusLine` block as a snippet
/// the user can paste (or that `--install` merges in).
// trace:TASK-0414
pub(crate) fn claude_statusline_block() -> serde_json::Value {
    serde_json::json!({
        "type": "command",
        "command": STATUSLINE_SETUP_COMMAND,
    })
}

/// Render the Antigravity `settings.json` statusLine/title fragment. Antigravity
/// can run a command for both the footer and terminal title, so it gets the full
/// Claude command-backed statusline plus AIDA's OSC-title parity hook.
// trace:TASK-1199 | ai:codex
pub(crate) fn antigravity_statusline_fragment(stack_with_default: bool) -> serde_json::Value {
    serde_json::json!({
        "statusLine": {
            "type": "command",
            "command": STATUSLINE_SETUP_COMMAND,
            "stack_with_default": stack_with_default,
        },
        "title": {
            "type": "command",
            "command": "aida statusline title",
        },
    })
}

/// Print the Claude Code statusline setup guidance (and the JSON snippet).
// trace:TASK-0414
fn print_claude_statusline_setup(settings_path: &std::path::Path) {
    let snippet = serde_json::to_string_pretty(&serde_json::json!({
        "statusLine": claude_statusline_block(),
    }))
    .unwrap_or_else(|_| "{}".to_string());

    println!("Claude Code — command-backed statusLine");
    println!("  Add this to {}:", settings_path.display());
    println!();
    for line in snippet.lines() {
        println!("  {line}");
    }
    println!();
    println!("  Or install it for this project:");
    println!("    aida statusline setup --client claude --install");
    println!();
    println!("  To disable later, remove the \"statusLine\" key from");
    println!(
        "  {} (or run `aida statusline setup --client claude --install` after",
        settings_path.display()
    );
    println!("  deleting it to re-add). Claude Code falls back to its built-in footer.");
    println!();
    println!("  Richer footer (opt-in): add `--client claude` to the command above to");
    println!("  merge Claude Code's own live model/context-window fields alongside the");
    println!("  AIDA segment (reads the statusLine JSON Claude Code already pipes on");
    println!("  stdin). See docs/internal/agents/statusline-contract.md.");
}

/// Print the Antigravity statusline setup guidance (and the JSON fragment).
// trace:TASK-1199 | ai:codex
fn print_antigravity_statusline_setup(settings_path: &std::path::Path, stack_with_default: bool) {
    println!(
        "{}",
        antigravity_statusline_setup_text(settings_path, stack_with_default)
    );
}

// trace:TASK-1199 | ai:codex
fn antigravity_statusline_setup_text(
    settings_path: &std::path::Path,
    stack_with_default: bool,
) -> String {
    let snippet =
        serde_json::to_string_pretty(&antigravity_statusline_fragment(stack_with_default))
            .unwrap_or_else(|_| "{}".to_string());

    [
        "Antigravity CLI — command-backed statusLine + title".to_string(),
        format!("  Add this to {}:", settings_path.display()),
        String::new(),
        snippet
            .lines()
            .map(|line| format!("  {line}"))
            .collect::<Vec<_>>()
            .join("\n"),
        String::new(),
        "  Or install it for this user:".to_string(),
        "    aida statusline setup --client antigravity --install".to_string(),
        String::new(),
        "  Use `--replace-default` to emit/install `stack_with_default: false`.".to_string(),
        "  To disable later, remove the \"statusLine\" and \"title\" keys from".to_string(),
        format!("  {}.", settings_path.display()),
        String::new(),
        "  Richer footer (opt-in): add `--client antigravity` (alias `agy`) to the".to_string(),
        "  statusLine command above to merge Agy's own live model/context/activity/VCS".to_string(),
        "  fields alongside the AIDA segment, when Agy pipes that payload on stdin. See"
            .to_string(),
        "  docs/internal/agents/statusline-contract.md.".to_string(),
    ]
    .join("\n")
}

#[cfg(test)]
// trace:TASK-1199 | ai:codex
pub(crate) fn print_statusline_setup_text_for_test(
    client: &str,
    stack_with_default: bool,
) -> String {
    let claude_path = std::path::Path::new("/tmp/aida-test/.claude/settings.json");
    let antigravity_path =
        std::path::Path::new("/tmp/aida-test/.gemini/antigravity-cli/settings.json");
    match client {
        "codex" => codex_statusline_setup_text(),
        "antigravity" => antigravity_statusline_setup_text(antigravity_path, stack_with_default),
        "all" => [
            "Claude Code — command-backed statusLine".to_string(),
            format!("  Add this to {}:", claude_path.display()),
            codex_statusline_setup_text(),
            antigravity_statusline_setup_text(antigravity_path, stack_with_default),
        ]
        .join("\n\n"),
        _ => "Claude Code — command-backed statusLine".to_string(),
    }
}

/// Render the Codex TUI footer guidance. Codex's footer renders built-in
/// item IDs only — it does NOT run `aida statusline` as a command — so we
/// configure companion built-in fields, disable Codex's terminal-title writer
/// so it does not fight external status integrations, and point at tmux for
/// the full AIDA-aware segment.
// trace:TASK-0414
// trace:TASK-896
// trace:TASK-1188 | ai:codex
pub(crate) fn codex_statusline_setup_text() -> String {
    [
        "Codex CLI — built-in TUI footer",
        "  Codex's footer renders built-in item IDs; it does not run",
        "  `aida statusline` as a command. Configure the companion built-in",
        "  fields in `~/.codex/config.toml` (personal) or a trusted project's",
        "  `.codex/config.toml` (team):",
        "",
        "  [tui]",
        "  status_line = [\"model-with-reasoning\", \"context-remaining\", \"git-branch\", \"current-dir\"]",
        "  terminal_title = null",
        "",
        "  `terminal_title = null` disables Codex's OSC title writer. Current",
        "  Codex releases overwrite shell prompt title hooks, so this prevents",
        "  Codex from racing AIDA or your multiplexer for terminal-title ownership.",
        "",
        "  Recommended full-fidelity path: put the AIDA segment in your",
        "  multiplexer status line so it survives inside any Codex or Claude",
        "  session:",
        "",
        "    # tmux",
        "    set -g status-right '#(cd #{q:pane_current_path} && aida statusline --color=never --tmux-pane-pid #{pane_pid})'",
        "    set -g status-interval 15",
        "",
        "  `aida statusbar --plain` is the lower-cost ambient meter variant for",
        "  the same tmux `status-right` slot.",
        "",
        "  Tripwire: at each competitive refresh, re-check upstream Codex for a",
        "  command-backed `[tui] status_line` item. If that lands, prefer the",
        "  native footer over the tmux/title workaround.",
        "",
        "  Why no `--client codex` live-field adapter: Codex's footer never runs a",
        "  command and so never pipes a stdin JSON payload — there's nothing for an",
        "  adapter to parse. `--client claude`/`--client antigravity` (see",
        "  docs/internal/agents/statusline-contract.md) merge model/context/activity/VCS from",
        "  a client's own live payload; Codex's built-in items above are the closest",
        "  in-footer equivalent for this client.",
        "",
        "  To disable later, remove the `[tui] status_line` and `terminal_title`",
        "  lines (or the whole `[tui]` block) from your Codex config.toml.",
    ]
    .join("\n")
}

fn print_codex_statusline_setup() {
    println!("{}", codex_statusline_setup_text());
}

/// Merge the AIDA `statusLine` block into `.claude/settings.json`,
/// preserving any existing keys (hooks, etc.). Creates the file if absent.
/// Returns whether the file was created (vs merged).
// trace:TASK-0414
pub(crate) fn install_claude_statusline(settings_path: &std::path::Path) -> Result<bool> {
    let existed = settings_path.exists();
    let mut root: serde_json::Value = if existed {
        let raw = std::fs::read_to_string(settings_path).with_context(|| {
            format!(
                "reading existing settings.json at {}",
                settings_path.display()
            )
        })?;
        serde_json::from_str(&raw).with_context(|| {
            format!(
                "{} is not valid JSON — fix it by hand, then re-run install",
                settings_path.display()
            )
        })?
    } else {
        if let Some(parent) = settings_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {} for settings.json", parent.display()))?;
        }
        serde_json::json!({})
    };

    let obj = root
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("{} is not a JSON object", settings_path.display()))?;
    obj.insert("statusLine".to_string(), claude_statusline_block());

    let mut serialized = serde_json::to_string_pretty(&root)?;
    serialized.push('\n');
    std::fs::write(settings_path, serialized)
        .with_context(|| format!("writing {}", settings_path.display()))?;
    Ok(!existed)
}

/// Merge the AIDA Antigravity `statusLine` and `title` blocks into
/// `~/.gemini/antigravity-cli/settings.json` (or an override path), preserving
/// unrelated keys. Existing valid files are backed up before writing; invalid
/// JSON is refused untouched, matching Antigravity's own save behavior.
// trace:TASK-1199 | ai:codex
pub(crate) fn install_antigravity_statusline(
    settings_path: &std::path::Path,
    stack_with_default: bool,
) -> Result<(bool, Option<std::path::PathBuf>)> {
    let existed = settings_path.exists();
    let mut root: serde_json::Value = if existed {
        let raw = std::fs::read_to_string(settings_path).with_context(|| {
            format!(
                "reading existing settings.json at {}",
                settings_path.display()
            )
        })?;
        serde_json::from_str(&raw).with_context(|| {
            format!(
                "{} is not valid JSON — fix it by hand, then re-run install",
                settings_path.display()
            )
        })?
    } else {
        if let Some(parent) = settings_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {} for settings.json", parent.display()))?;
        }
        serde_json::json!({})
    };

    let obj = root
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("{} is not a JSON object", settings_path.display()))?;
    let fragment = antigravity_statusline_fragment(stack_with_default);
    let fragment_obj = fragment.as_object().ok_or_else(|| {
        anyhow::anyhow!("internal Antigravity statusline fragment was not an object")
    })?;
    for (key, value) in fragment_obj {
        obj.insert(key.clone(), value.clone());
    }

    let backup_path = if existed {
        let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
        let backup = settings_path.with_extension(format!("json.aida-bak-{stamp}"));
        std::fs::copy(settings_path, &backup).with_context(|| {
            format!(
                "writing backup {} before updating {}",
                backup.display(),
                settings_path.display()
            )
        })?;
        Some(backup)
    } else {
        None
    };

    let mut serialized = serde_json::to_string_pretty(&root)?;
    serialized.push('\n');
    std::fs::write(settings_path, serialized)
        .with_context(|| format!("writing {}", settings_path.display()))?;
    Ok((!existed, backup_path))
}

// trace:TASK-1199 | ai:codex
fn default_antigravity_settings_path() -> Result<std::path::PathBuf> {
    if let Ok(raw) = std::env::var("AIDA_ANTIGRAVITY_SETTINGS") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Ok(std::path::PathBuf::from(trimmed));
        }
    }
    let home = crate::home_dir()
        .context("HOME not set; cannot locate ~/.gemini/antigravity-cli/settings.json")?;
    Ok(home
        .join(".gemini")
        .join("antigravity-cli")
        .join("settings.json"))
}

// trace:TASK-0414
/// Dispatch for `aida statusline setup`.
pub(crate) fn handle_statusline_setup_command(action: &cli::StatuslineAction) -> Result<()> {
    let cli::StatuslineAction::Setup {
        client,
        install,
        settings_path,
        replace_default,
    } = action
    else {
        anyhow::bail!("statusline setup handler received a non-setup action");
    };

    let project_root = statusline_project_root();
    let claude_settings_path = project_root.join(".claude").join("settings.json");
    let antigravity_settings_path = || -> Result<std::path::PathBuf> {
        match settings_path {
            Some(path) => Ok(path.clone()),
            None => default_antigravity_settings_path(),
        }
    };
    let antigravity_stack_with_default = !*replace_default;

    match client.as_str() {
        "claude" => {
            if *install {
                let created = install_claude_statusline(&claude_settings_path)?;
                if created {
                    println!(
                        "Created {} with the AIDA statusLine.",
                        claude_settings_path.display()
                    );
                } else {
                    println!(
                        "Merged the AIDA statusLine into {} (existing keys preserved).",
                        claude_settings_path.display()
                    );
                }
                println!(
                    "To disable later, remove the \"statusLine\" key from {}.",
                    claude_settings_path.display()
                );
            } else {
                print_claude_statusline_setup(&claude_settings_path);
            }
        }
        "codex" => {
            if *install {
                anyhow::bail!(
                    "Codex's footer config is hand-edited and cannot be auto-installed.\n\
                     Run `aida statusline setup --client codex` to print the snippet."
                );
            }
            print_codex_statusline_setup();
        }
        "antigravity" => {
            let antigravity_settings_path = antigravity_settings_path()?;
            if *install {
                let (created, backup_path) = install_antigravity_statusline(
                    &antigravity_settings_path,
                    antigravity_stack_with_default,
                )?;
                if created {
                    println!(
                        "Created {} with the AIDA statusLine and title command.",
                        antigravity_settings_path.display()
                    );
                } else {
                    println!(
                        "Merged the AIDA statusLine and title command into {} (existing keys preserved).",
                        antigravity_settings_path.display()
                    );
                    if let Some(backup) = backup_path {
                        println!("Backup: {}", backup.display());
                    }
                }
                println!(
                    "To disable later, remove the \"statusLine\" and \"title\" keys from {}.",
                    antigravity_settings_path.display()
                );
            } else {
                print_antigravity_statusline_setup(
                    &antigravity_settings_path,
                    antigravity_stack_with_default,
                );
            }
        }
        // "all" (default): print every supported client's guidance. Install
        // is meaningless for the mixed view, so it prints rather than writes.
        _ => {
            if *install {
                anyhow::bail!(
                    "--install needs a specific client. Use `--client claude --install` or `--client antigravity --install`."
                );
            }
            print_claude_statusline_setup(&claude_settings_path);
            println!();
            print_codex_statusline_setup();
            println!();
            let antigravity_settings_path = antigravity_settings_path()?;
            print_antigravity_statusline_setup(
                &antigravity_settings_path,
                antigravity_stack_with_default,
            );
        }
    }
    Ok(())
}

// trace:TASK-60 | ai:claude
/// TASK-60: pure function deciding what (if anything) to append to
/// the `sess:` segment given the lease scope and branch. Returns an
/// empty string when the branch already matches the slugified scope
/// (no point repeating "epic-20" after "EPIC-20"). Otherwise either
/// `#<suffix>` (when branch shares the scope's slug prefix — the
/// common `epic-N-batchM` pattern) or `@<branch>` (free-form).
pub(crate) fn derive_session_branch_suffix(scope: &str, branch: &str) -> String {
    let scope_slug = slugify(scope);
    if scope_slug.is_empty() || branch == scope_slug {
        return String::new();
    }
    let prefix = format!("{}-", scope_slug);
    if let Some(rest) = branch.strip_prefix(&prefix) {
        if !rest.is_empty() {
            return format!("#{}", rest);
        }
    }
    format!("@{}", branch)
}

/// STORY-1843 C2: the statusline segment for a session whose end was refused
/// to keep its mail; `None` for every other lease.
// trace:STORY-1843 | ai:claude
pub(crate) fn ending_retained_segment(lease: &SessionLease) -> Option<String> {
    crate::leases::is_ending_retained(lease).then(|| "end-refused:mail-kept".to_string())
}

// trace:TASK-60 | ai:claude
/// TASK-60: assemble the `sess:` label, fitting scope + suffix into
/// `max_total` characters. Scope is truncated first if the combined
/// length overflows.
pub(crate) fn sess_label_with_suffix(scope: &str, suffix: &str, max_total: usize) -> String {
    if suffix.is_empty() {
        return truncate(scope, max_total).to_string();
    }
    let suffix_len = suffix.chars().count();
    if suffix_len >= max_total {
        // Pathological — suffix alone overflows. Render scope-truncated
        // anyway so the segment still shows context.
        return truncate(scope, max_total).to_string();
    }
    let scope_budget = max_total - suffix_len;
    let scope_part = truncate(scope, scope_budget);
    format!("{}{}", scope_part, suffix)
}

// trace:TASK-282 | ai:claude
/// TASK-282: the `[sess:<anchor>]` annotation folded into the `@SPEC`
/// statusline segment. Returns `None` when the session anchor is
/// redundant with the `@<scope>` label — identical scope AND no
/// batch/branch suffix, the boring common case where a separate `sess:`
/// segment would only repeat `@`. Returns `Some("[sess:<label>]")` on
/// divergence: a child-spec `@` (current scope ≠ session anchor) or a
/// batch suffix the bare `@<scope>` can't carry. Keeping the suffix as a
/// divergence trigger preserves TASK-60's batch disambiguation (three
/// EPIC-20 batches stay distinguishable even when `@` equals the scope).
pub(crate) fn sess_anchor_annotation(
    at_spec: &str,
    sess_scope: &str,
    suffix: &str,
) -> Option<String> {
    if at_spec == sess_scope && suffix.is_empty() {
        return None;
    }
    let label = sess_label_with_suffix(sess_scope, suffix, SESS_LABEL_MAX);
    Some(format!("[sess:{}]", label))
}

// trace:TASK-282 | ai:claude
/// TASK-282: the `wt:<name>` statusline segment. Returns `Some` only when
/// the session worktree's directory name diverges from the scope slug.
/// `aida session start` auto-names worktrees `<repo>-<slug>` (and a bare
/// `<slug>` dir also counts as matching), so the common case renders
/// nothing rather than echoing `@<scope>`. An explicit `--path` that
/// names the worktree something else (e.g. `hot-fix`) is the divergence
/// the segment exists to surface. The matched name is truncated to the
/// `sess:` budget so a long path doesn't blow the line width.
pub(crate) fn wt_divergence_segment(worktree_path: &std::path::Path, slug: &str) -> Option<String> {
    let basename = worktree_path.file_name().and_then(|s| s.to_str())?;
    if slug.is_empty() {
        return None;
    }
    let matches = basename == slug || basename.ends_with(&format!("-{}", slug));
    if matches {
        None
    } else {
        Some(format!("wt:{}", truncate(basename, SESS_LABEL_MAX)))
    }
}

/// One-line project + role summary suitable for shell prompts and
/// the `statusLine.command` setting in ~/.claude/settings.json.
/// Sub-50ms (reads the cache + the orphan-store queue YAML). Format:
///   aida · <project> · role:<name> · @SPEC · q:N · cache:fresh|stale
/// Where `q:N` is the depth of the queue routed to the active role
/// (omitted when zero).
// trace:FR-1-041 | ai:claude
// trace:TASK-1214 | ai:codex
#[derive(clap::Parser, Debug)]
#[clap(name = "statusline")]
pub(crate) struct StatuslineArgs {
    /// When to emit ANSI color: `auto` (default — color iff stdout
    /// is a TTY and `NO_COLOR` is unset), `always`, `never`.
    #[clap(long, value_parser = ["auto", "always", "never"], default_value = "auto")]
    pub color: String,

    /// Merge live fields from a client's stdin JSON payload into the
    /// AIDA segment: model, context-window usage, activity, and VCS
    /// branch where the client sends them. `claude` parses Claude
    /// Code's statusLine JSON; `antigravity` (alias `agy`) parses
    /// Antigravity's live agent-state JSON. Omit for the default,
    /// AIDA-only segment — this never reads stdin unless a client is
    /// named, so plain `aida statusline` is unaffected. When stdin is
    /// a TTY (no payload piped), or a piped read doesn't finish within
    /// ~200ms (an open pipe with no data waiting), this degrades to
    /// the AIDA-only segment rather than blocking. See
    /// docs/internal/agents/statusline-contract.md.
    // trace:TASK-1479 | ai:claude
    #[clap(long, value_parser = ["claude", "antigravity", "agy"])]
    pub client: Option<String>,

    /// The tmux pane's shell pid (`#{pane_pid}`). A tmux `#(...)` render
    /// runs in tmux's own environment, so this is how it finds the agent
    /// session running in that pane and shows its handle.
    // trace:STORY-1843 | ai:claude
    #[clap(long, hide = true)]
    pub tmux_pane_pid: Option<u32>,

    /// Opt-in bootstrap helper. With no subcommand, `aida statusline`
    /// renders the one-liner (the default, quiet behavior); the
    /// `setup` subcommand prints (or installs) client-appropriate
    /// statusline configuration.
    // trace:TASK-0414
    #[clap(subcommand)]
    pub action: Option<crate::cli::StatuslineAction>,
}

/// The handle segment's value: the session named by the client payload or
/// the running client's own session variable, else the agent session that
/// spawned this render (Claude and Agy run the command themselves), else,
/// for a tmux `#(aida statusline --tmux-pane-pid #{pane_pid})` render that
/// runs in tmux's environment (the Codex integration), the agent running in
/// that pane. `None` when nothing identifies a session.
///
/// Agy's `conversationId` is documented for hook payloads (Antigravity CLI
/// 1.4.2 builtin `agy-customizations/docs/hooks.md`, "Common Input
/// Fields"); its statusline payload is not documented upstream, so an Agy
/// render that carries no id resolves by ancestry instead.
// trace:STORY-1843 | ai:claude
pub(crate) fn statusline_session_handle(
    project_root: &std::path::Path,
    client: Option<&str>,
    raw_payload: Option<&str>,
    tmux_pane_pid: Option<u32>,
) -> Option<String> {
    let vendor = client
        .map(str::to_string)
        .unwrap_or_else(crate::agent_registry::detect_agent_type);
    let payload_session_id = raw_payload.and_then(crate::agent_handle::session_id_from_payload);
    let session_id = payload_session_id
        .clone()
        .or_else(|| crate::agent_handle::current_native_session_id_for(&vendor));
    if let Some(handle) = crate::agent_handle::current_session_handle_for(
        project_root,
        session_id.as_deref(),
        &vendor,
    ) {
        return Some(handle);
    }
    if let Some(pane) = tmux_pane_pid {
        return crate::agent_handle::session_handle_in_pane(project_root, pane);
    }
    // A client renders through a child process it spawned; a session id it
    // did not supply means no ancestry guess for Codex/plain renders. A
    // payload session id that matched no row is a session not registered
    // yet: ancestry would find its parent's handle. trace:STORY-1843 | ai:claude
    client
        .filter(|_| payload_session_id.is_none())
        .and_then(|_| {
            crate::agent_handle::session_handle_by_ancestry(project_root, std::process::id())
        })
}

pub(crate) fn run_statusline(
    matches: &clap::ArgMatches,
    usage_root: &mut Option<std::path::PathBuf>,
) -> Result<()> {
    let args = <StatuslineArgs as clap::FromArgMatches>::from_arg_matches(matches)?;
    let StatuslineArgs {
        color,
        client,
        tmux_pane_pid,
        action,
    } = &args;
    // trace:TASK-0414 — the opt-in `setup` subcommand bootstraps the
    // statusline; with no subcommand we render the one-liner (default).
    // trace:TASK-896 — `title` emits the same one-liner wrapped in an
    // OSC terminal-title escape so the AIDA segment rides the terminal
    // title bar (the in-agent parity surface for clients without a
    // command-backed footer, e.g. Codex CLI).
    // trace:TASK-1479 — `--client` opts into merging a client's live
    // stdin JSON payload (model/context/activity/VCS) with the AIDA
    // segment; omitted, behavior is unchanged (no stdin read).
    match action {
        Some(cli::StatuslineAction::Title) | None => self::handle_statusline_command(
            color,
            action.is_some(),
            client.as_deref(),
            *tmux_pane_pid,
            usage_root,
        ),
        Some(act) => handle_statusline_setup_command(act),
    }
}

// trace:STORY-1728 | ai:claude
pub(crate) static STATUSLINE: crate::cmdkit::CommandReg = crate::cmdkit::CommandReg {
    name: "statusline",
    help_after: "statusbar",
    command: <StatuslineArgs as clap::CommandFactory>::command,
    policy: |_| crate::cmdkit::CmdPolicy {
        stakeholder: crate::stakeholder_role::StakeholderAction::Write,
        per_write_auto_push: false,
        skip_role_restore_prompt: true,
        team_identity_write: false,
    },
    run: crate::cmdkit::Handler::EarlyWithRoot(run_statusline),
};

// trace:TASK-2631 | ai:codex
pub(crate) fn native_containment_statusline_segment(
    root: &std::path::Path,
    client: Option<&str>,
) -> Option<String> {
    // AIDA's actual containment marker wins over an inherited native display hint.
    // trace:TASK-2631 | ai:codex
    if session::aida_contained_env().unwrap_or(true) {
        return None;
    }
    // A stamped child reports its actual argv posture, not a later config edit.
    if let Ok(posture) = std::env::var("AIDA_CONTAINMENT_POSTURE") {
        return (posture == "native")
            .then(|| session::ContainmentPosture::Native.label().to_string());
    }
    let vendor = client
        .map(str::to_string)
        .or_else(|| std::env::var("AIDA_AGENT_TYPE").ok())
        .unwrap_or_else(|| session::resolve_headless_vendor(root).as_str().to_string());
    let requested = session::drain_contained(root).ok()?;
    matches!(
        session::containment_posture_in(root, &vendor, requested),
        Ok(session::ContainmentPosture::Native)
    )
    .then(|| format!("{vendor}: {}", session::ContainmentPosture::Native.label()))
}
