//! `aida pr train-request N`: hand one `aida pr train N` to the operator's
//! command deputy. A job the deputy runs already counts as the human who
//! named the PR, so this adds no authority: it is `aida deputy submit -- aida
//! pr train N` with N checked, the PR checked open and duplicates refused.
// trace:STORY-3512 | ai:claude

use anyhow::{bail, Context, Result};
use chrono::Utc;
use std::io::Write;

use crate::deputy::{self, JobBody, Spool};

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
    /// Which deputy.
    #[arg(long, default_value = "default")]
    pub name: String,
}

pub(crate) fn run(args: &TrainRequestArgs) -> Result<()> {
    let spool = deputy::current_spool(&args.name)?;
    let requester = deputy::current_requester(args.spec.clone());
    let open_prs = || -> Result<Vec<u64>> {
        let root = crate::worktree_gc::find_main_worktree_root()?;
        let rows = crate::forge::pr_state_batch(&root, std::time::Duration::from_secs(15))?;
        Ok(rows.iter().filter_map(|r| r["number"].as_u64()).collect())
    };
    let mut out = std::io::stdout();
    let rc = request(
        &spool,
        args,
        requester,
        &open_prs,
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

/// A queued or running job with the same argv, unless it already has a
/// result or is older than its own timeout + 600 s (dead: named in a warning,
/// never blocking). Reads the spool only; writes and locks nothing.
fn blocking_job(
    spool: &Spool,
    argv: &[String],
    err: &mut dyn Write,
) -> Option<(String, &'static str)> {
    for state in ["incoming", "running"] {
        for id in spool.list_ids(state) {
            let Ok(rec) = deputy::read_job_file(&spool.job_path(state, &id), &id) else {
                continue;
            };
            let JobBody::Argv(job_argv) = &rec.body;
            if job_argv != argv || spool.read_result(&id).is_some() {
                continue;
            }
            let dead_after =
                i64::try_from(rec.timeout_secs.saturating_add(600)).unwrap_or(i64::MAX);
            if (Utc::now() - rec.created_at).num_seconds() > dead_after {
                let _ = writeln!(err, "warning: earlier request {id} ({state}) has no result past its timeout + 600s; treating it as dead (`aida deputy status {id}`)");
                continue;
            }
            return Some((id, state));
        }
    }
    None
}

/// Check N, read the open PRs once (any error refuses), refuse a live
/// duplicate, then submit through the same path as `aida deputy submit`.
pub(crate) fn request(
    spool: &Spool,
    a: &TrainRequestArgs,
    requester: deputy::Requester,
    open_prs: &dyn Fn() -> Result<Vec<u64>>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32> {
    let pr = parse_pr(&a.pr)?;
    let open = open_prs().context("could not read the open PRs; nothing was queued")?;
    if !open.contains(&pr) {
        bail!("PR {pr} is not open; nothing was queued");
    }
    let argv = train_argv(pr);
    if let Some((id, state)) = blocking_job(spool, &argv, err) {
        bail!("PR {pr} already has a train request {state} as job {id}; see `aida deputy status {id}`");
    }
    let sub = crate::deputy_cmd::DeputySubmitArgs {
        name: a.name.clone(),
        serial: None,
        wait: a.wait,
        timeout: "30m".into(),
        spec: a.spec.clone(),
        argv,
    };
    crate::deputy_cmd::submit(spool, &sub, requester, out)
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
        let reads = std::cell::Cell::new(0);
        let reader = || {
            reads.set(reads.get() + 1);
            open.clone().map_err(|e| anyhow::anyhow!("{e}"))
        };
        let a = TrainRequestArgs {
            pr: pr.into(),
            spec: None,
            wait: false,
            name: "test".into(),
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let r = request(sp, &a, Default::default(), &reader, &mut out, &mut err);
        let s = |v: Vec<u8>| String::from_utf8(v).unwrap().trim().to_string();
        (r, s(out), s(err), reads.get())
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
}
