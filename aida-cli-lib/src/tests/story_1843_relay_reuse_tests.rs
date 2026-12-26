//! Reusing an ended relay run's label (STORY-1843 D2b): the exact unread
//! count, the refusal without a choice, leave-with-old, handover, and the
//! legacy-mail refusal.
// trace:STORY-1843 | ai:claude

use super::reuse::ReuseChoice;
use super::*;
use crate::agent_handle::load_reservation;
use crate::mailbox_resolver::{delivery_sidecar, RecipientDirectory};
use aida_core::mailbox_delivery::RecipientUuid;
use fs2::FileExt;
use std::io::Write;

pub(crate) struct HeldLock {
    _file: std::fs::File,
    pub(crate) path: PathBuf,
}

pub(crate) fn held_lock(dir: &Path, name: &str) -> HeldLock {
    let path = dir.join(name);
    let mut file = std::fs::File::create(&path).unwrap();
    writeln!(file, "{}", std::process::id()).unwrap();
    file.lock_exclusive().unwrap();
    HeldLock { _file: file, path }
}

fn message(id: &str, to: &str) -> aida_core::mailbox::Message {
    serde_json::from_value(serde_json::json!({
        "id": id, "thread_id": format!("thread-{id}"), "from": "sender-x",
        "to": {"kind": "agent", "agent": to},
        "timestamp": 10, "body": "body", "subject": format!("subject {id}"),
    }))
    .unwrap()
}

/// Send through the shared resolver and delivery helper, as the CLI does.
fn send(project: &Path, id: &str, to: &str) {
    let resolved = RecipientDirectory::load(project, &project.join(".aida-store"))
        .unwrap()
        .resolve(to)
        .unwrap();
    let (sidecar, _) = delivery_sidecar(&resolved, id, 10, false).unwrap();
    crate::mailbox_store::write_message_with_deliveries(
        project,
        &message(id, to),
        sidecar.as_ref(),
    )
    .unwrap();
}

/// The unread mail `run` owns under `label`, by count.
fn owned_unread(project: &Path, label: &str, run: &str) -> usize {
    let ctx = aida_core::mailbox_logical::MailboxContext::resolve_or_local(project, None).unwrap();
    let unread = aida_core::mailbox_logical::relay_run_unread(
        &ctx,
        label,
        &RecipientUuid::parse(run).unwrap(),
        &aida_core::mailbox_logical::ReadLimits::explicit_read(),
    );
    assert!(unread.complete);
    unread.owned
}

/// An ended run under `relay-a` with three unread messages, and the run
/// lock a new controller (this process) holds.
fn ended_with_unread(project: &Path) -> (String, HeldLock) {
    let lock = held_lock(project, "relay.lock");
    let first = bind(project, "relay-a", std::process::id(), &lock.path, PROTOCOL).unwrap();
    for id in ["m1", "m2", "m3"] {
        send(project, id, "relay-a");
    }
    end(project, &first.run, &first.capability, TerminalReason::Stop).unwrap();
    assert_eq!(owned_unread(project, "relay-a", &first.run), 3);
    (first.run, lock)
}

fn rebind(project: &Path, lock: &HeldLock, choice: Option<ReuseChoice>) -> Result<BindOutcome> {
    bind_reusing(
        project,
        "relay-a",
        std::process::id(),
        &lock.path,
        PROTOCOL,
        choice,
        None,
        None,
    )
}

#[test]
fn reuse_without_a_choice_refuses_with_the_exact_unread_count_and_reserves_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let (old, lock) = ended_with_unread(tmp.path());
    let before = std::fs::read_dir(runs_dir(tmp.path())).unwrap().count();
    let err = rebind(tmp.path(), &lock, None).unwrap_err().to_string();
    assert!(
        err.contains(&format!("relay run {old}, which has 3 unread messages")),
        "{err}"
    );
    assert!(
        err.contains("--leave-with-old") && err.contains("--handover"),
        "{err}"
    );
    assert_eq!(
        load_reservation(tmp.path(), "relay-a")
            .unwrap()
            .recipient_id,
        old
    );
    assert_eq!(
        std::fs::read_dir(runs_dir(tmp.path())).unwrap().count(),
        before
    );
}

#[test]
fn leave_with_old_keeps_the_mail_with_the_old_run() {
    let tmp = tempfile::tempdir().unwrap();
    let (old, lock) = ended_with_unread(tmp.path());
    let new = rebind(tmp.path(), &lock, Some(ReuseChoice::LeaveWithOld)).unwrap();
    let reuse = new.reuse.unwrap();
    assert_eq!((reuse.unread, reuse.handed_over), (3, 0));
    assert_eq!(owned_unread(tmp.path(), "relay-a", &new.run), 0);
    assert_eq!(owned_unread(tmp.path(), "relay-a", &old), 3);
    assert_eq!(
        load_reservation(tmp.path(), "relay-a")
            .unwrap()
            .recipient_id,
        new.run
    );
}

#[test]
fn handover_lets_the_new_run_read_the_mail_and_keeps_the_old_runs_ownership() {
    let tmp = tempfile::tempdir().unwrap();
    let (old, lock) = ended_with_unread(tmp.path());
    let new = rebind(tmp.path(), &lock, Some(ReuseChoice::Handover)).unwrap();
    let reuse = new.reuse.unwrap();
    assert_eq!((reuse.unread, reuse.handed_over), (3, 3));
    assert!(
        reuse.handover_errors.is_empty(),
        "{:?}",
        reuse.handover_errors
    );
    assert_eq!(owned_unread(tmp.path(), "relay-a", &new.run), 3);
    // Nothing moved or acknowledged: the old run still owns its deliveries.
    assert_eq!(owned_unread(tmp.path(), "relay-a", &old), 3);
}

#[test]
fn bug_3016_broadcast_allows_reuse_without_a_choice() {
    let tmp = tempfile::tempdir().unwrap();
    let (old, lock) = ended_with_broadcast(tmp.path());
    let new = rebind(tmp.path(), &lock, None).unwrap();
    assert_ne!(new.run, old);
}

fn ended_with_broadcast(project: &Path) -> (String, HeldLock) {
    let lock = held_lock(project, "relay.lock");
    let first = bind(project, "relay-a", std::process::id(), &lock.path, PROTOCOL).unwrap();
    let broadcast = aida_core::mailbox::Message {
        to: aida_core::mailbox::Recipient::Broadcast,
        ..message("broadcast", "relay-a")
    };
    crate::mailbox_store::write_message_with_deliveries(project, &broadcast, None).unwrap();
    end(project, &first.run, &first.capability, TerminalReason::Stop).unwrap();
    (first.run, lock)
}

#[test]
fn bug_3016_broadcast_and_direct_mail_refuse_reuse_for_one_message() {
    let tmp = tempfile::tempdir().unwrap();
    let (_, lock) = ended_with_broadcast(tmp.path());
    let direct = message("direct", "relay-a");
    crate::mailbox_store::write_message_with_deliveries(tmp.path(), &direct, None).unwrap();
    let err = rebind(tmp.path(), &lock, None).unwrap_err().to_string();
    assert!(
        err.contains("1 unread message addressed to the label"),
        "{err}"
    );
}

#[test]
fn bug_3016_broadcast_creates_no_end_notices() {
    let tmp = tempfile::tempdir().unwrap();
    let (old, _lock) = ended_with_broadcast(tmp.path());
    assert!(super::outbox::list_entries(tmp.path(), &old)
        .unwrap()
        .is_empty());
}

#[test]
fn legacy_label_mail_refuses_reuse_whatever_the_choice() {
    let tmp = tempfile::tempdir().unwrap();
    let (_old, lock) = ended_with_unread(tmp.path());
    // Label mail with no delivery record is readable by whoever holds the
    // spelling.
    crate::mailbox_store::write_message_with_deliveries(
        tmp.path(),
        &message("legacy", "relay-a"),
        None,
    )
    .unwrap();
    for choice in [
        None,
        Some(ReuseChoice::LeaveWithOld),
        Some(ReuseChoice::Handover),
    ] {
        let err = rebind(tmp.path(), &lock, choice).unwrap_err().to_string();
        assert!(
            err.contains("1 unread message addressed to the label"),
            "{err}"
        );
    }
}

fn git(dir: &Path, args: &[&str]) {
    let out = crate::test_git::git_command()
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A Git project with a registered sibling worktree whose directory is
/// gone (missing or prunable).
fn project_with_missing_sibling(tmp: &Path) -> PathBuf {
    let project = tmp.join("main");
    std::fs::create_dir(&project).unwrap();
    git(&project, &["init", "-q"]);
    git(&project, &["commit", "-q", "--allow-empty", "-m", "init"]);
    git(&project, &["worktree", "add", "-q", "../sibling"]);
    std::fs::remove_dir_all(tmp.join("sibling")).unwrap();
    project
}

#[test]
fn a_missing_or_prunable_sibling_does_not_block_reuse_or_archiving() {
    let tmp = tempfile::tempdir().unwrap();
    let project = project_with_missing_sibling(tmp.path());
    // The fixture exercises the narrowed rule: Git lists the sibling as
    // prunable, and the relay count is still complete.
    let listed = crate::test_git::git_command()
        .args(["worktree", "list", "--porcelain"])
        .current_dir(&project)
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&listed.stdout).contains("prunable"));
    let ctx = aida_core::mailbox_logical::MailboxContext::resolve_or_local(&project, None).unwrap();
    assert!(
        aida_core::mailbox_logical::relay_run_unread(
            &ctx,
            "relay-a",
            &RecipientUuid::parse("00000000-0000-4000-8000-000000000001").unwrap(),
            &aida_core::mailbox_logical::ReadLimits::explicit_read(),
        )
        .complete
    );

    // An ended run with no unread mail settles and archives.
    let lock = held_lock(&project, "quiet.lock");
    let quiet = bind(
        &project,
        "relay-quiet",
        std::process::id(),
        &lock.path,
        PROTOCOL,
    )
    .unwrap();
    let ended = end(
        &project,
        &quiet.run,
        &quiet.capability,
        TerminalReason::Stop,
    )
    .unwrap();
    assert_eq!(ended.notices.unwrap().archived, 1);

    // A label whose ended run has unread mail is reused on an explicit choice.
    let (old, lock) = ended_with_unread(&project);
    let new = rebind(&project, &lock, Some(ReuseChoice::LeaveWithOld)).unwrap();
    assert_eq!(new.reuse.unwrap().previous_run, old);
}

fn session_req(label: &str) -> crate::agent_handle::HandleRequest<'_> {
    crate::agent_handle::HandleRequest {
        agent_type: "claude",
        explicit: Some(label),
        native_session_id: Some("sess-new"),
        registry_id: Some("sess-new"),
        ..Default::default()
    }
}

#[test]
fn a_session_taking_an_ended_runs_label_passes_the_unread_gate() {
    let tmp = tempfile::tempdir().unwrap();
    let (old, _lock) = ended_with_unread(tmp.path());
    // A session cannot choose what happens to the old run's mail, so it is
    // refused like a headless reuse, and nothing is reserved.
    let err = crate::agent_handle::reserve_handle(tmp.path(), &session_req("relay-a"))
        .unwrap_err()
        .to_string();
    assert!(
        err.contains(&format!("relay run {old}, which has 3 unread messages")),
        "{err}"
    );
    assert!(crate::agent_handle::preview_handle(tmp.path(), &session_req("relay-a")).is_err());
    assert_eq!(
        load_reservation(tmp.path(), "relay-a")
            .unwrap()
            .recipient_id,
        old
    );

    // An ended run with no unread mail gives its label up.
    let lock = held_lock(tmp.path(), "quiet.lock");
    let quiet = bind(
        tmp.path(),
        "relay-quiet",
        std::process::id(),
        &lock.path,
        PROTOCOL,
    )
    .unwrap();
    end(
        tmp.path(),
        &quiet.run,
        &quiet.capability,
        TerminalReason::Stop,
    )
    .unwrap();
    let taken =
        crate::agent_handle::reserve_handle(tmp.path(), &session_req("relay-quiet")).unwrap();
    assert_ne!(taken.recipient_id, quiet.run);
}

#[test]
fn unreadable_read_receipts_make_the_count_unknown_and_record_no_notice() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("main");
    std::fs::create_dir(&project).unwrap();
    git(&project, &["init", "-q"]);
    git(&project, &["commit", "-q", "--allow-empty", "-m", "init"]);
    let lock = held_lock(&project, "relay.lock");
    let first = bind(
        &project,
        "relay-a",
        std::process::id(),
        &lock.path,
        PROTOCOL,
    )
    .unwrap();
    for id in ["m1", "m2"] {
        send(&project, id, "relay-a");
    }
    // The receipt anchor cannot be read: read mail would look unread.
    let anchor = project.join(".git").join("aida");
    let _ = std::fs::remove_dir_all(&anchor);
    std::fs::write(&anchor, "not a directory").unwrap();

    let ended = end(
        &project,
        &first.run,
        &first.capability,
        TerminalReason::Stop,
    )
    .unwrap();
    let report = ended.notices.unwrap();
    assert_eq!(
        (report.inserted, report.delivered, report.partial_runs),
        (0, 0, 1)
    );
    assert!(super::outbox::list_entries(&project, &first.run)
        .unwrap()
        .is_empty());
    let err = rebind(&project, &lock, Some(ReuseChoice::Handover))
        .unwrap_err()
        .to_string();
    assert!(err.contains("could not be fully counted"), "{err}");

    // Once the anchor reads, the notices are recorded.
    std::fs::remove_file(&anchor).unwrap();
    let settled = super::outbox::settle_ended_runs(&project).unwrap();
    assert_eq!(settled.partial_runs, 0);
    assert!(!super::outbox::list_entries(&project, &first.run)
        .unwrap()
        .is_empty());
}

/// A crashed seat under `seat-a`, a relay run or (`plain`) a seat without
/// rotation. Unread with a record for its ID: m1 and m2 to the label (a plain
/// seat's label mail has none). Read: m3. Not handed over: r1 to the role and
/// s1 to the seat, recorded for the old ID. No record: l0 and a broadcast.
#[rustfmt::skip]
pub(crate) fn crashed(p: &Path, plain: bool) -> String {
    git(p, &["init", "-q"]);
    git(p, &["commit", "-q", "--allow-empty", "-m", "init"]);
    let lock = held_lock(p, "relay.lock");
    let run = (!plain).then(|| bind(p, "seat-a", std::process::id(), &lock.path, PROTOCOL).unwrap());
    let old = run.as_ref().map_or_else(|| reserved_long_ago(p, &session_req("seat-a")), |run| run.run.clone());
    let me = RecipientUuid::parse(&old).unwrap();
    recorded(p, &me, &[("r1", "advisor"), ("s1", "seat:advisor")]);
    let label = |id| if plain { crate::mailbox_store::write_message_with_deliveries(p, &message(id, "seat-a"), None).unwrap() } else { send(p, id, "seat-a") };
    ["m1", "m2", "m3"].map(label);
    let broadcast = aida_core::mailbox::Message { to: aida_core::mailbox::Recipient::Broadcast, ..message("b0", "x") };
    [message("l0", "seat-a"), broadcast].map(|m| crate::mailbox_store::write_message_with_deliveries(p, &m, None).unwrap());
    crate::mailbox_store::record_seen(p, &me.receipt_key(), &["m3"]).unwrap();
    crate::mailbox_store::record_seen(p, "seat-a", &["m3"]).unwrap();
    run.map(|run| end(p, &run.run, &run.capability, TerminalReason::Stop).unwrap());
    old
}

/// A crashed plain seat's reservation of `req`'s handle, past the TTL.
pub(crate) fn reserved_long_ago(p: &Path, req: &crate::agent_handle::HandleRequest<'_>) -> String {
    let mut r = crate::agent_handle::reserve_handle(p, req).unwrap();
    r.reserved_at = chrono::DateTime::UNIX_EPOCH;
    crate::agent_handle::write_reservation(p, &r).unwrap();
    r.recipient_id
}

/// `(id, address)` messages, each with a delivery record for `reader`.
pub(crate) fn recorded(p: &Path, reader: &RecipientUuid, mail: &[(&str, &str)]) {
    for (id, to) in mail {
        let record = aida_core::mailbox_delivery::DeliverySidecar::cohort(
            id,
            to,
            10,
            std::slice::from_ref(reader),
        );
        crate::mailbox_store::write_message_with_deliveries(p, &message(id, to), Some(&record))
            .unwrap();
    }
}

fn restore(p: &Path) -> Result<crate::agent_rotation::RotationRun> {
    crate::agent_rotation::RotationRun::bind_restoring(p, "seat-a", Some("advisor"), true)
}

/// What `run` owns unread under `label`, and the unread mail without a record it sees.
#[rustfmt::skip]
pub(crate) fn seen_by(p: &Path, label: &str, run: &str) -> (usize, usize) {
    let ctx = aida_core::mailbox_logical::MailboxContext::resolve_or_local(p, None).unwrap();
    let found = aida_core::mailbox_logical::relay_run_unread(&ctx, label, &RecipientUuid::parse(run).unwrap(), &aida_core::mailbox_logical::ReadLimits::explicit_read());
    (found.owned, found.legacy_label)
}

/// Per seat kind: the old ID's own count, whether a bind without a restore
/// refuses the unrecorded label mail (as on main), and what the restored run
/// owns and sees, with its note. A launch's own reservation refuses.
#[test]
#[rustfmt::skip]
fn story_1158_a_restore_hands_over_the_old_ids_unread_mail() {
    let got = [(false, false), (true, false), (true, true)].map(|(plain, own)| {
        let tmp = tempfile::tempdir().unwrap();
        let old = crashed(tmp.path(), plain);
        let launcher = crate::agent_handle::HandleRequest { agent_type: "claude", explicit: Some("seat-a"), launcher: true, ..Default::default() };
        own.then(|| crate::agent_handle::reserve_handle(tmp.path(), &launcher).unwrap());
        let today = (!plain).then(|| bind_reusing(tmp.path(), "seat-a", std::process::id(), &held_lock(tmp.path(), "today.lock").path, PROTOCOL, Some(ReuseChoice::Handover), None, None).unwrap_err().to_string().contains("no delivery record"));
        let restored = restore(tmp.path()).map(|run| (seen_by(tmp.path(), "seat-a", &run.run_id), run.restore_note.clone()));
        (seen_by(tmp.path(), "seat-a", &old).0, today, restored.map_err(|e| format!("{e:#}")))
    });
    let note = Some(crate::agent_rotation::RESTORE_NOTE.to_string());
    let own = "this launch reserved `seat-a` itself; a restore takes no reservation, so nothing is restored";
    assert_eq!(got, [(2, Some(true), Ok(((2, 1), note.clone()))), (0, None, Ok(((0, 3), note))), (0, None, Err(own.into()))]);
}

/// A restore cut short before or after its first handover leaves the mail
/// to the next one; after a full restore, what generation 1 read stays read.
#[test]
#[rustfmt::skip]
fn story_1158_a_cut_short_restore_loses_no_mail_and_read_mail_stays_read() {
    let got = [0, 1].map(|fault| {
        let tmp = tempfile::tempdir().unwrap();
        crashed(tmp.path(), false);
        super::reuse::FAULT_AFTER.with(|f| f.set(Some(fault)));
        let first = restore(tmp.path()).map(|_| ()).unwrap_err().to_string();
        super::reuse::FAULT_AFTER.with(|f| f.set(None));
        let mut second = restore(tmp.path()).unwrap();
        let handed = seen_by(tmp.path(), "seat-a", &second.run_id).0;
        crate::mailbox_store::record_seen(tmp.path(), &RecipientUuid::parse(&second.run_id).unwrap().receipt_key(), &["m1"]).unwrap();
        second.end(TerminalReason::Exit);
        let third = restore(tmp.path()).map(|run| seen_by(tmp.path(), "seat-a", &run.run_id).0);
        (first.contains("test fault"), handed, third.map_err(|e| format!("{e:#}")))
    });
    assert_eq!(got, [(true, 2, Ok(1)), (true, 2, Ok(1))]);
}

/// A failure while clearing the marker (a missing record, a failed write)
/// releases the run and its lock, and the next restore gets the mail.
#[test]
#[rustfmt::skip]
fn story_1158_a_failure_at_clearing_the_marker_releases_the_run() {
    let got = ["missing", "write"].map(|fault| {
        let tmp = tempfile::tempdir().unwrap();
        crashed(tmp.path(), false);
        super::CLEAR_FAULT.with(|f| f.set(Some(fault)));
        let first = restore(tmp.path()).map(|_| ()).unwrap_err().to_string();
        let failed = load_reservation(tmp.path(), "seat-a").unwrap().recipient_id;
        let ended = load_run(tmp.path(), &failed).unwrap().is_some_and(|run| run.terminal.is_some());
        let locks = std::fs::read_dir(crate::agent_registry::agents_dir(tmp.path()).join("rotation-locks")).unwrap().count();
        let next = restore(tmp.path()).map(|run| seen_by(tmp.path(), "seat-a", &run.run_id).0);
        (first.contains(fault), ended, locks, next.map_err(|e| format!("{e:#}")))
    });
    assert_eq!(got, [(true, true, 0, Ok(2)), (true, true, 0, Ok(2))]);
}

#[test]
#[rustfmt::skip]
fn story_1158_an_incomplete_count_refuses_before_anything_is_written() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path();
    let (old, lock) = (crashed(p, false), held_lock(p, "restore.lock"));
    let anchor = p.join(".git").join("aida");
    let _ = std::fs::remove_dir_all(&anchor);
    std::fs::write(&anchor, "not a directory").unwrap();
    // Every file under `.aida` with its contents, but the end-notice outboxes
    // every bind settles first, as on main.
    fn tree(dir: &Path, out: &mut std::collections::BTreeMap<PathBuf, Vec<u8>>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().map(Result::unwrap) {
            if e.file_name() == "outbox" { continue }
            if e.file_type().unwrap().is_dir() { tree(&e.path(), out) } else { out.insert(e.path(), std::fs::read(e.path()).unwrap()); }
        }
    }
    let files = || { let mut out = Default::default(); tree(&p.join(".aida"), &mut out); out };
    let before = files();
    let refused = bind_reusing(p, "seat-a", std::process::id(), &lock.path, PROTOCOL, None, None, Some(&old));
    assert!(refused.map(|_| ()).unwrap_err().to_string().contains("could not be fully counted"));
    let after = files();
    let changed: Vec<_> = before.keys().chain(after.keys()).filter(|k| before.get(*k) != after.get(*k)).collect();
    assert!(before.len() > 3);
    assert_eq!(changed, Vec::<&PathBuf>::new());
}
/// A run record on the chain that cannot be read refuses the restore.
#[test]
#[rustfmt::skip]
fn story_1158_an_unreadable_run_on_the_chain_refuses_the_restore() {
    let tmp = tempfile::tempdir().unwrap();
    let old = crashed(tmp.path(), false);
    super::reuse::FAULT_AFTER.with(|f| f.set(Some(0)));
    assert!(restore(tmp.path()).is_err());
    super::reuse::FAULT_AFTER.with(|f| f.set(None));
    std::fs::write(run_path(tmp.path(), &old), "[").unwrap();
    let list = |dir: PathBuf| std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name()).collect::<std::collections::BTreeSet<_>>();
    let before = (list(runs_dir(tmp.path())), list(crate::agent_registry::agents_dir(tmp.path())));
    let refused = restore(tmp.path()).map(|_| ()).unwrap_err();
    assert!(format!("{refused:#}").contains(&format!("the relay run {old} cannot be read")), "{refused:#}");
    assert_eq!((list(runs_dir(tmp.path())), list(crate::agent_registry::agents_dir(tmp.path()))), before);
}

/// A handle that changed hands between the count and the bind refuses.
#[test]
#[rustfmt::skip]
fn story_1158_a_handle_taken_while_it_was_counted_refuses_the_restore() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().to_path_buf();
    crashed(&p, true);
    let other = move || {
        let lock = held_lock(&p, "other.lock");
        let run = bind(&p, "seat-a", std::process::id(), &lock.path, PROTOCOL).unwrap();
        end(&p, &run.run, &run.capability, TerminalReason::Stop).unwrap();
    };
    super::AFTER_PLAN.with(|hook| hook.set(Some(Box::new(other))));
    let refused = restore(tmp.path()).map(|_| ()).unwrap_err();
    assert!(format!("{refused:#}").contains("changed while it was checked"), "{refused:#}");
}
