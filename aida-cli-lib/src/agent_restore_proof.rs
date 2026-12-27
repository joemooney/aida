//! Proof that the old holder of a seat is gone, before a crashed seat is
//! restored under a new grant.
// trace:STORY-HOME-1158 | ai:claude

use crate::agent_registry::{is_repo_scoped_role, AgentRegistryEntry};
use crate::mailbox_root::mail_key;
use aida_core::proc_identity::{UnknownReason, Verdict};
use std::path::Path;

/// How a refused row relates to the row chosen for the restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Relation {
    Chosen,
    SameHandle,
    SameConversation,
    SameSeat,
}

/// Why a row is not proven gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NotGone {
    Alive,
    NoProcessIdentity,
    Unknown(UnknownReason),
}

/// The first row that keeps the old holder from being proven gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HolderNotGone {
    pub(crate) id: String,
    pub(crate) name: Option<String>,
    pub(crate) pid: u32,
    pub(crate) relation: Relation,
    pub(crate) why: NotGone,
}

impl std::fmt::Display for HolderNotGone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let who = self.name.as_deref().unwrap_or(&self.id);
        let relation = match self.relation {
            Relation::Chosen => "is the holder to restore",
            Relation::SameHandle => "has the same handle",
            Relation::SameConversation => "holds the same conversation",
            Relation::SameSeat => "holds the same seat",
        };
        let why = match &self.why {
            NotGone::Alive => "is still running".to_string(),
            NotGone::NoProcessIdentity => "has no complete process identity".to_string(),
            NotGone::Unknown(reason) => format!("cannot be proven gone: {}", unknown_words(reason)),
        };
        write!(f, "agent {who} (pid {}) {relation} and {why}", self.pid)
    }
}

fn unknown_words(reason: &UnknownReason) -> String {
    match reason {
        UnknownReason::OtherNode => "it runs on another machine".into(),
        UnknownReason::MissingIdentity => "its process identity is missing".into(),
        UnknownReason::NamespaceMismatch => "it runs in another process namespace".into(),
        UnknownReason::IncompleteProcfs => "the process table could not be read in full".into(),
        UnknownReason::Unreadable(detail) => format!("its process could not be read ({detail})"),
    }
}

/// Proves that `chosen` and every row sharing its handle, its conversation or
/// its repo-wide seat run no process: each needs a complete process identity
/// and `observe` must say `Dead`. `ended_at` plays no role. Rows are judged
/// `chosen` first, then in the order of `rows`; the first refusal is returned.
///
/// Pure: the caller owes the rows. A row file that cannot be read must be a
/// refusal before this function, which cannot see what is missing.
pub(crate) fn prove_holder_gone(
    rows: &[AgentRegistryEntry],
    chosen: &AgentRegistryEntry,
    observe: impl Fn(&AgentRegistryEntry) -> Verdict,
) -> Result<(), HolderNotGone> {
    let judge = |row: &AgentRegistryEntry, relation| {
        let why = match row.process_identity().map(|_| observe(row)) {
            Some(Verdict::Dead(_)) => return Ok(()),
            Some(Verdict::Alive) => NotGone::Alive,
            Some(Verdict::ForeignUnknown(reason)) => NotGone::Unknown(reason),
            None => NotGone::NoProcessIdentity,
        };
        let (id, name, pid) = (row.id.clone(), row.name.clone(), row.pid);
        Err(HolderNotGone {
            id,
            name,
            pid,
            relation,
            why,
        })
    };
    judge(chosen, Relation::Chosen)?;
    for row in rows.iter().filter(|row| row.id != chosen.id) {
        match relation(row, chosen) {
            Some(Relation::SameSeat) if own_role_shell(row, &observe) => {}
            Some(relation) => judge(row, relation)?,
            None => {}
        }
    }
    Ok(())
}

/// Whether `row` is the role entry of this restore's own shell: it holds the role, not the
/// seat. Only on positive evidence: a complete process identity that observes Alive, and an
/// ancestor pid. trace:STORY-HOME-1158 | ai:claude
fn own_role_shell(
    row: &AgentRegistryEntry,
    observe: &impl Fn(&AgentRegistryEntry) -> Verdict,
) -> bool {
    row.source == "role-enter"
        && row.process_identity().is_some()
        && observe(row) == Verdict::Alive
        && aida_core::liveness::walk_ancestor_pids(std::process::id()).contains(&row.pid)
}

/// The relation of `row` to `chosen`, if any; a missing value never matches.
fn relation(row: &AgentRegistryEntry, chosen: &AgentRegistryEntry) -> Option<Relation> {
    let key = |value: &Option<String>| value.as_deref().map(mail_key);
    if key(&row.name).is_some_and(|name| key(&chosen.name) == Some(name)) {
        return Some(Relation::SameHandle);
    }
    let talks = |r: &AgentRegistryEntry| [r.native_session_id.clone(), r.claude_session_id.clone()];
    let theirs = talks(chosen);
    if talks(row)
        .iter()
        .flatten()
        .any(|id| theirs.contains(&Some(id.clone())))
    {
        return Some(Relation::SameConversation);
    }
    let seats = |r: &AgentRegistryEntry| [key(&r.role), key(&r.seat)];
    let chosen_seats = seats(chosen);
    seats(row)
        .into_iter()
        .flatten()
        .any(|s| is_repo_scoped_role(&s) && chosen_seats.iter().flatten().any(|c| *c == s))
        .then_some(Relation::SameSeat)
}

/// The conversation a row can be resumed with.
fn conversation(row: &AgentRegistryEntry) -> Option<&str> {
    let ids = [&row.native_session_id, &row.claude_session_id];
    ids.into_iter()
        .flatten()
        .map(|id| id.trim())
        .find(|id| !id.is_empty())
}

/// A generated handle corroborates the seat after an MCP role overwrite.
// trace:BUG-3051 | ai:codex
fn restore_identity(row: &AgentRegistryEntry) -> (Option<&str>, Option<&str>) {
    let recorded = (row.role.as_deref(), row.current_spec.as_deref());
    let (Some(seat), Some(name)) = (row.seat.as_deref(), row.name.as_deref()) else {
        return recorded;
    };
    if row.source != "agent-launcher"
        || !is_repo_scoped_role(seat)
        || recorded.0.is_some_and(is_repo_scoped_role)
        || recorded.0.map(mail_key) == Some(mail_key(seat))
    {
        return recorded;
    }
    let name = mail_key(name);
    let suffix = name.rsplit('-').next().unwrap_or_default();
    let seq = suffix.parse().unwrap_or(0);
    let generated = crate::agent_handle::generated_handle(&row.agent_type, Some(seat), seq);
    if seq > 0 && name == mail_key(&generated) {
        return (Some(seat), None);
    }
    recorded
}

/// An exact ID takes precedence. A handle or `latest` (within `role` if given)
/// must not silently skip a newer launch, even if that launch ended.
// trace:BUG-3057 | ai:codex
// trace:BUG-3051 | ai:codex
pub(crate) fn find_restore_row<'a>(
    rows: &'a [AgentRegistryEntry],
    vendor: &str,
    target: &str,
    role: Option<&str>,
) -> Result<&'a AgentRegistryEntry, String> {
    let key = |value: Option<&str>| value.map(mail_key);
    let wanted = |row: &AgentRegistryEntry| match target {
        "latest" => role.is_none_or(|role| key(restore_identity(row).0) == key(Some(role))),
        _ => key(row.name.as_deref()) == key(Some(target)),
    };
    let missing = || format!("no {vendor} session with a conversation matches `{target}`");
    let later = |row: &AgentRegistryEntry, old: Option<&AgentRegistryEntry>| {
        old.is_none_or(|old| row.started_at >= old.started_at)
    };
    let (mut chosen, mut blocker) = (None, None);
    for row in rows.iter().filter(|row| row.agent_type == vendor) {
        if row.id == target {
            return conversation(row).map(|_| row).ok_or_else(missing);
        }
        let matches = wanted(row);
        if matches && conversation(row).is_some() {
            if later(row, chosen) {
                chosen = Some(row);
            }
        } else if row.source == "agent-launcher"
            && (matches
                || target == "latest" && role.is_some() && key(row.seat.as_deref()) == key(role))
            && later(row, blocker)
        {
            blocker = Some(row);
        }
    }
    if let Some(newer) =
        blocker.filter(|row| chosen.is_none_or(|old| row.started_at > old.started_at))
    {
        use aida_core::work_binding::shell_quote;
        let gap = wanted(newer);
        let reason = if gap {
            "has no conversation recorded".into()
        } else {
            format!("has recorded role {:?} and seat {:?}; its role and seat differ, so it is not taken",
                newer.role.as_deref().unwrap_or(""), newer.seat.as_deref().unwrap_or(""))
        };
        let started = newer.started_at.to_rfc3339();
        let text = format!("row {} started at {started} {reason}", newer.id);
        let Some(chosen) = chosen else {
            return Err(if gap { missing() } else { text });
        };
        return Err(format!(
            "{text}; to restore older row {} started at {}, run `aida agent new {} --rotate --resume {}`",
            chosen.id, chosen.started_at.to_rfc3339(), shell_quote(vendor), shell_quote(&chosen.id)
        ));
    }
    chosen.ok_or_else(missing)
}

/// What a restore asks besides its target; each differing value refuses.
#[derive(Debug, Default)]
pub(crate) struct RestoreAsk<'a> {
    pub(crate) role: Option<&'a str>,
    pub(crate) spec: bool,
    pub(crate) bg: bool,
    pub(crate) cwd: Option<&'a Path>,
    pub(crate) name: Option<&'a str>,
    pub(crate) seat: Option<&'a str>,
}

/// Refuses what a restore does not cover, saying what works instead.
pub(crate) fn refuse_outside(
    row: &AgentRegistryEntry,
    vendor: &str,
    ask: &RestoreAsk<'_>,
) -> Result<(), String> {
    let who = row.name.as_deref().unwrap_or(&row.id);
    let plain = if resumable(row) {
        format!("resume it without rotation: {}", resume_steps(row))
    } else {
        resume_steps(row)
    };
    let differs = |asked: Option<&str>, own: Option<&str>| {
        asked.is_some_and(|asked| Some(mail_key(asked)) != own.map(mail_key))
    };
    let (role, spec) = restore_identity(row);
    let why = if crate::vendors::agy_rotation::is_agy(vendor) {
        format!("a {vendor} seat cannot be restored; `aida agent new {vendor} --rotate` starts a new one")
    } else if spec.is_some() || !role.is_some_and(is_repo_scoped_role) {
        format!("{who} is not a repo-wide seat; {plain}")
    } else if ask.spec || ask.bg {
        format!("a restore takes neither `--spec` nor `--bg`; drop them to restore {who}")
    } else if differs(ask.role, role) || differs(ask.seat, row.seat.as_deref()) {
        format!("the role and seat of {who} come from its row; drop `--role` and `--seat`")
    } else if differs(ask.name, row.name.as_deref())
        || ask.cwd.is_some_and(|c| c != row.worktree_path)
    {
        format!("the handle and directory of {who} come from its row; drop `--name` and `--cwd`")
    } else {
        return Ok(());
    };
    Err(why)
}

/// The rows, read fresh; a row file that cannot be read refuses.
pub(crate) fn load_rows(project_root: &Path) -> anyhow::Result<Vec<AgentRegistryEntry>> {
    let (dir, mut errors) = (crate::agent_registry::agents_dir(project_root), 0);
    let rows = crate::agent_registry::load_entries_counted(&dir, &mut errors);
    anyhow::ensure!(
        errors == 0,
        "{errors} agent registry file(s) could not be read, so no seat is restored"
    );
    Ok(rows.into_iter().map(|(_, row)| row).collect())
}

/// The seat being launched: a row found again by its ID must still be it,
/// because a row ID (vendor plus pid) can be reused.
#[rustfmt::skip]
pub(crate) struct Launched<'a> {
    pub(crate) vendor: &'a str, pub(crate) conversation: Option<&'a str>,
    pub(crate) handle: &'a str, pub(crate) role: Option<&'a str>,
}

/// Reads the rows fresh, finds `chosen_id` again, checks it is still the
/// `launched` seat and proves its holder gone.
pub(crate) fn prove_restorable(
    project_root: &Path,
    chosen_id: &str,
    launched: &Launched<'_>,
) -> anyhow::Result<AgentRegistryEntry> {
    let rows = load_rows(project_root)?;
    let Some(chosen) = rows.iter().find(|row| row.id == chosen_id) else {
        anyhow::bail!("the agent registry no longer has the row {chosen_id} to restore");
    };
    let key = |value: Option<&str>| value.map(mail_key);
    let same = chosen.agent_type == launched.vendor
        && conversation(chosen) == launched.conversation
        && key(chosen.name.as_deref()) == key(Some(launched.handle))
        && key(restore_identity(chosen).0) == key(launched.role);
    if !same {
        anyhow::bail!("the registry row {chosen_id} now belongs to another session");
    }
    prove_holder_gone(&rows, chosen, verdict).map_err(|e| anyhow::anyhow!(refusal(&e, chosen)))?;
    Ok(chosen.clone())
}

/// The refusal of a holder not proven gone; every command in it works as
/// printed. trace:STORY-HOME-1158 | ai:claude
#[rustfmt::skip]
fn refusal(e: &HolderNotGone, chosen: &AgentRegistryEntry) -> String {
    let (id, resume) = (&chosen.id, resume_steps(chosen));
    match e.why {
        // A role entry of another terminal. trace:STORY-HOME-1158 | ai:claude
        NotGone::Alive if e.name.as_deref().is_some_and(|n| n.starts_with("role:")) => format!("{e} (row {}), so {id} is not restored; that is another terminal that entered the role: close it, then run the restore again with the row ID {id}", e.id),
        NotGone::Alive => format!("{e} (row {}), so {id} is not restored; end that session in its own window, then run the restore again with the row ID {id}", e.id),
        NotGone::NoProcessIdentity if !resumable(chosen) => format!("{e}, so {id} cannot be restored with rotation; {resume}"),
        NotGone::NoProcessIdentity => format!("{e}, so {id} cannot be restored with rotation; only the resume without rotation remains: {resume}"),
        // Its directory cannot be judged from here. trace:STORY-HOME-1158 | ai:claude
        NotGone::Unknown(_) => format!("{e}, so {id} is not restored; run the restore in a normal terminal on the machine where the seat ran; if it still refuses there and you are sure that it is gone, run there: {}", resume_there(chosen)),
    }
}

/// The line before a restore starts; `--no-exec` adds that nothing started.
/// trace:STORY-HOME-1158 | ai:claude
#[rustfmt::skip]
pub(crate) fn print_restore_checked(row: &AgentRegistryEntry, dir: &Path, noexec: bool) {
    let (handle, role, seen) = (row.name.as_deref().unwrap_or(&row.id), row.role.as_deref().unwrap_or("-"), row.last_active_at.to_rfc3339());
    let mut lines = vec![format!("restoring {handle} ({role}, {}), last seen {seen}, in {}", row.agent_type, dir.display())];
    lines.extend(noexec.then(|| "the checks passed; --no-exec starts nothing".to_string()));
    #[cfg(test)]
    PRINTED.with(|p| p.borrow_mut().extend(lines.iter().cloned()));
    lines.iter().for_each(|line| eprintln!("  {line}"));
}

/// A restore's launch, from its row only; `launch_cwd` holds its conversation.
pub(crate) fn restore_plan(
    project_root: &Path,
    row: AgentRegistryEntry,
    launch_cwd: std::path::PathBuf,
) -> crate::agent_launch::AgentLaunchPlan {
    crate::agent_launch::AgentLaunchPlan {
        project_root: project_root.into(),
        launch_cwd,
        native_session_id: conversation(&row).map(str::to_owned),
        resumed_from: Some(row.id),
        role: row.role,
        role_instance: crate::role::RoleInstanceKind::Driver,
        seat: row.seat,
        current_spec: None,
        name: row.name.unwrap_or_default(),
        lease_id: None,
    }
}

/// The row's role for a restore without `--role`, posture included; `None`: the checks refuse.
pub(crate) fn restore_row_role(cwd: Option<&Path>, vendor: &str, target: &str) -> Option<String> {
    let base = cwd
        .map_or_else(std::env::current_dir, |cwd| Ok(cwd.into()))
        .ok()?;
    let root = crate::agent_registry_root::agent_launch_project_root_from(
        &crate::agent_registry_root::find_aida_project_root_from(&base).ok()?,
    );
    let rows = load_rows(&root).ok()?;
    let row = find_restore_row(&rows, vendor, target, None).ok()?;
    restore_identity(row).0.map(str::to_owned)
}

#[cfg(test)]
thread_local! {
    /// What [`print_restore_checked`] printed, for the tests.
    pub(crate) static PRINTED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The resume without rotation, by row ID. A plain resume finds only ended
/// rows, so a row without `ended_at` is ended by `aida agent gc` first.
pub(crate) fn resume_steps(row: &AgentRegistryEntry) -> String {
    if !row.worktree_path.is_dir() {
        let conversation = conversation(row).unwrap_or("unknown");
        return format!("AIDA cannot resume it: its directory {} is gone; its conversation ID is {conversation}", row.worktree_path.display());
    }
    resume_there(row)
}

/// Whether a plain resume of `row` can work from here.
fn resumable(row: &AgentRegistryEntry) -> bool {
    row.native_session_id.is_some() && row.worktree_path.is_dir()
}

/// [`resume_steps`] without the directory check, for where the row ran.
fn resume_there(row: &AgentRegistryEntry) -> String {
    let conversation = conversation(row).unwrap_or("unknown");
    let Some(_) = row.native_session_id else {
        return format!("AIDA cannot resume it; its conversation ID is {conversation}");
    };
    let resume = format!("`aida agent new {} --resume {}`", row.agent_type, row.id);
    match row.ended_at {
        Some(_) => resume,
        None => format!("once its process has ended, run `aida agent gc`, then {resume}"),
    }
}

/// A restore's checks, before anything is written: row, ask, proof 1, lease,
/// grant of now, the conversation in the row's directory (returned).
// trace:STORY-HOME-1158 | ai:claude
#[rustfmt::skip]
pub(crate) fn restore_checks(project_root: &Path, vendor: &str, target: &str, ask: &RestoreAsk<'_>) -> anyhow::Result<(AgentRegistryEntry, std::path::PathBuf)> {
    restore_checks_with(project_root, vendor, target, ask,
        crate::agent_launch::preflight_agent_new_delegation_with_rotate,
        crate::gate::seat_authority::validate_launch_delegable_seats)
}

#[rustfmt::skip]
fn restore_checks_with(
    project_root: &Path, vendor: &str, target: &str, ask: &RestoreAsk<'_>,
    grant: impl FnOnce(&Path, Option<&str>, bool) -> anyhow::Result<()>,
    delegation: impl FnOnce(&Path, Option<&str>, &[String]) -> anyhow::Result<()>,
) -> anyhow::Result<(AgentRegistryEntry, std::path::PathBuf)> {
    let rows = load_rows(project_root)?;
    let row = find_restore_row(&rows, vendor, target, ask.role).map_err(anyhow::Error::msg)?;
    refuse_outside(row, vendor, ask).map_err(anyhow::Error::msg)?;
    let Some(handle) = row.name.as_deref() else {
        anyhow::bail!("{} has no handle to restore; {}", row.id, resume_steps(row));
    };
    let launched = Launched { vendor, conversation: conversation(row), handle, role: restore_identity(row).0 };
    let mut row = prove_restorable(project_root, &row.id, &launched)?;
    let (role, spec) = restore_identity(&row);
    (row.role, row.current_spec) = (role.map(str::to_owned), spec.map(str::to_owned));
    let (role, dir) = (row.role.as_deref(), &row.worktree_path);
    crate::agent_launch::preflight_agent_launch_lease(project_root, role, None, Some(dir))?;
    grant(project_root, role, true)?;
    delegation(project_root, role, &row.delegate_seats)?;
    let conversation = conversation(&row).unwrap_or_default();
    let dir = crate::agent_launch::verify_agent_native_session_available(project_root, vendor, dir, conversation)?;
    anyhow::ensure!(dir.is_dir(), "the directory {} of {} is gone, so it is not restored", dir.display(), row.id);
    Ok((row, dir))
}

#[cfg(test)]
thread_local! {
    /// Verdicts by pid for the tests; a pid not listed is dead.
    pub(crate) static VERDICTS: std::cell::RefCell<Option<std::collections::HashMap<u32, Verdict>>> =
        const { std::cell::RefCell::new(None) };
}

/// This machine's verdict on a row with a process identity.
fn verdict(row: &AgentRegistryEntry) -> Verdict {
    #[cfg(test)]
    if let Some(map) = VERDICTS.with(|v| v.borrow().clone()) {
        let dead = Verdict::Dead(aida_core::proc_identity::DeadReason::Exited);
        return map.get(&row.pid).cloned().unwrap_or(dead);
    }
    let missing = Verdict::ForeignUnknown(UnknownReason::MissingIdentity);
    row.process_identity()
        .map_or(missing, |id| aida_core::proc_identity::observe(&id, true))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use aida_core::proc_identity::DeadReason::{self, *};
    use UnknownReason::*;
    use Verdict::{Alive, Dead, ForeignUnknown};

    pub(crate) fn row(id: &str, pid: u32, name: &str, role: &str) -> AgentRegistryEntry {
        let mut row: AgentRegistryEntry = serde_json::from_value(serde_json::json!({
            "id": id, "agent_type": "claude", "pid": pid, "source": "t", "worktree_path": "/",
            "started_at": "2026-12-25T00:00:00Z", "last_active_at": "2026-12-25T00:00:00Z",
        }))
        .unwrap();
        row.pid_start = Some(format!("linux:6f1c2a8e-3b4d-4e5f-8a9b-0c1d2e3f4a5b:{pid}"));
        (row.pid_namespace, row.name) = (Some(7), Some(name.into()));
        row.role = Some(role.into());
        row
    }

    /// Judges `rows[0]`: the pid `pid` gets `verdict`, every other pid is dead.
    fn judge(rows: &[AgentRegistryEntry], pid: u32, v: Verdict) -> Result<(), HolderNotGone> {
        prove_holder_gone(rows, &rows[0], |r| match r.pid == pid {
            true => v.clone(),
            false => Dead(Exited),
        })
    }

    fn why(rows: &[AgentRegistryEntry], pid: u32, v: Verdict) -> Option<(Relation, NotGone)> {
        judge(rows, pid, v).err().map(|e| (e.relation, e.why))
    }

    #[test]
    fn a_the_chosen_row_must_be_proven_dead() {
        let rows = [row("a", 10, "claude-product-1", "product")];
        let chosen = |n| Some((Relation::Chosen, n));
        assert_eq!(why(&rows, 10, Alive), chosen(NotGone::Alive));
        let gone = [
            Reboot,
            Absent,
            Exited,
            Reused,
            DeadReason::Observed("x".into()),
        ];
        for reason in gone {
            assert_eq!(why(&rows, 10, Dead(reason)), None);
        }
        let unknown = [
            OtherNode,
            MissingIdentity,
            NamespaceMismatch,
            IncompleteProcfs,
        ];
        for reason in unknown.into_iter().chain([Unreadable("x".into())]) {
            let refused = why(&rows, 10, ForeignUnknown(reason.clone()));
            assert_eq!(refused, chosen(NotGone::Unknown(reason)));
        }
        let mut bare = rows[0].clone();
        bare.pid_start = None;
        let asked = std::cell::Cell::new(false);
        let refused = prove_holder_gone(&[], &bare, |_| {
            asked.set(true);
            Dead(Exited)
        });
        assert_eq!(refused.map_err(|e| e.why), Err(NotGone::NoProcessIdentity));
        assert!(!asked.get(), "observe was asked for a row without identity");
        let mut ended = rows[0].clone();
        ended.ended_at = Some(ended.started_at);
        assert_eq!(why(&[ended], 10, Alive), chosen(NotGone::Alive));
    }

    #[test]
    fn b_a_related_row_must_be_proven_dead_too() {
        let chosen = row("a", 10, "claude-product-1", "product");
        let handle = row("b", 20, "CLAUDE-Product-1", "implementer");
        let (mut talk_a, mut talk_b) = (chosen.clone(), row("b", 20, "x", "implementer"));
        talk_a.native_session_id = Some("c-1".into());
        talk_b.claude_session_id = Some("c-1".into());
        let mut seat = row("b", 20, "x", "implementer");
        seat.seat = Some("Product".into());
        for (rows, relation) in [
            ([chosen.clone(), handle], Relation::SameHandle),
            ([talk_a, talk_b], Relation::SameConversation),
            ([chosen.clone(), seat], Relation::SameSeat),
        ] {
            assert_eq!(why(&rows, 20, Alive), Some((relation, NotGone::Alive)));
            let unknown = Some((relation, NotGone::Unknown(OtherNode)));
            assert_eq!(why(&rows, 20, ForeignUnknown(OtherNode)), unknown);
            assert_eq!(why(&rows, 20, Dead(Absent)), None);
        }
    }

    #[test]
    fn c_an_unrelated_row_is_ignored_although_alive() {
        let chosen = row("a", 10, "claude-implementer-1", "implementer");
        let other_role = row("b", 20, "claude-product-2", "product");
        let pool = row("c", 20, "claude-implementer-2", "implementer");
        for other in [other_role, pool] {
            assert_eq!(why(&[chosen.clone(), other], 20, Alive), None);
        }
    }

    #[test]
    fn d_the_refusal_reads_as_one_sentence() {
        let a = row("a", 10, "claude-product-77", "product");
        let rows = [a.clone(), row("b", 1234, "claude-product-78", "product")];
        let say = |v| judge(&rows, 1234, v).unwrap_err().to_string();
        let seat = "agent claude-product-78 (pid 1234) holds the same seat and";
        assert_eq!(say(Alive), format!("{seat} is still running"));
        let foreign = format!("{seat} cannot be proven gone: it runs on another machine");
        assert_eq!(say(ForeignUnknown(OtherNode)), foreign);
        let mut bare = a;
        bare.pid_start = None;
        let own = "agent claude-product-77 (pid 10) is the holder to restore and";
        let said = judge(&[bare], 10, Alive).unwrap_err().to_string();
        assert_eq!(said, format!("{own} has no complete process identity"));
    }

    #[test]
    fn e_a_related_row_without_identity_is_refused_unasked() {
        let chosen = row("a", 10, "claude-product-1", "product");
        for cut_start in [true, false] {
            let mut other = row("b", 20, "claude-product-2", "product");
            other.ended_at = Some(other.started_at);
            other.pid_start = other.pid_start.filter(|_| !cut_start);
            other.pid_namespace = other.pid_namespace.filter(|_| cut_start);
            let asked = std::cell::Cell::new(false);
            let refused = prove_holder_gone(&[chosen.clone(), other], &chosen, |r| {
                asked.set(asked.get() || r.pid == 20);
                Dead(Exited)
            });
            let gone = Err((Relation::SameSeat, NotGone::NoProcessIdentity));
            assert_eq!(refused.map_err(|e| (e.relation, e.why)), gone);
            assert!(!asked.get(), "observe was asked for a row without identity");
        }
    }

    #[test]
    fn f_every_conversation_pairing_and_the_seat_of_the_chosen_row_relate() {
        let put = |r: &mut AgentRegistryEntry, native: bool| match native {
            true => r.native_session_id = Some("c-9".into()),
            false => r.claude_session_id = Some("c-9".into()),
        };
        for (mine, theirs) in [(true, true), (true, false), (false, true), (false, false)] {
            let (mut a, mut b) = (row("a", 10, "h-1", "implementer"), row("b", 20, "h-2", "x"));
            put(&mut a, mine);
            put(&mut b, theirs);
            let related = Some((Relation::SameConversation, NotGone::Alive));
            assert_eq!(why(&[a, b], 20, Alive), related, "{mine} {theirs}");
        }
        let mut chosen = row("a", 10, "h-1", "implementer");
        chosen.seat = Some("Product".into());
        let mut by_seat = row("b", 20, "h-2", "implementer");
        by_seat.seat = Some("product".into());
        for other in [row("b", 20, "h-2", "product"), by_seat] {
            let related = Some((Relation::SameSeat, NotGone::Alive));
            assert_eq!(why(&[chosen.clone(), other], 20, Alive), related);
        }
    }

    #[test]
    fn h_the_first_blocking_row_in_order_is_named_after_the_chosen_one() {
        let [chosen, b, c] =
            [("a", 10), ("b", 20), ("c", 30)].map(|(id, pid)| row(id, pid, id, "product"));
        for verdict in [Alive, ForeignUnknown(OtherNode)] {
            let named = judge(&[chosen.clone(), b.clone(), c.clone()], 30, verdict);
            assert_eq!(named.map_err(|e| e.id), Err("c".into()));
        }
        let seen = std::cell::RefCell::new(vec![]);
        let alive = std::cell::RefCell::new(vec![20, 30]);
        let observe = |r: &AgentRegistryEntry| {
            seen.borrow_mut().push(r.pid);
            match alive.borrow().contains(&r.pid) {
                true => Alive,
                false => Dead(Exited),
            }
        };
        let named = prove_holder_gone(&[chosen.clone(), c.clone(), b.clone()], &chosen, &observe);
        let first = (named.map_err(|e| e.id), seen.take()[0]);
        assert_eq!(first, (Err("c".into()), 10), "the chosen row first");
        alive.borrow_mut().clear();
        let late = [b, chosen.clone()];
        assert_eq!(prove_holder_gone(&late, &chosen, &observe), Ok(()));
        assert_eq!(seen.take(), [10, 20], "the chosen row once, first");
        *alive.borrow_mut() = vec![10];
        let refused = prove_holder_gone(&late, &chosen, &observe).map_err(|e| e.relation);
        assert_eq!((refused, seen.take()), (Err(Relation::Chosen), vec![10]));
    }

    /// `row` with the conversation `conv-<id>`, started `secs` after midnight.
    // trace:STORY-HOME-1158 | ai:claude
    #[rustfmt::skip]
    pub(crate) fn talking(id: &str, pid: u32, name: &str, role: &str, secs: i64) -> AgentRegistryEntry {
        let mut row = row(id, pid, name, role);
        row.native_session_id = Some(format!("conv-{id}"));
        row.started_at += chrono::Duration::seconds(secs);
        row
    }

    /// The seat `row` describes.
    #[rustfmt::skip]
    fn launched(row: &AgentRegistryEntry) -> Launched<'_> {
        let (vendor, handle, role) = (&row.agent_type[..], row.name.as_deref().unwrap(), row.role.as_deref());
        Launched { vendor, conversation: conversation(row), handle, role }
    }

    /// Writes `rows` as the registry of `project`; the pids in `alive` live.
    pub(crate) fn store(project: &Path, rows: &[AgentRegistryEntry], alive: &[(u32, Verdict)]) {
        let dir = crate::agent_registry::agents_dir(project);
        std::fs::create_dir_all(&dir).unwrap();
        for row in rows {
            let body = toml::to_string(row).unwrap();
            std::fs::write(dir.join(format!("{}.toml", row.id)), body).unwrap();
        }
        VERDICTS.with(|v| *v.borrow_mut() = Some(alive.iter().cloned().collect()));
    }

    #[rustfmt::skip]
    fn refusal(rows: &[AgentRegistryEntry], alive: &[(u32, Verdict)], chosen: &str) -> String {
        let tmp = tempfile::tempdir().unwrap();
        store(tmp.path(), rows, alive);
        let seat = launched(rows.iter().find(|row| row.id == chosen).unwrap());
        prove_restorable(tmp.path(), chosen, &seat).err().map(|e| e.to_string()).unwrap_or_default()
    }

    #[test]
    fn bug_3057_newest_gap_blocks_both_searches_but_not_an_exact_id() {
        let old = talking("release(v2)", 1, "Adv-1", "advisor", 1);
        let mut gap = row("new", 2, "adv-1", "advisor");
        gap.source = "agent-launcher".into();
        gap.started_at = old.started_at + chrono::Duration::seconds(2);
        let mut middle = gap.clone();
        middle.id = "middle".into();
        middle.started_at -= chrono::Duration::seconds(1);
        middle.native_session_id = Some("  ".into());
        let expected = "row new started at 2026-12-25T00:00:03+00:00 has no conversation recorded; to restore older row release(v2) started at 2026-12-25T00:00:01+00:00, run `aida agent new claude --rotate --resume 'release(v2)'`";
        for ended in [None, Some(gap.started_at)] {
            gap.ended_at = ended;
            let rows = [gap.clone(), old.clone(), middle.clone()];
            for target in ["ADV-1", "adv-1", "latest"] {
                assert_eq!(
                    find_restore_row(&rows, "claude", target, Some("Advisor")),
                    Err(expected.into())
                );
            }
            assert_eq!(find_restore_row(&rows, "claude", &old.id, None), Ok(&old));
        }
        let missing = "no claude session with a conversation matches `adv-1`";
        for rows in [&[][..], &[gap, middle][..]] {
            assert_eq!(
                find_restore_row(rows, "claude", "adv-1", None),
                Err(missing.into())
            );
        }
    }

    #[test]
    fn bug_3057_only_later_matching_launches_count() {
        let old = talking("r1", 1, "adv-1", "advisor", 1);
        let mut newest = talking("r2", 2, "ADV-1", "advisor", 2);
        let mut gap = row("r3", 3, "adv-1", "advisor");
        gap.source = "agent-launcher".into();
        gap.started_at = newest.started_at + chrono::Duration::seconds(1);
        let mut other_vendor = gap.clone();
        other_vendor.agent_type = "codex".into();
        let mut other_handle = gap.clone();
        other_handle.name = Some("adv-2".into());
        let mut other_role = gap.clone();
        other_role.role = Some("product".into());
        let mut mcp = gap.clone();
        mcp.source = "mcp".into();
        let mut equal = gap.clone();
        equal.started_at = newest.started_at;
        for (target, ignored) in [("adv-1", other_handle), ("latest", other_role)] {
            let rows = [
                newest.clone(),
                old.clone(),
                other_vendor.clone(),
                mcp.clone(),
                equal.clone(),
                ignored,
            ];
            assert_eq!(
                find_restore_row(&rows, "claude", target, Some("advisor"))
                    .unwrap()
                    .id,
                "r2"
            );
        }
        newest.name = Some("r1".into());
        gap.name = Some("r1".into());
        let mut collision = newest.clone();
        collision.name = Some("r3".into());
        collision.id = "r4".into();
        let rows = [newest, gap, old, collision];
        assert_eq!(find_restore_row(&rows, "claude", "r1", None), Ok(&rows[2]));
        assert_eq!(
            find_restore_row(&rows, "claude", "r3", None),
            Err("no claude session with a conversation matches `r3`".into())
        );
    }

    #[test]
    fn bug_3057_latest_checks_the_entire_history() {
        let old = talking("old", 1, "adv-1", "advisor", 0);
        let mut rows = vec![old];
        for n in (1..=1000).rev() {
            let mut gap = row(&format!("row-{n}"), n, "adv-2", "advisor");
            gap.source = "agent-launcher".into();
            gap.started_at += chrono::Duration::seconds(n.into());
            rows.push(gap);
        }
        let text = find_restore_row(&rows, "claude", "latest", Some("advisor")).unwrap_err();
        assert!(text.starts_with("row row-1000 started at"), "{text}");
        assert_eq!(
            find_restore_row(&rows, "claude", "adv-1", None),
            Ok(&rows[0])
        );
    }

    #[cfg(unix)]
    #[test]
    fn bug_3057_cli_refusal_and_json_id_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        // The launcher checks PATH before restore selection. Nothing should run.
        std::fs::copy("/bin/false", root.join("claude")).unwrap();
        let mut old = talking("older", 1, "adv-1", "advisor", 1);
        old.worktree_path = root.into();
        old.pid_start = None;
        old.source = "agent-launcher".into();
        let mut gap = old.clone();
        gap.id = "newer".into();
        gap.native_session_id = None;
        gap.started_at += chrono::Duration::seconds(1);
        let mut other = gap.clone();
        other.id = "other".into();
        other.role = Some("product".into());
        other.name = Some("prod-1".into());
        other.started_at += chrono::Duration::seconds(1);
        store(root, &[gap.clone(), other], &[]);
        std::fs::write(root.join(".aida/config.toml"), "").unwrap();
        crate::agent_registry::write_entry(root, &old).unwrap();
        let path = crate::agent_registry::registry_path(root, &old.id);
        assert!(std::fs::read_to_string(path)
            .unwrap()
            .contains("proc-identity-v1:older"));
        assert_eq!(restore_row_role(Some(root), "claude", "adv-1"), None);
        assert_eq!(
            restore_row_role(Some(root), "claude", "older").as_deref(),
            Some("advisor")
        );
        let run = |args: &[&str]| {
            std::process::Command::new(crate::test_exec::matching_aida_cli())
                .current_dir(root)
                .env_clear()
                .env("HOME", root)
                .env("PATH", format!("{}:/usr/bin:/bin", root.display()))
                .args(["agent"])
                .args(args)
                .output()
                .unwrap()
        };
        let refusal = |args: &[&str]| {
            let result = run(args);
            assert!(!result.status.success(), "{result:?}");
            String::from_utf8([result.stdout, result.stderr].concat()).unwrap()
        };
        let expected = find_restore_row(&[old.clone(), gap], "claude", "adv-1", None).unwrap_err();
        for args in [
            &["new", "claude", "--rotate", "--resume", "adv-1"][..],
            &[
                "new", "claude", "--rotate", "--resume", "latest", "--role", "advisor",
            ][..],
        ] {
            let text = refusal(args);
            assert!(text.contains(&expected), "{text}");
        }
        let text = refusal(&["new", "claude", "--rotate", "--resume", "latest"]);
        assert!(text.contains("row other started at"), "{text}");
        let lease = crate::leases::lease_path(root, "fixture");
        std::fs::create_dir_all(lease.parent().unwrap()).unwrap();
        std::fs::write(lease, "id='fixture'\nscope='fixture'\nslug='fixture'\nowner='test'\nworktree_path=''\nbranch=''\nhostname='local'\nstarted_at='2026-12-25T00:00:00Z'\n").unwrap();
        let listed = run(&["list", "--format", "json", "--all"]);
        assert!(listed.status.success(), "{listed:?}");
        let json: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
        let agents = json["agents"].as_array().unwrap();
        assert!(
            agents
                .iter()
                .any(|row| row["spec"] == "fixture"
                    && row.get("id") == Some(&serde_json::Value::Null)),
            "{json}"
        );
        let id = agents.iter().find(|row| row["id"] == "older").unwrap()["id"]
            .as_str()
            .unwrap();
        let text = refusal(&["new", "claude", "--rotate", "--resume", id]);
        assert!(
            text.contains("is the holder to restore and has no complete process identity")
                && text.contains("older"),
            "{text}"
        );
    }

    fn damaged(id: &str, seq: u32) -> AgentRegistryEntry {
        let mut entry = talking(id, seq, "claude-product-03", "implementer", seq.into());
        entry.name = Some(crate::agent_handle::generated_handle(
            &entry.agent_type,
            Some("product"),
            seq,
        ));
        entry.source = "agent-launcher".into();
        entry.seat = Some("product".into());
        entry.current_spec = Some("S".into());
        entry
    }

    #[test]
    fn bug_3051_restore_selects_the_newest_conversation() {
        let find = |rows: &[AgentRegistryEntry], target: &str, role: &str| {
            find_restore_row(rows, "claude", target, Some(role)).map(|entry| entry.id.clone())
        };
        let old = talking("old", 1, "old-product", "product", 1);
        let mut new = damaged("new", 3);
        new.name = Some("Claude-Product-03".into());
        for target in ["latest", "claude-product-03"] {
            let missing = format!("no claude session with a conversation matches `{target}`");
            assert_eq!(find(&[], target, "product"), Err(missing));
            for older in [old.clone(), damaged("older", 2)] {
                assert_eq!(
                    find(&[new.clone(), older], target, "PRODUCT"),
                    Ok("new".into())
                );
            }
        }
        let mut history = (1..=1000)
            .map(|seq| damaged(&format!("row-{seq}"), seq))
            .collect::<Vec<_>>();
        history.insert(0, damaged("newest", 1001));
        assert_eq!(find(&history, "latest", "product"), Ok("newest".into()));
        assert_eq!(
            find(&[new], "latest", "implementer"),
            Err("no claude session with a conversation matches `latest`".into())
        );
    }

    #[test]
    fn bug_3051_restore_gap_blocks_both_searches() {
        let mut gap = damaged("gap", 4);
        gap.native_session_id = None;
        let old = talking("old", 3, "claude-product-04", "product", 3);
        let rows = [old, gap];
        for target in ["latest", "claude-product-04"] {
            let error = find_restore_row(&rows, "claude", target, Some("product")).unwrap_err();
            assert!(
                error.contains("row gap started at")
                    && error.contains("has no conversation recorded"),
                "{error}"
            );
        }
        assert!(find_restore_row(&rows, "claude", "old", Some("product")).is_ok());
    }

    #[test]
    fn bug_3051_restore_refuses_newer_seat_launches() {
        let old = talking("old", 1, "prod-1", "product", 1);
        for role in ["implementer", "advisor"] {
            let mut newer = damaged("new", 3);
            newer.name = Some("roadmap".into());
            newer.role = Some(role.into());
            newer.current_spec = (role == "implementer").then(|| "S".into());
            let reason = format!("row new started at 2026-12-25T00:00:03+00:00 has recorded role \"{role}\" and seat \"product\"; its role and seat differ, so it is not taken");
            let full = format!("{reason}; to restore older row old started at 2026-12-25T00:00:01+00:00, run `aida agent new claude --rotate --resume old`");
            for conversation in [true, false] {
                if !conversation {
                    newer.native_session_id = None;
                }
                for (rows, expected) in [
                    (vec![newer.clone(), old.clone()], &full),
                    (vec![newer.clone()], &reason),
                ] {
                    let tmp = tempfile::tempdir().unwrap();
                    store(tmp.path(), &rows, &[]);
                    std::fs::write(tmp.path().join(".aida/config.toml"), "").unwrap();
                    let ask = RestoreAsk {
                        role: Some("PRODUCT"),
                        ..Default::default()
                    };
                    let error = restore_checks(tmp.path(), "claude", "latest", &ask)
                        .unwrap_err()
                        .to_string();
                    assert_eq!(&error, expected);
                    assert!(!error.contains("--resume new"));
                    if rows.len() == 2 {
                        let chosen = find_restore_row(&rows, "claude", "old", ask.role).unwrap();
                        assert_eq!(chosen, &old);
                        refuse_outside(chosen, "claude", &ask).unwrap();
                        assert_eq!(
                            restore_row_role(Some(tmp.path()), "claude", "latest").as_deref(),
                            conversation.then_some(role)
                        );
                    }
                    if conversation {
                        for target in ["roadmap", "new"] {
                            let error = restore_checks(tmp.path(), "claude", target, &ask)
                                .unwrap_err()
                                .to_string();
                            assert!(
                                error.contains(if role == "advisor" {
                                    "drop `--role`"
                                } else {
                                    "not a repo-wide seat"
                                }),
                                "{error}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn bug_3051_restore_only_later_launches_of_the_requested_seat_block() {
        let old = talking("old", 1, "prod-1", "product", 2);
        let mut other = damaged("other", 3);
        other.name = Some("roadmap".into());
        other.seat = Some("advisor".into());
        let mut mcp = other.clone();
        mcp.source = "mcp".into();
        mcp.seat = Some("product".into());
        let mut earlier = mcp.clone();
        earlier.source = "agent-launcher".into();
        earlier.started_at = old.started_at - chrono::Duration::seconds(1);
        let mut equal = earlier.clone();
        equal.started_at = old.started_at;
        let mut vendor = other.clone();
        vendor.agent_type = "codex".into();
        vendor.seat = Some("product".into());
        for ignored in [other, mcp, earlier, equal, vendor] {
            let rows = [ignored, old.clone()];
            assert_eq!(
                find_restore_row(&rows, "claude", "latest", Some("product")),
                Ok(&old)
            );
        }
    }

    #[test]
    fn bug_3051_restore_names_the_newest_blocker_with_its_reason() {
        let old = talking("old", 1, "prod-1", "product", 1);
        let mut gap = damaged("gap", 2);
        gap.native_session_id = None;
        let mut mismatch = damaged("new", 3);
        mismatch.name = Some("roadmap".into());
        mismatch.seat = Some(" Product ".into());
        let mut rows = vec![mismatch, old, gap];
        let refusal = |rows: &[AgentRegistryEntry]| {
            find_restore_row(rows, "claude", "latest", Some("PRODUCT")).unwrap_err()
        };
        let text = refusal(&rows);
        assert!(
            text.starts_with("row new started at") && text.contains("role and seat differ"),
            "{text}"
        );
        rows[2].started_at += chrono::Duration::seconds(2);
        assert_eq!(refusal(&rows), "row gap started at 2026-12-25T00:00:04+00:00 has no conversation recorded; to restore older row old started at 2026-12-25T00:00:01+00:00, run `aida agent new claude --rotate --resume old`");
        for n in (1..=1000).rev() {
            let mut row = rows[0].clone();
            row.id = format!("row-{n}");
            row.started_at += chrono::Duration::seconds(n);
            rows.push(row);
        }
        assert!(refusal(&rows).starts_with("row row-1000 started at"));
    }

    #[test]
    fn bug_3051_restore_requires_all_the_launcher_evidence() {
        let base = damaged("r", 3);
        let mut lane = base.clone();
        lane.seat = None;
        let mut mcp = base.clone();
        mcp.source = "mcp".into();
        let mut integration = base.clone();
        integration.seat = Some("integration".into());
        integration.name = Some("claude-integration-03".into());
        let mut equal = base.clone();
        equal.role = Some("PRODUCT".into());
        let mut padded = base.clone();
        padded.role = Some(" Product ".into());
        for entry in [lane, mcp, integration, equal, padded] {
            let rows = std::slice::from_ref(&entry);
            assert!(find_restore_row(rows, "claude", "latest", entry.role.as_deref()).is_ok());
            let error = refuse_outside(&entry, "claude", &RestoreAsk::default()).unwrap_err();
            assert!(error.contains("not a repo-wide seat"), "{error}");
        }
        for name in [
            "claude-implementer-3",
            "claude-implementer-03",
            "custom",
            "claude-product-00",
            "claude-product-003",
            "claude-product-3x",
            "codex-product-03",
            "claude-product-4294967296",
        ] {
            let mut entry = base.clone();
            entry.name = Some(name.into());
            let rows = std::slice::from_ref(&entry);
            assert!(find_restore_row(rows, "claude", "latest", Some("implementer")).is_ok());
            let error = refuse_outside(&entry, "claude", &RestoreAsk::default()).unwrap_err();
            assert!(error.contains("not a repo-wide seat"), "{name}: {error}");
        }
        for role in ["implementer", "advisor"] {
            let ask = RestoreAsk {
                role: Some(role),
                ..Default::default()
            };
            let error = refuse_outside(&base, "claude", &ask).unwrap_err();
            assert!(error.contains("drop `--role` and `--seat`"), "{error}");
        }
    }

    #[test]
    fn bug_3051_restore_proves_original_holders_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let chosen = damaged("chosen", 3);
        let mut by_seat = row("other", 4, "other", "implementer");
        by_seat.seat = Some("product".into());
        let mut overwritten = chosen.clone();
        overwritten.role = Some("advisor".into());
        overwritten.current_spec = None;
        let mut seat_holder = by_seat.clone();
        seat_holder.role = Some("integrator".into());
        let mut other_overwritten = damaged("other", 4);
        other_overwritten.role = Some("advisor".into());
        let mut advisor = row("chosen", 3, "advisor", "advisor");
        advisor.native_session_id = chosen.native_session_id.clone();
        other_overwritten.started_at = advisor.started_at - chrono::Duration::seconds(1);
        for (selected, other, pid, reason) in [
            (
                chosen.clone(),
                row("other", 4, "other", "product"),
                3,
                "is the holder to restore",
            ),
            (
                chosen.clone(),
                row("other", 4, "other", "product"),
                4,
                "holds the same seat",
            ),
            (chosen, by_seat, 4, "holds the same seat"),
            (overwritten.clone(), seat_holder, 4, "holds the same seat"),
            (
                overwritten,
                row("other", 4, "other", "advisor"),
                4,
                "holds the same seat",
            ),
            (advisor, other_overwritten, 4, "holds the same seat"),
        ] {
            store(tmp.path(), &[selected.clone(), other], &[(pid, Alive)]);
            let role = if selected.role.as_deref() == Some("advisor") {
                Some("advisor")
            } else {
                selected.seat.as_deref().or(selected.role.as_deref())
            };
            let ask = RestoreAsk {
                role,
                ..Default::default()
            };
            for target in ["latest", selected.name.as_deref().unwrap()] {
                let error = restore_checks(tmp.path(), "claude", target, &ask)
                    .unwrap_err()
                    .to_string();
                assert!(
                    error.contains(reason) && error.contains("still running"),
                    "{error}"
                );
            }
        }
    }

    #[test]
    fn bug_3051_restore_returns_seat_and_checks_delegation() {
        if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join(".aida")).unwrap();
        std::fs::write(root.join(".aida/config.toml"), "").unwrap();
        let mut entry = damaged("chosen", 3);
        entry.worktree_path = root.into();
        entry.native_session_id = Some("018f0000-0000-7000-8000-000000000001".into());
        let transcripts = crate::session::claude_project_dir(root).unwrap();
        std::fs::create_dir_all(&transcripts).unwrap();
        std::fs::write(
            transcripts.join("018f0000-0000-7000-8000-000000000001.jsonl"),
            "{}\n",
        )
        .unwrap();
        entry.delegate_seats = vec!["reviewer".into()];
        let mut older = talking("older", 1, "adv-1", "advisor", 1);
        older.source = "agent-launcher".into();
        older.worktree_path = root.into();
        older.seat = Some("product".into());
        older.native_session_id = Some("018f0000-0000-7000-8000-000000000002".into());
        std::fs::write(
            transcripts.join("018f0000-0000-7000-8000-000000000002.jsonl"),
            "{}\n",
        )
        .unwrap();
        for (expected, spec) in [
            ("product", None),
            ("product", Some("S".into())),
            ("advisor", None),
        ] {
            entry.current_spec = spec;
            entry.role = Some(
                if expected == "advisor" {
                    "advisor"
                } else {
                    "implementer"
                }
                .into(),
            );
            store(root, std::slice::from_ref(&entry), &[]);
            let typed = if expected == "product" {
                "PRODUCT"
            } else {
                "advisor"
            };
            let mut cases = vec![("latest", Some(typed)), ("claude-product-03", Some(typed))];
            if expected == "advisor" {
                store(root, std::slice::from_ref(&older), &[]);
                cases.push(("claude-product-03", None));
            }
            for (target, role) in cases {
                let ask = RestoreAsk {
                    role,
                    seat: (expected == "advisor").then_some("product"),
                    ..Default::default()
                };
                assert_eq!(
                    restore_row_role(Some(root), "claude", target).as_deref(),
                    Some(expected)
                );
                let calls = std::cell::RefCell::new(Vec::new());
                let (restored, dir) = restore_checks_with(
                    root,
                    "claude",
                    target,
                    &ask,
                    |project, role, rotate| {
                        assert_eq!((project, role, rotate), (root, Some(expected), true));
                        calls.borrow_mut().push("grant");
                        Ok(())
                    },
                    |project, role, seats| {
                        assert_eq!(
                            (project, role, seats),
                            (root, Some(expected), entry.delegate_seats.as_slice())
                        );
                        calls.borrow_mut().push("delegation");
                        Ok(())
                    },
                )
                .unwrap();
                assert_eq!(calls.into_inner(), ["grant", "delegation"]);
                assert_eq!(restored.id, entry.id);
                assert_eq!(restored.native_session_id, entry.native_session_id);
                assert_eq!(restored.role.as_deref(), Some(expected));
                assert_eq!(restored.current_spec, None);
                let plan = restore_plan(root, restored, dir);
                assert_eq!(plan.role.as_deref(), Some(expected));
                assert_eq!(plan.current_spec, None);
                let original = load_rows(root)
                    .unwrap()
                    .into_iter()
                    .find(|row| row.id == entry.id)
                    .unwrap();
                assert_eq!(original.role, entry.role);
                assert_eq!(original.current_spec, entry.current_spec);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn bug_3051_restore_argv_stops_at_the_product_grant() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::copy("/bin/false", root.join("claude")).unwrap();
        let mut entry = damaged("chosen", 3);
        entry.worktree_path = root.into();
        store(root, &[entry], &[]);
        std::fs::write(root.join(".aida/config.toml"), "").unwrap();
        let result = std::process::Command::new(crate::test_exec::matching_aida_cli())
            .current_dir(root)
            .env_clear()
            .env("HOME", root)
            .env("PATH", format!("{}:/usr/bin:/bin", root.display()))
            .args([
                "agent", "new", "claude", "--rotate", "--resume", "latest", "--role", "product",
            ])
            .output()
            .unwrap();
        assert!(!result.status.success());
        let text = String::from_utf8([result.stdout, result.stderr].concat()).unwrap();
        assert!(
            text.contains("cannot launch child seat `product`")
                && text.contains("no valid parent seat grant")
                && !text.contains("implementer"),
            "{text}"
        );
    }

    #[test]
    #[rustfmt::skip]
    fn story_1158_the_search_takes_crashed_rows_and_the_newest() {
        let mut rows = vec![
            talking("r1", 1, "Adv-1", "advisor", 1), talking("r2", 2, "adv-1", "advisor", 2),
            talking("r3", 3, "prod-1", "product", 3), talking("r4", 4, "adv-1", "advisor", 9),
            talking("r5", 5, "adv-1", "advisor", 8), talking("r6", 6, "adv-2", "advisor", 5),
        ];
        rows[0].ended_at = Some(rows[0].started_at);
        rows[3].agent_type = "codex".into();
        rows[4].native_session_id = None;
        rows[4].source = "agent-launcher".into();
        // `latest` does not jump over a living newest row: the proof refuses it.
        let refused = refusal(&rows, &[(3, Alive)], "r3");
        assert!(refused.contains("prod-1 (pid 3) is the holder to restore and is still running"), "{refused}");
        let find = |target, role| find_restore_row(&rows, "claude", target, role).map(|r| &r.id[..]);
        let none = find("nobody", None).unwrap_err();
        assert!(none.contains("no claude session") && none.contains("`nobody`"), "{none}");
        let got = [find("r1", None), find("ADV-1", None), find("latest", None), find("latest", Some("Advisor"))];
        assert_eq!(got[0], Ok("r1"));
        for (result, older) in got[1..].iter().zip(["r2", "r6", "r6"]) {
            let text = result.as_ref().unwrap_err();
            assert!(text.contains("row r5") && text.ends_with(&format!("--resume {older}`")), "{text}");
        }
    }

    #[test]
    #[rustfmt::skip]
    fn story_1158_a_row_file_that_cannot_be_read_refuses() {
        let got = ["broken.toml", "folder.toml"].map(|bad| {
            let tmp = tempfile::tempdir().unwrap();
            store(tmp.path(), &[talking("r1", 1, "adv-1", "advisor", 0)], &[]);
            let path = crate::agent_registry::agents_dir(tmp.path()).join(bad);
            match bad {
                "broken.toml" => std::fs::write(path, "id = [").unwrap(),
                _ => std::fs::create_dir(path).unwrap(),
            }
            let row = talking("r1", 1, "adv-1", "advisor", 0);
            prove_restorable(tmp.path(), "r1", &launched(&row)).map(|_| ()).map_err(|e| e.to_string())
        });
        let refused = Err("1 agent registry file(s) could not be read, so no seat is restored".into());
        assert_eq!(got, [refused.clone(), refused]);
    }

    #[test]
    #[rustfmt::skip]
    fn story_1158_what_a_restore_does_not_cover_is_refused() {
        let seat = talking("r1", 1, "adv-1", "advisor", 0);
        let (mut spec, lane) = (seat.clone(), talking("r2", 2, "impl-1", "implementer", 0));
        spec.current_spec = Some("S".into());
        let mut gone = spec.clone();
        gone.worktree_path = "/gone-1158".into();
        let ask = RestoreAsk::default;
        let cases = [
            (&spec, "claude", ask(), "adv-1 is not a repo-wide seat; resume it without rotation"),
            (&gone, "claude", ask(), "seat; AIDA cannot resume it: its directory /gone-1158 is gone"),
            (&lane, "claude", ask(), "once its process has ended, run `aida agent gc`, then `aida agent new claude --resume r2`"),
            (&seat, "claude", RestoreAsk { spec: true, ..ask() }, "neither `--spec` nor `--bg`"),
            (&seat, "claude", RestoreAsk { bg: true, ..ask() }, "neither `--spec` nor `--bg`"),
            (&seat, "antigravity", ask(), "`aida agent new antigravity --rotate` starts a new one"),
            (&seat, "claude", RestoreAsk { role: Some("product"), ..ask() }, "drop `--role`"),
            (&seat, "claude", RestoreAsk { seat: Some("x"), ..ask() }, "drop `--role` and `--seat`"),
            (&seat, "claude", RestoreAsk { name: Some("adv-2"), ..ask() }, "drop `--name`"),
            (&seat, "claude", RestoreAsk { cwd: Some(Path::new("/x")), ..ask() }, "and `--cwd`"),
        ];
        let got = cases.iter().map(|(row, vendor, ask, want)| (*want, refuse_outside(row, vendor, ask)));
        let wrong: Vec<_> = got.filter(|(want, got)| !got.as_ref().is_err_and(|e| e.contains(want))).collect();
        assert!(wrong.is_empty(), "{wrong:#?}");
        let same = RestoreAsk { role: Some("ADVISOR"), name: Some("ADV-1"), cwd: Some(Path::new("/")), ..ask() };
        assert_eq!(refuse_outside(&seat, "claude", &same), Ok(()));
    }

    #[test]
    #[rustfmt::skip]
    fn story_1158_proof_one_refuses_every_holder_not_proven_gone() {
        let chosen = talking("r1", 1, "adv-1", "advisor", 0);
        let (mut ended, mut bare) = (chosen.clone(), chosen.clone());
        ended.ended_at = Some(chosen.started_at);
        bare.pid_start = None;
        let mut talk = talking("r3", 3, "adv-9", "implementer", 0);
        talk.native_session_id = chosen.native_session_id.clone();
        let other = |id, pid, name, role| vec![chosen.clone(), talking(id, pid, name, role, 0)];
        let cases = [
            (vec![chosen.clone()], (1, Alive), "adv-1 (pid 1) is the holder to restore and is still running"),
            (vec![ended], (1, Alive), "is the holder to restore and is still running"),
            (other("r2", 2, "ADV-1", "x"), (2, Alive), "has the same handle"),
            (vec![chosen.clone(), talk], (3, Alive), "holds the same conversation"),
            (other("r4", 4, "adv-4", "advisor"), (4, Alive), "holds the same seat"),
            (vec![chosen.clone()], (1, ForeignUnknown(OtherNode)), "it runs on another machine"),
            (vec![bare], (9, Alive), "no complete process identity, so r1 cannot be restored with rotation"),
            (other("r5", 5, "adv-5", "product"), (5, Alive), ""),
        ];
        let got = cases.iter().map(|(rows, alive, want)| (*want, refusal(rows, &[alive.clone()], "r1")));
        let wrong: Vec<_> = got.filter(|(want, got)| !got.contains(want) || want.is_empty() != got.is_empty()).collect();
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Rule 6, on the full text: every command printed works as printed.
    #[test]
    #[rustfmt::skip]
    fn story_1158_every_printed_command_works_as_printed() {
        let chosen = talking("r1", 1, "adv-1", "advisor", 0);
        let (mut ended, mut bare) = (chosen.clone(), chosen.clone());
        (ended.ended_at, bare.pid_start) = (Some(chosen.started_at), None);
        let cases = [
            (vec![chosen.clone(), talking("r2", 2, "adv-1", "advisor", 0)], (2, Alive), "agent adv-1 (pid 2) has the same handle and is still running (row r2), so r1 is not restored; end that session in its own window, then run the restore again with the row ID r1"),
            (vec![bare], (9, Alive), "agent adv-1 (pid 1) is the holder to restore and has no complete process identity, so r1 cannot be restored with rotation; only the resume without rotation remains: once its process has ended, run `aida agent gc`, then `aida agent new claude --resume r1`"),
            (vec![ended.clone()], (1, ForeignUnknown(OtherNode)), "agent adv-1 (pid 1) is the holder to restore and cannot be proven gone: it runs on another machine, so r1 is not restored; run the restore in a normal terminal on the machine where the seat ran; if it still refuses there and you are sure that it is gone, run there: `aida agent new claude --resume r1`"),
            (vec![chosen.clone()], (1, ForeignUnknown(OtherNode)), "agent adv-1 (pid 1) is the holder to restore and cannot be proven gone: it runs on another machine, so r1 is not restored; run the restore in a normal terminal on the machine where the seat ran; if it still refuses there and you are sure that it is gone, run there: once its process has ended, run `aida agent gc`, then `aida agent new claude --resume r1`"),
        ];
        let mut lost = chosen.clone();
        (lost.pid_start, lost.native_session_id, lost.claude_session_id) = (None, None, Some("c-9".into()));
        let lost_text = "agent adv-1 (pid 1) is the holder to restore and has no complete process identity, so r1 cannot be restored with rotation; AIDA cannot resume it; its conversation ID is c-9";
        assert_eq!(refusal(&[lost], &[], "r1"), lost_text);
        // A gone directory: no resume advised here, but where the row ran.
        let mut gone = ended.clone();
        (gone.pid_start, gone.worktree_path) = (None, "/gone-1158".into());
        let text = refusal(&[gone.clone()], &[], "r1");
        assert_eq!(text, "agent adv-1 (pid 1) is the holder to restore and has no complete process identity, so r1 cannot be restored with rotation; AIDA cannot resume it: its directory /gone-1158 is gone; its conversation ID is conv-r1");
        gone.pid_start = chosen.pid_start.clone();
        let text = refusal(&[gone], &[(1, ForeignUnknown(OtherNode))], "r1");
        assert!(text.ends_with("run there: `aida agent new claude --resume r1`"), "{text}");
        for (rows, alive, want) in cases {
            assert_eq!(refusal(&rows, &[alive], "r1"), want);
        }
        // The two steps for a row without `ended_at` find exactly this row.
        let tmp = tempfile::tempdir().unwrap();
        let mut dead = talking("r1", i32::MAX as u32 - 1, "adv-1", "advisor", 0);
        (dead.pid_start, dead.pid_namespace) = (None, crate::agent_registry::current_pid_namespace());
        store(tmp.path(), &[dead], &[]);
        crate::agent_registry::gc_dead_agents(tmp.path(), false, None).unwrap();
        assert_eq!(crate::agent_registry::resolve_resumable_ended_agent(tmp.path(), "r1").unwrap().id, "r1");
    }
}

#[cfg(test)]
#[path = "tests/story_1158_restore_command_tests.rs"]
mod command_tests;
