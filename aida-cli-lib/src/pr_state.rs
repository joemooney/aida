//! Read-only PR derivation. Decisions describe work; they grant no authority.
// trace:STORY-2688 | ai:codex
use crate::forge_observed::Observed;
use crate::gate::review_verdict::VerdictKind;
use crate::{forge, pr_list::GhPr};
use anyhow::{Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, path::Path, time::Duration};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) enum PrState {
    Gone,
    EvidencePending,
    Held,
    InFlight,
    NeedsRuling,
    Conflict,
    BehindBase,
    NeedsRework,
    RedCi,
    CiPendingThenVerdict,
    NeedsVerdict,
    ApprovedCiPending,
    ReadyForTrain,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ci {
    Green,
    Pending,
    Red,
}
#[derive(Debug, Clone)]
pub(crate) struct Verdict {
    pub head: String,
    pub kind: VerdictKind,
    pub identity: String,
    pub attested: bool,
}
#[derive(Debug, Clone, Default)]
pub(crate) struct Owners {
    pub advisor: Vec<String>,
    pub implementer: Vec<String>,
    pub reviewer: Vec<String>,
    pub train: Vec<String>,
}
#[derive(Debug, Clone)]
pub(crate) struct PrFacts {
    pub observed_at: String,
    pub project: String,
    pub number: u64,
    pub head: String,
    pub observed_head: String,
    pub base: String,
    pub workflow: Observed<String>,
    pub workflow_fresh: bool,
    pub open: Observed<bool>,
    pub mergeable: Observed<bool>,
    pub behind: bool,
    pub ci: Observed<Ci>,
    pub held: Observed<bool>,
    /// Accepted operation receipt, possibly for an earlier head; never a bare PID.
    pub operation_owner: Option<String>,
    pub unsafe_evidence: Option<String>,
    pub policy_ruling: Option<String>,
    pub verdict: Option<Verdict>,
    pub attempts: u8,
    pub retry_backoff: bool,
    pub retry_exhausted: bool,
    pub owners: Owners,
}
impl PrFacts {
    pub(crate) fn observe_operation(&mut self, owner: Option<String>) {
        let owner = owner.unwrap_or_default();
        self.operation_owner = Some(match self.operation_owner.take() {
            Some(previous) if previous != owner => String::new(),
            _ => owner,
        });
    }
}
#[derive(Debug, Clone, Serialize)]
pub(crate) struct PrDecision {
    pub state: PrState,
    pub next_action: &'static str,
    pub owner: Option<String>,
    pub reason: String,
    pub evidence_key: String,
    pub attempt_count: u8,
}
fn unique(ids: &[String]) -> Option<String> {
    let ids: std::collections::BTreeSet<_> = ids.iter().filter(|s| !s.trim().is_empty()).collect();
    (ids.len() == 1).then(|| (*ids.first().unwrap()).clone())
}
/// First-match precedence from the signed sketch. No filesystem, clock or effects.
pub(crate) fn classify(f: PrFacts) -> PrDecision {
    use PrState::*;
    let verdict = f
        .verdict
        .as_ref()
        .filter(|v| v.head == f.head && v.kind != VerdictKind::Waiting);
    let approval = verdict.is_some_and(|v| v.kind == VerdictKind::Approved && v.attested);
    let ruling = f
        .unsafe_evidence
        .as_deref()
        .or(f.policy_ruling.as_deref())
        .or_else(|| {
            (f.retry_exhausted && verdict.is_none()).then_some("review retry policy exhausted")
        })
        .or_else(|| {
            verdict
                .filter(|v| {
                    !v.attested || matches!(v.kind, VerdictKind::Unknown | VerdictKind::Rejected)
                })
                .map(|_| "judgment or unattested verdict")
        });
    let pending = [
        &f.open as &dyn PendingReason,
        &f.mergeable,
        &f.workflow,
        &f.ci,
        &f.held,
    ]
    .into_iter()
    .find_map(|v| v.pending_reason());
    let (mut state, mut action, mut owner, mut reason) = if f.open == Observed::Known(false) {
        (
            Gone,
            "retire confirmed reservations",
            Some("reconciler".into()),
            "confirmed closed or merged".into(),
        )
    } else if let Some(why) = pending {
        (
            EvidencePending,
            "reobserve",
            Some("reconciler".into()),
            why.to_string(),
        )
    } else if f.head.is_empty()
        || f.head != f.observed_head
        || (verdict.is_none() && f.retry_backoff)
    {
        (
            EvidencePending,
            "reobserve",
            Some("reconciler".into()),
            "moving head or review retry backoff".into(),
        )
    } else if f.held == Observed::Known(true) {
        (
            Held,
            "request authorized clearance",
            unique(&f.owners.advisor),
            "effective hold or punt".into(),
        )
    } else if let Some(owner) = &f.operation_owner {
        (
            InFlight,
            "observe recorded operation",
            Some(owner.clone()),
            "accepted operation or ambiguous receipt".into(),
        )
    } else if let Some(why) = ruling {
        (
            NeedsRuling,
            "request decision",
            unique(&f.owners.advisor),
            why.to_string(),
        )
    } else if f.mergeable == Observed::Known(false) {
        (
            Conflict,
            "queue conflict resolution",
            unique(&f.owners.implementer),
            "confirmed merge conflict".into(),
        )
    } else if f.behind || !f.workflow_fresh {
        (
            BehindBase,
            "request guarded branch update",
            unique(&f.owners.implementer),
            "base or workflow is stale".into(),
        )
    } else if verdict.is_some_and(|v| v.kind == VerdictKind::RequestChanges) {
        (
            NeedsRework,
            "enqueue findings-bound rework",
            unique(&f.owners.implementer),
            "current-head findings".into(),
        )
    } else if f.ci == Observed::Known(Ci::Red) {
        (
            RedCi,
            "route CI diagnosis",
            unique(&f.owners.implementer),
            "blocking CI failure".into(),
        )
    } else if !approval && f.ci == Observed::Known(Ci::Pending) {
        (
            CiPendingThenVerdict,
            "dispatch review now",
            unique(&f.owners.reviewer),
            "no current-head verdict; CI pending".into(),
        )
    } else if !approval {
        (
            NeedsVerdict,
            "dispatch review",
            unique(&f.owners.reviewer),
            "no current-head verdict; CI green".into(),
        )
    } else if f.ci == Observed::Known(Ci::Pending) {
        (
            ApprovedCiPending,
            "observe CI",
            Some("reconciler".into()),
            "current-head approval; CI pending".into(),
        )
    } else {
        (
            ReadyForTrain,
            "nominate exact head",
            unique(&f.owners.train),
            "approval, CI and freshness confirmed".into(),
        )
    };
    if owner.as_deref().is_none_or(|o| o.trim().is_empty()) {
        state = NeedsRuling;
        action = "request decision";
        owner = unique(&f.owners.advisor);
        reason = "missing or ambiguous operation/role owner".into();
    }
    if state == NeedsRuling && owner.is_none() {
        reason.push_str("; configuration refusal: advisor seat is missing or ambiguous");
    }
    // Include round identity and update target; this is diagnostic, never a ledger key.
    let evidence_key = serde_json::json!([
        f.project,
        f.number,
        f.head,
        f.base,
        f.workflow.as_known(),
        verdict.map(|v| &v.identity),
        action
    ])
    .to_string();
    PrDecision {
        state,
        next_action: action,
        owner,
        reason,
        evidence_key,
        attempt_count: f.attempts,
    }
}
trait PendingReason {
    fn pending_reason(&self) -> Option<&str>;
}
impl<T> PendingReason for Observed<T> {
    fn pending_reason(&self) -> Option<&str> {
        self.unsettled_reason()
    }
}

// trace:STORY-HOME-889 trace:STORY-2901 | ai:codex
pub(crate) fn print_batch(source: &Value, prs: &impl Serialize, json: bool) -> Result<()> {
    if json {
        let report = serde_json::json!({"source": source, "prs": prs});
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "forge data: {}",
            source["description"].as_str().unwrap_or("")
        );
    }
    Ok(())
}

type BatchRepository = (String, String);

#[derive(Serialize, Deserialize)]
struct BatchSnapshot {
    repository: Option<BatchRepository>,
    fetched_at: i64,
    rows: Vec<Value>,
}

// trace:BUG-2873 | ai:claude
pub(crate) const STATE_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) fn github_batch(
    root: &Path,
    timeout: Duration,
    output: crate::forge::BatchOutput,
    origin: Option<&str>,
    display_list: bool,
) -> (Vec<Value>, Value) {
    let extra = ",body,reviewDecision,updatedAt";
    cached_batch::<GhPr>(root, "github", origin, || {
        let repo = origin.and_then(|url| forge::pr_state_remote(url).ok());
        if repo.is_none() && !display_list {
            anyhow::bail!("cannot resolve PR state repository");
        }
        forge::read_pr_batch(root, timeout, extra, output, repo, display_list)
    })
}

// trace:STORY-3499 | ai:codex
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct PrDisplay {
    pub head: Option<String>,
    pub approval_head: Option<String>,
    pub approved_at_head: bool,
    pub train_pins: Option<Vec<String>>,
    pub active_holds: Vec<String>,
    pub protected: Option<bool>, // trace:STORY-2901 | ai:codex
}

impl PrDisplay {
    fn mark_protection(mut self) -> Self {
        let heads = self.head.as_deref().zip(self.approval_head.as_deref());
        self.approved_at_head =
            heads.is_some_and(|(head, approved)| head.eq_ignore_ascii_case(approved));
        self.protected = self
            .approved_at_head
            .then_some(true)
            .or_else(|| self.train_pins.as_ref().map(|pins| !pins.is_empty()));
        self
    }
    pub(crate) fn human(&self) -> String {
        let train = match self.train_pins.as_deref() {
            None => "unknown".into(),
            Some([]) => "—".into(),
            Some(pins) => pins.join(", "),
        };
        let holds = self.active_holds.join("; ");
        format!(
            "Head: {} | Approval: {} (at head: {}) | Train: {} | Holds: {}{}",
            self.head.as_deref().unwrap_or("unknown"),
            self.approval_head.as_deref().unwrap_or("—"),
            if self.approved_at_head { "yes" } else { "no" },
            train,
            if holds.is_empty() { "—" } else { &holds },
            match self.protected {
                Some(true) => " | PROTECTED",
                None => " | PROTECTION UNKNOWN",
                Some(false) => "",
            },
        )
        .replace(char::is_control, " ")
    }
}

// trace:STORY-2901 | ai:codex
fn display_train_pins(root: &Path, pr: u64, listed: Option<bool>) -> Option<Vec<String>> {
    use crate::ownership::{
        dual::change, reader::ended_record, store::OwnershipStore, Ownership, Phase, WorkKey,
    };

    let store = OwnershipStore::at(root.join(".aida/ownership"));
    let load_train = |train| store.peek_record(&WorkKey::Train { train }).ok().flatten();
    let owner = |record: Option<&Ownership>| {
        record
            .and_then(|record| record.holder.as_ref())
            .map(|holder| format!("{} ({})", holder.seat, holder.session))
            .unwrap_or_else(|| "unknown".into())
    };
    let mut pins = Vec::new();
    let mut journal_trains = Vec::new();
    if listed == Some(true) {
        for pin in crate::pr_train::pr_head_pins(root, pr).unwrap_or_default() {
            let number = pin
                .rsplit_once(" (PR #")
                .and_then(|(_, n)| n.strip_suffix(')'))
                .and_then(|n| n.parse().ok());
            let record = number.and_then(|n| load_train(change(n)));
            journal_trains.extend(number);
            pins.push(format!("{pin} (owner: {})", owner(record.as_ref())));
        }
        if pins.is_empty() {
            pins.push("unknown (owner: unknown)".into());
        }
    }
    let rider = store.peek_record(&WorkKey::Change { change: change(pr) });
    if let Ok(Some(Ownership {
        phase: Phase::Training { train },
        ..
    })) = &rider
    {
        if !journal_trains.contains(&train.n) {
            let record = load_train(train.clone());
            if record.as_ref().and_then(ended_record).is_none() {
                pins.push(format!(
                    "PR #{} (owner: {})",
                    train.n,
                    owner(record.as_ref())
                ));
            }
        }
    }
    (!pins.is_empty() || (listed.is_some() && rider.is_ok())).then_some(pins)
}

pub(crate) fn display_rows(root: &Path, rows: &[Value], github: bool) -> BTreeMap<u64, PrDisplay> {
    use crate::gate::{
        merge_hold_core as hold, review_approval, review_publication, review_verdict,
    };
    let missing_holds = std::cell::OnceCell::new();
    let members = if github && !rows.is_empty() {
        crate::pr_train::pr_state_members(root).ok()
    } else {
        Some(Vec::new())
    };
    let (id, oid, branch_name, prefix) = if github {
        ("number", "headRefOid", "headRefName", "PR")
    } else {
        ("iid", "sha", "source_branch", "MR")
    };
    let mut displays = BTreeMap::new();
    for row in rows {
        let Some(number) = row[id].as_u64() else {
            continue;
        };
        let head = row[oid]
            .as_str()
            .filter(|sha| crate::forge::is_full_commit_sha(sha));
        let branch = row[branch_name].as_str();
        let key = format!("{prefix}-{number}");
        let mut specs = crate::extract_spec_ids_from_commit(row["title"].as_str().unwrap_or(""));
        specs.extend(crate::extract_spec_ids_from_commit(branch.unwrap_or("")));
        specs.sort();
        specs.dedup();
        let approval_head = head
            .and_then(|sha| review_publication::current_at_head(root, &[&key], sha))
            .or_else(|| review_verdict::current_verdict(root, &key))
            .and_then(|record| review_verdict::parse_recorded_verdict(&record.body))
            .filter(|v| review_approval::independent_approval_authorized(root, &specs, branch, v))
            .and_then(|v| v.reviewed_sha);
        let train_pins = if github {
            display_train_pins(
                root,
                number,
                members.as_ref().map(|prs| prs.contains(&number)),
            )
        } else {
            Some(Vec::new())
        };
        let labels = |name| {
            row["labels"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|label| label.as_str().or_else(|| label["name"].as_str()) == Some(name))
        };
        let mut active_holds = Vec::new();
        if let Some(record) = hold::read_hold_record(root, number) {
            active_holds.push(record.detail);
        } else if missing_holds
            .get_or_init(|| hold::unrecorded_marker_removals(root))
            .contains(&number)
        {
            active_holds.push(hold::MARKER_MISSING_REASON.into());
        }
        if active_holds.is_empty()
            && (labels("aida:merge-hold")
                || (labels("aida:merge-hold-recorded") && !labels("aida:merge-hold-cleared")))
        {
            active_holds.push("merge hold (forge label)".into());
        }
        for spec in specs {
            if let Ok(Some(_)) = crate::punt::read_seat_signal(root, &spec) {
                active_holds.push(format!("{spec} punt"));
            }
            if let Ok(Some(_)) = crate::punt::read_seat_hold_signal(root, &spec) {
                active_holds.push(format!("{spec} hold"));
            }
        }
        let display = PrDisplay {
            head: head.map(str::to_owned),
            approval_head,
            train_pins,
            active_holds,
            ..PrDisplay::default()
        };
        displays.insert(number, display.mark_protection());
    }
    displays
}

// trace:BUG-2873 | ai:codex
pub(crate) fn cached_batch<T: serde::de::DeserializeOwned>(
    root: &Path,
    forge: &str,
    origin: Option<&str>,
    batch: impl FnOnce() -> Result<Vec<Value>>,
) -> (Vec<Value>, Value) {
    let path = root.join(format!(".aida/cache/pr-display-{forge}.json"));
    let ttl = crate::landing_policy::load(root).pr_display_ttl;
    let repository = origin.and_then(forge::origin_repository);
    let github = forge == "github";
    let same_project = |a: &str, b: &str| a == b || (github && a.eq_ignore_ascii_case(b));
    let (url, route, id) = match forge {
        "github" => ("url", "pull", "number"),
        _ => ("web_url", "-/merge_requests", "iid"),
    };
    let cacheable = |repo: &BatchRepository, saved: &BatchRepository, rows: &[Value]| {
        let (host, project) = saved;
        let matches_origin = repo.0 == *host && same_project(&repo.1, project);
        if !matches_origin || (github && rows.len() >= 1000) {
            return false;
        }
        rows.iter().all(|row| {
            let Ok(link) = reqwest::Url::parse(row[url].as_str().unwrap_or_default()) else {
                return false;
            };
            let suffix = format!("/{route}/{}", row[id]);
            let prefix = link.path().strip_suffix(&suffix);
            let same_path = prefix.is_some_and(|p| same_project(p, &format!("/{project}")));
            let same_host = link
                .host_str()
                .is_some_and(|h| h.eq_ignore_ascii_case(host));
            let web = matches!(link.scheme(), "http" | "https");
            web && same_host && same_path && T::deserialize(row).is_ok()
        })
    };
    cached_batch_with(
        &path,
        repository,
        ttl,
        || Utc::now().timestamp_millis(),
        cacheable,
        batch,
    )
}

fn cached_batch_with(
    path: &Path,
    repository: Option<BatchRepository>,
    ttl: Duration,
    now: impl Fn() -> i64,
    cacheable: impl Fn(&BatchRepository, &BatchRepository, &[Value]) -> bool,
    batch: impl FnOnce() -> Result<Vec<Value>>,
) -> (Vec<Value>, Value) {
    let cached = repository.as_ref().and_then(|repo| {
        aida_core::seat_clone_detect::read_regular_file_result_with_limit(path, 9 * 1024 * 1024)
            .ok()
            .and_then(|body| serde_json::from_str::<BatchSnapshot>(&body).ok())
            .filter(|s| s.fetched_at <= now())
            .filter(|s| {
                s.repository
                    .as_ref()
                    .is_some_and(|saved| cacheable(repo, saved, &s.rows))
            })
    });
    let age = |at| Duration::from_millis(now().saturating_sub(at).max(0) as u64);
    let (kind, snapshot, reason) = if cached.as_ref().is_some_and(|s| age(s.fetched_at) < ttl) {
        ("cache", cached, None)
    } else {
        match batch() {
            Ok(rows) => {
                let save = repository
                    .as_ref()
                    .is_some_and(|repo| cacheable(repo, repo, &rows));
                let snapshot = BatchSnapshot {
                    repository,
                    fetched_at: now(),
                    rows,
                };
                let _ = (|| -> Result<()> {
                    if !save {
                        return Ok(());
                    }
                    let dir = path.parent().context("missing PR cache directory")?;
                    std::fs::create_dir_all(dir)?;
                    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
                    serde_json::to_writer(&mut tmp, &snapshot)?;
                    tmp.persist(path)?;
                    Ok(())
                })();
                ("live", Some(snapshot), None)
            }
            Err(error) => {
                let kind = if cached.is_some() {
                    "stale_cache"
                } else {
                    "unavailable"
                };
                let error = match repository {
                    Some(_) => error,
                    None => anyhow::anyhow!("no origin for the cache; {error}"),
                };
                (
                    kind,
                    cached,
                    Some(error.to_string().replace(char::is_control, " ")),
                )
            }
        }
    };
    let age_secs = snapshot.as_ref().map(|s| age(s.fetched_at).as_secs());
    let secs = age_secs.unwrap_or_default();
    let why = reason.as_deref().unwrap_or("");
    let description = match kind {
        "cache" => format!("cache {secs}s old"),
        "stale_cache" => {
            format!("not current: stale cache {secs}s old (live read failed: {why})")
        }
        "unavailable" => format!("unavailable: {why}"),
        _ => "live".into(),
    };
    let source = serde_json::json!({"kind": kind, "current": matches!(kind, "live" | "cache"), "age_secs": age_secs, "reason": reason, "description": description});
    (snapshot.map(|s| s.rows).unwrap_or_default(), source)
}

#[derive(clap::Args, Debug)]
pub(crate) struct StateArgs {
    /// Emit the read-only decisions as JSON.
    #[arg(long)]
    pub json: bool,
}
pub(crate) fn run(args: &StateArgs) -> Result<()> {
    let root = crate::find_main_worktree_root()?;
    let origin = crate::forge::pr_display_origin(&root);
    let output = forge::pr_state_output;
    let (rows, source) = github_batch(&root, STATE_TIMEOUT, output, origin.as_deref(), false);
    let display = display_rows(&root, &rows, true);
    let live = source["kind"] == "live";
    let facts = if rows.is_empty() {
        Vec::new()
    } else {
        collect(&root, rows, live)?
    };
    let numbers: Vec<_> = facts.iter().map(|fact| fact.number).collect();
    let mut actors = match crate::pr_train::next_actors(&root, if live { &numbers } else { &[] }) {
        Ok(actors) => actors,
        Err(error) => {
            eprintln!("warning: PR next actors could not be verified: {error:#}");
            Default::default()
        }
    };
    let decisions: Vec<_> = facts
        .into_iter()
        .map(|facts| {
            let number = facts.number;
            let head = facts.head.clone();
            let next = match actors.remove(&number) {
                Some(next) if next.head.as_deref().is_none_or(|seen| {
                    seen == head && seen == facts.observed_head
                }) => next,
                Some(_) => crate::pr_train::NextActor::unverified("PR head changed during observation"),
                None => crate::pr_train::NextActor::unverified("train gate evidence unavailable"),
            };
            serde_json::json!({"number": number, "next_actor": next, "head": head, "observed_at": facts.observed_at,
                "base": facts.base, "workflow_digest": facts.workflow.as_known(),
                "verdict_head": facts.verdict.as_ref().map(|v| &v.head),
                "verdict_kind": facts.verdict.as_ref().map(|v| v.kind.label()),
                "protection": display.get(&number), "decision": classify(facts.clone())})
        })
        .collect();
    let json = args.json || crate::output_format::output_format_is_json();
    print_batch(&source, &decisions, json)?;
    if !json && source["kind"] != "unavailable" {
        println!("PR\tNEXT ACTOR\tGATE\tGATE REASON\tSTATE\tNEXT ACTION\tOWNER\tATTEMPTS\tREASON\tPROTECTION EVIDENCE");
        for row in decisions {
            let proof = row["number"].as_u64().and_then(|n| display.get(&n));
            let d = &row["decision"];
            let next = &row["next_actor"];
            println!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                row["number"],
                next["actor"].as_str().unwrap_or(""),
                next["gate"].as_str().unwrap_or(""),
                next["reason"]
                    .as_str()
                    .unwrap_or("")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" "),
                d["state"].as_str().unwrap_or(""),
                d["next_action"].as_str().unwrap_or(""),
                d["owner"].as_str().unwrap_or("UNRESOLVED"),
                d["attempt_count"],
                d["reason"].as_str().unwrap_or(""),
                proof.map(PrDisplay::human).unwrap_or_default(),
            );
        }
    }
    Ok(())
}

fn collect(root: &Path, rows: Vec<serde_json::Value>, live: bool) -> Result<Vec<PrFacts>> {
    let started = std::time::Instant::now();
    let mut rows = Some(rows);
    let mut facts = collect_with(
        root,
        |root, budget| match rows.take() {
            Some(rows) => Ok(rows),
            None if live => crate::forge::pr_state_batch(root, budget),
            None => anyhow::bail!("head recheck requires a live observation"),
        },
        |root, rows, budget| {
            anyhow::ensure!(live, "workflow evidence requires a live observation");
            crate::forge::pr_state_workflows(root, rows, budget)
        },
    )?;
    for f in &mut facts {
        if f.behind {
            continue;
        }
        if started.elapsed() >= std::time::Duration::from_secs(9) {
            f.mergeable = Observed::Pending("observation budget exhausted".into());
            continue;
        }
        let mut cmd = aida_core::git_ops::host_git_command(root);
        cmd.current_dir(root)
            .args(["merge-base", "--is-ancestor", &f.base, &f.head]);
        match crate::command_output_with_timeout(cmd, std::time::Duration::from_millis(100))
            .and_then(|out| out.status.code())
        {
            Some(0) => f.workflow_fresh = true,
            Some(1) => f.behind = true,
            _ => {
                f.mergeable = Observed::Pending(
                    "base ancestry unavailable locally; no fetch in read-only collection".into(),
                )
            }
        }
    }
    Ok(facts)
}
fn collect_with(
    root: &std::path::Path,
    mut batch: impl FnMut(&std::path::Path, std::time::Duration) -> Result<Vec<serde_json::Value>>,
    workflows: impl FnOnce(
        &std::path::Path,
        &[serde_json::Value],
        std::time::Duration,
    ) -> Result<serde_json::Value>,
) -> Result<Vec<PrFacts>> {
    let start = std::time::Instant::now();
    let first = batch(root, std::time::Duration::from_secs(2))?;
    let owners = collect_owners(root);
    let agents = crate::agent_registry::load_live_identity_entries(root);
    let leases = crate::list_leases(root);
    let train = crate::pr_train::pr_state_members(root);
    let runtime = crate::review_watch::pr_state_snapshot(root)?;
    let required = crate::review_watch::required_checks(root)?;
    let config = crate::ci_gate::read_ci_gate_config(root);
    let workflows = if first.is_empty() {
        Ok(serde_json::json!({}))
    } else {
        workflows(root, &first, std::time::Duration::from_secs(2))
    };
    let mut facts = Vec::new();
    for (index, row) in first.iter().enumerate() {
        let mut required = required.clone();
        if let Ok(w) = &workflows {
            if let Some(names) = w[format!("r{index}")]["baseRef"]["branchProtectionRule"]
                ["requiredStatusCheckContexts"]
                .as_array()
            {
                required.extend(names.iter().filter_map(|v| v.as_str().map(str::to_owned)));
            }
        }
        let mut f = parse_row(row, &required, &config)?;
        if start.elapsed() >= std::time::Duration::from_millis(5500) {
            f.ci = Observed::Pending("local evidence observation budget exhausted".into());
            facts.push(f);
            continue;
        }
        f.owners = owners.clone();
        match &workflows {
            Ok(w) => {
                let head = w[format!("p{index}h")]["oid"].as_str();
                let base = w[format!("p{index}b")]["oid"].as_str();
                match (head, base) {
                    (Some(h), Some(b)) => {
                        f.workflow = Observed::Known(h.into());
                        f.workflow_fresh = h == b;
                    }
                    (None, None)
                        if w.get(format!("p{index}h")).is_some()
                            && w.get(format!("p{index}b")).is_some() =>
                    {
                        f.workflow = Observed::Known("absent".into());
                        f.workflow_fresh = true;
                    }
                    _ => f.workflow = Observed::Pending("workflow tree unavailable".into()),
                }
            }
            Err(e) => f.workflow = Observed::Transient(format!("workflow observation: {e}")),
        }
        crate::review_watch::apply_pr_state_snapshot(&runtime, &mut f);
        let key = format!("PR-{}", f.number);
        let mut specs = crate::extract_spec_ids_from_commit(row["title"].as_str().unwrap_or(""));
        specs.extend(crate::extract_spec_ids_from_commit(
            row["headRefName"].as_str().unwrap_or(""),
        ));
        specs.sort();
        specs.dedup();
        let branch = row["headRefName"].as_str().unwrap_or("");
        let branch_leases: Vec<_> = leases
            .iter()
            .filter(|l| l.branch == branch || l.scope == key)
            .collect();
        let implementers: Vec<_> = agents
            .iter()
            .filter(|a| {
                a.role.as_deref() == Some("implementer")
                    && (a.current_spec.as_ref().is_some_and(|id| specs.contains(id))
                        || branch_leases
                            .iter()
                            .any(|l| l.worktree_path == a.worktree_path))
            })
            .map(|a| a.id.clone())
            .collect();
        f.owners.implementer = implementers;
        for lease in &branch_leases {
            if let Some(holder) = crate::leases::lease_holder_record(lease) {
                match holder.observe() {
                    Ok(aida_core::proc_identity::Verdict::Dead(_)) => (),
                    _ => {
                        let ids: Vec<_> = agents
                            .iter()
                            .filter(|a| {
                                holder.identity().is_some()
                                    && a.process_identity().as_ref() == holder.identity()
                            })
                            .map(|a| a.id.clone())
                            .collect();
                        f.observe_operation(unique(&ids));
                    }
                }
            }
        }
        match &train {
            Ok(members) if members.contains(&f.number) => {
                f.observe_operation(unique(&f.owners.train))
            }
            Err(e) => f.unsafe_evidence = Some(format!("train receipts unreadable: {e}")),
            _ => (),
        }
        for spec in &specs {
            match (
                crate::punt::read_seat_signal(root, spec),
                crate::punt::read_seat_hold_signal(root, spec),
            ) {
                (Ok(None), Ok(None)) => (),
                (Ok(_), Ok(_)) => f.held = Observed::Known(true),
                _ => f.unsafe_evidence = Some("unreadable punt or hold evidence".into()),
            }
        }
        let path = crate::gate::review_verdict::verdict_path(root, &key);
        if crate::gate::review_verdict::verdict_file_refused(&path) {
            f.unsafe_evidence = Some("refused review evidence".into());
        } else if let Some(body) = crate::gate::review_verdict::current_verdict_body_at(&path) {
            if let Some(v) = crate::gate::review_verdict::parse_recorded_verdict(&body) {
                if v.reviewed_sha.as_deref().is_none_or(|sha| sha.is_empty()) {
                    f.unsafe_evidence = Some("review record has no head binding".into());
                }
                let attested = v
                    .attestation
                    .as_ref()
                    .is_some_and(|a| a.authorizes(v.reviewed_sha.as_deref()))
                    && v.attestation
                        .as_ref()
                        .and_then(|a| a.authority_key(v.recorded_at.as_deref()))
                        .is_some_and(|key| {
                            crate::gate::review_authority::verified_authority_keys(
                                root,
                                std::slice::from_ref(&v),
                            )
                            .contains_key(&key)
                        });
                let attested = if v.kind.approves()
                    && v.reviewed_sha.as_deref() == Some(f.head.as_str())
                {
                    let mut cmd = aida_core::git_ops::host_git_command(root);
                    cmd.current_dir(root)
                        .args(["show", "-s", "--format=%cI", &f.head]);
                    let at = crate::command_output_with_timeout(
                        cmd,
                        std::time::Duration::from_millis(100),
                    )
                    .filter(|out| out.status.success())
                    .and_then(|out| String::from_utf8(out.stdout).ok())
                    .and_then(|text| chrono::DateTime::parse_from_rfc3339(text.trim()).ok())
                    .map(|at| at.with_timezone(&chrono::Utc));
                    if at.is_none() {
                        f.ci = Observed::Pending("reviewed commit date unavailable locally".into());
                    }
                    let candidates = std::slice::from_ref(&v);
                    let policy = crate::gate::ship::ShipApprovalPolicy {
                        author_sessions: crate::gate::review_authority::all_author_sessions(
                            root,
                            Some(branch),
                        ),
                        verified_authority: crate::gate::review_authority::verified_authority_keys(
                            root, candidates,
                        ),
                        reviewed_committed_at: at,
                        shipper: Vec::new(),
                        solo_human: false,
                        verified_solo: Default::default(),
                    };
                    crate::gate::ship::approval_authority_refusal(candidates, &policy).is_none()
                } else {
                    attested
                };
                f.verdict = Some(Verdict {
                    head: v.reviewed_sha.clone().unwrap_or_default(),
                    kind: v.kind,
                    identity: format!(
                        "{}:{:?}",
                        v.recorded_at.as_deref().unwrap_or(""),
                        v.recorded_by
                    ),
                    attested: attested && !v.is_closed(),
                });
            } else {
                f.unsafe_evidence = Some("malformed review evidence".into());
            }
        }
        // Existing read-only hold policy includes deleted-marker evidence.
        if let Some(why) = crate::gate::merge_hold_core::read_hold(root, f.number).or_else(|| {
            crate::gate::merge_hold_core::read_hold_record(root, f.number).map(|r| r.detail)
        }) {
            f.held = Observed::Known(true);
            f.policy_ruling.get_or_insert(why);
        }
        facts.push(f);
    }
    let remaining = std::time::Duration::from_secs(7).saturating_sub(start.elapsed());
    anyhow::ensure!(
        !remaining.is_zero(),
        "PR state collection exceeded observation budget"
    );
    match batch(root, remaining.min(std::time::Duration::from_secs(2))) {
        Ok(second) => {
            for f in &mut facts {
                let row = second
                    .iter()
                    .find(|r| r["number"].as_u64() == Some(f.number));
                f.observed_head = row
                    .and_then(|r| r["headRefOid"].as_str())
                    .unwrap_or("")
                    .to_string();
                if row.and_then(|r| r["baseRefOid"].as_str()) != Some(f.base.as_str()) {
                    f.workflow = Observed::Pending("base moved during collection".into());
                }
            }
        }
        Err(e) => {
            for f in &mut facts {
                f.open = Observed::Transient(format!("head recheck failed: {e}"));
            }
        }
    }
    Ok(facts)
}
fn collect_owners(root: &std::path::Path) -> Owners {
    let mut out = Owners::default();
    for entry in crate::agent_registry::load_live_identity_entries(root) {
        let list = match entry.role.as_deref() {
            Some("advisor") => &mut out.advisor,
            Some("implementer") => &mut out.implementer,
            Some("reviewer") => &mut out.reviewer,
            Some("integrator") => &mut out.train,
            _ => continue,
        };
        list.push(entry.id);
    }
    out
}
fn parse_row(
    row: &serde_json::Value,
    required: &[String],
    config: &crate::ci_gate::CiGateConfig,
) -> Result<PrFacts> {
    let string = |key: &str| {
        row[key]
            .as_str()
            .map(str::to_owned)
            .with_context(|| format!("missing {key} in PR snapshot"))
    };
    let head = string("headRefOid")?;
    let base = string("baseRefOid")?;
    anyhow::ensure!(
        crate::forge::is_full_commit_sha(&head) && crate::forge::is_full_commit_sha(&base),
        "invalid commit ID in PR snapshot"
    );
    let status = string("mergeStateStatus")?;
    let held = row["labels"]
        .as_array()
        .context("missing labels")?
        .iter()
        .any(|l| {
            matches!(
                l["name"].as_str(),
                Some("aida:merge-hold" | "aida:merge-hold-recorded")
            )
        });
    let checks = row["statusCheckRollup"]
        .as_array()
        .context("missing check rollup")?;
    let rows: Vec<_> = checks
        .iter()
        .map(|c| {
            let result = c["conclusion"]
                .as_str()
                .or_else(|| c["state"].as_str())
                .unwrap_or("");
            let bucket = match result {
                "SUCCESS" | "NEUTRAL" | "SKIPPED" => "pass",
                "FAILURE" | "ERROR" | "TIMED_OUT" | "ACTION_REQUIRED" | "CANCELLED" => "fail",
                _ => "pending",
            };
            crate::ci_gate::CheckRow {
                name: c["name"]
                    .as_str()
                    .or_else(|| c["context"].as_str())
                    .unwrap_or("")
                    .into(),
                workflow: c["workflowName"].as_str().unwrap_or("").into(),
                bucket: bucket.into(),
                run_id: None,
                job_id: None,
            }
        })
        .collect();
    let classified = crate::ci_gate::classify_red(&rows, required, config, held, held);
    let missing_required = required.iter().any(|n| {
        !rows
            .iter()
            .any(|c| crate::ci_gate::check_name_eq(n, &c.name))
    });
    let ci = if classified.is_real() {
        Ci::Red
    } else if checks.is_empty() || missing_required || classified.has_pending() {
        Ci::Pending
    } else {
        Ci::Green
    };
    Ok(PrFacts {
        observed_at: chrono::Utc::now().to_rfc3339(),
        project: string("url")?.split("/pull/").next().unwrap_or("").into(),
        number: row["number"].as_u64().context("missing PR number")?,
        observed_head: head.clone(),
        head,
        base: base.clone(),
        // Filled from the batched immutable workflow-tree observation before classification.
        workflow: if matches!(
            status.as_str(),
            "CLEAN" | "BEHIND" | "DIRTY" | "BLOCKED" | "UNSTABLE" | "HAS_HOOKS" | "DRAFT"
        ) {
            Observed::Known(base)
        } else {
            Observed::Pending("forge freshness has not settled".into())
        },
        workflow_fresh: status != "BEHIND",
        behind: status == "BEHIND",
        open: match string("state")?.as_str() {
            "OPEN" => Observed::Known(true),
            "CLOSED" | "MERGED" => Observed::Known(false),
            _ => Observed::Pending("lifecycle unknown".into()),
        },
        mergeable: match (status.as_str(), string("mergeable")?.as_str()) {
            ("UNKNOWN", _) => Observed::Pending("freshness unknown".into()),
            (_, "MERGEABLE") => Observed::Known(true),
            (_, "CONFLICTING") => Observed::Known(false),
            _ => Observed::Pending("mergeability unknown".into()),
        },
        ci: Observed::Known(ci),
        held: Observed::Known(held),
        operation_owner: None,
        unsafe_evidence: None,
        policy_ruling: row["isDraft"]
            .as_bool()
            .unwrap_or(true)
            .then(|| "draft or unsupported policy".into()),
        verdict: None,
        attempts: 0,
        retry_backoff: false,
        retry_exhausted: false,
        owners: Owners::default(),
    })
}

#[cfg(test)]
#[path = "pr_state_tests.rs"]
mod tests;
