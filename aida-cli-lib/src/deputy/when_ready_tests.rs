//! A train request that waits in the deputy until its PR is ready at the head
//! it named: the worker's side (scan, claim, fail).
// trace:BUG-2952 | ai:claude

use super::ready::{self, Live, ReadyProbe};
use super::worker::{self, GrantState, WorkerConfig};
use super::*;
use chrono::Duration as CDuration;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const NEW: &str = "fedcba9876543210fedcba9876543210fedcba98";

type Calls = Arc<Mutex<Vec<Vec<u64>>>>;

/// A waiting job for `pr` bound to `head`, expiring `hours` after creation.
fn waiting(pr: u64, head: &str, hours: i64) -> JobRecord {
    let n = pr.to_string();
    let argv = ["aida", "pr", "train", &n, "--expect-head", head].map(String::from);
    shaped(argv.to_vec(), head, hours)
}

fn shaped(argv: Vec<String>, head: &str, hours: i64) -> JobRecord {
    let body = JobBody::Argv(argv);
    let created_at = Utc::now();
    JobRecord {
        id: new_job_id(),
        created_at,
        requester: Requester {
            role: Some("lane-x".into()),
            pid: 1,
            ..Default::default()
        },
        serial: None,
        timeout_secs: 60,
        sha256: body.digest(),
        body,
        delegation: None,
        wait_until_ready: Some(WaitUntilReady {
            head: head.into(),
            expires_at: created_at + CDuration::hours(hours),
        }),
        extra: Default::default(),
    }
}

fn live(open: bool, head: &str, eligible: bool) -> Live {
    Live {
        open,
        head: Some(head.into()),
        eligible,
    }
}

/// A readiness reader answering `answer` per PR, recording every call.
fn probe(
    answer: impl Fn(u64) -> Option<Live> + Send + Sync + 'static,
    calls: &Calls,
) -> ReadyProbe {
    let calls = Arc::clone(calls);
    Arc::new(move |prs: &[u64]| {
        calls.lock().unwrap().push(prs.to_vec());
        Ok(prs
            .iter()
            .filter_map(|pr| answer(*pr).map(|l| (*pr, l)))
            .collect())
    })
}

fn cfg(dir: &tempfile::TempDir, ready: ReadyProbe) -> WorkerConfig {
    WorkerConfig {
        progress: Default::default(),
        startup: "started test command deputy".into(),
        name: "test".into(),
        workers: 2,
        allow_exec: vec![],
        tty_idle: Duration::from_secs(2),
        poll: Duration::from_millis(50),
        grant: Arc::new(|| GrantState::Valid {
            expires_at: Some(Utc::now() + CDuration::hours(1)),
        }),
        mandate: worker::no_mandate_stop(),
        mail_root: Some(dir.path().to_path_buf()),
        max_jobs: None,
        // `aida pr train …` runs as `echo pr train …`: the output is the argv.
        aida_program: "echo".into(),
        ready,
    }
}

fn setup(jobs: &[&JobRecord]) -> (tempfile::TempDir, Spool) {
    let dir = tempfile::tempdir().unwrap();
    let sp = spool_for(dir.path(), "test").unwrap();
    sp.ensure().unwrap();
    for j in jobs {
        sp.submit(j).unwrap();
    }
    (dir, sp)
}

fn state_of(sp: &Spool, id: &str) -> &'static str {
    STATES
        .into_iter()
        .find(|s| sp.job_path(s, id).exists())
        .unwrap_or("gone")
}

fn reason(sp: &Spool, id: &str) -> String {
    sp.read_result(id).map(|r| r.reason).unwrap_or_default()
}

fn mails(dir: &tempfile::TempDir, id: &str) -> usize {
    let msgs = crate::mailbox_store::read_local_messages(dir.path()).unwrap_or_default();
    msgs.iter().filter(|m| m.body.contains(id)).count()
}

/// T2: not eligible, unreadable or unanswered keeps the job queued.
#[test]
fn bug_2952_not_ready_or_unreadable_keeps_the_job_waiting() {
    let j = waiting(7, SHA, 6);
    let (dir, sp) = setup(&[&j]);
    let calls = Calls::default();
    worker::claim_once(
        &sp,
        &cfg(&dir, probe(|_| Some(live(true, SHA, false)), &calls)),
    );
    assert_eq!(
        (state_of(&sp, &j.id), calls.lock().unwrap().len()),
        ("incoming", 1)
    );
    for unreadable in [
        Arc::new(|_: &[u64]| Err(anyhow::anyhow!("forge down"))) as ReadyProbe,
        probe(|_| None, &calls),
    ] {
        std::fs::remove_file(sp.root.join("ready-scan.at")).unwrap();
        worker::claim_once(&sp, &cfg(&dir, unreadable));
        assert_eq!(state_of(&sp, &j.id), "incoming");
    }
    assert_eq!(mails(&dir, &j.id), 0);
}

/// T3: eligible but the head moved: failed, mailed, never run.
#[test]
fn bug_2952_moved_head_fails_the_job_with_mail_and_runs_nothing() {
    let j = waiting(7, SHA, 6);
    let (dir, sp) = setup(&[&j]);
    let calls = Calls::default();
    worker::claim_once(
        &sp,
        &cfg(&dir, probe(|_| Some(live(true, NEW, true)), &calls)),
    );
    assert_eq!(state_of(&sp, &j.id), "failed");
    assert_eq!(
        reason(&sp, &j.id),
        format!("refused:when-ready head-moved {SHA}->{NEW}")
    );
    let res = sp.read_result(&j.id).unwrap();
    assert_eq!((res.rc, res.started_at), (RC_REFUSED, None));
    assert_eq!(mails(&dir, &j.id), 1);
}

/// T4: a closed PR, or an expired request, fails the job.
#[test]
fn bug_2952_closed_pr_or_expiry_fails_the_job() {
    let closed = waiting(7, SHA, 6);
    let expired = waiting(9, SHA, -1);
    let (dir, sp) = setup(&[&closed, &expired]);
    let calls = Calls::default();
    worker::claim_once(
        &sp,
        &cfg(&dir, probe(|_| Some(live(false, SHA, false)), &calls)),
    );
    assert_eq!(reason(&sp, &closed.id), "refused:when-ready closed");
    assert_eq!(reason(&sp, &expired.id), "refused:when-ready expired");
    for j in [&closed, &expired] {
        assert_eq!((state_of(&sp, &j.id), mails(&dir, &j.id)), ("failed", 1));
    }
    // The expired job was never asked about.
    assert_eq!(*calls.lock().unwrap(), vec![vec![7]]);
}

/// T5: rounds inside 5 minutes read readiness once, for every waiting job.
#[test]
fn bug_2952_one_batched_readiness_read_per_five_minutes() {
    let (a, b) = (waiting(9, SHA, 6), waiting(7, SHA, 6));
    let (dir, sp) = setup(&[&a, &b]);
    let calls = Calls::default();
    let c = cfg(&dir, probe(|_| Some(live(true, SHA, false)), &calls));
    worker::claim_once(&sp, &c);
    worker::claim_once(&sp, &c);
    assert_eq!(*calls.lock().unwrap(), vec![vec![7, 9]]);
    assert_eq!(
        (state_of(&sp, &a.id), state_of(&sp, &b.id)),
        ("incoming", "incoming")
    );
}

/// T6 + T7: ready at the bound head runs the exact argv, even though the
/// requesting process is gone.
#[test]
fn bug_2952_ready_at_the_bound_head_runs_the_exact_argv_after_the_requester_died() {
    let mut j = waiting(7, SHA, 6);
    let mut gone = std::process::Command::new("true").spawn().unwrap();
    gone.wait().unwrap();
    j.requester.pid = gone.id();
    let (dir, sp) = setup(&[&j]);
    let calls = Calls::default();
    worker::claim_once(
        &sp,
        &cfg(&dir, probe(|_| Some(live(true, SHA, true)), &calls)),
    );
    assert_eq!(
        (state_of(&sp, &j.id), reason(&sp, &j.id)),
        ("done", "ok".into())
    );
    let out = std::fs::read_to_string(sp.out_path(&j.id)).unwrap();
    assert_eq!(out.trim(), format!("pr train 7 --expect-head {SHA}"));
}

/// T8 (G): the field is honoured only on exactly the job a request writes.
#[test]
fn bug_2952_malformed_waiting_job_is_refused_and_never_run() {
    let other = shaped(
        ["aida", "pr", "train", "7"].map(String::from).to_vec(),
        SHA,
        6,
    );
    let mut differs = waiting(7, SHA, 6);
    differs.wait_until_ready.as_mut().unwrap().head = NEW.into();
    let too_long = waiting(7, SHA, 25);
    let (dir, sp) = setup(&[&other, &differs, &too_long]);
    let calls = Calls::default();
    worker::claim_once(
        &sp,
        &cfg(&dir, probe(|_| Some(live(true, SHA, true)), &calls)),
    );
    for j in [&other, &differs, &too_long] {
        assert_eq!(state_of(&sp, &j.id), "failed");
        assert!(
            reason(&sp, &j.id).starts_with("refused:when-ready-malformed"),
            "{}",
            reason(&sp, &j.id)
        );
        assert!(sp.read_result(&j.id).unwrap().started_at.is_none());
    }
    assert!(calls.lock().unwrap().is_empty());
}

/// (A) Every worker slot busy: no readiness read and no `ready-scan.at`
/// stamp; the next round with a free slot reads and claims.
#[test]
fn bug_2952_saturated_slots_neither_scan_nor_stamp_and_lose_no_verdict() {
    let j = waiting(7, SHA, 6);
    let (dir, sp) = setup(&[&j]);
    let calls = Calls::default();
    let c = cfg(&dir, probe(|_| Some(live(true, SHA, true)), &calls));
    worker::claim_once_with_running(&sp, &c, c.workers);
    assert!(calls.lock().unwrap().is_empty());
    assert!(!sp.root.join("ready-scan.at").exists());
    assert_eq!(state_of(&sp, &j.id), "incoming");
    worker::claim_once(&sp, &c);
    assert_eq!(*calls.lock().unwrap(), vec![vec![7]]);
    assert_eq!(state_of(&sp, &j.id), "done");
}

fn check_row(pr: u64, eligible: bool, evidence: crate::pr_train::Evidence) -> crate::pr_train::Row {
    crate::pr_train::Row {
        pr,
        eligible,
        head: eligible.then(|| SHA.to_string()),
        subject: None,
        gate: None,
        reason: None,
        remedy: None,
        evidence,
    }
}

/// (C) The production mapping over the check's own rows: an unreadable or
/// unchecked row is not eligible, a read eligible row is, and a PR absent
/// from the complete open listing is closed and never checked.
#[test]
fn bug_2952_forge_probe_maps_check_rows_and_the_open_listing() {
    use crate::pr_train::Evidence::{NotChecked, Read, Unavailable};
    let listing: Vec<serde_json::Value> = [1u64, 2, 3, 4]
        .iter()
        .map(|n| serde_json::json!({"number": n, "headRefOid": SHA}))
        .collect();
    crate::pr_train::set_test_check_rows(
        Some("main".into()),
        vec![
            check_row(1, true, Unavailable),
            check_row(2, true, NotChecked),
            check_row(3, true, Read),
            check_row(4, false, Read),
        ],
    );
    let asked = Mutex::new(Vec::new());
    let root = std::path::PathBuf::from("/nonexistent");
    let live = ready::read_live(&[1, 2, 3, 4, 9], &listing, |open| {
        asked.lock().unwrap().extend_from_slice(open);
        let opts = crate::pr_train::CheckOptions {
            prs: open,
            all_open: false,
            json: false,
            skip_full_check: false,
            timeout: Duration::from_secs(1),
        };
        crate::pr_train::collect_report(&opts, || Ok((root.clone(), root.clone())))
            .map(|(_, rows)| rows)
    })
    .unwrap();
    assert_eq!(*asked.lock().unwrap(), vec![1, 2, 3, 4]);
    let eligible: Vec<(u64, bool, bool)> = live
        .iter()
        .map(|(pr, l)| (*pr, l.open, l.eligible))
        .collect();
    assert_eq!(
        eligible,
        vec![
            (1, true, false),
            (2, true, false),
            (3, true, true),
            (4, true, false),
            (9, false, false),
        ]
    );
    assert_eq!(
        ready::step(
            SHA,
            Utc::now() + CDuration::hours(1),
            Utc::now(),
            live.get(&9)
        ),
        ready::Step::Fail("refused:when-ready closed".into())
    );
}

/// (E) A waiting request lists and reports as waiting, with its PR and
/// expiry, not as an ordinary queued job.
#[test]
fn bug_2952_list_and_status_show_a_waiting_request_as_waiting() {
    let j = waiting(7, SHA, 6);
    let (_dir, sp) = setup(&[&j]);
    let expiry = j
        .wait_until_ready
        .as_ref()
        .unwrap()
        .expires_at
        .format("%Y-%m-%d %H:%M UTC")
        .to_string();
    let want = format!("waiting for PR #7 at {}, expires {expiry}", &SHA[..12]);
    let mut listing = Vec::new();
    let ls = crate::deputy_cmd::DeputyListArgs {
        name: "test".into(),
        state: None,
        limit: 5,
    };
    crate::deputy_cmd::list(&sp, &ls, &mut listing).unwrap();
    let listing = String::from_utf8(listing).unwrap();
    assert!(
        listing.contains(&format!("{}  {want}  aida pr train 7", j.id)),
        "{listing}"
    );
    let mut status = Vec::new();
    let id = crate::deputy_cmd::DeputyIdArgs {
        id: j.id.clone(),
        name: "test".into(),
    };
    crate::deputy_cmd::status(&sp, &id, &mut status).unwrap();
    let status = String::from_utf8(status).unwrap();
    assert!(
        status.starts_with(&format!("job {}: {want}\n", j.id)),
        "{status}"
    );
}
