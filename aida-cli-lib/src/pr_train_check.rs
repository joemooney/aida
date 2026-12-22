//! `aida pr train --check`: would each PR ride a train right now, and if not,
//! which step of the member gate stops it and what clears that step.
//!
//! The answer comes from the member gate `aida pr train` itself runs
//! ([`typed_gate_member_with`] behind the two rider checks), in read-only
//! mode, so the report cannot drift from the train. Read-only means no label,
//! hold, journal, gate-ledger, event or activity write; the gate still
//! refreshes remote-tracking refs, as any fetch does.
//!
//! The PRs that pass the gate are then stacked in order on origin's default
//! branch with the train's own car step, so a PR the train would eject behind
//! an earlier one is reported as a would-eject, not as eligible.
// trace:STORY-2824 | ai:claude
// trace:TASK-3964 | ai:claude

use super::*;
use crate::gate::mandate::MandateRefusal;
use crate::gate::mandate_gates::{load_human_gates_for_base, HumanGates, ProtectedPaths};
use crate::gate::train_generated::{ledger_entry, Tolerance, TrainEntry};
#[path = "train_ci_display.rs"]
pub(super) mod train_ci_display;
use std::time::{Duration, Instant};
use train_ci_display::Display;

/// `aida pr train --check` options.
// trace:STORY-2824 | ai:claude
// trace:STORY-2824 | ai:codex
pub(crate) struct CheckOptions<'a> {
    pub prs: &'a [u64],
    /// Every open PR on the default branch, instead of `prs`.
    pub all_open: bool,
    pub json: bool,
    /// Override full-tier admission for this read-only report only.
    pub skip_full_check: bool,
    /// Shared budget for discovery and member checks.
    pub timeout: Duration,
}

/// How far a PR's check got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Evidence {
    /// The gate reached a verdict.
    Read,
    /// A read failed; the PR is reported not eligible, fail closed.
    Unavailable,
    Unknown, // trace:TASK-3871 | ai:codex
    /// The time budget ran out before this PR's verdict.
    NotChecked,
}

impl Evidence {
    fn token(self) -> &'static str {
        match self {
            Evidence::Unknown => "unknown",
            Evidence::Read => "read",
            Evidence::Unavailable => "unavailable",
            Evidence::NotChecked => "not-checked",
        }
    }
}

/// One PR's line of the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Row {
    pub pr: u64,
    pub eligible: bool,
    /// The head the train would carry, when eligible.
    pub head: Option<String>,
    pub(crate) subject: Option<String>,
    /// The first step that stopped it.
    pub gate: Option<&'static str>,
    pub reason: Option<String>,
    pub remedy: Option<String>,
    pub evidence: Evidence,
}

/// The gate's name in the report.
pub(crate) fn gate_token(gate: Gate) -> &'static str {
    match gate {
        Gate::PrState => "pr-state",
        Gate::Riding => "riding-train",
        Gate::Drive => "live-drive",
        Gate::Hold => "merge-hold",
        Gate::HoldLabels => "hold-labels",
        Gate::ReviewClaim => "review-in-progress",
        Gate::Head => "head",
        Gate::Approval => "approval",
        Gate::FullCi => "full-ci",
        Gate::Corpus => "verdict-corpus",
        Gate::Message => "commit-message",
        Gate::SpecPolicy => "spec-policy",
        Gate::Mandate => "mandate",
        Gate::PromotionHold => "promotion-hold",
        Gate::CulpritHold => "culprit-hold",
    }
}

/// What clears a refusal at `gate` for PR `pr`.
pub(crate) fn remedy(gate: Gate, pr: u64) -> String {
    match gate {
        Gate::PrState => format!(
            "only an open, ready, same-repository PR on the default branch rides a train; \
             mark a draft ready with `gh pr ready {pr}`"
        ),
        Gate::Riding => "wait for that train to land or leave it out, then check again".into(),
        Gate::Drive => "let the drive finish; its reviewer gates the merge".into(),
        Gate::Hold => format!(
            "resolve the hold's reason, then a human clears it with `aida merge-hold clear {pr}`"
        ),
        Gate::HoldLabels => format!(
            "`aida merge-hold list` shows the label state; `aida merge-hold clear {pr}` \
             records the clearance"
        ),
        Gate::ReviewClaim => "wait for the running review to record its verdict".into(),
        Gate::Head => "check again; the head branch could not be fetched".into(),
        Gate::Approval => {
            format!("get an approval recorded at the current head: `aida pr review {pr}`")
        }
        Gate::FullCi => "wait for full-tier CI on this head to finish green".into(),
        Gate::Corpus => format!(
            "address the blocking verdict, then get a fresh approval at the head: \
             `aida pr review {pr}`"
        ),
        Gate::Message => "check again; the PR's title and body could not be read".into(),
        Gate::SpecPolicy => {
            format!("a human lands it from a terminal: `aida pr train {pr}` or `aida pr ship {pr}`")
        }
        Gate::PromotionHold => {
            format!("ask an advisor or integrator to run `aida pr train release {pr}`")
        }
        Gate::Mandate => {
            format!("address the reported mandate refusal, then rerun `aida pr train --check {pr}`")
        }
        Gate::CulpritHold => format!("push a new head, or name it: `aida pr train {pr}`"),
    }
}

fn refused(pr: u64, gate: Gate, reason: String, evidence: Evidence) -> Row {
    Row {
        pr,
        eligible: false,
        head: None,
        subject: None,
        gate: Some(gate_token(gate)),
        remedy: Some(match evidence {
            Evidence::Read => remedy(gate, pr),
            _ => "check again; the evidence for this step could not be read".into(),
        }),
        reason: Some(reason),
        evidence,
    }
}

/// One PR through the train's admission: `rider` is the already-riding
/// refusal the train checks first, then the member gate.
pub(crate) fn check_one(
    checks: &mut dyn MemberChecks,
    base: &str,
    pr: u64,
    rider: std::result::Result<Option<String>, String>,
) -> Row {
    match rider {
        Ok(None) => {}
        Ok(Some(reason)) => return refused(pr, Gate::Riding, reason, Evidence::Read),
        Err(why) => return refused(pr, Gate::Riding, why, Evidence::Unavailable),
    }
    match typed_gate_member_with(checks, base, pr).inspect(|_| at_gate(Gate::CulpritHold)) {
        // A red train's culprit at an unchanged head. trace:BUG-2767 | ai:claude
        Ok(member) => match culprit::hold(checks.marker_root(), pr, &member.head) {
            Some(why) => Row {
                pr,
                eligible: false,
                head: None,
                subject: None,
                gate: Some(gate_token(Gate::CulpritHold)),
                reason: Some(why),
                remedy: Some(remedy(Gate::CulpritHold, pr)),
                evidence: Evidence::Read,
            },
            None => Row {
                pr,
                eligible: true,
                head: Some(member.head),
                subject: Some(member.subject),
                gate: None,
                reason: None,
                remedy: None,
                evidence: Evidence::Read,
            },
        },
        Err(MemberGateError::Refused(reason)) => refused(pr, last_gate(), reason, Evidence::Read),
        Err(MemberGateError::Unavailable(reason)) => {
            refused(pr, last_gate(), reason, Evidence::Unavailable)
        }
        Err(MemberGateError::GateConfigUnreadable(reason)) => {
            refused(pr, last_gate(), reason, Evidence::Unknown)
        }
    }
}

fn not_checked(pr: u64) -> Row {
    Row {
        pr,
        eligible: false,
        head: None,
        subject: None,
        gate: None,
        reason: Some("not checked: the time budget ran out".into()),
        remedy: Some("check again with fewer PRs or a longer --timeout".into()),
        evidence: Evidence::NotChecked,
    }
}

/// Every PR in order, each once. Discard a verdict if its check used up the budget.
// trace:TASK-3792 | ai:codex
pub(crate) fn check_all(
    prs: &[u64],
    mut expired: impl FnMut() -> bool,
    mut one: impl FnMut(u64) -> (Row, bool),
) -> Vec<Row> {
    let mut seen = std::collections::BTreeSet::new();
    let mut out_of_time = false;
    prs.iter()
        .copied()
        .filter(|pr| seen.insert(*pr))
        .map(|pr| {
            out_of_time = out_of_time || expired();
            if out_of_time {
                return not_checked(pr);
            }
            let (row, timed_out) = one(pr);
            out_of_time = timed_out;
            if out_of_time {
                not_checked(pr)
            } else {
                row
            }
        })
        .collect()
}

/// The report as text: one line per PR.
pub(crate) fn render_text(base: Option<&str>, rows: &[Row]) -> String {
    let mut out = format!(
        "train eligibility on {} ({} PR(s); nothing was changed)\n",
        base.map_or_else(|| "an unknown base".into(), |base| format!("`{base}`")),
        rows.len()
    );
    for row in rows {
        if row.eligible {
            out.push_str(&format!(
                "  #{}  yes  head {}\n",
                row.pr,
                short(row.head.as_deref().unwrap_or(""))
            ));
            continue;
        }
        let gate = row.gate.map(|g| format!("{g}: ")).unwrap_or_default();
        out.push_str(&format!(
            "  #{}  no   {gate}{} — fix: {}\n",
            row.pr,
            row.reason.as_deref().unwrap_or("").trim(),
            row.remedy.as_deref().unwrap_or("")
        ));
    }
    let eligible = rows.iter().filter(|r| r.eligible).count();
    out.push_str(&format!("{eligible} of {} eligible\n", rows.len()));
    out
}

/// The report as JSON.
pub(crate) fn render_json(base: Option<&str>, rows: &[Row]) -> serde_json::Value {
    serde_json::json!({
        "base": base,
        "eligible": rows.iter().all(|r| r.eligible),
        "prs": rows.iter().map(|r| serde_json::json!({
            "pr": r.pr,
            "eligible": r.eligible,
            "head": r.head,
            "gate": r.gate,
            "reason": r.reason,
            "remedy": r.remedy,
            "evidence": r.evidence.token(),
        })).collect::<Vec<_>>(),
    })
}

/// Refuse incomplete discovery before train reads or eligibility reporting.
// trace:STORY-2824 | ai:codex
pub(crate) fn all_open_candidates(root: &Path, base: &str) -> Result<Vec<u64>> {
    // The listing's own 15s ceiling, tightened to what is left of a scoped
    // `--timeout` budget. trace:TASK-3792 | ai:claude
    let ceiling =
        crate::forge_lookup::forge_lookup_deadline().map_or(Duration::from_secs(15), |deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(15))
        });
    let rows = crate::forge::pr_state_batch(root, ceiling)?;
    let mut ids = Vec::new();
    for row in rows {
        let id = row["number"]
            .as_u64()
            .filter(|id| *id > 0)
            .context("open PR listing row has no valid number")?;
        let branch = row["headRefName"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("open PR listing row has no head branch")?;
        let target = row["baseRefName"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("open PR listing row has no base branch")?;
        anyhow::ensure!(
            row["state"].as_str() == Some("OPEN"),
            "open PR listing row has invalid state"
        );
        if target == base && !branch.starts_with(BRANCH_PREFIX) {
            ids.push(id);
        }
    }
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

/// `aida pr train --check`. Fails unless every PR is eligible.
// trace:STORY-2824 | ai:claude
// trace:STORY-2824 | ai:codex
pub(crate) fn pr_train_check_handler(opts: &CheckOptions<'_>) -> Result<()> {
    with_skip_full_check(opts.skip_full_check, || {
        #[cfg(test)]
        if let Some(probe) = TEST_CHECK_DISPATCH.with(|hook| hook.take()) {
            return probe(opts);
        }
        check_report(opts, || {
            let project_root = crate::find_project_root()?;
            let main_worktree = crate::main_worktree_root_from(&project_root);
            crate::landing_preflight::require(&project_root)?;
            crate::landing_preflight::require(&main_worktree)?;
            Ok((project_root, main_worktree))
        })
    })
}

fn expired() -> bool {
    expired_at(Instant::now())
}

// trace:BUG-2813 | ai:codex
fn expired_at(finished: Instant) -> bool {
    crate::forge_lookup::forge_lookup_deadline().is_some_and(|deadline| finished >= deadline)
}

// trace:TASK-3792 | ai:codex
fn check_report(
    opts: &CheckOptions<'_>,
    roots: impl FnOnce() -> Result<(PathBuf, PathBuf)>,
) -> Result<()> {
    let (output, result) = check_output(
        opts,
        roots,
        crate::landing_preflight::check_deadline(),
        train_policy_read,
    )?;
    print!("{output}");
    // The JSON report already names each refused PR and why; a second
    // `error:` document after it on stdout makes the output unparseable.
    // trace:STORY-27 | ai:claude
    if opts.json {
        return result.map_err(|_| crate::TypedPayloadEmitted.into());
    }
    result
}

// trace:TASK-4347 | ai:codex
fn check_output(
    opts: &CheckOptions<'_>,
    roots: impl FnOnce() -> Result<(PathBuf, PathBuf)>,
    deadline: Option<Instant>,
    api: impl FnMut(&Path, &str) -> Result<std::process::Output> + Send + 'static,
) -> Result<(String, Result<()>)> {
    let deadline = deadline.or_else(|| Instant::now().checked_add(opts.timeout));
    let mut main = None;
    let capture_root = || {
        let roots = roots()?;
        main = Some(roots.1.clone());
        Ok(roots)
    };
    let (base, rows, (_, stack)) =
        crate::forge_lookup::with_forge_lookup_deadline_at(deadline, || {
            collect_checks(opts, capture_root, false)
        })?;
    // Manual trains the auto-train yields its next train to.
    // trace:BUG-2771 TASK-3924 | ai:claude
    let waiters = main
        .as_deref()
        .map(crate::admission_owner::waiter_lines)
        .unwrap_or_default();
    let base = base.as_deref();
    let display = match (opts.prs, rows.as_slice()) {
        ([pr], [row]) if !opts.all_open && row.pr == *pr && row.eligible => {
            Some(train_ci_display::read(
                main.unwrap(),
                (base.unwrap().into(), stack),
                (row.pr, row.head.clone(), row.subject.clone()),
                deadline,
                api,
            ))
        }
        _ => None,
    };
    let output = render_check(base, &rows, &waiters, opts.json, display.as_ref())?;
    let result = match rows.iter().filter(|r| !r.eligible).count() {
        0 => Ok(()),
        count => Err(anyhow::anyhow!(
            "{count} of {} PR(s) would not ride a train right now",
            rows.len()
        )),
    };
    Ok((output, result))
}

/// `--check`'s output: the report plus one `admission:` line (text) or a
/// `manual_waiters` array (JSON, only when any wait). trace:TASK-3924 | ai:claude
fn render_check(
    base: Option<&str>,
    rows: &[Row],
    waiters: &[String],
    json: bool,
    display: Option<&Display>,
) -> Result<String> {
    if json {
        let mut value = render_json(base, rows);
        if let Some(display) = display {
            value["train_ci"] = display.json();
        }
        if !waiters.is_empty() {
            value["manual_waiters"] = serde_json::json!(waiters);
        }
        return Ok(format!("{}\n", serde_json::to_string_pretty(&value)?));
    }
    let mut text = render_text(base, rows);
    if let Some(display) = display {
        text.push_str(&display.text());
    }
    for line in waiters {
        text.push_str(&format!("admission: {line}\n"));
    }
    Ok(text)
}

// The read-only train-CI trial: whether each train's second CI run could have
// been skipped, and its real result. Host-local; no train path reads it.
// trace:STORY-3607 | ai:claude
pub(crate) type TrialApi = Box<dyn FnMut(&Path, &str) -> Result<std::process::Output> + Send>;
const TRIAL: &str = "train-ci-trial.jsonl";

/// One line per record in one O_APPEND write; the trim to 200 lines is best effort.
fn append_trial(dir: &Path, line: serde_json::Value) {
    use std::io::Write;
    let (path, mut open) = (dir.join(TRIAL), std::fs::OpenOptions::new());
    let file = open.create(true).append(true).open(&path);
    let Ok(()) = file.and_then(|mut f| f.write_all(format!("{line}\n").as_bytes())) else {
        return;
    };
    let body = std::fs::read_to_string(&path).unwrap_or_default();
    let extra = body.lines().count().saturating_sub(200);
    let keep: String = body.lines().skip(extra).map(|l| format!("{l}\n")).collect();
    let temporary = dir.join(format!("{TRIAL}.{}.tmp", uuid::Uuid::new_v4()));
    if extra > 0
        && std::fs::write(&temporary, keep)
            .and_then(|()| std::fs::rename(&temporary, &path))
            .is_err()
    {
        let _ = std::fs::remove_file(temporary);
    }
}

/// Records a train start on a thread the train never joins.
pub(super) fn record_train_start(
    dir: &Path,
    t: &Built,
    train: &crate::forge::ChangeRef,
    mut api: TrialApi,
) {
    let (Some(root), [car, ..]) = (dir.parent().and_then(Path::parent), &t.cars[..]) else {
        return;
    };
    let (dir, root, car, several) = (
        dir.to_owned(),
        root.to_owned(),
        car.clone(),
        t.cars.len() > 1,
    );
    let mut line = serde_json::json!({"kind": "decision", "pr": car.member.pr, "head": car.member.head,
        "train_tip": t.tip, "main_tip": t.base, "train_pr": train.id});
    let tips = (train.base.clone(), (Some(t.base.clone()), Some(car.commit)));
    let _ = std::thread::Builder::new().spawn(move || {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let deadline = Instant::now() + Duration::from_secs(20);
            line["answer"] = match core_left(&root, &mut api, deadline) {
                _ if several => "run: several PRs".into(),
                Some(left) if left >= 500 => {
                    let member = car.member;
                    let pr = (member.pr, Some(member.head), Some(member.subject));
                    line["check"] =
                        train_ci_display::read(root, tips, pr, Some(deadline), api).json();
                    trial_answer(&line["check"]).into()
                }
                _ => "not-measured".into(),
            };
            append_trial(&dir, line);
        }));
    });
}

/// GitHub's remaining core rate limit: the trial's one read before any other.
fn core_left(root: &Path, api: &mut TrialApi, deadline: Instant) -> Option<u64> {
    crate::forge_lookup::with_forge_lookup_deadline_at(Some(deadline), || {
        let out = api(root, "rate_limit").ok()?.stdout;
        serde_json::from_slice::<serde_json::Value>(&out).ok()?["resources"]["core"]["remaining"]
            .as_u64()
    })
}

fn trial_answer(check: &serde_json::Value) -> &'static str {
    let [same, disjoint] = ["skip_identical", "skip_disjoint"].map(|k| check[k]["answer"].as_str());
    match (same, disjoint) {
        (Some("skip"), _) => "skip-identical",
        (_, Some("skip")) => "skip-disjoint",
        (Some("run"), Some("run")) => "run",
        _ => "not-measured",
    }
}

/// Records an `aida pr ship` landing without a train. Ship waits at most 30 s
/// and never sees the answer. trace:STORY-3607 | ai:claude
pub(crate) fn record_untrained_ship(root: &Path, main: &Path, pr: u64, head: Option<String>) {
    let api = Box::new(train_policy_read);
    untrained_ship((root, main), (pr, head), Duration::from_secs(30), api);
}

pub(super) fn untrained_ship(
    (root, main): (&Path, &Path),
    (pr, head): (u64, Option<String>),
    wait: Duration,
    mut api: TrialApi,
) {
    let (tx, rx) = std::sync::mpsc::channel();
    let (root, main) = (root.to_owned(), main.to_owned());
    let work = move || {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut line = serde_json::json!({"kind": "untrained", "pr": pr, "head": head,
            "main_tip": null, "answer": "not-measured"});
        if core_left(&root, &mut api, deadline).is_some_and(|left| left >= 500) {
            let opts = CheckOptions {
                prs: &[pr],
                all_open: false,
                json: true,
                skip_full_check: true,
                timeout: Duration::from_secs(20),
            };
            let roots = || Ok((root.clone(), main.clone()));
            let report: Option<serde_json::Value> = check_output(&opts, roots, Some(deadline), api)
                .ok()
                .and_then(|(out, _)| serde_json::from_str(&out).ok());
            let check = report.map(|r| r["train_ci"].clone()).unwrap_or_default();
            if check.is_object() {
                line["main_tip"] = check["tip"].clone();
                line["answer"] = trial_answer(&check).into();
                line["check"] = check;
            }
        }
        let dir = main.join(".aida/train");
        let _ = std::fs::create_dir_all(&dir);
        append_trial(&dir, line);
    };
    // A failed spawn drops `tx`, so the wait ends at once.
    let _ = std::thread::Builder::new().spawn(move || {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
        let _ = tx.send(());
    });
    let _ = rx.recv_timeout(wait);
}

/// Records a one-PR train's final train CI result.
pub(super) fn record_train_result(dir: &Path, t: &Built, result: &str) {
    if let [car] = &t.cars[..] {
        append_trial(
            dir,
            serde_json::json!({"kind": "result", "pr": car.member.pr,
            "head": car.member.head, "train_tip": t.tip, "result": result}),
        );
    }
}

/// The last 50 one-PR train starts joined with their results, as JSON and one
/// line of text; the first decision for a train wins, unparsable lines are skipped.
pub(super) fn trial_report(dir: &Path) -> (serde_json::Value, String) {
    let body = std::fs::read_to_string(dir.join(TRIAL)).unwrap_or_default();
    let lines: Vec<serde_json::Value> = body.lines().flat_map(serde_json::from_str).collect();
    let key = |l: &serde_json::Value| format!("{} {} {}", l["pr"], l["head"], l["train_tip"]);
    let (mut seen, mut counts) = (std::collections::HashSet::new(), [[0usize; 5]; 2]);
    // Untrained Ship landings share the window, counted apart. trace:STORY-3607 | ai:claude
    let counted = |l: &&serde_json::Value| {
        l["kind"] == "untrained" || (l["kind"] == "decision" && l["answer"] != "run: several PRs")
    };
    let decisions: Vec<_> = lines
        .iter()
        .filter(counted)
        .filter(|l| seen.insert(format!("{} {}", l["kind"], key(l))))
        .collect();
    let window = &decisions[decisions.len().saturating_sub(50)..];
    for d in window {
        let slot = ["skip-identical", "skip-disjoint", "run"]
            .iter()
            .position(|a| d["answer"] == *a);
        let counts = &mut counts[usize::from(d["kind"] == "untrained")];
        counts[slot.unwrap_or(3)] += 1;
        let red = |r: &serde_json::Value| {
            r["kind"] == "result" && r["result"] == "red" && key(r) == key(d)
        };
        counts[4] += usize::from(matches!(slot, Some(0 | 1)) && lines.iter().any(red));
    }
    let [[a, b, c, d, e], [f, g, h, i, _]] = counts;
    let (n, u) = (a + b + c + d, f + g + h + i);
    let json = serde_json::json!({"trains": n, "would_skip_identical": a, "would_skip_disjoint_only": b,
        "run": c, "not_measured": d, "would_skip_with_red_train_ci": e, "untrained": {"landings": u,
        "would_skip_identical": f, "would_skip_disjoint_only": g, "run": h, "not_measured": i}});
    (json, format!("Train CI trial (last {} of 50 one-PR trains and untrained ships, information only): would-skip-identical {a}, would-skip-disjoint only {b}, run {c}, not-measured {d}; untrained {u}: would-skip-identical {f}, would-skip-disjoint only {g}, run {h}, not-measured {i}; WOULD-SKIP WITH A RED TRAIN CI: {e}", n + u))
}

#[cfg(test)]
pub(crate) fn check_at(
    opts: &CheckOptions<'_>,
    project_root: &Path,
    main_worktree: &Path,
) -> Result<()> {
    check_report(opts, || {
        Ok((project_root.to_owned(), main_worktree.to_owned()))
    })
}

pub(crate) fn collect_report(
    opts: &CheckOptions<'_>,
    roots: impl FnOnce() -> Result<(PathBuf, PathBuf)>,
) -> Result<(Option<String>, Vec<Row>)> {
    let (base, rows, _) = collect_checks(opts, roots, false)?;
    Ok((base, rows))
}

/// The member checks a check runs (`aida pr train --check`, the next-actor
/// probe, the deputy's readiness read): judge, and record nothing. A
/// refusing mandate cover is previewed, never logged as a ship attempt or a
/// held gate.
// trace:BUG-2952 | ai:claude
pub(crate) fn read_only_checks<'a>(
    project_root: &'a Path,
    main_worktree: &'a Path,
    forge: &'a dyn crate::forge::Forge,
    base: &'a str,
    named: bool,
    observe_actors: bool,
) -> LiveChecks<'a> {
    LiveChecks {
        project_root,
        main_worktree,
        forge,
        base,
        named,
        read_only: true,
        actor_probe: observe_actors.then(ActorProbe::default),
        request_full: false,
        dry_run: true,
        released_member: None,
    }
}

/// Tests: the rows the next [`collect_report`] on this thread returns.
#[cfg(test)]
pub(crate) fn set_test_check_rows(base: Option<String>, rows: Vec<Row>) {
    TEST_CHECK_ROWS.set(Some((base, rows, Default::default())));
}

#[cfg(test)]
thread_local! {
    static TEST_CHECK_ROWS: std::cell::Cell<Option<Checks>> = const { std::cell::Cell::new(None) };
}

type Checks = (
    Option<String>,
    Vec<Row>,
    (std::collections::BTreeMap<u64, ActorProbe>, StackProof),
);

// Every caller, the next-actor probe included, collects under the deadline
// scope. trace:TASK-3792 STORY-2893 | ai:claude
fn collect_checks(
    opts: &CheckOptions<'_>,
    roots: impl FnOnce() -> Result<(PathBuf, PathBuf)>,
    observe_actors: bool,
) -> Result<Checks> {
    #[cfg(test)]
    if let Some(checks) = TEST_CHECK_ROWS.take() {
        return roots().map(|_| checks);
    }
    crate::forge_lookup::with_forge_lookup_deadline(opts.timeout, || {
        collect_before_deadline(opts, roots, observe_actors)
    })
}

// trace:BUG-2813 | ai:codex
fn advance_discovery(
    phase: &std::cell::Cell<&'static str>,
    started: &std::cell::Cell<Option<Instant>>,
    next: Option<&'static str>,
    finished: Instant,
    log: impl FnOnce(&str, Duration),
) -> Result<()> {
    if let Some(started) = started.take() {
        log(phase.get(), finished - started);
    }
    if let Some(next) = next {
        anyhow::ensure!(!expired_at(finished), "{} timed out", phase.get());
        phase.set(next);
        started.set(Some(Instant::now()));
    }
    Ok(())
}

#[test]
fn expired_discovery_transition_records_the_default_branch_once() {
    let phase = std::cell::Cell::new("remote default branch");
    let started = std::cell::Cell::new(Some(Instant::now()));
    let mut records = Vec::new();
    let mut log = |n: &str, _| records.push(n.to_owned());
    let mut advance = |next| advance_discovery(&phase, &started, next, Instant::now(), &mut log);
    crate::forge_lookup::with_forge_lookup_deadline_at(started.get(), || {
        assert!(advance(Some("live train discovery")).is_err());
        advance(None).unwrap();
    });
    assert_eq!(records, ["remote default branch"]);
}

// trace:BUG-2813 | ai:codex
#[test]
fn discovery_step_excludes_slow_timing_sink() {
    let phase = std::cell::Cell::new("remote default branch");
    let finished = Instant::now();
    let step_time = Duration::from_millis(2);
    let started = std::cell::Cell::new(Some(finished - step_time));
    let slow_sink = |name: &str, elapsed| {
        std::thread::sleep(Duration::from_millis(10));
        assert!(expired());
        assert_eq!((name, elapsed), ("remote default branch", step_time));
    };
    crate::forge_lookup::with_forge_lookup_deadline_at(Some(finished + step_time), || {
        let next = Some("live train discovery");
        advance_discovery(&phase, &started, next, finished, slow_sink).unwrap();
    });
    assert_eq!(phase.get(), "live train discovery");
}

fn collect_before_deadline(
    opts: &CheckOptions<'_>,
    roots: impl FnOnce() -> Result<(PathBuf, PathBuf)>,
    observe_actors: bool,
) -> Result<Checks> {
    // trace:BUG-2813 | ai:codex
    let timings = aida_core::exec_context::Environment::capture()
        .var("AIDA_TRAIN_CHECK_TIMINGS")
        .is_ok_and(|value| value == "1");
    let phase = std::cell::Cell::new("worktree discovery");
    let started = std::cell::Cell::new(Some(Instant::now()));
    let records = std::cell::RefCell::new(Vec::new());
    let log = |name: &str, elapsed: Duration| {
        if timings {
            records.borrow_mut().push((name.to_owned(), elapsed));
        }
    };
    let enter = |name| advance_discovery(&phase, &started, Some(name), Instant::now(), log);
    let mut base = None;
    let mut probes = std::collections::BTreeMap::new();
    let mut candidates = (!opts.all_open).then(|| opts.prs.to_vec());
    let mut last_pr = None;
    let mut stack_started = false;
    let mut stack = StackProof::default();
    let result: Result<Vec<Row>> = (|| {
        anyhow::ensure!(!expired(), "train discovery timed out");
        let (project_root, main_worktree) = roots()?;
        // Root and origin reads run under the deadline too: one it cut off
        // fell back to a guess, which must not steer the rest of the check.
        // trace:TASK-3792 | ai:claude
        anyhow::ensure!(!expired(), "worktree discovery timed out");
        let (project_root, main_worktree) = (project_root.as_path(), main_worktree.as_path());
        enter("forge discovery")?;
        let kind = crate::forge::peek_forge_kind(project_root);
        anyhow::ensure!(!expired(), "forge discovery timed out");
        if let Some(why) = forge_refusal(kind) {
            anyhow::bail!(why);
        }
        let forge = crate::forge::forge_for_kind(project_root, kind);
        enter("remote default branch")?;
        let protected =
            crate::gate::review_carryover::protected_base(main_worktree).map_err(|e| {
                anyhow::anyhow!("could not read origin's default branch: {}", e.reason())
            })?;
        let base = base.insert(protected).as_str();
        if opts.all_open {
            enter("open PR discovery")?;
            let ids = all_open_candidates(project_root, base)?;
            anyhow::ensure!(!expired(), "open PR discovery timed out");
            candidates = Some(ids);
        }
        enter("live train discovery")?;
        let (open_trains, leased_trains, _abandoned) = live_trains(main_worktree)?;
        anyhow::ensure!(!expired(), "live train discovery timed out");
        let ids = candidates
            .as_deref()
            .context("open PR discovery is incomplete")?;
        // trace:TASK-4027 | ai:codex
        let holds = if observe_actors {
            None
        } else {
            enter("promotion hold policy")?;
            let holds = promotion::enabled_store(main_worktree)?;
            anyhow::ensure!(!expired(), "promotion hold policy timed out");
            holds
        };
        advance_discovery(&phase, &started, None, Instant::now(), log)?;
        let mut rows = check_all(ids, expired, |pr| {
            last_pr = Some(pr);
            if let Some(store) = holds.as_deref() {
                phase.set(gate_token(Gate::PromotionHold));
                let start = Instant::now();
                let hold = promotion::reason(Some(store), pr);
                let finished = Instant::now();
                if timings {
                    log(&format!("#{pr} {}", phase.get()), finished - start);
                }
                if expired_at(finished) {
                    return (not_checked(pr), true);
                }
                let (why, evidence) = match hold {
                    Ok(None) => (None, Evidence::Read),
                    Ok(Some(why)) => (Some(why), Evidence::Read),
                    Err(error) => (Some(format!("{error:#}")), Evidence::Unavailable),
                };
                if let Some(why) = why {
                    return (refused(pr, Gate::PromotionHold, why, evidence), false);
                }
            }
            phase.set("train ownership");
            let start = Instant::now();
            reset_gate_steps();
            let rider = ownership_rider_refusal(main_worktree, pr, true, forge.as_ref())
                .map(|own| own.or_else(|| train_rider_refusal(pr, &open_trains, &leased_trains)))
                .map_err(|e| format!("its train ownership could not be read ({e:#})"));
            // trace:BUG-2813 | ai:codex
            let ownership_finished = Instant::now();
            let rider_finished = (!matches!(rider, Ok(None))).then_some(ownership_finished);
            let mut checks = read_only_checks(
                project_root,
                main_worktree,
                forge.as_ref(),
                base,
                !opts.all_open,
                observe_actors,
            );
            let row = check_one(&mut checks, &base, pr, rider);
            let (gate, timed_out) = finish_check_gate(rider_finished.unwrap_or_else(Instant::now));
            log("train ownership", ownership_finished - start);
            if let Some(gate) = gate {
                phase.set(gate_token(gate));
            }
            if timings {
                for (gate, elapsed) in gate_step_times() {
                    log(&format!("#{pr} {}", gate_token(gate)), elapsed);
                }
            }
            if let Some(probe) = checks.actor_probe {
                probes.insert(pr, probe);
            }
            (row, timed_out)
        });
        // The report stacks; the next-actor probe judges each PR alone.
        // trace:TASK-3964 | ai:claude
        if !observe_actors && !expired() {
            stack_started = true;
            let start = Instant::now();
            // The branch the live train reads its gates from. trace:TASK-4030 | ai:claude
            let on = base.to_owned();
            let load = move |r: &Path, tip: &str| load_human_gates_for_base(r, &on, tip);
            stack = stack_report(main_worktree, base, &mut rows, load);
            log("git stack build", start.elapsed());
        }
        Ok(rows)
    })();
    let finished = Instant::now();
    let discovery_expired = result.is_err() && expired_at(finished);
    if result.is_err() {
        advance_discovery(&phase, &started, None, finished, log)?;
    }
    for (name, elapsed) in records.into_inner() {
        eprintln!("train check: {name} {}ms", elapsed.as_millis());
    }
    let mut rows = match result {
        Err(error) if discovery_expired => {
            let ids = candidates.with_context(|| {
                format!("train check timed out during {}: {error:#}", phase.get())
            })?;
            anyhow::ensure!(
                !ids.is_empty(),
                "train check timed out during {}: {error:#}",
                phase.get()
            );
            check_all(&ids, || true, |pr| (not_checked(pr), true))
        }
        other => other?,
    };
    for row in &mut rows {
        if !observe_actors && !stack_started && row.eligible {
            let why = "not stacked: budget exhausted before git stack build".into();
            *row = stacked_row(row.pr, why, Evidence::NotChecked);
        } else if row.evidence == Evidence::NotChecked {
            if row.gate.is_none() && !discovery_expired && last_pr != Some(row.pr) {
                row.reason = Some("not checked: budget exhausted before this PR".into());
                continue;
            }
            let step = row.gate.map_or(phase.get(), |_| "git stack build");
            if let Some(reason) = &mut row.reason {
                reason.push_str(&format!(" during {step}"));
            }
        }
    }
    Ok((base, rows, (probes, stack)))
}

/// The report's token for a PR the train's own build would eject.
const STACKED_GATE: &str = "stacked-build";

fn stacked_row(pr: u64, reason: String, evidence: Evidence) -> Row {
    let remedy = match evidence {
        Evidence::Read => format!(
            "the train would eject it behind the PRs listed before it; follow the reason, \
             or check it without them: `aida pr train --check {pr}`"
        ),
        Evidence::NotChecked => "check again with fewer PRs or a longer --timeout".into(),
        _ => "check again; the evidence for this step could not be read".into(),
    };
    Row {
        pr,
        eligible: false,
        head: None,
        subject: None,
        gate: Some(STACKED_GATE),
        reason: Some(reason),
        remedy: Some(remedy),
        evidence,
    }
}

/// The train's offline build, dry: stack every eligible row on `base_tip` in
/// the train's order ([`sort_for_stacking`]) with the step `build` runs per
/// member ([`add_car_with_ledger`]), and turn a member the train would drop into a
/// would-eject row carrying the train's own reason. Cars are unreferenced
/// objects in `repo`; no ref moves. The deadline is read before every car.
/// trace:TASK-3964 | ai:claude
#[cfg(test)]
fn stack_eligible(
    repo: &Path,
    base_tip: &str,
    rows: &mut [Row],
    ledger: Option<&'static TrainEntry>,
    expired: impl FnMut() -> bool,
) -> Result<()> {
    stack_eligible_with(repo, base_tip, rows, Ok(ledger.into()), |_| {}, expired).map(|_| ())
}

// trace:TASK-4223 | ai:codex
fn stack_eligible_with(
    repo: &Path,
    base_tip: &str,
    rows: &mut [Row],
    ledger: Result<Tolerance, &anyhow::Error>,
    mut completed: impl FnMut(&Row),
    mut expired: impl FnMut() -> bool,
) -> Result<String> {
    let mut members: Vec<Member> = rows
        .iter()
        .filter(|r| r.eligible)
        .map(|r| Member {
            pr: r.pr,
            head: r.head.clone().unwrap_or_default(),
            ..Member::default()
        })
        .collect();
    sort_for_stacking(repo, base_tip, &mut members)?;
    let mut tip = base_tip.to_string();
    let mut timed_out = false;
    for member in &members {
        let Some(row) = rows.iter_mut().find(|r| r.pr == member.pr) else {
            continue;
        };
        if timed_out || expired() {
            timed_out = true;
            let why = "not stacked: the time budget ran out".into();
            *row = stacked_row(row.pr, why, Evidence::NotChecked);
            completed(row);
            continue;
        }
        let car = add_car_with_ledger(repo, base_tip, &tip, member, ledger.unwrap_or_default());
        let probe = ledger.err().and_then(|error| {
            // A dry probe against the always-protected floor can identify a
            // policy-dependent refusal. Its car never advances the stack.
            if car.is_ok() || expired() {
                return None;
            }
            let entry = ledger_entry(ProtectedPaths::floor_ref())?;
            Some((error, add_ledger_car(repo, base_tip, &tip, member, entry)))
        });
        match (car, probe) {
            // The runner can report a timeout independently of the follow-up
            // clock check. Either means stacking reached no verdict.
            // trace:TASK-3724 | ai:codex
            (ref car, ref probe)
                if expired()
                    || car.as_ref().is_err_and(git_timed_out)
                    || matches!(probe, Some((_, Err(Some(error)))) if git_timed_out(error)) =>
            {
                timed_out = true;
                *row = stacked_row(
                    row.pr,
                    "not stacked: the time budget ran out".into(),
                    Evidence::NotChecked,
                );
            }
            (Ok(car), _) => tip = car.commit,
            (Err(_), Some((error, Ok(_)))) => {
                let reason = format!(
                    "not stacked: ledger fallback needs readable human-gate config: {error:#}"
                );
                *row = stacked_row(row.pr, reason, Evidence::Unknown);
            }
            (Err(why), _) => {
                *row = stacked_row(row.pr, format!("would be ejected: {why:#}"), Evidence::Read)
            }
        }
        completed(row);
    }
    Ok(tip)
}

type StackProof = (Option<String>, Option<String>);

/// Stack the report's eligible rows on origin's `base` tip; fail closed when
/// the stack cannot be built. trace:TASK-3964 | ai:claude
// trace:TASK-3653 | ai:codex
fn stack_report(
    repo: &Path,
    base: &str,
    rows: &mut [Row],
    load: impl FnOnce(&Path, &str) -> Result<HumanGates> + Send + 'static,
) -> StackProof {
    if !rows.iter().any(|r| r.eligible) {
        return StackProof::default();
    }
    if let Some(deadline) = crate::forge_lookup::forge_lookup_deadline() {
        let (tx, rx) = std::sync::mpsc::channel();
        let (repo, base, mut work) = (repo.to_owned(), base.to_owned(), rows.to_vec());
        let (proof_tx, proof_rx) = std::sync::mpsc::channel();
        let worker = std::thread::Builder::new().spawn(move || {
            crate::forge_lookup::with_forge_lookup_deadline_at(Some(deadline), || {
                let proof = stack_report_inner(&repo, &base, &mut work, load, |row| {
                    let _ = tx.send((Instant::now(), row.clone()));
                });
                let _ = proof_tx.send(proof);
            });
        });
        for row in rows.iter_mut().filter(|r| r.eligible) {
            *row = match &worker {
                Ok(_) => stacked_row(
                    row.pr,
                    "not stacked: the time budget ran out".into(),
                    Evidence::NotChecked,
                ),
                Err(e) => stacked_row(row.pr, format!("not stacked: {e}"), Evidence::Unavailable),
            };
        }
        collect_stack_results(rows, rx, deadline);
        proof_rx.try_recv().unwrap_or_default()
    } else {
        stack_report_inner(repo, base, rows, load, |_| {})
    }
}

fn collect_stack_results(
    rows: &mut [Row],
    rx: std::sync::mpsc::Receiver<(Instant, Row)>,
    deadline: Instant,
) {
    while let Ok((finished, result)) =
        rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        if finished >= deadline {
            break;
        }
        if let Some(row) = rows.iter_mut().find(|r| r.pr == result.pr) {
            *row = result;
        }
    }
}

fn stack_report_inner(
    repo: &Path,
    base: &str,
    rows: &mut [Row],
    load: impl FnOnce(&Path, &str) -> Result<HumanGates>,
    mut completed: impl FnMut(&Row),
) -> StackProof {
    let stacked = origin_tip(repo, base)
        .with_context(|| format!("origin's `{base}` tip could not be read"))
        .and_then(|tip| {
            anyhow::ensure!(!expired(), "the time budget ran out");
            let gates = load(repo, &tip);
            anyhow::ensure!(!expired(), "the time budget ran out");
            let ledger = gates.as_ref().map(|g| Tolerance::of(&g.protected)); // trace:TASK-3973 | ai:claude
            let car = stack_eligible_with(repo, &tip, rows, ledger, &mut completed, expired)?;
            let car = (car != tip).then_some(car);
            Ok((Some(tip), car))
        });
    match stacked {
        Ok(proof) => proof,
        Err(e) => {
            let evidence = if expired() {
                Evidence::NotChecked
            } else {
                Evidence::Unavailable
            };
            for row in rows.iter_mut().filter(|r| r.eligible) {
                *row = stacked_row(row.pr, format!("not stacked: {e:#}"), evidence);
                completed(row);
            }
            StackProof::default()
        }
    }
}

/// Origin's `base` tip, the base the train builds on, with its objects
/// fetched and no ref written: `ls-remote`, then a fetch with an empty refmap
/// (no remote-tracking update) and no FETCH_HEAD. trace:TASK-3964 | ai:claude
fn origin_tip(repo: &Path, base: &str) -> Result<String> {
    let spec = format!("refs/heads/{base}");
    let listed = origin_git(repo, &["ls-remote", "origin", &spec])?;
    let tip = listed
        .lines()
        .find_map(|l| {
            let (sha, name) = l.split_once('\t')?;
            (name.trim() == spec).then(|| sha.trim().to_string())
        })
        .with_context(|| format!("origin has no `{base}` branch"))?;
    origin_git(
        repo,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--refmap=",
            "origin",
            &spec,
        ],
    )?;
    rev_parse(repo, &format!("{tip}^{{commit}}"))
}

// trace:STORY-2893 | ai:codex
#[derive(Default)]
pub(super) struct ActorProbe {
    pub(super) head: Option<String>,
    pub(super) mandate_refusal: Option<MandateRefusal>,
    pub(super) human_clearance_label: bool,
}

#[derive(serde::Serialize)]
pub(crate) struct NextActor {
    pub actor: &'static str,
    pub gate: &'static str,
    pub reason: String,
    pub head: Option<String>,
}

impl NextActor {
    pub(crate) fn unverified(reason: &str) -> Self {
        Self {
            actor: "unverified",
            gate: "train-check",
            reason: reason.into(),
            head: None,
        }
    }
}

fn mandate_actor(refusal: &MandateRefusal) -> &'static str {
    use MandateRefusal::*;
    match refusal {
        AlwaysHuman { .. }
        | Excluded { .. }
        | HumanGated { .. }
        | TouchesGates(_)
        | SupervisedNotIncluded { .. }
        | ScopeNotCovered { .. } => "operator",
        HoldNotReleasable { kind } if matches!(kind.as_str(), "recusal" | "untyped legacy") => {
            "operator"
        }
        Approval(_) | StaleApproval(_) | ApproverIsShipper | SoloSelfApproval => "reviewer",
        NotAdvisor { .. }
        | PrincipalMismatch { .. }
        | AdvisorAuthored { .. }
        | ShipperUnanchored => "advisor",
        _ => "unverified",
    }
}

pub(in crate::pr_train) fn next_actor(row: Row, probe: ActorProbe) -> NextActor {
    let (actor, gate) = match (row.evidence, row.eligible, row.gate) {
        (Evidence::Read, true, _) => ("train", "train-eligible"),
        (Evidence::Read, false, Some(gate)) => {
            let actor = match gate {
                "riding-train" => "train",
                "live-drive" | "review-in-progress" | "approval" | "verdict-corpus" => "reviewer",
                "full-ci" => "CI",
                "mandate" => probe
                    .mandate_refusal
                    .as_ref()
                    .map_or("unverified", mandate_actor),
                "spec-policy" => "operator",
                "hold-labels" if probe.human_clearance_label => "operator",
                _ => "unverified",
            };
            (actor, gate)
        }
        (_, _, gate) => ("unverified", gate.unwrap_or("train-check")),
    };
    NextActor {
        actor,
        gate,
        reason: row
            .reason
            .unwrap_or_else(|| "train admission passed".into()),
        head: probe.head,
    }
}

pub(crate) fn next_actors(
    project_root: &Path,
    prs: &[u64],
) -> Result<std::collections::BTreeMap<u64, NextActor>> {
    if prs.is_empty() {
        return Ok(Default::default());
    }
    let main_worktree = crate::main_worktree_root_from(project_root);
    let opts = CheckOptions {
        prs,
        all_open: false,
        json: false,
        skip_full_check: false,
        timeout: Duration::from_secs(9),
    };
    let (_, rows, (mut probes, _)) =
        collect_checks(&opts, || Ok((project_root.to_owned(), main_worktree)), true)?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let pr = row.pr;
            (pr, next_actor(row, probes.remove(&pr).unwrap_or_default()))
        })
        .collect())
}

// Exercise command dispatch and its scoped override without live forge I/O.
// trace:STORY-2824 | ai:codex
#[cfg(test)]
thread_local! {
    pub(crate) static TEST_CHECK_DISPATCH: std::cell::Cell<Option<fn(&CheckOptions<'_>) -> Result<()>>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
mod task3924_waiter_tests {
    use super::*;

    /// TASK-3924 AC3: `--check` appends each queued manual train as an
    /// `admission:` line (text) and a `manual_waiters` array (JSON), and
    /// adds nothing when none wait. trace:TASK-3924 trace:TASK-3924.AC3 | ai:claude
    #[test]
    fn task_4347_check_report_shows_waiters_in_text_and_json() {
        let temp = tempfile::tempdir().unwrap();
        let id = crate::admission_owner::record_test_waiter(temp.path(), &[4464]);
        let waiters = crate::admission_owner::waiter_lines(temp.path());
        assert_eq!(waiters.len(), 1);
        let text = render_check(None, &[], &waiters, false, None).unwrap();
        let line = text.lines().last().unwrap();
        assert!(
            line.starts_with("admission: operator train for #4464 waiting since "),
            "{text}"
        );
        assert!(line.contains(&format!("release-waiter {id}")), "{text}");
        let json: serde_json::Value =
            serde_json::from_str(&render_check(None, &[], &waiters, true, None).unwrap()).unwrap();
        assert_eq!(json["manual_waiters"][0], waiters[0]);
        assert!(render_check(None, &[], &[], false, None)
            .unwrap()
            .find("admission:")
            .is_none());
        let json: serde_json::Value =
            serde_json::from_str(&render_check(None, &[], &[], true, None).unwrap()).unwrap();
        assert!(
            json.get("manual_waiters").is_none() && json.get("train_ci").is_none(),
            "{json}"
        );
        let display = train_ci_display::read(
            temp.path().into(),
            ("main".into(), StackProof::default()),
            (4464, None, None),
            Some(Instant::now()),
            |_, _| panic!("display read after deadline"),
        );
        let output = render_check(None, &[], &waiters, false, Some(&display)).unwrap();
        assert_eq!(output.lines().rev().nth(1), Some(display.text().trim_end()));
        assert_eq!(display.json()["skip_identical"]["answer"], "unknown");
        assert_eq!(display.json()["skip_disjoint"]["answer"], "unknown");
    }
}

#[cfg(test)]
mod task3964_stacked_tests {
    use super::*;
    use crate::gate::mandate_gates::load_human_gates_at;

    fn git(repo: &Path, args: &[&str]) -> String {
        let out = crate::test_git::git_command()
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// `main` holds `f.txt` (20 lines); each PR branch sets one line.
    fn repo() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let r = tmp.path();
        git(r, &["init", "--quiet", "-b", "main"]);
        git(r, &["config", "user.email", "train@example.com"]);
        git(r, &["config", "user.name", "Train Test"]);
        git(r, &["config", "commit.gpgsign", "false"]);
        let body: String = (1..=20).map(|i| format!("line {i}\n")).collect();
        std::fs::write(r.join("f.txt"), body).unwrap();
        git(r, &["add", "-A"]);
        git(r, &["commit", "--quiet", "-m", "base"]);
        tmp
    }

    fn pr_branch(r: &Path, name: &str, line: usize) -> String {
        git(r, &["checkout", "--quiet", "-b", name, "main"]);
        let body = std::fs::read_to_string(r.join("f.txt")).unwrap();
        let mut ls: Vec<String> = body.lines().map(str::to_string).collect();
        ls[line - 1] = format!("{name}'s line {line}");
        std::fs::write(r.join("f.txt"), ls.join("\n") + "\n").unwrap();
        git(r, &["commit", "--quiet", "-am", name]);
        let head = git(r, &["rev-parse", "HEAD"]);
        git(r, &["checkout", "--quiet", "main"]);
        head
    }

    fn eligible(pr: u64, head: &str) -> Row {
        Row {
            pr,
            eligible: true,
            head: Some(head.into()),
            subject: None,
            gate: None,
            reason: None,
            remedy: None,
            evidence: Evidence::Read,
        }
    }

    #[rustfmt::skip]
    fn recorded_ci_replies(base: &str, head: &str, tree: &str, wrong_head: bool) -> serde_json::Value {
        use crate::forge::{tier_runs::fixture, CI_AGGREGATOR_CHECK};
        use serde_json::{json, Value};

        let job = |id, run, sha: &str, name, steps| {
            json!({
                "id":id,"run_id":run,"head_sha":sha,"name":name,"steps":steps,"status":"completed","conclusion":"success"
            })
        };
        let runs = |run| json!({"total_count":1,"workflow_runs":[run]});
        let jobs = |jobs: &[Value]| json!({"total_count":jobs.len(),"jobs":jobs});
        let mut pr = fixture::run(10, "full", "success");
        pr["head_sha"] = json!(head);
        let mut main = fixture::run(11, "full", "success");
        main["event"] = json!("push");
        main["head_branch"] = json!("main");
        main["head_sha"] = json!(base);
        json!({
            "actions/runs": runs(pr.clone()),
            "actions/runs/10/attempts/1/jobs": jobs(&[
                job(1, 10, head, "ci-tier: full", json!([{"name":format!("ci-tested: {}", fixture::HEAD),"status":"completed","conclusion":"success"}])),
                job(2, 10, head, CI_AGGREGATOR_CHECK, json!([])),
            ]),
            format!("git/commits/{}", fixture::HEAD): {
                "sha":fixture::HEAD, "parents":[{"sha":base},{"sha":if wrong_head { base } else { head }}], "tree":{"sha":tree}
            },
            "branches/main/protection":{"required_status_checks":{"contexts":["merge-hold-gate"]}},
            "rules/branches/main":[],
            "actions/workflows/ci.yml/runs":runs(main.clone()),
            "actions/runs/11/attempts/1/jobs": jobs(&[
                job(1, 11, base, CI_AGGREGATOR_CHECK, json!([])),
                job(2, 11, base, "ci-tier: full", json!([])),
                job(3, 11, base, "CI (unit)", json!([{"name":"CI docs-only short-circuit","status":"completed","conclusion":"skipped"}])),
            ]),
        })
    }

    // trace:STORY-3607 | ai:codex
    #[test]
    #[rustfmt::skip]
    fn story_3607_skip_identical_gives_the_recorded_proof() {
        use std::{os::unix::process::ExitStatusExt, process::Output, sync::mpsc};
        use crate::forge::tier_runs::fixture::HEAD;

        let tmp = repo();
        let r = tmp.path();
        std::fs::create_dir(r.join(".aida")).unwrap();
        let set_policy = |setting| {
            std::fs::write(r.join(".aida/config.toml"), format!("[landing]\ntrain_ci = '{setting}'\n")).unwrap();
            git(r, &["add", ".aida/config.toml"]);
            git(r, &["commit", "-qm", setting]);
            git(r, &["rev-parse", "HEAD"])
        };
        let always = set_policy("always");
        let disjoint = set_policy("skip-disjoint");
        let base = set_policy("skip-identical");
        let head = pr_branch(r, "feature", 17);
        let tree = git(r, &["rev-parse", &format!("{head}^{{tree}}")]);
        let tip = git(r, &["commit-tree", &tree, "-p", &base, "-m", "car"]);
        let car = Car {
            member: Member { pr: 1, head: head.clone(), subject: "feature".into(), ..Default::default() },
            commit: tip.clone(), patch_id: String::new(), row_merged: Vec::new(),
        };
        let mut train = Built {
            base: base.clone(), tip, cars: vec![car.clone()], dropped: Vec::new(),
            regen: None, regen_refused: None,
        };
        let change = crate::forge::ChangeRef {
            id: 2, base: "main".into(), branch: "train".into(), title: None, url: String::new(),
        };
        let reuse = |train: &Built| {
            // Run 10's recorded owner is the source PR (1).
            let replies = recorded_ci_replies(&base, &head, &tree, false);
            let source_runs = format!("actions/runs?head_sha={head}&per_page=100&page=1");
            train_ci_display::skip_identical(r, train, &change, Box::new(move |_, endpoint| {
                let path = endpoint.strip_prefix("repos/{owner}/{repo}/").unwrap();
                let key = path.split('?').next().unwrap();
                anyhow::ensure!(key != "actions/runs" || path == source_runs, "unexpected source query: {path}");
                Ok(Output { status: std::process::ExitStatus::from_raw(0),
                    stdout: replies.get(key).unwrap().to_string().into_bytes(), stderr: vec![] })
            }))
        };
        let proof = reuse(&train).expect("eligible policy and one car").expect("recorded source proof");
        assert_eq!((proof["run_id"].as_u64(), proof["attempt"].as_u64(), proof["tested_merge"].as_str()),
            (Some(10), Some(1), Some(HEAD)));

        std::fs::write(r.join("other"), "disjoint main change\n").unwrap();
        git(r, &["add", "other"]);
        git(r, &["commit", "-qm", "advance main"]);
        let moved = git(r, &["rev-parse", "HEAD"]);
        let moved_tree = git(r, &["merge-tree", "--write-tree", &moved, &head]);
        train.tip = git(r, &["commit-tree", &moved_tree, "-p", &car.commit, "-m", "regenerated"]);
        assert_eq!(reuse(&train), Some(Err("the train's merge differs from a plain merge".into())));

        train.base = moved;
        train.tip = git(r, &["commit-tree", &moved_tree, "-p", &train.base, "-m", "moved car"]);
        train.cars[0].commit = train.tip.clone();
        assert_eq!(reuse(&train), Some(Err("trees differ".into())));

        train.cars.push(car);
        for (case, policy_base) in [("two cars", base), ("always", always),
                                    ("skip-disjoint", disjoint), ("unreadable", HEAD.into())] {
            train.base = policy_base;
            let (sent, calls) = mpsc::channel();
            let reuse = train_ci_display::skip_identical(r, &train, &change, Box::new(move |_, _| {
                sent.send(()).unwrap();
                anyhow::bail!("unexpected forge call");
            }));
            assert!(reuse.is_none(), "{case}: {reuse:?}");
            assert_eq!(calls.try_iter().count(), 0, "{case}");
            train.cars.truncate(1);
        }
    }

    // trace:TASK-4347 | ai:codex
    #[test]
    fn task_4347_recorded_check_output_task_4367_shared_deadline() {
        use crate::forge::tier_runs::fixture;
        use serde_json::Value;
        use std::{os::unix::process::ExitStatusExt, process::Output, sync::mpsc};

        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let tmp = repo();
        let r = tmp.path();
        let trace = r.join(".git/calls");
        let _trace = crate::test_env::EnvVarsGuard::set(&[("GIT_TRACE", trace.to_str().unwrap())]);
        pr_branch(r, "feature", 17);
        git(r, &["checkout", "-q", "feature"]);
        std::fs::create_dir(r.join("a")).unwrap();
        std::fs::write(r.join("a/b"), "file in PR\n").unwrap();
        git(r, &["add", "a/b"]);
        git(r, &["commit", "--amend", "--no-edit", "-q"]);
        let head = git(r, &["rev-parse", "HEAD"]);
        git(r, &["checkout", "-q", "main"]);
        let base = pr_branch(r, "tested", 2);
        git(r, &["reset", "--hard", &base]);
        let tree = git(r, &["merge-tree", "--write-tree", &base, &head]);
        let [moved, protected, conflict] = ["other", "aida-ci-guards/input", "a"].map(|path| {
            if path == "a" {
                git(r, &["reset", "--hard", &base]);
            }
            let file = r.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, path).unwrap();
            git(r, &["add", path]);
            git(r, &["commit", "-qm", path]);
            git(r, &["rev-parse", "HEAD"])
        });
        git(r, &["reset", "--hard", "feature^"]);
        let block = "a\nb\nc\nd\ne\nf\n";
        let padding = "one\ntwo\nthree\nfour\nfive\nsix\nseven\n";
        let repeated = format!("{block}{padding}{block}{padding}last\n");
        let write = |body: &str| std::fs::write(r.join("repeated.txt"), body).unwrap();
        write(&repeated);
        std::fs::write(r.join(".gitattributes"), "repeated.txt merge=relocate\n").unwrap();
        git(r, &["add", "repeated.txt", ".gitattributes"]);
        git(r, &["commit", "-qm", "repeated blocks"]);
        git(r, &["checkout", "-qb", "relocated-feature"]);
        write(&repeated.replacen("c\n", "c\nX\n", 1));
        git(r, &["commit", "-qam", "insert X in first block"]);
        let driver_head = git(r, &["rev-parse", "HEAD"]);
        git(r, &["checkout", "-q", "main"]);
        let main_body = repeated.replace("last\n", "changed on main\n");
        write(&main_body);
        git(r, &["commit", "-qam", "change last line"]);
        let driver_base = git(r, &["rev-parse", "HEAD"]);
        let driver_tree = git(
            r,
            &["merge-tree", "--write-tree", &driver_base, &driver_head],
        );
        std::fs::write(r.join("advance"), "disjoint main change\n").unwrap();
        git(r, &["add", "advance"]);
        git(r, &["commit", "-qm", "advance main"]);
        let driver_moved = git(r, &["rev-parse", "HEAD"]);
        let driver_cmd = "awk '/^c$/ && ++seen == 2 { print; print \"X\"; next } { print }' %A > %A.new && mv %A.new %A";
        git(r, &["remote", "add", "origin", "."]);
        let roots = || Ok((r.into(), r.into()));
        let driver = "run (the train's merge differs from a plain merge)";
        let cases = [
            (&base, "", ["skip (identical)", "skip (identical)"]),
            (&moved, "", ["run (trees differ)", "skip (disjoint)"]),
            (&protected, "", ["run (CI proof path changed)"; 2]),
            (&base, "setting", ["unknown"; 2]),
            (&base, "proof", ["unknown"; 2]),
            (&base, "required checks", ["unknown"; 2]),
            (&base, "main CI", ["unknown"; 2]),
            (&base, "comparison", ["unknown"; 2]),
            (&base, "conflict", ["run (the merge has conflicts)"; 2]),
            (&base, "wrong head", ["unknown"; 2]),
            (&base, "deadline", ["unknown"; 2]),
            (&driver_base, "driver", [driver; 2]),
            (&driver_moved, "driver", [driver; 2]),
            (&base, "multiple", [""; 2]),
            (&base, "all-open", [""; 2]),
            (&base, "ineligible", [""; 2]),
            (&base, "collect", [""; 2]),
            (&base, "subject", ["run (source subject does not match)"; 2]),
        ];
        for (tip, case, expected) in cases {
            git(r, &["reset", "--hard", tip]);
            let (base, head, tree) = if case == "driver" {
                (&driver_base, &driver_head, &driver_tree)
            } else {
                (&base, &head, &tree)
            };
            let plain_tree = git(r, &["merge-tree", "--write-tree", tip, head]);
            if case == "driver" {
                git(r, &["config", "merge.relocate.driver", driver_cmd]);
            }
            let mut rows = vec![eligible(1, head)];
            rows[0].subject = Some(if case == "subject" {
                "unmatched".into()
            } else {
                git(r, &["show", "-s", "--format=%s", head])
            });
            // As in production, a deadline moves the stack to a worker that
            // hands its proof back; without it every answer is unknown.
            let mut stack =
                crate::forge_lookup::with_forge_lookup_deadline(Duration::from_secs(60), || {
                    stack_report(r, "main", &mut rows, load_human_gates_at)
                });
            assert!(rows[0].eligible, "{case}: {rows:?}");
            assert_eq!(stack.0.as_ref(), Some(tip), "{case}");
            assert!(stack.1.is_some(), "{case}: the car was not handed back");
            if case == "driver" {
                let car = stack.1.as_ref().unwrap();
                let blob = format!("{car}:repeated.txt");
                let expected_body = format!(
                    "{block}{padding}{}",
                    main_body[block.len() + padding.len()..].replacen("c\n", "c\nX\n", 1)
                );
                assert_eq!(git(r, &["show", &blob]), expected_body.trim_end());
                assert_ne!(
                    git(r, &["rev-parse", &format!("{car}^{{tree}}")]),
                    plain_tree
                );
                git(r, &["config", "--unset", "merge.relocate.driver"]);
            }
            match case {
                "setting" => stack.0 = Some(fixture::HEAD.into()),
                "comparison" => stack.1 = Some(fixture::HEAD.into()),
                "conflict" => stack.0 = Some(conflict.clone()),
                "multiple" => rows.push(eligible(2, head)),
                "ineligible" => rows[0] = refused(1, Gate::Hold, "held".into(), Evidence::Read),
                _ => (),
            }
            for json in [false, true] {
                let (sent, calls) = mpsc::channel();
                let (release, blocked) = mpsc::channel::<()>();
                let opts = CheckOptions {
                    prs: if case == "multiple" { &[1, 2] } else { &[1] },
                    all_open: case == "all-open",
                    json,
                    skip_full_check: false,
                    timeout: Duration::from_secs(if case == "deadline" { 5 } else { 20 }),
                };
                let replies = recorded_ci_replies(base, head, tree, case == "wrong head");
                std::fs::write(&trace, "").unwrap();
                TEST_CHECK_ROWS.set(Some((
                    Some("main".into()),
                    rows.clone(),
                    (Default::default(), stack.clone()),
                )));
                let git_calls = || std::fs::read_to_string(&trace).unwrap().lines().count();
                if case == "collect" {
                    assert_eq!(collect_report(&opts, roots).unwrap().1, rows);
                    assert_eq!(git_calls(), 0);
                    continue;
                }
                let failure = match case {
                    "proof" => "actions/runs",
                    "required checks" => "branches/main/protection",
                    "main CI" => "actions/workflows/ci.yml/runs",
                    _ => "",
                };
                let start = Instant::now();
                let deadline = (case == "deadline").then(|| start + opts.timeout);
                if deadline.is_some() {
                    // Model time already spent in successful preflight discovery.
                    std::thread::sleep(Duration::from_secs(2));
                }
                let (output, result) = check_output(&opts, roots, deadline, move |_, endpoint| {
                    sent.send(()).unwrap();
                    if case == "deadline" {
                        // Outlasts the bound below; the test releases it.
                        let _ = blocked.recv_timeout(Duration::from_secs(60));
                    }
                    let path = endpoint.strip_prefix("repos/{owner}/{repo}/").unwrap();
                    let path = path.split('?').next().unwrap();
                    anyhow::ensure!(path != failure, "recorded API failure");
                    let reply = replies.get(path).unwrap();
                    Ok(Output {
                        status: std::process::ExitStatus::from_raw(0),
                        stdout: reply.to_string().into_bytes(),
                        stderr: vec![],
                    })
                })
                .unwrap();
                drop(release);
                let requested = calls.try_iter().count();
                assert_eq!(result.is_ok(), case != "ineligible");
                let baseline = render_check(Some("main"), &rows, &[], json, None).unwrap();
                if expected[0].is_empty() {
                    assert_eq!(output, baseline);
                    assert_eq!((requested, git_calls()), (0, 0));
                    continue;
                }
                if case == "deadline" {
                    assert!(requested == 1 && start.elapsed() < Duration::from_secs(6));
                }
                let reason = match case {
                    "wrong head" => "proof: second parent differs".into(),
                    "deadline" => "proof: read deadline expired".into(),
                    "setting" => "setting: the default branch's tree cannot be read".into(),
                    "comparison" => "comparison: `git".into(),
                    other => format!("{other}: recorded API failure"),
                };
                let summary = if json {
                    let mut report: Value = serde_json::from_str(&output).unwrap();
                    let ci = report.as_object_mut().unwrap().remove("train_ci").unwrap();
                    if expected[0] == "skip (identical)" {
                        let proof = &ci["proof"];
                        assert_eq!(proof["run_id"], 10);
                        assert_eq!(proof["attempt"], 1);
                        assert_eq!(proof["tested_merge"], fixture::HEAD);
                    }
                    let without_display = serde_json::to_string_pretty(&report).unwrap() + "\n";
                    assert_eq!(without_display, baseline);
                    let label = |key: &str| {
                        let [answer, reason] =
                            ["answer", "reason"].map(|field| ci[key][field].as_str().unwrap());
                        format!("{answer} ({reason})")
                    };
                    let [a, b] = ["skip_identical", "skip_disjoint"].map(label);
                    let setting = ci["setting"].as_str().unwrap_or("unknown");
                    format!("train CI: setting {setting}; skip-identical: {a}; skip-disjoint: {b};")
                } else {
                    if expected[0] == "skip (identical)" {
                        assert!(
                            output.contains(&format!("run 10 attempt 1 tested {}", fixture::HEAD))
                        );
                    }
                    output.strip_prefix(&baseline).unwrap().into()
                };
                for (mode, answer) in ["identical", "disjoint"].into_iter().zip(expected) {
                    let detail = answer.replace("unknown", &format!("unknown ({reason}"));
                    let expected = format!("skip-{mode}: {detail}");
                    assert!(summary.contains(&expected), "{case}: {summary}");
                }
                if case == "subject" {
                    assert_eq!(requested, 0);
                } else if expected[0] != "unknown" {
                    assert_eq!(requested, 8);
                    assert!(summary.starts_with("train CI: setting always;"));
                }
            }
        }
    }

    /// AC1+AC2: #1 and #2 each apply cleanly on main and conflict only when
    /// stacked; #3 merges cleanly but its diff drifts behind #1. The gate said
    /// yes to all three; the stacked dry run keeps #1 and reports the others
    /// as would-ejects with the train's own reasons, moving no ref.
    /// trace:TASK-3964 trace:TASK-3964.AC1 trace:TASK-3964.AC2 | ai:claude
    #[test]
    fn task3964_stacked_dry_run_reports_a_would_eject_for_two_prs_that_conflict_only_when_stacked()
    {
        let tmp = repo();
        let r = tmp.path();
        let (a, b, c) = (
            pr_branch(r, "a", 5),
            pr_branch(r, "b", 5),
            pr_branch(r, "c", 7),
        );
        let main = git(r, &["rev-parse", "main"]);
        for head in [&a, &b] {
            let mut alone = [eligible(9, head)];
            stack_eligible(r, &main, &mut alone, None, || false).unwrap();
            assert!(alone[0].eligible, "each PR rides alone: {:?}", alone[0]);
        }
        let refs = git(r, &["for-each-ref"]);
        // Listed #2 first: the train's order (numeric on a tie) still stacks #1 first.
        let mut rows = vec![eligible(2, &b), eligible(1, &a), eligible(3, &c)];
        let mut unreadable = rows.clone();
        stack_eligible_with(
            r,
            &main,
            &mut unreadable,
            Err(&anyhow::anyhow!("unreadable policy")),
            |_| {},
            || false,
        )
        .unwrap();
        stack_eligible(r, &main, &mut rows, None, || false).unwrap();
        assert_eq!(unreadable, rows);
        assert!(rows[1].eligible, "{:?}", rows[1]);
        for (row, cause) in [(&rows[0], "conflicts"), (&rows[2], STACKED_DRIFT)] {
            assert!(!row.eligible);
            assert_eq!(row.gate, Some(STACKED_GATE));
            assert_eq!(row.evidence, Evidence::Read);
            let reason = row.reason.as_deref().unwrap();
            assert!(
                reason.starts_with("would be ejected: ") && reason.contains(cause),
                "{reason}"
            );
        }
        let text = render_text(Some("main"), &rows);
        assert!(
            text.contains("#2  no   stacked-build: would be ejected: it conflicts"),
            "{text}"
        );
        assert!(text.ends_with("1 of 3 eligible\n"), "{text}");
        assert_eq!(git(r, &["for-each-ref"]), refs, "the dry run moved a ref");
    }

    // trace:TASK-3653 | ai:codex
    // trace:TASK-3724 | ai:codex
    #[test]
    fn task3653_stacked_plan_accepts_disjoint_store_writer_rows() {
        check_disjoint_store_writer_rows(&[]);
    }

    #[test]
    fn task3653_stacked_plan_e2_setup_git_timeouts() {
        check_disjoint_store_writer_rows(&["rev-parse", "merge-base", "diff-tree"]);
    }

    #[test]
    fn task3653_stacked_plan_e2_patch_git_timeouts() {
        check_disjoint_store_writer_rows(&["diff", "patch-id"]);
    }

    /// `--check` gives the live train's E1 answer: a docs member whose search
    /// data conflicts only when stacked rides, and is a would-eject once the
    /// search data is protected. trace:TASK-3973 | ai:claude
    #[test]
    fn task3973_check_stacks_a_member_that_leaves_its_search_data_to_regeneration() {
        const SEARCH: &str = "docs/showcase/search-data.js";
        let tmp = repo();
        let r = tmp.path();
        std::fs::create_dir_all(r.join("docs/showcase")).unwrap();
        std::fs::write(r.join(SEARCH), "a\nb\n").unwrap();
        git(r, &["add", "-A"]);
        git(r, &["commit", "--quiet", "-m", "search"]);
        let main = git(r, &["rev-parse", "main"]);
        let mut rows = Vec::new();
        for (pr, guide, search) in [(1, "a", "A\nb\n"), (2, "b", "a\nB\n")] {
            git(r, &["checkout", "--quiet", "-b", guide, "main"]);
            std::fs::write(r.join(format!("docs/{guide}.md")), guide).unwrap();
            std::fs::write(r.join(SEARCH), search).unwrap();
            git(r, &["add", "-A"]);
            git(r, &["commit", "--quiet", "-m", guide]);
            rows.push(eligible(pr, &git(r, &["rev-parse", "HEAD"])));
        }
        let floor = Tolerance::of(ProtectedPaths::floor_ref());
        for (tolerance, rides) in [(floor, true), (floor.strict(), false)] {
            let mut checked = rows.clone();
            stack_eligible_with(r, &main, &mut checked, Ok(tolerance), |_| {}, || false).unwrap();
            assert!(checked[0].eligible, "{:?}", checked[0]);
            assert_eq!(checked[1].eligible, rides, "{:?}", checked[1]);
        }
    }

    /// Two PRs, each adding a ledger row: #2 stacks behind #1 only by the ledger merge.
    fn ledger_prs(r: &Path) -> (String, Vec<Row>) {
        use crate::gate::train_generated::LEDGER;
        let ledger = |ids: &[&str]| {
            let rows: String = ids
                .iter()
                .map(|id| format!("  {{ id = \"{id}\", disposition = \"blocked\" }},\n"))
                .collect();
            format!("version = 2\n\nwriter = [\n{rows}]\n")
        };
        std::fs::create_dir(r.join("scripts")).unwrap();
        std::fs::write(r.join(LEDGER), ledger(&["a", "z"])).unwrap();
        git(r, &["add", LEDGER]);
        git(r, &["commit", "-qm", "ledger"]);
        let main = git(r, &["rev-parse", "main"]);
        let mut rows = Vec::new();
        for (pr, id) in [(1, "b"), (2, "c")] {
            git(r, &["checkout", "-qb", id, "main"]);
            std::fs::write(r.join(LEDGER), ledger(&["a", id, "z"])).unwrap();
            std::fs::write(r.join(format!("{id}.rs")), "// source\n").unwrap();
            git(r, &["add", "."]);
            git(r, &["commit", "-qm", id]);
            rows.push(eligible(pr, &git(r, &["rev-parse", "HEAD"])));
        }
        (main, rows)
    }

    /// The ledger-only car's `--check` answer in a clone of an origin with default
    /// branch `base`, each `[branch, config]` and the operator's `[gate_branches]`
    /// `entry` (or ""). `--check` must accept the live train's cars and move no ref.
    /// trace:TASK-4030 | ai:claude
    fn ledger_car(base: &'static str, configs: &[[&str; 2]], entry: &str) -> (bool, Evidence) {
        let (tmp, clone) = (repo(), tempfile::tempdir().unwrap());
        let (r, c) = (tmp.path(), clone.path().canonicalize().unwrap());
        let (main, mut rows) = ledger_prs(r);
        git(r, &["branch", "-m", "main", base]);
        for [branch, config] in configs {
            git(r, &["checkout", "-qB", branch, &main]);
            std::fs::create_dir_all(r.join(".aida")).unwrap();
            std::fs::write(r.join(".aida/config.toml"), config).unwrap();
            git(r, &["add", ".aida"]);
            git(r, &["commit", "-qm", "gate config"]);
        }
        git(r, &["clone", "-q", ".", c.to_str().unwrap()]);
        let home = tempfile::tempdir_in(crate::test_home::test_home()).unwrap();
        let _home =
            crate::test_env::EnvVarsGuard::set(&[("AIDA_HOME", home.path().to_str().unwrap())]);
        if !entry.is_empty() {
            let text = format!("[gate_branches]\n{:?} = {entry:?}\n", c.join(".git"));
            std::fs::create_dir(home.path().join(".aida")).unwrap();
            std::fs::write(home.path().join(".aida/config.toml"), text).unwrap();
        }
        let members = [0, 1].map(|i| Member {
            pr: rows[i].pr,
            head: rows[i].head.clone().unwrap(),
            ..Member::default()
        });
        let refs = git(&c, &["for-each-ref"]);
        let load = move |r: &Path, tip: &str| load_human_gates_for_base(r, base, tip);
        stack_report(&c, base, &mut rows, load);
        assert_eq!(git(&c, &["for-each-ref"]), refs, "--check moved a ref");
        let tip = fetch_base(&c, base).unwrap();
        let live = build_with(&c, &tip, &members, regen::ledger_gate(&c)).unwrap();
        let live: Vec<u64> = live.cars.iter().map(|car| car.member.pr).collect();
        let check = rows.iter().filter(|r| r.eligible).map(|r| r.pr);
        assert_eq!(check.collect::<Vec<_>>(), live, "{rows:?}");
        assert!(rows[0].eligible, "{rows:?}");
        (rows[1].eligible, rows[1].evidence)
    }

    const PROTECTS: &str = "mandate.human_gates.protected_paths = ['scripts/store-writers.toml']";

    /// trace:TASK-4030 trace:TASK-4030.AC2 | ai:claude
    #[test]
    fn task4030_master_default_without_an_entry_is_unknown() {
        assert_eq!(ledger_car("master", &[], ""), (false, Evidence::Unknown));
    }

    /// trace:TASK-4030 trace:TASK-4030.AC2 | ai:claude
    #[test]
    fn task4030_named_gate_branch_decides_in_both() {
        for (policy, main, rides) in [(PROTECTS, "", false), ("", PROTECTS, true)] {
            let configs = [["policy", policy], ["main", main]];
            let car = ledger_car("main", &configs, "policy");
            assert_eq!(car, (rides, Evidence::Read));
        }
    }

    /// trace:TASK-4030 trace:TASK-4030.AC3 | ai:claude
    #[test]
    fn task4030_check_accepts_the_cars_the_live_train_accepts() {
        for (base, config, entry, car) in [
            ("main", "", "", (true, Evidence::Read)),
            ("master", PROTECTS, "master", (false, Evidence::Read)),
            ("main", "not toml", "", (false, Evidence::Unknown)),
            ("main", "", "gone", (false, Evidence::Unknown)),
        ] {
            assert_eq!(ledger_car(base, &[[base, config]], entry), car, "{config}");
        }
    }

    fn check_disjoint_store_writer_rows(commands: &[&str]) {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        use crate::gate::train_generated::TRAIN_GENERATED;

        let tmp = repo();
        let r = tmp.path();
        let (main, rows) = ledger_prs(r);
        let mut strict = rows.clone();
        stack_eligible(r, &main, &mut strict, None, || false).unwrap();
        assert!(!strict[1].eligible);
        let entry = TRAIN_GENERATED
            .iter()
            .find(|e| e.name == "store-writers")
            .unwrap();
        if commands.is_empty() {
            check_ledger_policy(r, main.clone(), rows.clone(), entry);
        }
        check_e2_git_timeouts(r, main, rows, entry, commands);
    }

    fn check_ledger_policy(r: &Path, main: String, mut rows: Vec<Row>, entry: &'static TrainEntry) {
        use crate::gate::train_generated::LEDGER;
        crate::forge_lookup::with_forge_lookup_deadline(Duration::from_secs(10), || {
            stack_eligible(r, &main, &mut rows, Some(entry), expired).unwrap();
        });
        assert!(rows.iter().all(|r| r.eligible), "{rows:?}");

        let members: Vec<_> = rows
            .iter()
            .map(|row| Member {
                pr: row.pr,
                head: row.head.clone().unwrap(),
                ..Member::default()
            })
            .collect();
        let plan = build_with(r, &main, &members, Some(entry).into()).unwrap();
        assert_eq!(plan.cars.len(), 2);
        let tip = plan.tip.clone();
        let mut rails = LocalRails {
            repo: r.to_owned(),
            main: main.clone(),
            ledger: Some(entry).into(),
            initial_plan: Some(plan),
            history: Vec::new(),
            check: Box::new(|checkout| {
                assert_eq!(git(checkout, &["rev-parse", "HEAD"]), tip);
                Ok(())
            }),
        };
        let outcome = drive(&mut rails, members.clone()).unwrap();
        assert_eq!(outcome.landed.len(), 2);
        assert_eq!(rails.build(&main, &members).unwrap().cars.len(), 2);

        // Keep the clone's origin/main stale while the remote changes policy.
        let clone = tempfile::tempdir().unwrap();
        git(r, &["clone", "-q", ".", clone.path().to_str().unwrap()]);
        let home = tempfile::tempdir_in(crate::test_home::test_home()).unwrap();
        let _home =
            crate::test_env::EnvVarsGuard::set(&[("AIDA_HOME", home.path().to_str().unwrap())]);
        git(r, &["checkout", "-q", "main"]);
        std::fs::create_dir(r.join(".aida")).unwrap();
        let config = ".aida/config.toml";
        std::fs::write(
            r.join(config),
            format!("[mandate.human_gates]\nprotected_paths = [\"{LEDGER}\"]\n"),
        )
        .unwrap();
        git(r, &["add", config]);
        git(r, &["commit", "-qm", "protect ledger"]);
        let mut stalled = rows.clone();
        let entered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let marker = entered.clone();
        let start = Instant::now();
        crate::forge_lookup::with_forge_lookup_deadline(Duration::from_secs(2), || {
            stack_report(clone.path(), "main", &mut stalled, move |_, _| {
                marker.store(true, std::sync::atomic::Ordering::SeqCst);
                std::thread::sleep(Duration::from_secs(10));
                anyhow::bail!("stalled lookup finished")
            });
        });
        assert!(entered.load(std::sync::atomic::Ordering::SeqCst));
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(stalled.iter().all(|r| !r.eligible
            && r.evidence == Evidence::NotChecked
            && r.reason.as_deref() == Some("not stacked: the time budget ran out")));
        let report = || {
            let mut checked = rows.clone();
            // trace:TASK-4030 | ai:claude
            let load = |r: &Path, tip: &str| load_human_gates_for_base(r, "main", tip);
            stack_report(clone.path(), "main", &mut checked, load);
            assert!(checked[0].eligible, "{checked:?}");
            checked
        };
        assert!(!report()[1].eligible);
        assert_eq!(git(clone.path(), &["rev-parse", "origin/main"]), main);
        git(r, &["revert", "--no-edit", "HEAD"]);
        assert!(report()[1].eligible);
        let (entered, marker) = std::sync::mpsc::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let mut staged = rows.clone();
        let start = Instant::now();
        crate::forge_lookup::with_forge_lookup_deadline(Duration::from_secs(3), || {
            stack_report(clone.path(), "main", &mut staged, move |repo, tip| {
                regen::BEFORE_LEDGER_MERGE.set(Some(Box::new(move || {
                    entered.send(()).unwrap();
                    let _: std::result::Result<(), _> =
                        blocked.recv_timeout(Duration::from_secs(12));
                })));
                load_human_gates_at(repo, tip)
            });
        });
        assert!(marker.try_recv().is_ok());
        assert!(start.elapsed() < Duration::from_secs(7));
        drop(release);
        assert!(staged[0].eligible);
        assert_eq!(
            staged[1],
            stacked_row(
                staged[1].pr,
                "not stacked: the time budget ran out".into(),
                Evidence::NotChecked
            )
        );
        std::fs::create_dir(home.path().join(".aida")).unwrap();
        assert!(std::process::Command::new("mkfifo")
            .arg(home.path().join(config))
            .status()
            .unwrap()
            .success());
        let mut checked = rows.clone();
        stack_report(clone.path(), "main", &mut checked, load_human_gates_at);
        let rendered = render_json(None, &checked);
        let rendered_rows = rendered["prs"].as_array().unwrap();
        assert_eq!(rendered_rows.len(), 2);
        assert_eq!(checked[0], rows[0]);
        let row = &rendered_rows[1];
        assert_eq!(row["eligible"], false, "{row}");
        assert_eq!(row["gate"], STACKED_GATE, "{row}");
        assert_eq!(row["evidence"], "unknown", "{row}");
        assert!(row["reason"]
            .as_str()
            .unwrap()
            .contains("ledger fallback needs readable human-gate config"));
    }

    fn check_e2_git_timeouts(
        r: &Path,
        main: String,
        mut rows: Vec<Row>,
        entry: &'static TrainEntry,
        commands: &[&str],
    ) {
        // Stall Git during E2 and leave evidence that we reached the chosen command.
        // trace:TASK-3724 | ai:codex
        use std::os::unix::fs::PermissionsExt;
        let bin = tempfile::tempdir().unwrap();
        let wrapper = bin.path().join("git");
        std::fs::write(
            &wrapper,
            r#"#!/bin/sh
if [ "$3" = merge-tree ] && [ "$9" = "$(/usr/bin/git -C "$2" rev-parse c)" ]; then
    touch "$2/e2-armed"
fi
if [ -f "$2/stall-command" ]; then
    command=$3
    for arg in "$@"; do
        if [ "$arg" = diff ]; then
            command=diff
            break
        fi
    done
    if [ -f "$2/e2-armed" ] && [ "$command" = "$(cat "$2/stall-command")" ]; then
        touch "$2/entered-$command"
        sleep 15
    fi
elif [ "$3" = cat-file ] && [ "$4" = blob ]; then
    touch "$2/entered-blob-read"
    sleep 15
    touch "$2/finished-blob-read"
fi
exec /usr/bin/git "$@"
"#,
        )
        .unwrap();
        std::fs::set_permissions(wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _path = crate::test_env::EnvVarGuard::prepend_path(bin.path());
        for &command in commands {
            std::fs::write(r.join("stall-command"), command).unwrap();
            let mut checked = rows.clone();
            checked.push(eligible(3, rows[1].head.as_deref().unwrap()));
            let mut reads = 0;
            crate::forge_lookup::with_forge_lookup_deadline(Duration::from_secs(4), || {
                stack_eligible(r, &main, &mut checked, Some(entry), || {
                    reads += 1;
                    false
                })
                .unwrap();
            });
            assert!(r.join(format!("entered-{command}")).exists(), "{command}");
            assert!(checked[0].eligible, "{command}");
            assert_eq!(checked[1].evidence, Evidence::NotChecked, "{command}");
            assert_eq!(checked[2].evidence, Evidence::NotChecked, "{command}");
            assert_eq!(reads, 4, "no clock checks for the skipped third car");
            std::fs::remove_file(r.join("e2-armed")).unwrap();
        }
        if !commands.is_empty() {
            std::fs::remove_file(r.join("stall-command")).unwrap();
            return;
        }
        let mut unreadable = rows.clone();
        unreadable.push(eligible(3, rows[1].head.as_deref().unwrap()));
        let start = Instant::now();
        crate::forge_lookup::with_forge_lookup_deadline(Duration::from_secs(4), || {
            // Exercise timeout propagation independently of the final clock check.
            stack_eligible(r, &main, &mut rows, Some(entry), || false).unwrap();
        });
        assert!(start.elapsed() < Duration::from_secs(7));
        assert!(r.join("entered-blob-read").exists());
        assert!(!r.join("finished-blob-read").exists());
        assert!(rows[0].eligible);
        assert_eq!(rows[1].evidence, Evidence::NotChecked);
        assert_eq!(
            render_json(None, &rows)["prs"][1]["evidence"],
            "not-checked"
        );

        std::fs::remove_file(r.join("entered-blob-read")).unwrap();
        let mut reads = 0;
        crate::forge_lookup::with_forge_lookup_deadline(Duration::from_secs(4), || {
            stack_eligible_with(
                r,
                &main,
                &mut unreadable,
                Err(&anyhow::anyhow!("unreadable policy")),
                |_| {},
                || {
                    reads += 1;
                    false
                },
            )
            .unwrap();
        });
        assert!(r.join("entered-blob-read").exists());
        assert!(!r.join("finished-blob-read").exists());
        assert_eq!(unreadable[0], rows[0]);
        for row in &unreadable[1..] {
            assert_eq!(
                *row,
                stacked_row(
                    row.pr,
                    "not stacked: the time budget ran out".into(),
                    Evidence::NotChecked,
                )
            );
        }
        assert_eq!(reads, 5, "no clock checks for the skipped third car");
    }

    // trace:TASK-3653 | ai:codex
    #[test]
    fn task3653_handoff_keeps_only_on_time_success() {
        let deadline = Instant::now();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut rows = [1, 2].map(|pr| {
            stacked_row(
                pr,
                "not stacked: the time budget ran out".into(),
                Evidence::NotChecked,
            )
        });
        let late = rows[1].clone();
        tx.send((deadline - Duration::from_millis(1), eligible(1, "a")))
            .unwrap();
        tx.send((deadline + Duration::from_millis(1), eligible(2, "b")))
            .unwrap();
        collect_stack_results(&mut rows, rx, deadline);
        assert!(rows[0].eligible);
        assert_eq!(rows[1], late);
    }

    /// AC2: the deadline is read before every car; a PR it cuts off is not
    /// reported eligible, and a refused row is left as it was.
    /// trace:TASK-3964 trace:TASK-3964.AC2 | ai:claude
    #[test]
    fn task3964_stacked_dry_run_stops_at_the_deadline() {
        let tmp = repo();
        let r = tmp.path();
        let (a, b) = (pr_branch(r, "a", 3), pr_branch(r, "b", 15));
        let main = git(r, &["rev-parse", "main"]);
        let held = refused(4, Gate::Hold, "held".into(), Evidence::Read);
        let mut rows = vec![eligible(1, &a), held.clone(), eligible(2, &b)];
        let mut reads = 0;
        stack_eligible(r, &main, &mut rows, None, || {
            reads += 1;
            reads > 2
        })
        .unwrap();
        assert!(rows[0].eligible);
        assert_eq!(rows[1], held);
        assert!(!rows[2].eligible);
        assert_eq!(rows[2].evidence, Evidence::NotChecked);
        assert_eq!(reads, 3);

        let mut rows = [eligible(1, &a), eligible(2, &b)];
        let mut reads = 0;
        stack_eligible(r, &main, &mut rows, None, || {
            reads += 1;
            reads >= 2
        })
        .unwrap();
        assert!(rows.iter().all(|r| !r.eligible
            && r.evidence == Evidence::NotChecked
            && r.reason.as_deref() == Some("not stacked: the time budget ran out")));
    }

    /// Read-only: the base tip comes from origin, its objects arrive, and no
    /// ref in the clone moves (no remote-tracking update, no FETCH_HEAD).
    /// trace:TASK-3964 | ai:claude
    #[test]
    fn task3964_origin_tip_fetches_the_base_without_writing_a_ref() {
        let tmp = repo();
        let origin = tmp.path();
        let clone = tempfile::tempdir().unwrap();
        let c = clone.path().join("c");
        git(origin, &["clone", "--quiet", ".", &c.to_string_lossy()]);
        let moved = pr_branch(origin, "next", 9);
        git(origin, &["merge", "--quiet", "--ff-only", "next"]);
        let state = |c: &Path| {
            (
                git(c, &["for-each-ref"]),
                std::fs::read(c.join(".git/FETCH_HEAD")).ok(),
            )
        };
        let before = state(&c);
        assert_eq!(origin_tip(&c, "main").unwrap(), moved);
        assert_eq!(state(&c), before);
        assert!(origin_tip(&c, "no-such-branch").is_err());
    }
}
