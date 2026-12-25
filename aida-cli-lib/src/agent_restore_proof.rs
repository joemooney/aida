//! Proof that the old holder of a seat is gone, before a crashed seat is
//! restored under a new grant.
// trace:STORY-HOME-1158 | ai:claude

use crate::agent_registry::{is_repo_scoped_role, AgentRegistryEntry};
use crate::mailbox_root::mail_key;
use aida_core::proc_identity::{UnknownReason, Verdict};

/// How a refused row relates to the row chosen for the restore.
#[allow(dead_code)] // trace:STORY-HOME-1158 | ai:claude, used from slice 4
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Relation {
    Chosen,
    SameHandle,
    SameConversation,
    SameSeat,
}

/// Why a row is not proven gone.
#[allow(dead_code)] // trace:STORY-HOME-1158 | ai:claude, used from slice 4
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NotGone {
    Alive,
    NoProcessIdentity,
    Unknown(UnknownReason),
}

/// The first row that keeps the old holder from being proven gone.
#[allow(dead_code)] // trace:STORY-HOME-1158 | ai:claude, used from slice 4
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
#[allow(dead_code)] // trace:STORY-HOME-1158 | ai:claude, used from slice 4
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
        if let Some(relation) = relation(row, chosen) {
            judge(row, relation)?;
        }
    }
    Ok(())
}

/// The relation of `row` to `chosen`, if any; a missing value never matches.
#[allow(dead_code)] // trace:STORY-HOME-1158 | ai:claude, used from slice 4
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

#[cfg(test)]
mod tests {
    use super::*;
    use aida_core::proc_identity::DeadReason::{self, *};
    use UnknownReason::*;
    use Verdict::{Alive, Dead, ForeignUnknown};

    fn row(id: &str, pid: u32, name: &str, role: &str) -> AgentRegistryEntry {
        let mut row: AgentRegistryEntry = serde_json::from_value(serde_json::json!({
            "id": id, "agent_type": "claude", "pid": pid, "source": "t", "worktree_path": "/w",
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
}
