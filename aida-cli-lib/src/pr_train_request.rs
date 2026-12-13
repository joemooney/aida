//! `aida pr train-request N`: hand one `aida pr train N` to the operator's
//! command deputy. A job the deputy runs already counts as the human who
//! named the PR, so this adds no authority: it is `aida deputy submit -- aida
//! pr train N` with N checked, the PR checked open and duplicates refused.
// trace:STORY-3512 | ai:claude

use anyhow::{bail, Context, Result};
use chrono::Utc;
use std::io::Write;

use crate::deputy::{self, JobBody, Spool};
use crate::pr_train::{train_listing, TrainListing};

/// Ask the operator's command deputy to run `aida pr train N`.
///
/// The PR must be open, and no request for the same PR may be waiting or
/// running. Prints the job id; follow it with `aida deputy status <id>`.
#[derive(clap::Args, Debug)]
pub(crate) struct TrainRequestArgs {
    /// The open PR to train.
    #[arg(value_name = "N")]
    pub pr: String,
    /// The spec this request is for (recorded in the deputy's ledger).
    #[arg(long, value_name = "SPEC-ID", value_parser = crate::spec_arg::spec_id)]
    pub spec: Option<String>,
    /// Wait for the train and exit with its exit code.
    #[arg(long)]
    pub wait: bool,
    /// Leave the request with the deputy until the PR could ride a train at
    /// its current head; the request fails if the head moves, the PR closes
    /// or it expires.
    // trace:BUG-2952 | ai:claude
    #[arg(long, conflicts_with = "wait")]
    pub when_ready: bool,
    /// How long a --when-ready request may wait (default 6h, at most 24h).
    #[arg(long, value_name = "DUR", requires = "when_ready")]
    pub expires: Option<String>,
    /// Which deputy.
    #[arg(long, default_value = "default")]
    pub name: String,
}

pub(crate) fn run(args: &TrainRequestArgs) -> Result<()> {
    let spool = deputy::current_spool(&args.name)?;
    let requester = deputy::current_requester(args.spec.clone());
    let root = crate::worktree_gc::find_main_worktree_root()?;
    let open_prs = || -> Result<Vec<(u64, Option<String>)>> {
        let rows = crate::forge::pr_state_batch(&root, std::time::Duration::from_secs(15))?;
        let head = |r: &serde_json::Value| r["headRefOid"].as_str().map(str::to_string);
        Ok(rows
            .iter()
            .filter_map(|r| Some((r["number"].as_u64()?, head(r))))
            .collect())
    };
    let mut out = std::io::stdout();
    let rc = request(
        &spool,
        args,
        requester,
        &open_prs,
        &root.join(".aida/train"),
        &mut out,
        &mut std::io::stderr(),
    )?;
    out.flush()?;
    if rc != 0 {
        std::process::exit(rc.clamp(1, 255));
    }
    Ok(())
}

/// The argv `aida deputy submit -- aida pr train N` records.
fn train_argv(pr: u64) -> Vec<String> {
    vec!["aida".into(), "pr".into(), "train".into(), pr.to_string()]
}

/// N as `aida pr train` takes it: ASCII digits only, 1..=9_999_999.
fn parse_pr(raw: &str) -> Result<u64> {
    let digits = (1..=7).contains(&raw.len()) && raw.bytes().all(|b| b.is_ascii_digit());
    let n = digits.then(|| raw.parse::<u64>().ok()).flatten();
    n.filter(|n| *n >= 1)
        .with_context(|| format!("not a PR number: {raw:?} (give one open PR number, e.g. 4242)"))
}

/// The PR a job trains: `aida pr train N`, or a waiting request's
/// `aida pr train N --expect-head SHA` whatever its SHA.
// trace:BUG-2952 | ai:claude
fn train_pr(rec: &deputy::JobRecord) -> Option<u64> {
    let JobBody::Argv(argv) = &rec.body;
    let n = argv.get(3)?.parse().ok()?;
    let plain = train_argv(n);
    let waiting = rec.wait_until_ready.is_some() && argv.starts_with(&plain);
    (*argv == plain || waiting).then_some(n)
}

/// A queued or running job for the same PR, unless it already has a
/// result or is past its own timeout + 600 s, counted from its expiry while it
/// may wait (dead: named in a warning, never blocking). Reads the spool only;
/// writes and locks nothing.
fn blocking_job(spool: &Spool, pr: u64, err: &mut dyn Write) -> Option<(String, &'static str)> {
    for state in ["incoming", "running"] {
        for id in spool.list_ids(state) {
            let Ok(rec) = deputy::read_job_file(&spool.job_path(state, &id), &id) else {
                continue;
            };
            if train_pr(&rec) != Some(pr) || spool.read_result(&id).is_some() {
                continue;
            }
            let dead_after =
                i64::try_from(rec.timeout_secs.saturating_add(600)).unwrap_or(i64::MAX);
            let since = rec
                .wait_until_ready
                .as_ref()
                .map_or(rec.created_at, |w| w.expires_at);
            if (Utc::now() - since.max(rec.created_at)).num_seconds() > dead_after {
                let _ = writeln!(err, "warning: earlier request {id} ({state}) has no result past its timeout + 600s; treating it as dead (`aida deputy status {id}`)");
                continue;
            }
            return Some((id, state));
        }
    }
    None
}

/// Check N, read the open PRs once (any error refuses), refuse a live
/// duplicate or a PR riding a live train (journaled under `train_dir`), then
/// submit through the same path as `aida deputy submit`.
pub(crate) fn request(
    spool: &Spool,
    a: &TrainRequestArgs,
    requester: deputy::Requester,
    open_prs: &dyn Fn() -> Result<Vec<(u64, Option<String>)>>,
    train_dir: &std::path::Path,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32> {
    let pr = parse_pr(&a.pr)?;
    // trace:BUG-2952 | ai:claude
    let wait_secs = match (a.when_ready, a.expires.as_deref()) {
        (true, raw) => Some(expiry_secs(raw.unwrap_or("6h"))?),
        (false, _) => None,
    };
    let open = open_prs().context("could not read the open PRs; nothing was queued")?;
    let Some((_, head)) = open.into_iter().find(|(n, _)| *n == pr) else {
        bail!("PR {pr} is not open; nothing was queued");
    };
    let mut argv = train_argv(pr);
    let wait = match wait_secs {
        None => None,
        Some(secs) => {
            let head = head
                .filter(|h| {
                    h.len() == 40 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                })
                .with_context(|| {
                    format!("could not read PR {pr}'s head commit; nothing was queued")
                })?;
            argv.extend(["--expect-head".to_string(), head.clone()]);
            let expires_at = Utc::now() + chrono::Duration::seconds(secs);
            Some(deputy::WaitUntilReady { head, expires_at })
        }
    };
    if let Some((id, state)) = blocking_job(spool, pr, err) {
        bail!("PR {pr} already has a train request {state} as job {id}; see `aida deputy status {id}`");
    }
    // A journal that cannot be read refuses: the PR may be riding it.
    // trace:STORY-3512 | ai:codex
    match train_listing(train_dir, pr) {
        Ok(None) => {}
        Ok(Some(TrainListing::Running(train))) => bail!("PR {pr} is already riding the live train {train}; nothing was queued (see `aida pr train --status`)"),
        Ok(Some(TrainListing::Resumable(train))) => {
            let _ = writeln!(err, "PR {pr}: this request will attempt to resume {train} when the deputy runs it");
        }
        Err(e) => bail!("PR {pr} may be riding a live train ({e:#}); nothing was queued (see `aida pr train --status`)"),
    }
    let sub = crate::deputy_cmd::DeputySubmitArgs {
        name: a.name.clone(),
        serial: None,
        wait: a.wait,
        timeout: "30m".into(),
        spec: a.spec.clone(),
        argv,
    };
    crate::deputy_cmd::submit_waiting(spool, &sub, requester, wait, out)
}

/// `--expires` in seconds: 1s up to 24h, refused before anything is read.
// trace:BUG-2952 | ai:claude
fn expiry_secs(raw: &str) -> Result<i64> {
    let max = deputy::ready::MAX_WAIT_HOURS * 3600;
    crate::presence::parse_duration_secs(raw)
        .and_then(|s| i64::try_from(s).ok())
        .filter(|s| (1..=max).contains(s))
        .with_context(|| {
            format!(
                "--expires {raw:?}: give a duration up to 24h (e.g. 6h, 90m); nothing was queued"
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Request PR `pr` with `open` as the forge's answer.
    /// Returns (result, stdout, stderr, forge reads).
    fn go(
        sp: &Spool,
        pr: &str,
        open: Result<Vec<u64>, &str>,
    ) -> (Result<i32>, String, String, usize) {
        go_with(sp, &args(pr), open)
    }

    fn args(pr: &str) -> TrainRequestArgs {
        TrainRequestArgs {
            pr: pr.into(),
            spec: None,
            wait: false,
            when_ready: false,
            expires: None,
            name: "test".into(),
        }
    }

    /// The head the forge reports for PR `n`.
    fn head_of(n: u64) -> String {
        format!("{n:040x}")
    }

    fn go_with(
        sp: &Spool,
        a: &TrainRequestArgs,
        open: Result<Vec<u64>, &str>,
    ) -> (Result<i32>, String, String, usize) {
        let reads = std::cell::Cell::new(0);
        let reader = || {
            reads.set(reads.get() + 1);
            let open = open.clone().map_err(|e| anyhow::anyhow!("{e}"))?;
            Ok(open.into_iter().map(|n| (n, Some(head_of(n)))).collect())
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let train = train_dir(sp);
        let r = request(
            sp,
            a,
            Default::default(),
            &reader,
            &train,
            &mut out,
            &mut err,
        );
        let s = |v: Vec<u8>| String::from_utf8(v).unwrap().trim().to_string();
        (r, s(out), s(err), reads.get())
    }

    /// Where these tests journal trains.
    fn train_dir(sp: &Spool) -> std::path::PathBuf {
        sp.root.join("train-journals")
    }

    fn spool() -> (tempfile::TempDir, Spool) {
        let dir = tempfile::tempdir().unwrap();
        let sp = deputy::spool_for(dir.path(), "test").unwrap();
        sp.ensure().unwrap();
        (dir, sp)
    }

    /// An earlier request for `pr`, made `age` seconds ago, now in `state`.
    fn earlier(sp: &Spool, pr: u64, age: i64, state: &str) -> String {
        let id = go(sp, &pr.to_string(), Ok(vec![pr])).1;
        let from = sp.job_path("incoming", &id);
        let mut rec: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&from).unwrap()).unwrap();
        rec["created_at"] = serde_json::json!(Utc::now() - chrono::Duration::seconds(age));
        std::fs::write(&from, rec.to_string()).unwrap();
        std::fs::rename(from, sp.job_path(state, &id)).unwrap();
        id
    }

    #[test]
    fn story_3512_closed_pr_or_forge_error_refuses_and_queues_nothing() {
        let (_dir, sp) = spool();
        let e = go(&sp, "4242", Ok(vec![1, 2])).0.unwrap_err();
        assert!(e.to_string().contains("PR 4242 is not open"), "{e}");
        let e = go(&sp, "4242", Err("PR state probe timed out"))
            .0
            .unwrap_err();
        assert!(
            format!("{e:#}").contains("PR state probe timed out"),
            "{e:#}"
        );
        assert!(sp.list_ids("incoming").is_empty());
    }

    #[test]
    fn story_3512_exact_deputy_argv_and_bad_numbers_refused_before_any_read() {
        let (_dir, sp) = spool();
        for bad in ["0", "-5", "12a", "5 6", "--all-ready", "", "+5", "10000000"] {
            let (r, _, _, reads) = go(&sp, bad, Ok(vec![0, 5, 12]));
            assert!(
                r.unwrap_err().to_string().contains("not a PR number"),
                "{bad:?}"
            );
            assert_eq!(reads, 0, "{bad:?} reached the forge");
        }
        assert!(sp.list_ids("incoming").is_empty());
        let (r, id, _, _) = go(&sp, "4242", Ok(vec![4242]));
        assert_eq!(r.unwrap(), 0);
        let rec = deputy::read_job_file(&sp.job_path("incoming", &id), &id).unwrap();
        // What `aida deputy submit -- aida pr train 4242` records.
        let want = ["aida", "pr", "train", "4242"].map(String::from).to_vec();
        assert_eq!((rec.body, rec.timeout_secs), (JobBody::Argv(want), 1800));
    }

    #[test]
    fn story_3512_live_duplicate_blocks_but_finished_or_dead_jobs_do_not() {
        let (_dir, sp) = spool();
        let finished = earlier(&sp, 4242, 5, "running");
        let res = serde_json::json!({"id": finished, "rc": 0, "started_at": null, "finished_at": Utc::now(), "reason": "ok", "tty": false, "policy_entry": null, "output": "x"});
        sp.write_result("done", &serde_json::from_value(res).unwrap())
            .unwrap();
        let dead = earlier(&sp, 4242, 1800 + 601, "running");
        let other = earlier(&sp, 7, 5, "incoming");
        let (r, id, err, _) = go(&sp, "4242", Ok(vec![7, 4242]));
        assert_eq!(r.unwrap(), 0, "{err}");
        assert!(err.contains(&dead) && !err.contains(&finished), "{err}");
        let mut both = [other, id.clone()];
        both.sort();
        assert_eq!(sp.list_ids("incoming"), both);
        // The request just queued is live: a second one is refused, naming it.
        let e = go(&sp, "4242", Ok(vec![4242])).0.unwrap_err().to_string();
        let want = format!("incoming as job {id}; see `aida deputy status {id}`");
        assert!(e.contains(&want), "{e}");
        assert_eq!(sp.list_ids("incoming").len(), 2);
    }

    /// T1: `--when-ready` binds the PR's head, declares the wait, passes the
    /// claim hooks, blocks a second request for the PR, and refuses an expiry
    /// over 24h before anything is read or written.
    // trace:BUG-2952 | ai:claude
    #[test]
    fn bug_2952_when_ready_binds_the_head_and_passes_the_claim_hooks() {
        let (_dir, sp) = spool();
        let mut a = args("4242");
        a.when_ready = true;
        a.expires = Some("25h".into());
        let (r, _, _, reads) = go_with(&sp, &a, Ok(vec![4242]));
        assert!(r.unwrap_err().to_string().contains("24h"));
        assert_eq!((reads, sp.list_ids("incoming").len()), (0, 0));
        a.expires = None;
        let (r, id, err, _) = go_with(&sp, &a, Ok(vec![4242]));
        assert_eq!(r.unwrap(), 0, "{err}");
        let rec = deputy::read_job_file(&sp.job_path("incoming", &id), &id).unwrap();
        let verdict = deputy::hooks::check(&sp, &rec);
        assert_eq!(verdict, deputy::hooks::HookVerdict::Pass);
        let head = head_of(4242);
        let want = ["aida", "pr", "train", "4242", "--expect-head", &head].map(String::from);
        assert_eq!(rec.body, JobBody::Argv(want.to_vec()));
        let w = rec.wait_until_ready.clone().unwrap();
        let left = (w.expires_at - rec.created_at).num_seconds();
        assert_eq!(
            (w.head, (6 * 3600 - 60..=6 * 3600).contains(&left)),
            (head, true)
        );
        // A waiting request blocks another for the same PR, with or without the flag.
        for b in [&a, &args("4242")] {
            let e = go_with(&sp, b, Ok(vec![4242])).0.unwrap_err().to_string();
            assert!(e.contains(&format!("as job {id}")), "{e}");
        }
        assert_eq!(sp.list_ids("incoming"), [id]);
    }

    // trace:STORY-3512 | ai:codex
    #[test]
    fn story_3512_orphaned_single_pr_train_request_is_queued_for_resume() {
        let (_dir, sp) = spool();
        let dir = train_dir(&sp);
        crate::pr_train::write_test_journal(&dir, "train/orphan-1", &[4242], false);
        crate::pr_train::write_test_journal(&dir, "train/multi-1", &[7, 4242], false);
        std::fs::File::create(dir.join("run.lock")).unwrap();
        let (result, id, err, _) = go(&sp, "4242", Ok(vec![4242]));
        assert_eq!(result.unwrap(), 0);
        assert!(
            err.contains("resume train/orphan-1 (train PR 901)"),
            "{err}"
        );
        let job = deputy::read_job_file(&sp.job_path("incoming", &id), &id).unwrap();
        assert_eq!(job.body, JobBody::Argv(train_argv(4242)));
    }

    /// A held run lock and matching unfinished journal refuse the PR.
    /// Finished or unrelated journals still allow it; a broken journal
    /// refuses as unknown even after the lock is released.
    // trace:STORY-3512 | ai:claude
    #[test]
    fn story_3512_live_train_member_refused_finished_allowed_unparseable_unknown() {
        let (_dir, sp) = spool();
        let dir = train_dir(&sp);
        crate::pr_train::write_test_journal(&dir, "train/live-1", &[7, 4242], false);
        let lock = std::fs::File::create(dir.join("run.lock")).unwrap();
        fs2::FileExt::try_lock_exclusive(&lock).unwrap();
        let e = go(&sp, "4242", Ok(vec![4242])).0.unwrap_err().to_string();
        assert!(
            e.contains("riding the live train train/live-1 (train PR 901)"),
            "{e}"
        );
        assert!(sp.list_ids("incoming").is_empty());
        // Finished trains and trains without the PR do not block.
        crate::pr_train::write_test_journal(&dir, "train/live-1", &[7, 4242], true);
        crate::pr_train::write_test_journal(&dir, "train/other-1", &[7], false);
        let (r, _, err, _) = go(&sp, "4242", Ok(vec![4242]));
        assert_eq!(r.unwrap(), 0, "{err}");
        fs2::FileExt::unlock(&lock).unwrap();
        // An unreadable journal: unknown, refused.
        std::fs::write(dir.join("broken-1.json"), "{not json").unwrap();
        let e = go(&sp, "5", Ok(vec![5])).0.unwrap_err().to_string();
        assert!(e.contains("PR 5 may be riding a live train"), "{e}");
        assert_eq!(sp.list_ids("incoming").len(), 1);
    }
}
