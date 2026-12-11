//! `aida ps`: work sessions on OTHER HOSTS, read from the local copy of the
//! shared claim registry. Read-only: no store write, no fetch.
// trace:TASK-4323 | ai:claude

use crate::coordination::{self, Claim};
use crate::ps_integrate::{gather_running_work, running_work_spec_index, PsOrphan, PsRow};
use chrono::{DateTime, Utc};
use colored::Colorize;
use std::path::Path;

/// One claim of another host; serialized as a `remote_sessions` row.
#[derive(serde::Serialize)]
pub(crate) struct RemoteSession {
    host: String,
    scope: String,
    agent: String,
    /// Since the last heartbeat; `None` when it does not parse.
    age_secs: Option<u64>,
    live: bool,
    stale_reason: Option<String>,
}

pub(crate) struct RemoteSessions {
    /// Live claims, then the stale ones when `--all` asks for them.
    pub(crate) shown: Vec<RemoteSession>,
    pub(crate) hidden: usize,
}

/// This host's rows, the orphans no live claim of another host holds, and the
/// other hosts' sessions. Compares the host, not the clone path, which two
/// machines can share; other clones on this host are in `aida session leases`.
// trace:TASK-4323 | ai:claude
pub(crate) fn gather(
    root: &Path,
    all: bool,
    now: DateTime<Utc>,
) -> (Vec<PsRow>, Vec<PsOrphan>, RemoteSessions) {
    let (rows, mut orphans) = gather_running_work(root);
    let our_host = coordination::hostname();
    let mut claims = coordination::list_claims(&root.join(".aida-store"));
    claims.retain(|c| !c.host.is_empty() && c.host != our_host);
    let (live, mut stale) = coordination::partition_claims(claims, now, &our_host);
    prune_held_orphans(root, &live, &mut orphans);
    let hidden = if all { 0 } else { stale.len() };
    stale.truncate(stale.len() - hidden);
    let live = live.into_iter().map(|c| (c, None));
    let stale = stale.into_iter().map(|(c, why)| (c, Some(why)));
    let row = |(c, stale_reason): (Claim, Option<String>)| RemoteSession {
        age_secs: c.heartbeat_age_secs(now),
        host: c.host,
        scope: c.scope,
        agent: c.agent,
        live: stale_reason.is_none(),
        stale_reason,
    };
    let shown = live.chain(stale).map(row).collect();
    (rows, orphans, RemoteSessions { shown, hidden })
}

/// A claim's scope is the agreed or the long ID in any letter case: match through
/// the spec index. A locally driven spec stays; it prints as driven, not orphaned.
// trace:TASK-4323 | ai:claude
fn prune_held_orphans(root: &Path, live: &[Claim], orphans: &mut Vec<PsOrphan>) {
    if live.is_empty() || orphans.is_empty() {
        return;
    }
    let held = |id: &String| live.iter().any(|c| c.scope.eq_ignore_ascii_case(id));
    let mut specs = running_work_spec_index(root);
    specs.retain(|s| s.agreed_id.iter().chain(&s.spec_id).any(held));
    let driven = crate::driver_view::orphan_is_driven;
    orphans.retain(|o| driven(o) || !specs.iter().any(|s| s.disp == o.spec));
}

/// Text another machine wrote, made safe for one terminal line: control, line
/// separator and bidirectional override characters become spaces.
fn clean(s: &str) -> String {
    let bidi = |c| matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    s.replace(|c: char| c.is_control() || bidi(c), " ")
}

impl RemoteSessions {
    /// Every field of every row, cleaned for display.
    fn cells(&self) -> impl Iterator<Item = [String; 6]> + '_ {
        self.shown.iter().map(|r| {
            [
                clean(&r.host),
                clean(&aida_core::node_alias::display_spec_id(&r.scope)),
                clean(&r.agent),
                r.age_secs.map_or("-".into(), |s| s.to_string()),
                r.live.to_string(),
                clean(r.stale_reason.as_deref().unwrap_or_default()),
            ]
        })
    }

    /// The agent-mode table.
    pub(crate) fn toon(&self) -> String {
        let rows: Vec<Vec<String>> = self.cells().map(Vec::from).collect();
        let fields = ["host", "scope", "agent", "age_secs", "live", "stale_reason"];
        crate::toon::table_raw("remote_sessions", &fields, &rows)
    }

    /// The human "Other hosts" section; empty when there is nothing to say.
    pub(crate) fn human(&self) -> String {
        let mut out = String::new();
        if !self.shown.is_empty() {
            let title = "Other hosts".bold();
            out += &format!("\n{title} (as fresh as the last store sync)\n");
        }
        for (r, [host, scope, agent, _, _, why]) in self.shown.iter().zip(self.cells()) {
            let age = r.age_secs.map_or("?".into(), crate::humanize_duration_secs);
            let state = if r.live { "live" } else { "stale: " };
            let [host, agent] = [host, agent].map(|s| crate::truncate(&s, 16));
            let scope = crate::truncate(&scope, 44);
            out += &format!("{host:<16} {scope:<44} {agent:<16} {age:<10} {state}{why}\n");
        }
        if self.hidden > 0 {
            let n = self.hidden;
            let line = format!("({n} stale on other hosts hidden — pass --all to show)");
            out += &format!("\n{}\n", line.dimmed());
        }
        out
    }
}

#[cfg(test)]
#[path = "tests/task_4323_ps_hosts_tests.rs"]
mod task_4323_ps_hosts_tests;
