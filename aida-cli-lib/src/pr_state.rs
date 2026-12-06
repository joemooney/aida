//! Read-only PR derivation. Decisions describe work; they grant no authority.
// trace:STORY-2688 | ai:codex
use crate::forge_observed::Observed;
use crate::gate::review_verdict::VerdictKind;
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
    println!("{}", render_batch(source, prs, json)?);
    anyhow::ensure!(source["kind"] != "unavailable", "PR evidence unavailable");
    Ok(())
}

fn render_batch(source: &Value, prs: &impl Serialize, json: bool) -> Result<String> {
    if json {
        Ok(serde_json::to_string_pretty(
            &serde_json::json!({"source": source, "prs": prs}),
        )?)
    } else {
        Ok(format!(
            "forge data: {}",
            source["description"].as_str().unwrap_or("")
        ))
    }
}

#[derive(Serialize, Deserialize)]
struct BatchSnapshot {
    fetched_at: i64,
    rows: Vec<Value>,
}

pub(crate) fn github_batch(root: &Path, refresh: bool) -> Result<(Vec<Value>, Value)> {
    cached_batch(root, "github", refresh, |timeout| {
        crate::forge::read_pr_batch(root, timeout, ",body,reviewDecision,updatedAt")
    })
}

// trace:STORY-3499 trace:STORY-2901 | ai:codex
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct PrDisplay {
    pub head: Option<String>,
    pub approval_head: Option<String>,
    pub approved_at_head: bool,
    pub train_pins: Option<Vec<String>>,
    pub active_holds: Vec<String>,
    pub protected: bool,
}

impl PrDisplay {
    fn mark_protection(mut self) -> Self {
        let heads = self.head.as_deref().zip(self.approval_head.as_deref());
        self.approved_at_head =
            heads.is_some_and(|(head, approved)| head.eq_ignore_ascii_case(approved));
        self.protected =
            self.approved_at_head || !self.train_pins.as_deref().unwrap_or_default().is_empty();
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
            if self.protected { " | PROTECTED" } else { "" },
        )
        .replace(char::is_control, " ")
    }
}

pub(crate) fn display_rows(root: &Path, rows: &[Value], github: bool) -> BTreeMap<u64, PrDisplay> {
    use crate::gate::{
        merge_hold_core as hold, review_approval, review_publication, review_verdict,
    };
    let missing_holds = std::cell::OnceCell::new();
    let members = if github && !rows.is_empty() {
        crate::pr_train::display_pins(root).ok()
    } else {
        Some(BTreeMap::new())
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
            .and_then(|v| v.reviewed_sha)
            .filter(|sha| crate::forge::is_full_commit_sha(sha));
        let train_pins = members
            .as_ref()
            .map(|pins| pins.get(&number).cloned().unwrap_or_default());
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

pub(crate) fn cached_batch(
    root: &Path,
    forge: &str,
    refresh: bool,
    batch: impl FnOnce(Duration) -> Result<Vec<Value>>,
) -> Result<(Vec<Value>, Value)> {
    let path = crate::find_project_root()?.join(format!(".aida/cache/pr-display-{forge}.json"));
    let ttl = crate::landing_policy::load(root).pr_display_ttl;
    Ok(cached_batch_with(
        &path,
        ttl,
        || Utc::now().timestamp_millis(),
        (!refresh).then_some(spawn_display_refresh),
        batch,
    ))
}

// trace:STORY-2901 | ai:codex
fn spawn_display_refresh() -> Result<()> {
    use std::{os::unix::process::CommandExt, process::Stdio};
    crate::launch::control_child()?
        .args(["pr", "state", "--refresh-display-cache"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    Ok(())
}

fn cached_batch_with(
    path: &Path,
    ttl: Duration,
    now: impl Fn() -> i64,
    refresh: Option<fn() -> Result<()>>,
    batch: impl FnOnce(Duration) -> Result<Vec<Value>>,
) -> (Vec<Value>, Value) {
    let read = || {
        aida_core::seat_clone_detect::read_regular_file_result_with_limit(path, 9 * 1024 * 1024)
            .ok()
            .and_then(|body| serde_json::from_str::<BatchSnapshot>(&body).ok())
            .filter(|s| (0..=now()).contains(&s.fetched_at))
    };
    let age = |at| Duration::from_millis(now().saturating_sub(at).max(0) as u64);
    let fresh = |s: &BatchSnapshot| age(s.fetched_at) < ttl;
    let cached = read();
    let refresh = refresh.filter(|_| cached.is_some() && !ttl.is_zero());
    let (kind, snapshot, reason) = if cached.as_ref().is_some_and(fresh) {
        ("cache", cached, None)
    } else if let Some(refresh) = refresh {
        let reason = refresh().map_or_else(
            |e| format!("refresh could not start: {e:#}"),
            |()| "refresh scheduled".into(),
        );
        ("stale_cache", cached, Some(reason))
    } else {
        let dir = path.parent().expect("PR cache file has a parent");
        let lock = std::fs::create_dir_all(dir)
            .and_then(|()| aida_core::db::cache_refresh::RefreshLock::try_acquire(path));
        let observed = if matches!(lock, Ok(None)) {
            Err(anyhow::anyhow!("refresh already running"))
        } else if let Some(snapshot) = read().filter(fresh) {
            Ok(("cache", snapshot))
        } else {
            let fetched_at = now();
            batch(Duration::from_secs(2)).map(|rows| {
                let snapshot = BatchSnapshot { fetched_at, rows };
                let _ = (|| -> Result<()> {
                    if lock.is_ok() {
                        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
                        serde_json::to_writer(&mut tmp, &snapshot)?;
                        tmp.persist(path)?;
                    }
                    Ok(())
                })();
                ("live", snapshot)
            })
        };
        match observed {
            Ok((kind, snapshot)) => (kind, Some(snapshot), None),
            Err(error) => (
                if cached.is_some() {
                    "stale_cache"
                } else {
                    "unavailable"
                },
                cached,
                Some(format!("{error:#}")),
            ),
        }
    };
    let reason = reason.map(|s| s.replace(char::is_control, " "));
    let age_secs = snapshot.as_ref().map(|s| age(s.fetched_at).as_secs());
    let secs = age_secs.unwrap_or_default();
    let why = reason.as_deref().unwrap_or("");
    let description = match kind {
        "cache" => format!("cache {secs}s old"),
        "stale_cache" => format!("stale cache {secs}s old ({why})"),
        "unavailable" => format!("unavailable: {why}"),
        _ => format!("live ({secs}s old)"),
    };
    let source = serde_json::json!({"kind": kind, "age_secs": age_secs, "reason": reason, "description": description});
    (snapshot.map(|s| s.rows).unwrap_or_default(), source)
}

#[derive(clap::Args, Debug)]
pub(crate) struct StateArgs {
    /// Emit the read-only decisions as JSON.
    #[arg(long)]
    pub json: bool,
    #[arg(long, hide = true)]
    refresh_display_cache: bool,
}
pub(crate) fn run(args: &StateArgs) -> Result<()> {
    let root = crate::find_main_worktree_root()?;
    if args.refresh_display_cache {
        match crate::forge::peek_forge_kind(&root) {
            crate::forge::ForgeKind::GitHub => github_batch(&root, true)?,
            crate::forge::ForgeKind::GitLab => crate::pr_list::gitlab_batch(&root, true)?,
            crate::forge::ForgeKind::None => anyhow::bail!("refresh requires a forge"),
        };
        return Ok(());
    }
    let (rows, source) = github_batch(&root, false)?;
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
            None => anyhow::bail!("cached forge snapshot; head recheck skipped"),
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
                f.open = Observed::Transient(format!("head unverified: {e}"));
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
