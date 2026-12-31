//! `aida dev build --if-main-green`: promote the live dev binary to the
//! newest commit on `origin/main`'s first-parent line whose CI is green and
//! that is newer than the live binary. Merges land faster than CI finishes,
//! so the tip is rarely green when a tick looks; an in-progress or red tip
//! never blocks an older green commit (BUG-2687).
//!
//! A scheduled substrate job runs the tick side, which only decides and
//! launches: the build itself takes minutes, longer than a scheduled child
//! may run, so it goes to a detached child (`--autopromote-child <sha>`)
//! that calls [`run_dev_build`] and so re-checks every
//! promote gate. Every doubt (a probe, fetch or CI-read error, CI that is
//! not completed and green) is a skip that leaves the checkout and the live
//! binary as they were.
// trace:STORY-1689 | ai:claude

use crate::dev_build::{
    probe_checkout, read_promotion_meta, run_dev_build, BuildOutcome, BuildSteps, CheckoutState,
    DevBuildOptions, DevLayout, RealSteps,
};
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

/// The single-flight lock, beside the live pair.
pub(crate) const LOCK_FILE: &str = ".autopromote.lock";
/// The state of the last launched build, beside the live pair.
pub(crate) const STATE_FILE: &str = "autopromote.json";
/// The last tick's newest-green scan, beside the live pair, for
/// `aida dev status`. trace:BUG-2687 | ai:claude
pub(crate) const SCAN_FILE: &str = "autopromote-scan.json";
/// How many first-parent commits, from origin/main back, are searched for
/// the newest green one. trace:BUG-2687 | ai:claude
pub(crate) const GREEN_SEARCH: usize = 20;
/// Bound on `git fetch origin main`.
const FETCH_TIMEOUT: Duration = Duration::from_secs(40);
/// Bound on `git merge-base --is-ancestor`.
const IS_ANCESTOR_TIMEOUT: Duration = Duration::from_secs(30);
/// Bound on `git rev-parse`.
const REV_PARSE_TIMEOUT: Duration = Duration::from_secs(10);
/// What must remain of the budget to read CI: two `gh api` calls (check
/// runs and statuses), each bounded at 30s.
// trace:STORY-1689 | ai:claude
pub(crate) const CI_READ_RESERVE: Duration = Duration::from_secs(60);
/// Bound on `git merge --ff-only`.
const FF_TIMEOUT: Duration = Duration::from_secs(20);
/// The whole tick's budget, kept inside the scheduler's per-job kill
/// (`SCHEDULED_COMMAND_TIMEOUT`, 120s) so it is never killed mid-ff.
pub(crate) const TICK_BUDGET: Duration = Duration::from_secs(90);
/// What must remain of the budget to start the fast-forward: its own bound
/// plus the launch (`systemd-run` is bounded at 20s).
pub(crate) const FF_RESERVE: Duration = Duration::from_secs(45);
/// How long the child waits for the tick to release the lock. The tick
/// holds it across the `systemd-run` launch, so this outlasts that bound.
// trace:STORY-1689 | ai:claude
pub(crate) const CHILD_LOCK_WAIT: Duration =
    Duration::from_secs(crate::schedule_driver::WAVE_UNIT_RUN_TIMEOUT.as_secs() + 10);
/// A `running` record with no pid (a unit whose pid was never read) that
/// the child has not claimed within this long is a build that never started.
const UNCLAIMED_GRACE_SECS: i64 = 15 * 60;
/// The longest a build unit may run before systemd stops it.
const BUILD_RUNTIME_MAX_SECS: u64 = 60 * 60;
/// Lines of the build log carried on a reported failure.
const TAIL_LINES: usize = 40;
/// Characters of that tail carried on the one routed line.
const TAIL_CHARS: usize = 3000;
/// How long the scheduled build leaves an unlanded provisional live binary
/// alone before it reverts to green main. trace:STORY-3148 | ai:claude
pub(crate) const PROVISIONAL_TTL_SECS: i64 = 24 * 60 * 60;

/// Why a tick did not launch a build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Skip {
    /// The live pair was built from another checkout.
    NotLiveSource(String),
    // trace:BUG-3104 | ai:codex
    NoSource(String),
    /// Another tick or a launched build holds the lock or is still running.
    InFlight(String),
    Worktree,
    OffMain(String),
    Dirty(String),
    FetchFailed(String),
    /// The live binary is already at origin/main.
    Unchanged,
    /// origin/main is the commit whose build already failed.
    FailedSha(String),
    NonFf(String),
    CiPending(String),
    CiRed(String),
    CiUnknown(String),
    WavePinned(String),
    /// Too little of the tick's budget is left to fast-forward and launch.
    OutOfTime(String),
    /// The newest green commit is not newer than the live binary.
    // trace:BUG-2687 | ai:claude
    NotNewer(String),
    /// Live runs an unlanded provisional head inside its TTL.
    Provisional(String),
}

impl Skip {
    /// The stable reason token logged and printed.
    pub(crate) fn reason(&self) -> &'static str {
        match self {
            Skip::NotLiveSource(_) | Skip::NoSource(_) => "not-live-source",
            Skip::InFlight(_) => "in-flight",
            Skip::Worktree => "worktree",
            Skip::OffMain(_) => "off-main",
            Skip::Dirty(_) => "dirty",
            Skip::FetchFailed(_) => "fetch-failed",
            Skip::Unchanged => "unchanged",
            Skip::FailedSha(_) => "failed-sha",
            Skip::NonFf(_) => "non-ff",
            Skip::CiPending(_) => "ci-pending",
            Skip::CiRed(_) => "ci-red",
            Skip::CiUnknown(_) => "ci-unknown",
            Skip::WavePinned(_) => "wave-pinned",
            Skip::OutOfTime(_) => "out-of-time",
            Skip::NotNewer(_) => "not-newer",
            Skip::Provisional(_) => "provisional",
        }
    }

    fn detail(&self) -> String {
        match self {
            Skip::Worktree => "this is a linked worktree, not the primary checkout".into(),
            Skip::Unchanged => "the live binary is already at origin/main".into(),
            Skip::NotLiveSource(d)
            | Skip::NoSource(d)
            | Skip::InFlight(d)
            | Skip::OffMain(d)
            | Skip::Dirty(d)
            | Skip::FetchFailed(d)
            | Skip::FailedSha(d)
            | Skip::NonFf(d)
            | Skip::CiPending(d)
            | Skip::CiRed(d)
            | Skip::CiUnknown(d)
            | Skip::WavePinned(d)
            | Skip::OutOfTime(d)
            | Skip::NotNewer(d)
            | Skip::Provisional(d) => d.clone(),
        }
    }

    /// The same kind of skip with another detail.
    // trace:BUG-2687 | ai:claude
    fn with_detail(&self, d: String) -> Skip {
        match self {
            Skip::CiPending(_) => Skip::CiPending(d),
            Skip::CiRed(_) => Skip::CiRed(d),
            Skip::CiUnknown(_) => Skip::CiUnknown(d),
            Skip::FailedSha(_) => Skip::FailedSha(d),
            Skip::OutOfTime(_) => Skip::OutOfTime(d),
            _ => Skip::CiUnknown(d),
        }
    }
}

/// What the newest-green walk found on origin/main's first-parent line.
// trace:BUG-2687 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GreenWalk {
    /// The newest green commit newer than the live binary, if any.
    pub chosen: Option<String>,
    /// The newer commits passed over, newest first, each with why.
    pub passed_over: Vec<Skip>,
    /// Why the walk stopped before finding a green commit, when it did not
    /// simply reach the live binary, HEAD or the search bound.
    pub stopped: Option<Skip>,
    /// The walk searched [`GREEN_SEARCH`] commits without reaching the live
    /// binary or HEAD.
    pub exhausted: bool,
    unanswered: bool,
}

impl GreenWalk {
    /// One line per passed-over commit: `<short>: <why>`.
    pub(crate) fn passed_lines(&self) -> Vec<String> {
        self.passed_over
            .iter()
            .map(|s| format!("{} ({})", s.detail(), s.reason()))
            .collect()
    }

    /// The skip when no green commit was chosen.
    fn no_green_skip(&self) -> Skip {
        let mut parts = self.passed_lines();
        if let Some(stop) = &self.stopped {
            parts.push(stop.detail());
        }
        if self.exhausted {
            parts.push(format!(
                "none of the {GREEN_SEARCH} newest first-parent commits of origin/main is green"
            ));
        }
        let detail = format!(
            "no green commit newer than the live binary: {}",
            if parts.is_empty() {
                "origin/main lists no commit newer than the live binary".to_string()
            } else {
                parts.join("; ")
            }
        );
        // The reason token is the newest commit's (usually the tip's), so a
        // pending tip still logs `ci-pending`.
        match (self.passed_over.first(), &self.stopped) {
            (Some(first), _) => first.with_detail(detail),
            (None, Some(stop)) => stop.with_detail(detail),
            (None, None) => Skip::CiUnknown(detail),
        }
    }
}

// trace:BUG-3144 | ai:codex
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Unavailable {
    Forge(String),
    Fetch(String),
}

#[derive(Debug)]
struct NoAnswer;

impl std::fmt::Display for NoAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("forge did not answer")
    }
}

/// `<live>/autopromote-scan.json`: the last tick's walk.
// trace:BUG-2687 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub(crate) struct GreenScan {
    /// RFC 3339 time of the scan.
    pub at: String,
    /// origin/main when scanned.
    pub tip: String,
    /// The newest green commit newer than live, if one was found.
    #[serde(default)]
    pub newest_green: Option<String>,
    /// Newer commits passed over, `<short> ... (<reason>)`.
    #[serde(default)]
    pub passed_over: Vec<String>,
    #[serde(default)]
    pub unavailable: Option<Unavailable>,
}

pub(crate) fn read_scan(live: &Path) -> Option<GreenScan> {
    let raw = std::fs::read_to_string(live.join(SCAN_FILE)).ok()?;
    serde_json::from_str(&raw).ok()
}

fn save_scan(live: &Path, scan: &GreenScan) {
    if let Err(e) = write_scan(live, scan) {
        eprintln!("warning: could not record the newest-green scan: {e:#}");
    }
}

fn write_scan(live: &Path, scan: &GreenScan) -> Result<()> {
    let tmp = live.join(format!("{SCAN_FILE}.tmp"));
    std::fs::write(&tmp, serde_json::to_string_pretty(scan)?)
        .with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, live.join(SCAN_FILE))
        .with_context(|| format!("writing {}", live.join(SCAN_FILE).display()))
}

/// What one tick did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TickOutcome {
    Skipped(Skip),
    /// A build of `sha` was launched (`how` names the unit or pid).
    Launched {
        sha: String,
        how: String,
        /// Newer commits passed over, each with why (BUG-2687).
        passed_over: Vec<String>,
    },
    /// A failed build is reported now, once; the caller exits non-zero.
    Failure {
        sha: String,
        message: String,
    },
}

/// Where the last launched build stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Phase {
    Running,
    Promoted,
    Failed,
    /// The checkout moved under the build, so nothing was promoted. Not a
    /// failure: never reported, and the next tick decides afresh.
    // trace:STORY-1689 | ai:claude
    Refused,
}

/// `<live>/autopromote.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct State {
    pub sha: String,
    pub phase: Phase,
    /// The build process, once known.
    #[serde(default)]
    pub pid: Option<u32>,
    pub log: String,
    /// The failure has been reported (routed) once.
    #[serde(default)]
    pub reported: bool,
    /// RFC 3339 time of the last phase change.
    pub at: String,
    /// Why a build failed, when it did not fail inside the build log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub(crate) fn read_state(live: &Path) -> Option<State> {
    let raw = std::fs::read_to_string(live.join(STATE_FILE)).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Write the state record atomically (temp file, then rename).
pub(crate) fn write_state(live: &Path, state: &State) -> Result<()> {
    std::fs::create_dir_all(live)?;
    let tmp = live.join(format!("{STATE_FILE}.tmp"));
    std::fs::write(&tmp, serde_json::to_string_pretty(state)?)
        .with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, live.join(STATE_FILE))
        .with_context(|| format!("writing {}", live.join(STATE_FILE).display()))
}

/// Why [`pin_rolled_back`] pinned a SHA, as the state record's `error`.
pub(crate) const ROLLED_BACK_ERROR: &str = "the operator rolled the live binary back from it";

/// `aida dev rollback` pins the SHA it rolled away from as an already
/// reported failure, so the next tick skips it (`failed-sha`) until
/// origin/main moves instead of rebuilding and re-promoting it. Under the
/// autopromote lock, and never over a failure not yet reported: that report
/// still has to reach the advisor. `Some(why)` when nothing was pinned.
// trace:TASK-2272 | ai:claude
pub(crate) fn pin_rolled_back(live: &Path, sha: &str) -> Result<Option<String>> {
    let Some(_lock) = try_lock(live, Duration::from_secs(2))? else {
        return Ok(Some(
            "a scheduled autopromote tick or build holds its lock".to_string(),
        ));
    };
    if let Some(state) = read_state(live) {
        if state.phase == Phase::Failed && !state.reported && state.sha != sha {
            return Ok(Some(format!(
                "the failed build of {} is not reported yet",
                state.sha
            )));
        }
    }
    write_state(
        live,
        &State {
            sha: sha.to_string(),
            phase: Phase::Failed,
            pid: None,
            log: String::new(),
            reported: true,
            at: chrono::Utc::now().to_rfc3339(),
            error: Some(ROLLED_BACK_ERROR.to_string()),
        },
    )?;
    Ok(None)
}

/// Paths the tick and the child use besides the live dir.
#[derive(Debug, Clone)]
pub(crate) struct Paths {
    /// One line per promote, launch, failure and (changed) skip.
    pub log: PathBuf,
    /// Per-build output logs go here.
    pub build_logs: PathBuf,
}

impl Paths {
    pub(crate) fn default_paths() -> Result<Self> {
        let home = crate::aida_home_dir().context("could not resolve the home directory")?;
        let dir = home.join(".aida");
        Ok(Self {
            log: dir.join("dev-autopromote.log"),
            build_logs: dir.join("dev-autopromote"),
        })
    }
}

/// The side effects of a tick. [`RealAutopromoteSteps`] runs git, the
/// forge and the spawn; tests substitute fakes.
pub(crate) trait AutopromoteSteps {
    // trace:BUG-3104 | ai:codex
    fn retry_wait(&mut self, what: &str, delay: Duration);
    // trace:BUG-3144 | ai:codex
    fn remaining(&self, deadline: Instant) -> Duration {
        deadline.saturating_duration_since(Instant::now())
    }
    fn budget_skip(&self, deadline: Instant, need: Duration, what: &str) -> Option<Skip> {
        budget_skip(self.remaining(deadline), need, what)
    }
    fn before_lock(&mut self) {}
    fn tick_time(&self) -> chrono::DateTime<chrono::Utc> {
        now()
    }

    fn probe(&mut self, repo: &Path) -> Result<CheckoutState>;
    /// `git fetch origin main`, bounded.
    fn fetch(&mut self, repo: &Path) -> Result<()>;
    /// The full SHA `rev` resolves to.
    fn rev_parse(&mut self, repo: &Path, rev: &str) -> Result<String>;
    /// Up to `max` commits of `tip`'s first-parent line, newest first,
    /// starting with `tip` itself. trace:BUG-2687 | ai:claude
    fn first_parent(&mut self, repo: &Path, tip: &str, max: usize) -> Result<Vec<String>>;
    /// `git merge-base --is-ancestor ancestor descendant`.
    fn is_ancestor(&mut self, repo: &Path, ancestor: &str, descendant: &str) -> Result<bool>;
    /// Whether `into` already holds `head`'s change: merging `head` into it
    /// is clean and leaves its tree unchanged (a squash or train merge).
    fn change_contained(&mut self, repo: &Path, head: &str, into: &str) -> Result<bool>;
    /// The judged CI on `sha`, with the forge's required checks.
    fn commit_ci(&mut self, repo: &Path, sha: &str) -> Result<crate::forge::CommitCi>;
    /// The live-wave guard on `binary`, never waiting.
    fn wave_guard(&mut self, repo: &Path, binary: &Path) -> Result<()>;
    /// `git merge --ff-only sha`.
    fn ff_only(&mut self, repo: &Path, sha: &str) -> Result<()>;
    /// Launch `aida dev build --autopromote-child sha` detached, output to
    /// `log`. Returns the pid when known and a description.
    fn spawn_child(&mut self, repo: &Path, sha: &str, log: &Path) -> Result<(Option<u32>, String)>;
    fn pid_alive(&mut self, pid: u32) -> bool;
}

/// The canonical form of `path` as a string, for comparing checkouts.
fn canonical(path: &Path) -> String {
    path.canonicalize()
        .unwrap_or_else(|_| path.to_path_buf())
        .display()
        .to_string()
}

/// The not-live-source precondition: the live pair's record must name this
/// checkout. Read before anything touches the network, so another clone of
/// the repository never fetches or reads CI.
// trace:BUG-3104 | ai:codex
pub(crate) fn live_source_skip(layout: &DevLayout) -> Option<Skip> {
    let here = canonical(&layout.repo);
    match read_promotion_meta(&layout.live_dir) {
        None => Some(Skip::NoSource(format!(
            "{} has no promotion record",
            layout.live_dir.display()
        ))),
        Some(meta) => match meta.repo {
            Some(repo) if repo == here => None,
            // trace:STORY-3148 | ai:claude — a provisional build of this checkout.
            Some(repo)
                if meta.provisional.is_some()
                    && Path::new(&repo)
                        == crate::dev_provisional::provisional_tree(Path::new(&here)) =>
            {
                None
            }
            Some(repo) => Some(Skip::NotLiveSource(format!(
                "the live binary was built from {repo}, not {here}"
            ))),
            None => Some(Skip::NoSource(
                "the live binary's record does not name its checkout; run `aida dev build` \
                 once by hand from the primary checkout to record it"
                    .into(),
            )),
        },
    }
}

/// PURE: the checkout gate. Primary checkout, on `main`, and nothing
/// modified or untracked except untracked paths under top-level docs/.
// trace:BUG-3104 | ai:codex
pub(crate) fn checkout_skip(state: &CheckoutState) -> Option<Skip> {
    if state.is_linked_worktree {
        return Some(Skip::Worktree);
    }
    match state.branch.as_deref() {
        Some("main") => {}
        Some(other) => return Some(Skip::OffMain(format!("on branch `{other}`"))),
        None => return Some(Skip::OffMain("HEAD is detached".into())),
    }
    let outside_docs = state.untracked - state.untracked_docs;
    if !state.tracked_changes.is_empty() || outside_docs > 0 {
        // trace:STORY-1689 | ai:claude
        return Some(Skip::Dirty(format!(
            "{} modified and {outside_docs} untracked path(s) outside docs/; remove or \
             ignore them for the scheduled promote to run",
            state.tracked_changes.len(),
        )));
    }
    None
}

/// PURE: the CI gate. Only a green verdict (every check completed and
/// passing, required checks present) builds.
pub(crate) fn ci_skip(sha: &str, ci: Result<crate::forge::CommitCi>) -> Option<Skip> {
    use crate::forge::CommitCi;
    let short = &sha[..sha.len().min(12)];
    match ci {
        Ok(CommitCi::Green) => None,
        Ok(CommitCi::Pending(names)) => Some(Skip::CiPending(format!(
            "CI on {short} is still running: {}",
            names.join(", ")
        ))),
        Ok(CommitCi::Failed(names)) => Some(Skip::CiRed(format!(
            "CI on {short} failed: {}",
            names.join(", ")
        ))),
        Ok(CommitCi::NoChecks) => Some(Skip::CiUnknown(format!("no CI checks on {short}"))),
        Ok(CommitCi::MissingRequired(name)) => Some(Skip::CiUnknown(format!(
            "required check `{name}` did not pass on {short}"
        ))),
        Err(e) => Some(Skip::CiUnknown(format!(
            "could not read CI on {short}: {e:#}"
        ))),
    }
}

/// PURE: the checks that must be present and pass on a commit before it is
/// promoted: the project's `[review_watch] required_checks`, the same list
/// review-watch readiness uses. On GitHub the list must name at least one
/// check (the every-lane aggregator), or the commit's CI is unknown; an
/// unreadable setting is unknown too.
pub(crate) fn required_checks(
    kind: crate::forge::ForgeKind,
    configured: Result<Vec<String>>,
) -> Result<Vec<String>> {
    let names = configured.context("could not read `[review_watch] required_checks`")?;
    if kind == crate::forge::ForgeKind::GitHub && names.is_empty() {
        bail!(
            "`[review_watch] required_checks` in .aida/config.toml names no check; on GitHub \
             the promote needs the CI aggregator check named there"
        );
    }
    Ok(names)
}

/// PURE: the CI verdict on a commit, judged with the required checks.
pub(crate) fn judged_ci(
    kind: crate::forge::ForgeKind,
    configured: Result<Vec<String>>,
    checks: Result<crate::forge::CommitChecks>,
) -> Result<crate::forge::CommitCi> {
    let required = required_checks(kind, configured)?;
    let required: Vec<&str> = required.iter().map(String::as_str).collect();
    let checks = checks.context(NoAnswer)?;
    Ok(crate::forge::judge_commit_checks(&checks, &required))
}

/// A held lock file; released on drop.
pub(crate) struct Lock(#[allow(dead_code)] std::fs::File);

/// Try `<live>/.autopromote.lock` for up to `wait`. `None` when it is held.
pub(crate) fn try_lock(live: &Path, wait: Duration) -> Result<Option<Lock>> {
    use fs2::FileExt;
    std::fs::create_dir_all(live).with_context(|| format!("creating {}", live.display()))?;
    let path = live.join(LOCK_FILE);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    // A forked child shares the description until it execs; retry briefly
    // as `lock_live_dir` does.
    let deadline = Instant::now() + wait.max(Duration::from_millis(200));
    loop {
        if file.try_lock_exclusive().is_ok() {
            return Ok(Some(Lock(file)));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn now() -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now()
}

/// The last `TAIL_LINES` of `log`, joined onto one bounded line (the
/// scheduler routes only the last stderr line of a failed job).
pub(crate) fn log_tail_line(log: &Path) -> String {
    let body = std::fs::read_to_string(log).unwrap_or_default();
    let lines: Vec<&str> = body.lines().filter(|l| !l.trim().is_empty()).collect();
    let tail = lines[lines.len().saturating_sub(TAIL_LINES)..].join(" | ");
    let chars: Vec<char> = tail.chars().collect();
    if chars.len() > TAIL_CHARS {
        let kept: String = chars[chars.len() - TAIL_CHARS..].iter().collect();
        format!("...{kept}")
    } else if tail.is_empty() {
        "(the build log is empty or unreadable)".into()
    } else {
        tail
    }
}

/// The once-only failure report for `state`, or why a `running` record is
/// still in flight. Marks a reported failure `reported`.
fn settle_previous(
    live: &Path,
    steps: &mut dyn AutopromoteSteps,
    at: chrono::DateTime<chrono::Utc>,
) -> Result<Option<TickOutcome>> {
    let Some(mut state) = read_state(live) else {
        return Ok(None);
    };
    if state.phase == Phase::Running {
        let started = chrono::DateTime::parse_from_rfc3339(&state.at)
            .map(|t| t.with_timezone(&chrono::Utc))
            .unwrap_or(at);
        let age = (at - started).num_seconds();
        // A bare kill-0 cannot tell the build from an unrelated process that
        // reused its pid (after a reboot, say), so a record older than the
        // unit could ever live is dead whatever holds the pid now.
        // trace:STORY-1689 | ai:claude
        let overdue = age > UNCLAIMED_GRACE_SECS + BUILD_RUNTIME_MAX_SECS as i64;
        let dead = match state.pid {
            Some(_) if overdue => true,
            Some(pid) => !steps.pid_alive(pid),
            None => age > UNCLAIMED_GRACE_SECS,
        };
        if !dead {
            return Ok(Some(TickOutcome::Skipped(Skip::InFlight(format!(
                "the build of {} is still running",
                state.sha
            )))));
        }
        state.phase = Phase::Failed;
        state.reported = false;
        state.error = Some(match state.pid {
            Some(pid) if overdue => format!(
                "the build process {pid} outlived the build time limit without recording a result"
            ),
            Some(pid) => format!("the build process {pid} ended without recording a result"),
            None => "the launched build never started".into(),
        });
    }
    if state.phase != Phase::Failed || state.reported {
        return Ok(None);
    }
    state.reported = true;
    state.at = at.to_rfc3339();
    write_state(live, &state)?;
    let why = state
        .error
        .clone()
        .unwrap_or_else(|| "the build or its smoke test failed".into());
    // The scheduler routes only the last stderr line, so that line carries
    // the SHA, the log path and the tail.
    let message = format!(
        "the scheduled live-binary build of {} failed ({why}); the live binary was not changed. \
         It is not retried until origin/main moves.\nbuild of {} failed; log {}; tail: {}",
        state.sha,
        state.sha,
        state.log,
        log_tail_line(Path::new(&state.log))
    );
    Ok(Some(TickOutcome::Failure {
        sha: state.sha,
        message,
    }))
}

/// PURE: what the scheduled build does with a provisional live binary.
/// `Err` holds it with the loud notice; `Ok` replaces it with green main,
/// with the notice saying why. `landed`: its head is an ancestor of (or is)
/// the green commit, or its change is already on it. An unreadable promote time counts as expired.
// trace:STORY-3148 | ai:claude
pub(crate) fn provisional_verdict(
    m: &crate::dev_provisional::ProvisionalMarker,
    landed: bool,
    at: chrono::DateTime<chrono::Utc>,
) -> std::result::Result<String, String> {
    let what = match (m.pr, m.branch.as_deref()) {
        (Some(pr), _) => format!("PR #{pr}"),
        (None, Some(b)) => format!("branch {b}"),
        (None, None) => "an unreviewed head".into(),
    };
    let short = &m.head[..m.head.len().min(12)];
    if landed {
        return Ok(format!(
            "provisional {what} landed on main ({short}); replacing it"
        ));
    }
    let age = chrono::DateTime::parse_from_rfc3339(&m.at)
        .map(|t| (at - t.with_timezone(&chrono::Utc)).num_seconds().max(0));
    match age {
        Ok(age) if age < PROVISIONAL_TTL_SECS => Err(format!(
            "PROVISIONAL live binary left alone: it runs {what} at {short}, promoted by {}: {}. \
             Its head has not landed on green main; it reverts to green main when it lands or \
             in about {}h (the 24h provisional limit).",
            m.operator,
            m.reason.trim(),
            (PROVISIONAL_TTL_SECS - age + 1800) / 3600
        )),
        _ => Ok(format!(
            "provisional expired after 24h: {what} at {short} ({}: {}) never landed; \
             reverting to green main",
            m.operator,
            m.reason.trim()
        )),
    }
}

/// An out-of-time skip when less than `need` of the tick's budget is left
/// to `what`.
// trace:STORY-1689 | ai:claude
pub(crate) fn budget_skip(left: Duration, need: Duration, what: &str) -> Option<Skip> {
    (left < need).then(|| {
        Skip::OutOfTime(format!(
            "{}s of the tick's budget left, {}s needed to {what}; retrying next tick",
            left.as_secs(),
            need.as_secs()
        ))
    })
}

// trace:BUG-3104 | ai:codex
const SKIP_FILE: &str = "autopromote-skip.json";

#[derive(Serialize, Deserialize)]
struct SkipStreak {
    reason: String,
    first: chrono::DateTime<chrono::Utc>,
    reported: bool,
}

fn clear_streak(live: &Path, file: &str) -> Result<()> {
    match std::fs::remove_file(live.join(file)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// Called under the tick lock. A missing record or unnamed source counts
/// because every checkout skips. Foreign checkouts return before recording
/// anything. Busy ticks leave the streak alone.
// trace:BUG-3104 | ai:codex
fn record_skip(
    live: &Path,
    skip: Skip,
    at: chrono::DateTime<chrono::Utc>,
    err: &mut dyn Write,
) -> Result<TickOutcome> {
    match skip {
        Skip::InFlight(_) => return Ok(TickOutcome::Skipped(skip)),
        Skip::Unchanged => {
            clear_streak(live, SKIP_FILE)?;
            return Ok(TickOutcome::Skipped(skip));
        }
        _ => {}
    }
    let path = live.join(SKIP_FILE);
    let previous = match std::fs::read(&path) {
        Ok(bytes) => match serde_json::from_slice::<SkipStreak>(&bytes) {
            Ok(streak) => Some(streak),
            Err(_) => {
                let _ = writeln!(err, "invalid {SKIP_FILE}; restarting the skip clock");
                None
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    let streak = match previous {
        Some(mut s) if s.reason == skip.reason() => {
            if s.reported || at - s.first <= chrono::Duration::hours(24) {
                return Ok(TickOutcome::Skipped(skip));
            }
            s.reported = true;
            s
        }
        _ => SkipStreak {
            reason: skip.reason().into(),
            first: at,
            reported: false,
        },
    };
    aida_core::fs_atomic::write_atomic(&path, serde_json::to_vec(&streak)?)?;
    if streak.reported {
        // CronJobFailed carries only the last stderr line.
        let age = at - streak.first;
        let detail = skip.detail().replace(['\r', '\n'], " ");
        let message = format!(
            "dev-autopromote skipped {} for {}h ({}s): {detail}",
            streak.reason,
            age.num_hours(),
            age.num_seconds()
        );
        return Err(report_failure(&message, err));
    }
    Ok(TickOutcome::Skipped(skip))
}

// trace:BUG-3114 | ai:codex
const MAIN_REF: &str = "refs/remotes/origin/main";
const BUSY_FILE: &str = "autopromote-inflight.json";

#[derive(Default, Serialize, Deserialize)]
struct BusyStreak {
    first: DateTime<Utc>,
    count: u64,
    live_sha: String,
    reported: bool,
}

fn record_busy(live: &Path, log: &Path, tip: Result<String>, at: DateTime<Utc>) -> Result<()> {
    let sha = read_promotion_meta(live).map(|m| m.sha).unwrap_or_default();
    if let Ok(tip) = tip {
        // The scan found no green commit, or the one it chose is live already.
        let done = |s: GreenScan| s.tip == tip && s.newest_green.is_none_or(|green| green == sha);
        let known = read_scan(live).filter(|s| s.unavailable.is_none());
        if sha == tip || known.is_some_and(done) {
            return clear_streak(live, BUSY_FILE);
        }
    }
    let path = live.join(BUSY_FILE);
    let previous: Option<BusyStreak> = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    if previous.is_none() && path.exists() {
        eprintln!("invalid {BUSY_FILE}; restarting the skip clock");
    }
    let current = previous.filter(|s| s.live_sha == sha);
    let mut streak = current.unwrap_or(BusyStreak {
        first: at,
        live_sha: sha,
        ..Default::default()
    });
    streak.count = streak.count.saturating_add(1);
    let report = !streak.reported && at - streak.first > chrono::Duration::hours(24);
    streak.reported |= report;
    aida_core::fs_atomic::write_atomic(&path, serde_json::to_vec(&streak)?)?;
    if report {
        let message = format!(
            "dev-autopromote skipped {} times in-flight over {}h. Another builder holds \
             the checkout's build lock at every run. Move one of the two schedules.",
            streak.count,
            (at - streak.first).num_hours()
        );
        if let Err(e) = append_line(log, &message) {
            eprintln!("warning: could not write {}: {e:#}", log.display());
        }
        return Err(report_failure(&message, &mut std::io::stderr()));
    }
    Ok(())
}

/// One scheduled tick. Never builds: it decides, fast-forwards and
/// launches the detached child. `deadline` ends the tick's budget; the
/// fast-forward starts only with [`FF_RESERVE`] of it left.
pub(crate) fn run_tick(
    layout: &DevLayout,
    paths: &Paths,
    steps: &mut dyn AutopromoteSteps,
    deadline: Instant,
) -> Result<TickOutcome> {
    let repo = &layout.repo;
    let live = &layout.live_dir;
    // trace:BUG-3104 | ai:codex
    let first = live_source_skip(layout);
    if let Some(skip @ Skip::NotLiveSource(_)) = first {
        return Ok(TickOutcome::Skipped(skip));
    }
    steps.before_lock();
    let lock = match (try_lock(live, Duration::ZERO), first) {
        (Err(_), Some(skip)) => return Ok(TickOutcome::Skipped(skip)),
        (result, _) => result?,
    };
    let Some(lock) = lock else {
        return Ok(TickOutcome::Skipped(Skip::InFlight(
            "another tick or build holds the autopromote lock".into(),
        )));
    };
    let at = steps.tick_time();
    let skipped = |s| record_skip(live, s, at, &mut std::io::stderr());
    match live_source_skip(layout) {
        Some(skip @ Skip::NotLiveSource(_)) => return Ok(TickOutcome::Skipped(skip)),
        Some(skip) => return skipped(skip),
        None => {}
    }
    if let Some(outcome) = settle_previous(live, steps, at)? {
        return Ok(outcome);
    }
    let build_lock = if repo.join(".git").is_dir() {
        let Some(lock) = crate::dev_build::try_checkout_build_lock(repo)? else {
            let tip = steps.rev_parse(repo, MAIN_REF);
            record_busy(live, &paths.log, tip, at)?;
            return skipped(Skip::InFlight("build in progress in this checkout".into()));
        };
        Some(lock)
    } else {
        // The host cron only accepts a checkout with an in-tree Git directory.
        None
    };
    clear_streak(live, BUSY_FILE)?;
    let checkout = match steps.probe(repo) {
        Ok(c) => c,
        Err(e) => return skipped(Skip::Dirty(format!("could not read the checkout: {e:#}"))),
    };
    if let Some(skip) = checkout_skip(&checkout) {
        return skipped(skip);
    }
    // Every read-only step starts only when its own bound still fits in the
    // budget, so a slow network ends as an honest out-of-time skip rather
    // than a scheduler kill routed as a failed build.
    // trace:STORY-1689 | ai:claude
    if let Some(skip) = steps.budget_skip(deadline, FETCH_TIMEOUT, "fetch origin/main") {
        return skipped(skip);
    }
    // trace:BUG-3144 | ai:codex
    let mut fetch = steps.fetch(repo);
    let delay = Duration::from_secs(5);
    if fetch.is_err()
        && steps
            .budget_skip(deadline, delay + FETCH_TIMEOUT, "retry fetch")
            .is_none()
    {
        steps.retry_wait("fetch main", delay);
        fetch = steps.fetch(repo);
    }
    if let Err(e) = fetch {
        let mut scan = read_scan(live).unwrap_or_default();
        scan.unavailable = Some(Unavailable::Fetch(at.to_rfc3339()));
        save_scan(live, &scan);
        return skipped(Skip::FetchFailed(format!("{e:#}")));
    }
    let target = match steps.rev_parse(repo, MAIN_REF) {
        Ok(sha) => sha,
        Err(e) => return skipped(Skip::FetchFailed(format!("no origin/main: {e:#}"))),
    };
    let live_meta = read_promotion_meta(live);
    let live_sha = live_meta
        .as_ref()
        .map(|m| m.sha.clone())
        .unwrap_or_default();
    // trace:STORY-3148 | ai:claude — a provisional head is not on main's line.
    let marker = live_meta.and_then(|m| m.provisional);
    if marker.is_none() && !live_sha.is_empty() && live_sha == target {
        if let Some(mut scan) = read_scan(live).filter(|s| s.unavailable.is_some()) {
            scan.unavailable = None;
            if scan.at.is_empty() {
                clear_streak(live, SCAN_FILE)?;
            } else {
                save_scan(live, &scan);
            }
        }
        return skipped(Skip::Unchanged);
    }
    if let Some(skip) = steps.budget_skip(
        deadline,
        REV_PARSE_TIMEOUT + IS_ANCESTOR_TIMEOUT,
        "check the fast-forward",
    ) {
        return skipped(skip);
    }
    let head = match steps.rev_parse(repo, "HEAD") {
        Ok(sha) => sha,
        Err(e) => return skipped(Skip::NonFf(format!("could not read HEAD: {e:#}"))),
    };
    match steps.is_ancestor(repo, &head, &target) {
        Ok(true) => {}
        Ok(false) => {
            return skipped(Skip::NonFf(format!(
                "HEAD {head} is not an ancestor of origin/main {target}"
            )))
        }
        Err(e) => return skipped(Skip::NonFf(format!("{e:#}"))),
    }
    // trace:BUG-2687 | ai:claude — the newest green commit, not the tip.
    let failed = read_state(live).filter(|p| p.phase == Phase::Failed);
    let walk = match newest_green(
        repo,
        steps,
        &target,
        if marker.is_some() { "" } else { &live_sha },
        &head,
        failed.as_ref(),
        deadline,
    ) {
        Ok(walk) => walk,
        Err(skip) => return skipped(skip),
    };
    let scan = GreenScan {
        at: at.to_rfc3339(),
        tip: target.clone(),
        newest_green: walk.chosen.clone(),
        passed_over: walk.passed_lines(),
        unavailable: (walk.unanswered && walk.chosen.is_none())
            .then(|| Unavailable::Forge(at.to_rfc3339())),
    };
    save_scan(live, &scan);
    let Some(chosen) = walk.chosen.clone() else {
        return skipped(walk.no_green_skip());
    };
    // The search may have used up the time: every step below starts only when
    // its own bound still fits, like the steps before the search.
    // trace:BUG-3144 | ai:claude
    let no_time = |steps: &mut dyn AutopromoteSteps, need| {
        steps.budget_skip(deadline, need, "check the newest green commit")
    };
    // trace:STORY-3148 | ai:claude — hold, or replace through this same path.
    let mut notice = None;
    if let Some(m) = &marker {
        // trace:BUG-3144 | ai:claude
        if let Some(skip) = no_time(steps, IS_ANCESTOR_TIMEOUT) {
            return skipped(skip);
        }
        // An unanswered check is not landed: the TTL still applies. Main
        // lands by squash or train merge, so the head itself is rarely an
        // ancestor; its change being on main counts too.
        // trace:STORY-3148 | ai:claude
        let mut landed = steps.is_ancestor(repo, &m.head, &chosen).unwrap_or(false);
        if !landed {
            // It asks Git twice. trace:BUG-3144 | ai:claude
            if let Some(skip) = no_time(steps, IS_ANCESTOR_TIMEOUT + REV_PARSE_TIMEOUT) {
                return skipped(skip);
            }
            landed = steps
                .change_contained(repo, &m.head, &chosen)
                .unwrap_or(false);
        }
        match provisional_verdict(m, landed, at) {
            Ok(why) => notice = Some(why),
            Err(hold) => return skipped(Skip::Provisional(hold)),
        }
    }
    // Never a downgrade: the chosen commit must contain the live one.
    let live_asked = !live_sha.is_empty() && marker.is_none();
    if live_asked {
        if let Some(skip) = no_time(steps, IS_ANCESTOR_TIMEOUT) {
            return skipped(skip);
        }
        match steps.is_ancestor(repo, &live_sha, &chosen) {
            Ok(true) => {}
            Ok(false) => {
                return skipped(Skip::NotNewer(format!(
                    "the newest green commit {chosen} does not contain the live binary's \
                     commit {live_sha}"
                )))
            }
            Err(e) => return skipped(Skip::NonFf(format!("{e:#}"))),
        }
    }
    // The same question is not asked twice. trace:BUG-3144 | ai:claude
    if chosen != head && !(live_asked && head == live_sha) {
        if let Some(skip) = no_time(steps, IS_ANCESTOR_TIMEOUT) {
            return skipped(skip);
        }
        match steps.is_ancestor(repo, &head, &chosen) {
            Ok(true) => {}
            Ok(false) => {
                return skipped(Skip::NonFf(format!(
                    "HEAD {head} cannot fast-forward to the newest green commit {chosen}"
                )))
            }
            Err(e) => return skipped(Skip::NonFf(format!("{e:#}"))),
        }
    }
    let passed_over = walk.passed_lines();
    let target = chosen;
    if let Some(skip) = no_time(steps, FF_RESERVE) {
        return skipped(skip);
    }
    if let Err(e) = steps.wave_guard(repo, &layout.live("aida")) {
        return skipped(Skip::WavePinned(format!("{e:#}")));
    }
    // C1: re-probe under the same lock right before touching the checkout.
    match steps.probe(repo) {
        Ok(again) => {
            if let Some(skip) = checkout_skip(&again) {
                return skipped(skip);
            }
        }
        Err(e) => return skipped(Skip::Dirty(format!("could not read the checkout: {e:#}"))),
    }
    if let Some(skip) = steps.budget_skip(deadline, FF_RESERVE, "fast-forward and launch") {
        return skipped(skip);
    }
    if let Err(e) = steps.ff_only(repo, &target) {
        return skipped(Skip::NonFf(format!("fast-forward refused: {e:#}")));
    }
    let log = paths.build_logs.join(format!(
        "{}-{}.log",
        at.format("%Y%m%dT%H%M%SZ"),
        &target[..target.len().min(12)]
    ));
    let mut state = State {
        sha: target.clone(),
        phase: Phase::Running,
        pid: None,
        log: log.display().to_string(),
        reported: false,
        at: at.to_rfc3339(),
        error: None,
    };
    write_state(live, &state)?;
    match steps.spawn_child(repo, &target, &log) {
        Ok((pid, how)) => {
            let how = match notice {
                Some(n) => format!("{how}; {n}"),
                None => how,
            };
            if pid.is_some() {
                // The child may already have claimed the record; only fill
                // in a pid it has not written yet.
                if read_state(live).is_some_and(|s| s.phase == Phase::Running && s.pid.is_none()) {
                    state.pid = pid;
                    write_state(live, &state)?;
                }
            }
            // trace:BUG-3104 | ai:codex
            clear_streak(live, SKIP_FILE)?;
            // The child takes the state lock before the checkout lock.
            drop(build_lock);
            drop(lock);
            Ok(TickOutcome::Launched {
                sha: target,
                how,
                passed_over,
            })
        }
        Err(e) => {
            state.phase = Phase::Failed;
            state.error = Some(format!("the build could not be launched: {e:#}"));
            write_state(live, &state)?;
            // Report it now rather than on the next tick.
            settle_previous(live, steps, at)
                .map(|o| o.unwrap_or(TickOutcome::Skipped(Skip::FailedSha(target))))
        }
    }
}

/// Walk origin/main's first-parent line from `tip`, newest first, for the
/// newest commit whose CI is green. The walk ends at the live binary's
/// commit (nothing older is newer than live), after HEAD (nothing older can
/// be fast-forwarded to), at a commit whose build failed or was rolled back
/// (not retried until origin/main moves past it), or after
/// [`GREEN_SEARCH`] commits. Red, pending, missing and unreadable CI all
/// count as not green. `Err` is a skip before any commit could be judged.
// trace:BUG-2687 | ai:claude
pub(crate) fn newest_green(
    repo: &Path,
    steps: &mut dyn AutopromoteSteps,
    tip: &str,
    live_sha: &str,
    head: &str,
    failed: Option<&State>,
    deadline: Instant,
) -> std::result::Result<GreenWalk, Skip> {
    let line = steps
        .first_parent(repo, tip, GREEN_SEARCH)
        .map_err(|e| Skip::CiUnknown(format!("could not list origin/main's history: {e:#}")))?;
    let mut walk = GreenWalk {
        chosen: None,
        passed_over: Vec::new(),
        stopped: None,
        exhausted: false,
        unanswered: false,
    };
    // trace:BUG-3144 | ai:codex
    let mut unanswered = None;
    let mut multiple = false;
    let same = |a: &str, b: &str| !a.is_empty() && a.eq_ignore_ascii_case(b);
    let mut reached_end = false;
    for sha in line.iter().take(GREEN_SEARCH) {
        if same(live_sha, sha) {
            reached_end = true;
            break;
        }
        if let Some(f) = failed.filter(|f| same(&f.sha, sha)) {
            walk.stopped = Some(Skip::FailedSha(
                if f.error.as_deref() == Some(ROLLED_BACK_ERROR) {
                    format!("{ROLLED_BACK_ERROR} ({sha}); waiting for origin/main to move past it")
                } else {
                    format!("the build of {sha} already failed; waiting for origin/main to move past it")
                },
            ));
            reached_end = true;
            break;
        }
        if let Some(skip) = steps.budget_skip(deadline, CI_READ_RESERVE, "read CI") {
            if walk.passed_over.is_empty() {
                return Err(skip);
            }
            walk.stopped = Some(skip);
            reached_end = true;
            break;
        }
        let ci = steps.commit_ci(repo, sha);
        if ci.as_ref().is_err_and(|e| e.is::<NoAnswer>()) {
            multiple = unanswered.is_some();
            unanswered.get_or_insert((sha, walk.passed_over.len()));
        }
        match ci_skip(sha, ci) {
            None => {
                walk.chosen = Some(sha.clone());
                reached_end = true;
                break;
            }
            Some(skip) => walk.passed_over.push(skip),
        }
        if same(head, sha) {
            reached_end = true;
            break;
        }
    }
    walk.exhausted = !reached_end && line.len() >= GREEN_SEARCH;
    // trace:BUG-3144 | ai:codex
    if let (None, Some((sha, index))) = (&walk.chosen, unanswered) {
        walk.unanswered = true;
        for delay in [5, 15].map(Duration::from_secs) {
            let need = delay + Duration::from_secs(10);
            if steps.budget_skip(deadline, need, "retry CI").is_some() {
                break;
            }
            steps.retry_wait(sha, delay);
            let end = deadline.min(Instant::now() + steps.remaining(deadline));
            let ci = crate::forge::with_commit_ci_deadline(end, || steps.commit_ci(repo, sha));
            if ci.as_ref().is_err_and(|e| e.is::<NoAnswer>()) {
                continue;
            }
            walk.unanswered = multiple;
            if let Some(skip) = ci_skip(sha, ci) {
                walk.passed_over[index] = skip;
            } else {
                walk.chosen = Some(sha.clone());
                walk.passed_over.drain(index..);
            }
            break;
        }
    }
    Ok(walk)
}

/// The detached child: build and promote `sha` through the unchanged
/// pipeline, recording the result for the next tick.
pub(crate) fn run_child(
    layout: &DevLayout,
    sha: &str,
    pid: u32,
    build_steps: &mut dyn BuildSteps,
    out: &mut dyn Write,
) -> Result<BuildOutcome> {
    let live = &layout.live_dir;
    let lock = try_lock(live, CHILD_LOCK_WAIT)?
        .context("the autopromote lock is held; another build is running")?;
    let mut state = read_state(live)
        .filter(|s| s.sha == sha && s.phase == Phase::Running)
        .with_context(|| {
            format!(
                "no launched build of {sha} is recorded in {}; nothing was built",
                live.join(STATE_FILE).display()
            )
        })?;
    state.pid = Some(pid);
    write_state(live, &state)?;
    let result = (|| -> Result<BuildOutcome> {
        let _build_lock = if layout.repo.join(".git").is_dir() {
            let lock = crate::dev_build::try_checkout_build_lock(&layout.repo)?;
            Some(lock.ok_or_else(|| {
                crate::dev_build::PromotionRefused("build in progress in this checkout".into())
            })?)
        } else {
            None
        };
        let head = build_steps.probe(&layout.repo)?.head.unwrap_or_default();
        if head != sha {
            return Err(crate::dev_build::PromotionRefused(format!(
                "HEAD moved to {head} before the build of {sha} started"
            ))
            .into());
        }
        let opts = DevBuildOptions {
            autopromote_target: Some(sha.to_owned()),
            // trace:BUG-2687 | ai:claude
            green_commit: Some(sha.to_owned()),
            ..DevBuildOptions::default()
        };
        run_dev_build(layout, &opts, build_steps, out)
    })();
    state.at = now().to_rfc3339();
    match &result {
        Ok(_) => {
            state.phase = Phase::Promoted;
            state.error = None;
        }
        Err(e) => {
            // trace:STORY-1689 | ai:claude
            state.phase = if is_refusal(e) {
                Phase::Refused
            } else {
                Phase::Failed
            };
            state.reported = false;
            state.error = Some(format!("{e:#}").lines().next().unwrap_or("").to_string());
        }
    }
    write_state(live, &state)?;
    drop(lock);
    result
}

/// The pipeline refused to promote. The next tick can retry the same SHA.
// trace:STORY-1689 | ai:claude
pub(crate) fn is_refusal(e: &anyhow::Error) -> bool {
    e.downcast_ref::<crate::dev_build::PromotionRefused>()
        .is_some()
}

/// Append `line` to the autopromote log. A skip is written only when its
/// reason differs from the last line's; `unchanged` and `not-live-source`
/// never are.
pub(crate) fn log_outcome(tries: &str, log: &Path, outcome: &TickOutcome) -> Result<()> {
    let (token, line) = match outcome {
        // Keep both forms of not-live-source out of the log.
        TickOutcome::Skipped(Skip::Unchanged | Skip::NotLiveSource(_) | Skip::NoSource(_)) => {
            return Ok(())
        }
        TickOutcome::Skipped(skip) => (
            format!("skip {}", skip.reason()),
            format!("skip {}: {}", skip.reason(), skip.detail()),
        ),
        TickOutcome::Launched {
            sha,
            how,
            passed_over,
        } => ("launch".into(), launch_line(sha, how, passed_over)),
        TickOutcome::Failure { sha, .. } => ("failed".into(), format!("failed {sha}")),
    };
    if matches!(outcome, TickOutcome::Skipped(_)) {
        let last = std::fs::read_to_string(log)
            .ok()
            .and_then(|b| b.lines().last().map(str::to_string))
            .unwrap_or_default();
        if last
            .split_once(' ')
            .is_some_and(|(_, rest)| rest.starts_with(&format!("{token}:")))
        {
            return Ok(());
        }
    }
    append_line(log, &format!("{line}{tries}"))
}

/// PURE: the launch report: the chosen SHA, then the newer SHAs passed over
/// and why. trace:BUG-2687 | ai:claude
pub(crate) fn launch_line(sha: &str, how: &str, passed_over: &[String]) -> String {
    if passed_over.is_empty() {
        format!("launch {sha}: {how}")
    } else {
        format!(
            "launch {sha}: {how}; newer commits passed over: {}",
            passed_over.join("; ")
        )
    }
}

fn append_line(log: &Path, line: &str) -> Result<()> {
    if let Some(parent) = log.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .with_context(|| format!("opening {}", log.display()))?;
    writeln!(file, "{} {line}", now().to_rfc3339())?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Production steps
// ---------------------------------------------------------------------------

/// The production [`AutopromoteSteps`].
#[derive(Default)]
pub(crate) struct RealAutopromoteSteps(std::collections::BTreeMap<String, usize>);

fn git(repo: &Path) -> std::process::Command {
    let mut cmd = aida_core::git_ops::host_git_command(repo);
    cmd.env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    cmd
}

fn git_ok(cmd: std::process::Command, what: &str, timeout: Duration) -> Result<String> {
    use crate::BoundedCommandOutput::*;
    let out = match crate::command_output_with_timeout_detail(cmd, timeout) {
        Completed(out) => out,
        SpawnFailed => bail!("`{what}` could not start"),
        TimedOut => return Err(anyhow::anyhow!("`{what}`").context(std::io::ErrorKind::TimedOut)),
    };
    if !out.status.success() {
        bail!(
            "`{what}` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

impl AutopromoteSteps for RealAutopromoteSteps {
    fn retry_wait(&mut self, what: &str, delay: Duration) {
        *self.0.entry(what.into()).or_insert(1) += 1;
        std::thread::sleep(delay);
    }

    fn probe(&mut self, repo: &Path) -> Result<CheckoutState> {
        probe_checkout(repo)
    }

    fn fetch(&mut self, repo: &Path) -> Result<()> {
        let mut cmd = git(repo);
        cmd.args(["fetch", "--quiet", "origin", "main"]);
        git_ok(cmd, "git fetch origin main", FETCH_TIMEOUT).map(|_| ())
    }

    fn rev_parse(&mut self, repo: &Path, rev: &str) -> Result<String> {
        let mut cmd = git(repo);
        cmd.args(["rev-parse", "--verify", "-q", &format!("{rev}^{{commit}}")]);
        let sha = git_ok(cmd, "git rev-parse", REV_PARSE_TIMEOUT)?;
        anyhow::ensure!(
            crate::git_arg_guard::is_hex_sha(&sha),
            "`{rev}` did not resolve to a commit"
        );
        Ok(sha)
    }

    fn first_parent(&mut self, repo: &Path, tip: &str, max: usize) -> Result<Vec<String>> {
        anyhow::ensure!(
            crate::git_arg_guard::is_hex_sha(tip),
            "`{tip}` is not a commit SHA"
        );
        let mut cmd = git(repo);
        cmd.args([
            "rev-list",
            "--first-parent",
            &format!("--max-count={max}"),
            tip,
            "--",
        ]);
        let out = git_ok(cmd, "git rev-list --first-parent", REV_PARSE_TIMEOUT)?;
        let line: Vec<String> = out.lines().map(|l| l.trim().to_string()).collect();
        anyhow::ensure!(
            line.iter().all(|s| crate::git_arg_guard::is_hex_sha(s)),
            "`git rev-list` listed something that is not a commit"
        );
        Ok(line)
    }

    fn is_ancestor(&mut self, repo: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
        let mut cmd = git(repo);
        cmd.args(["merge-base", "--is-ancestor", ancestor, descendant]);
        let out = crate::command_output_with_timeout(cmd, IS_ANCESTOR_TIMEOUT)
            .context("`git merge-base --is-ancestor` timed out")?;
        match out.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => bail!(
                "`git merge-base --is-ancestor` failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        }
    }

    // trace:STORY-3148 | ai:claude
    fn change_contained(&mut self, repo: &Path, head: &str, into: &str) -> Result<bool> {
        anyhow::ensure!(
            [head, into]
                .iter()
                .all(|s| crate::git_arg_guard::is_hex_sha(s)),
            "the containment check needs commit SHAs"
        );
        let mut cmd = git(repo);
        cmd.args(["merge-tree", "--write-tree", "--no-messages", into, head]);
        let out = crate::command_output_with_timeout(cmd, IS_ANCESTOR_TIMEOUT)
            .context("`git merge-tree` timed out")?;
        match out.status.code() {
            Some(0) => {}
            // Conflicts: main does not hold this change as it stands.
            Some(1) => return Ok(false),
            _ => bail!(
                "`git merge-tree` failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        }
        let merged = String::from_utf8_lossy(&out.stdout);
        let merged = merged.lines().next().unwrap_or("").trim();
        let mut cmd = git(repo);
        cmd.args(["rev-parse", "--verify", "-q", &format!("{into}^{{tree}}")]);
        let tree = git_ok(cmd, "git rev-parse", REV_PARSE_TIMEOUT)?;
        Ok(crate::git_arg_guard::is_hex_sha(merged) && merged == tree)
    }

    fn commit_ci(&mut self, repo: &Path, sha: &str) -> Result<crate::forge::CommitCi> {
        let forge = crate::forge::forge_for(repo);
        judged_ci(
            forge.kind(),
            crate::review_watch::required_checks(repo),
            forge.commit_checks(sha),
        )
    }

    fn wave_guard(&mut self, repo: &Path, binary: &Path) -> Result<()> {
        crate::dev_cmd::guard_binary_change(repo, binary, false)
    }

    fn ff_only(&mut self, repo: &Path, sha: &str) -> Result<()> {
        let mut cmd = git(repo);
        cmd.args(["merge", "--ff-only", "--quiet", sha]);
        git_ok(cmd, "git merge --ff-only", FF_TIMEOUT).map(|_| ())
    }

    fn spawn_child(&mut self, repo: &Path, sha: &str, log: &Path) -> Result<(Option<u32>, String)> {
        spawn_child_real(repo, sha, log)
    }

    fn pid_alive(&mut self, pid: u32) -> bool {
        aida_core::liveness::pid_is_alive(pid)
    }
}

/// The child argv after the executable.
pub(crate) fn child_argv(sha: &str) -> Vec<String> {
    ["dev", "build", "--autopromote-child", sha]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

/// Launch the child in its own transient `systemd-run --user` unit when this
/// tick runs under the systemd driver (so the tick unit's stop and timeout
/// never reach it), else detached in a new session.
fn spawn_child_real(repo: &Path, sha: &str, log: &Path) -> Result<(Option<u32>, String)> {
    use crate::schedule_driver::{
        expands_in_unit, launch_transient_unit, repo_hash8, DriverHost, RealDriverHost, RunFailure,
        WaveLimits, WaveUnitSpec,
    };
    if let Some(parent) = log.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let exe = crate::aida_exe_path();
    let argv = child_argv(sha);
    let repo_s = repo.display().to_string();
    let exe_s = exe.display().to_string();
    let log_s = log.display().to_string();
    let path_env = std::env::var("PATH").unwrap_or_default();
    let mut host = RealDriverHost;
    let under_systemd = std::env::var("AIDA_SCHEDULE_INVOKER").ok().as_deref() == Some("systemd");
    let mut fallback = None;
    if under_systemd
        && host.systemd_supported()
        && ![&repo_s, &exe_s, &log_s, &path_env]
            .iter()
            .any(|v| expands_in_unit(v))
    {
        let unit = format!(
            "aida-dev-autopromote-{}-{}.service",
            repo_hash8(&repo_s),
            now().format("%Y%m%d-%H%M%S")
        );
        let set_env = crate::shift::wave_unit_set_env(&path_env);
        let unset_env = crate::shift::wave_unit_unset_env();
        let limits = WaveLimits::default();
        // trace:STORY-1689 | ai:claude — the shared launch (TASK-1510).
        let spec = WaveUnitSpec {
            unit: &unit,
            repo: &repo_s,
            exe: &exe_s,
            log: &log_s,
            description: &format!("AIDA live-binary build of {sha}"),
            runtime_max_secs: BUILD_RUNTIME_MAX_SECS,
            limits: &limits,
            set_env: &set_env,
            unset_env: &unset_env,
            argv: &argv,
        };
        match launch_transient_unit(&mut host, &spec) {
            Ok(()) => return Ok((None, format!("unit {unit}"))),
            Err(RunFailure::NotStarted(why)) => fallback = Some(why),
            // It may have started: never launch a second copy. The child
            // claims the record; an unclaimed one expires as a failure.
            Err(RunFailure::Ambiguous(why) | RunFailure::Exists(why)) => {
                return Ok((None, format!("unit {unit} (start unconfirmed: {why})")))
            }
        }
    }
    let mut cmd = crate::shift::wave_command(&exe, &argv, repo, log)?;
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    let child = cmd.spawn().context("could not launch the build")?;
    let how = match fallback {
        Some(why) => format!("detached pid {} ({why})", child.id()),
        None => format!("detached pid {}", child.id()),
    };
    Ok((Some(child.id()), how))
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// `aida dev build --if-main-green`.
pub(crate) fn handle_if_main_green() -> Result<()> {
    let repo = crate::dev_build::resolve_build_repo()?;
    let layout = DevLayout::for_repo(&repo)?;
    let paths = Paths::default_paths()?;
    let deadline = Instant::now() + TICK_BUDGET;
    let mut steps = RealAutopromoteSteps::default();
    let outcome = run_tick(&layout, &paths, &mut steps, deadline)?;
    let mut tries = String::new();
    for (what, n) in steps.0 {
        println!("{what}: {n} tries");
        tries.push_str(&format!(" ({what}: {n} tries)"));
    }
    if let Err(e) = log_outcome(&tries, &paths.log, &outcome) {
        eprintln!("warning: could not write {}: {e:#}", paths.log.display());
    }
    match outcome {
        TickOutcome::Skipped(Skip::Unchanged) => Ok(()),
        TickOutcome::Skipped(skip) => {
            println!("skip {}: {}", skip.reason(), skip.detail());
            Ok(())
        }
        TickOutcome::Launched {
            sha,
            how,
            passed_over,
        } => {
            println!("launched the build of {sha} ({how})");
            // trace:BUG-2687 | ai:claude
            for line in passed_over {
                println!("  passed over: {line}");
            }
            Ok(())
        }
        TickOutcome::Failure { message, .. } => {
            Err(report_failure(&message, &mut std::io::stderr()))
        }
    }
}

/// Write a failure's `message` to `err` and return the error that exits
/// non-zero without printing it again. The scheduler pipes the job's stdout,
/// which puts the error renderer in agent mode (stdout), while the routed
/// `CronJobFailed` carries only the last stderr line: the commit, log path
/// and tail must land on stderr whatever the output mode.
// trace:STORY-1689 | ai:claude
pub(crate) fn report_failure(message: &str, err: &mut dyn Write) -> anyhow::Error {
    let _ = writeln!(err, "{message}");
    let _ = err.flush();
    crate::TypedPayloadEmitted.into()
}

/// `aida dev build --autopromote-child <sha>` (hidden; launched by a tick).
pub(crate) fn handle_child(sha: &str) -> Result<()> {
    anyhow::ensure!(
        crate::git_arg_guard::is_hex_sha(sha),
        "--autopromote-child needs a commit SHA"
    );
    let repo = crate::dev_build::resolve_build_repo()?;
    let layout = DevLayout::for_repo(&repo)?;
    let paths = Paths::default_paths()?;
    let mut stdout = std::io::stdout();
    let result = run_child(
        &layout,
        sha,
        std::process::id(),
        &mut RealSteps,
        &mut stdout,
    );
    let line = match &result {
        Ok(BuildOutcome::AlreadyPromoted) => {
            format!("{sha} already promoted by a concurrent build")
        }
        Ok(_) => format!("promoted {sha}"),
        Err(e) if is_refusal(e) => format!(
            "refused {sha}: {}",
            format!("{e:#}").lines().next().unwrap_or("")
        ),
        Err(e) => format!(
            "build-failed {sha}: {}",
            format!("{e:#}").lines().next().unwrap_or("")
        ),
    };
    if let Err(e) = append_line(&paths.log, &line) {
        eprintln!("warning: could not write {}: {e:#}", paths.log.display());
    }
    child_exit(result.map(|_| ()))
}

/// The child's exit: a refusal is recorded (state and log) and retried by
/// the next tick, not a failure, so its unit must not end `failed`.
// trace:STORY-1689 | ai:claude
pub(crate) fn child_exit(result: Result<()>) -> Result<()> {
    match result {
        Err(e) if is_refusal(&e) => {
            eprintln!("{e:#}");
            Ok(())
        }
        other => other,
    }
}

#[cfg(test)]
#[path = "tests/story_1689_dev_autopromote_tests.rs"]
mod tests;
