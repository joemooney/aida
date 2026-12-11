// trace:STORY-2902 | ai:claude
// mandate-gate
use super::super::{checked, hold, project, store, ChangeKey};
use super::*;

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const C: &str = "cccccccccccccccccccccccccccccccccccccccc";

/// A change's ledger as today's binary writes it.
const EXISTING: &str = concat!(
    r#"{"v":1,"seq":1,"at":"2026-12-01T10:00:00Z","change":"PR-7","kind":"hold","hold":{"schema_version":1,"pr":7,"reason_kind":"supervision","detail":"wait","routing_state":"pending"}}"#,
    "\n",
    r#"{"v":2,"seq":2,"at":"2026-12-01T11:00:00Z","change":"PR-7","head":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","kind":"verdict","record":{"verdict":"approved","reviewed_sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","recorded_at":"2026-12-01T11:00:00Z"}}"#,
    "\n",
);

/// An event as its ledger line spells it.
fn line(kind: &str, from: &str, to: &str, rest: serde_json::Value) -> GateEvent {
    let mut line = serde_json::json!({"v": 2, "seq": 0, "at": "", "change": "PR-7",
        "kind": kind, "from": from, "to": to, "detected_by": "review-watch"});
    let fields = line.as_object_mut().unwrap();
    fields.extend(rest.as_object().unwrap().clone());
    serde_json::from_value(line).unwrap()
}

fn moved(from: &str, to: &str, sanctioned: bool, reason: Option<&str>) -> GateEvent {
    let rest = serde_json::json!({"sanctioned": sanctioned, "reason": reason});
    line("head-moved", from, to, rest)
}

fn raw(from: &str, to: &str) -> GateEvent {
    moved(from, to, false, None)
}

fn update(from: &str, to: &str) -> GateEvent {
    moved(from, to, true, Some(UPDATE_BASE))
}

fn notice(from: &str, to: &str) -> GateEvent {
    let rest = serde_json::json!({"comment_id": "42"});
    line("head-move-notice", from, to, rest)
}

fn approval() -> GateEvent {
    serde_json::from_str(EXISTING.lines().last().unwrap()).unwrap()
}

#[test]
fn story_2902_both_kinds_round_trip() {
    let rest = serde_json::json!({"sanctioned": true, "reason": "Rebase", "moved_by": "me"});
    let mut full = line("head-moved", A, B, rest);
    assert!(matches!(&full.body, EventBody::HeadMoved { actor: Some(a), .. } if a == "me"));
    // The mover and the recorder's attestation stay apart on one line.
    full.actor = Some(Default::default());
    for (event, optional) in [(full, true), (raw(A, B), false), (notice(A, B), false)] {
        let line = serde_json::to_string(&event).unwrap();
        assert_eq!(serde_json::from_str::<GateEvent>(&line).unwrap(), event);
        let json: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(json.get("moved_by").is_some(), optional, "{line}");
        assert_eq!(json.get("reason").is_some(), optional, "{line}");
    }
}

#[test]
fn story_2902_exact_lookups_and_the_newest_head() {
    let events = [approval(), raw(A, B), notice(B, C)];
    assert!(move_recorded(&events, A, B) && notice_recorded(&events, B, C));
    // Another pair, the reverse, an abbreviation, the other kind.
    for (from, to) in [(A, C), (B, A), (&A[..7], B), (B, C)] {
        assert!(!move_recorded(&events, from, to), "{from} {to}");
    }
    for (from, to) in [(A, C), (C, B), (B, &C[..7]), (A, B)] {
        assert!(!notice_recorded(&events, from, to), "{from} {to}");
    }
    assert_eq!(newest_moved_to(&[approval(), notice(A, B)]), None);
    let moves = [raw(A, B), update(B, C), notice(A, B)];
    assert_eq!(newest_moved_to(&moves), Some(C));
}

#[test]
fn story_2902_an_approval_stays_void_after_the_head_returns() {
    let ok = approval();
    let returned = [ok.clone(), raw(A, B), update(B, A)];
    assert_eq!(newest_moved_to(&returned), Some(A));
    assert!(unsanctioned_move_after(&returned, &ok, A));
    assert!(unsanctioned_move_after(&returned, &ok, &A[..7]));
    // Older than the approval, from another head, or sanctioned: no.
    for events in [
        [raw(A, B), ok.clone()],
        [ok.clone(), raw(B, C)],
        [ok.clone(), update(A, B)],
    ] {
        assert!(!unsanctioned_move_after(&events, &ok, A), "{events:?}");
    }
    // An approval the list does not hold proves no order: every move counts.
    assert!(unsanctioned_move_after(&[raw(A, B)], &ok, A));
}

#[test]
fn story_2902_only_an_unbroken_update_base_chain_holds() {
    assert!(update_base_chain(&[update(A, B)], A, B));
    let whole = [raw(C, A), approval(), update(A, B), update(B, C)];
    assert!(update_base_chain(&whole, A, C));
    for broken in [
        vec![approval()],
        vec![update(B, C)],                                        // no first hop
        vec![update(A, B)],                                        // no last hop
        vec![update(A, B), update(A, C)],                          // a gap in the middle
        vec![update(A, B), moved(B, C, false, Some(UPDATE_BASE))], // unsanctioned
        vec![update(A, B), moved(B, C, true, Some("Rebase"))],
        vec![update(A, B), moved(B, C, true, None)],
        vec![update(A, C), raw(C, B), raw(B, C)], // left and came back
        vec![update(A, C), raw(C, B)],            // moved past
    ] {
        assert!(!update_base_chain(&broken, A, C), "{broken:?}");
    }
}

/// An existing ledger reads as before, with and without the new kinds on it.
/// A kind the binary does not know (how an older one meets these two) makes
/// the strict reader refuse the ledger; the lossy one skips the line.
#[test]
fn story_2902_existing_ledgers_project_the_same() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (root, change) = (tmp.path().canonicalize().unwrap(), ChangeKey::pr(7));
    store::append(&root, change, vec![approval()]).unwrap(); // certifies the store
    let read = |body: &str| {
        std::fs::write(store::ledger_file(&root, change), body).unwrap();
        let events = store::read_file(&root, change);
        let newest = project::newest_of(project::change_verdict_events(events.clone(), "PR-7"));
        let strict = checked::read_change_events(&root, change, &mut Default::default());
        ((newest, hold::fold(&events).open), strict.map(|e| e.len()))
    };
    let (before, strict) = read(EXISTING);
    assert_eq!((&before.0, strict), (&Some(approval()), Ok(2)));
    assert!(before.1.is_some(), "the hold is open");
    let mut body = EXISTING.to_string();
    for (seq, mut event) in [(3, raw(A, B)), (4, notice(A, B))] {
        event.seq = seq;
        body += &format!("{}\n", serde_json::to_string(&event).unwrap());
    }
    assert_eq!(read(&body), (before.clone(), Ok(4)));
    let (older, strict) = read(&body.replace("\"head-move", "\"later-move"));
    assert_eq!(older, before);
    assert!(strict.unwrap_err().0.contains("unknown variant"));
    // It also numbers its next append from the last line it can read.
    let next = store::append(&root, change, vec![raw(B, C)]).unwrap();
    assert_eq!(next[0].seq, 3, "a number the skipped line already has");
}
