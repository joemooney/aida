//! Pure projections over one change's head-move events, in ledger order. A
//! caller that decides by the answer must load them through the strict reader
//! ([`super::checked`]): the lossy one skips a line it cannot parse. Nothing
//! here grants review or merge authority, and nothing calls it yet.
// mandate-gate
// trace:STORY-2902 | ai:claude
#![cfg_attr(not(test), allow(dead_code))]

use super::event::{EventBody, GateEvent};
use crate::gate::review_verdict::same_reviewed_sha;

/// The only `head-moved` reason an approval may be carried across.
pub(crate) const UPDATE_BASE: &str = "UpdateBase";

/// Each recorded move: from, to, whether sanctioned, its reason.
fn moves(events: &[GateEvent]) -> impl Iterator<Item = (&str, &str, bool, Option<&str>)> {
    events.iter().filter_map(|e| match &e.body {
        EventBody::HeadMoved {
            from,
            to,
            reason,
            sanctioned,
            ..
        } => Some((from.as_str(), to.as_str(), *sanctioned, reason.as_deref())),
        _ => None,
    })
}

/// Whole SHAs only: an abbreviation is never proof of the same commit here.
fn same(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// Whether a `head-moved` for exactly (`from`, `to`) is recorded.
pub(crate) fn move_recorded(events: &[GateEvent], from: &str, to: &str) -> bool {
    moves(events).any(|(f, t, ..)| same(f, from) && same(t, to))
}

/// Whether a `head-move-notice` for exactly (`from`, `to`) is recorded.
pub(crate) fn notice_recorded(events: &[GateEvent], from: &str, to: &str) -> bool {
    events.iter().any(|e| {
        matches!(&e.body, EventBody::HeadMoveNotice { from: f, to: t, .. }
            if same(f, from) && same(t, to))
    })
}

/// The head the newest recorded move went to.
pub(crate) fn newest_moved_to(events: &[GateEvent]) -> Option<&str> {
    moves(events).last().map(|(_, to, ..)| to)
}

/// Whether an unsanctioned move away from `from` is recorded after the event
/// `after` (an approval at `from`); a later return to `from` never undoes it.
/// Fails towards true: every move counts when `after` is not among `events`,
/// and an abbreviated SHA matches.
pub(crate) fn unsanctioned_move_after(events: &[GateEvent], after: &GateEvent, from: &str) -> bool {
    let start = events.iter().position(|e| e == after).map_or(0, |i| i + 1);
    moves(&events[start..]).any(|(f, _, sanctioned, _)| !sanctioned && same_reviewed_sha(f, from))
}

/// Whether the recorded moves from `approved` on are one unbroken chain of
/// sanctioned [`UPDATE_BASE`] hops that ends at `head`. Every one of them must
/// be a hop: a raw detour, a move past `head` and no move at all are false.
pub(crate) fn update_base_chain(events: &[GateEvent], approved: &str, head: &str) -> bool {
    let mut at = None;
    for (from, to, sanctioned, reason) in moves(events).skip_while(|m| !same(m.0, approved)) {
        if !same(from, at.unwrap_or(approved)) || !sanctioned || reason != Some(UPDATE_BASE) {
            return false;
        }
        at = Some(to);
    }
    at.is_some_and(|at| same(at, head))
}

#[cfg(test)]
#[path = "head_moves_tests.rs"]
mod tests;
