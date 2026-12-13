//! A train request that waits in the deputy until its PR could ride a train
//! at the head the request named. Readiness only decides WHEN the job is
//! tried: the job is `aida pr train N --expect-head SHA`, and the train
//! re-runs every gate. A moved head, a closed PR or an expiry fails the job;
//! the deputy never re-binds a request to another head.
// trace:BUG-2952 | ai:claude

use super::{JobBody, JobRecord, Spool};
use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

/// The longest a request may wait, counted from its creation.
pub(crate) const MAX_WAIT_HOURS: i64 = 24;
/// At most one readiness read per this many seconds, per deputy.
const SCAN_EVERY_SECS: i64 = 300;

/// What one readiness read says about one PR.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Live {
    pub open: bool,
    pub head: Option<String>,
    /// The train's own admission check passed on evidence it could read.
    pub eligible: bool,
}

/// One batched readiness read over the waiting PRs. The production reader
/// ([`forge_probe`]) answers every PR it was asked about: one missing from
/// the complete open-PR listing is closed (`open: false`, so its job fails).
/// A PR the reader leaves out of its answer is unknown, and its job keeps
/// waiting; a failed read keeps every job waiting.
// trace:BUG-2952 | ai:claude
pub(crate) type ReadyProbe = Arc<dyn Fn(&[u64]) -> Result<BTreeMap<u64, Live>> + Send + Sync>;

/// What the worker does with one waiting job this round.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Wait,
    Claim,
    Fail(String),
}

pub(crate) const MALFORMED: &str = "refused:when-ready-malformed (only `aida pr train N --expect-head SHA` naming the bound head, expiring within 24h of the request, may wait)";

/// The PR a waiting job trains, when the job is exactly what a request
/// writes: argv `aida pr train N --expect-head SHA`, SHA the bound head, and
/// an expiry within 24h of creation. `None` otherwise (refused, never run).
pub(crate) fn well_formed(rec: &JobRecord) -> Option<u64> {
    let w = rec.wait_until_ready.as_ref()?;
    let JobBody::Argv(argv) = &rec.body;
    let [aida, pr_cmd, train, n, flag, sha] = argv.as_slice() else {
        return None;
    };
    let pr = n
        .parse::<u64>()
        .ok()
        .filter(|p| *p >= 1 && p.to_string() == *n)?;
    let words = [aida, pr_cmd, train, flag].map(String::as_str);
    let hex = sha.len() == 40 && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    let within = w.expires_at <= rec.created_at + Duration::hours(MAX_WAIT_HOURS);
    (words == ["aida", "pr", "train", "--expect-head"] && hex && *sha == w.head && within)
        .then_some(pr)
}

/// The decision for a well-formed job bound to `bound`, given this round's
/// read of its PR (`None` between scans or when the read had no answer).
pub(crate) fn step(
    bound: &str,
    expires_at: DateTime<Utc>,
    now: DateTime<Utc>,
    live: Option<&Live>,
) -> Step {
    if now > expires_at {
        return Step::Fail("refused:when-ready expired".into());
    }
    match live {
        None => Step::Wait,
        Some(l) if !l.open => Step::Fail("refused:when-ready closed".into()),
        Some(Live { head: Some(h), .. }) if h != bound => {
            Step::Fail(format!("refused:when-ready head-moved {bound}->{h}"))
        }
        Some(Live {
            head: Some(_),
            eligible: true,
            ..
        }) => Step::Claim,
        Some(_) => Step::Wait,
    }
}

/// Whether a readiness scan is due; if so, stamp `<root>/ready-scan.at` with
/// `now` first, so a failing read is not retried before the next window.
pub(crate) fn take_scan(spool: &Spool, now: DateTime<Utc>) -> bool {
    let path = spool.root.join("ready-scan.at");
    let last = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| DateTime::parse_from_rfc3339(s.trim()).ok())
        .map(|t| t.with_timezone(&Utc));
    if last.is_some_and(|at| at <= now && now - at < Duration::seconds(SCAN_EVERY_SECS)) {
        return false;
    }
    std::fs::write(&path, now.to_rfc3339()).is_ok()
}

/// The deputy's reader: the open PRs and their heads in one listing, then the
/// read-only `aida pr train --check` evaluation over the open waiting PRs.
pub(crate) fn forge_probe(root: PathBuf) -> ReadyProbe {
    Arc::new(move |prs: &[u64]| {
        let rows = crate::forge::pr_state_batch(&root, std::time::Duration::from_secs(15))?;
        read_live(prs, &rows, |open| {
            let opts = crate::pr_train::CheckOptions {
                prs: open,
                all_open: false,
                json: false,
                skip_full_check: false,
                timeout: std::time::Duration::from_secs(120),
            };
            crate::pr_train::collect_report(&opts, || Ok((root.clone(), root.clone())))
                .map(|(_, rows)| rows)
        })
    })
}

/// [`forge_probe`]'s mapping: `listing` is the complete open-PR listing, so a
/// PR absent from it is closed; `check` evaluates the open ones, and only a
/// row eligible on evidence it read makes a PR eligible.
// trace:BUG-2952 | ai:claude
pub(crate) fn read_live(
    prs: &[u64],
    listing: &[serde_json::Value],
    check: impl FnOnce(&[u64]) -> Result<Vec<crate::pr_train::Row>>,
) -> Result<BTreeMap<u64, Live>> {
    let mut live: BTreeMap<u64, Live> = prs.iter().map(|pr| (*pr, Live::default())).collect();
    for row in listing {
        if let Some(l) = row["number"].as_u64().and_then(|n| live.get_mut(&n)) {
            l.open = true;
            l.head = row["headRefOid"].as_str().map(str::to_string);
        }
    }
    let open: Vec<u64> = live
        .iter()
        .filter(|(_, l)| l.open)
        .map(|(pr, _)| *pr)
        .collect();
    if !open.is_empty() {
        for row in check(&open)? {
            if let Some(l) = live.get_mut(&row.pr).filter(|l| l.open) {
                l.eligible = row.eligible && row.evidence == crate::pr_train::Evidence::Read;
                l.head = row.head.or(l.head.take());
            }
        }
    }
    Ok(live)
}
