//! STORY-1405: the "review in progress" marker.
//!
//! A per-PR file at the MAIN clone's `.aida/review-in-progress/PR-<N>` that a
//! reviewer writes when it STARTS on a PR and that is removed when its verdict
//! is recorded. Every merge surface (`aida pr ship`, the drain's merge phase)
//! consults it right before merging, and `aida awaiting` annotates a mergeable
//! PR that carries one — so a merge can no longer land seconds before the
//! verdict that would have refused it.
//!
//! Three states for a PR (STORY-1405 criterion 4): no marker and no verdict
//! ("no opinion"), a live marker ("under review"), a recorded refusing verdict
//! ("reviewed and refused" — the existing `merge_hold`, not this module).
//!
//! Keyed on PR number AND head sha: a marker for an older head does not block
//! a merge of the current head (that review is not about what would merge).
//! A marker with no recorded head is treated as covering every head — an
//! unknown head fails closed.
//!
//! Expiry (criterion 2): a marker written by a process that holds it for the
//! whole review (the drain's reviewer phase, `aida review <SPEC>`) records its
//! pid, and dies with it — a DEAD pid on this host expires it at once. Every
//! marker also carries a TTL backstop: 2h for pid-backed markers (a pid can be
//! reused), 30m (overridable) for an explicit `aida review claim`, which has no
//! process to watch. An expired marker is removed on read and the merger is
//! told so. During ownership-store discovery/read failures, pid-backed markers
//! fail closed even after process death or TTL expiry: repair the store or use
//! `aida review claim --release` to clear the marker explicitly.
//!
//! Cost (criterion 7): with no marker present the gate is one `stat` of a
//! local file. Only a LIVE marker costs a forge round-trip, to compare the
//! marker's head against the PR's current head.
// trace:STORY-1405 | ai:claude
// trace:STORY-2325 | ai:codex
// mandate-gate

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// TTL backstop for a marker whose holder process is watched (pid-backed).
pub(crate) const PID_BACKED_TTL_SECS: u64 = 2 * 60 * 60;
/// Default TTL for an explicit `aida review claim` (no process to watch).
pub(crate) const CLAIM_TTL_SECS: u64 = 30 * 60;
/// TASK-1459: hard cap for `aida review claim --ttl-mins` — an explicit claim
/// has no process to watch, so an unbounded TTL could hold a PR "under
/// review" for days after the reviewer walked away. 24h covers a reviewer
/// away for a full day (weekend/timezone) without letting a typo (`--ttl-mins
/// 14400`) or a copy-pasted value in the wrong unit wedge a PR indefinitely.
pub(crate) const MAX_CLAIM_TTL_MINS: u64 = 24 * 60;

/// Clamp a requested `--ttl-mins` to [`MAX_CLAIM_TTL_MINS`], returning the
/// value to use and whether it was clamped (so the caller can note it).
// trace:TASK-1459 | ai:claude
pub(crate) fn clamp_claim_ttl_mins(requested_mins: u64) -> (u64, bool) {
    if requested_mins > MAX_CLAIM_TTL_MINS {
        (MAX_CLAIM_TTL_MINS, true)
    } else {
        (requested_mins, false)
    }
}

/// The review-in-progress marker directory under `root`; other readers
/// (the ownership migration) take it from here.
// trace:STORY-2325 | ai:claude
pub(crate) fn markers_dir(root: &Path) -> PathBuf {
    root.join(".aida").join("review-in-progress")
}

pub(crate) fn marker_path(root: &Path, pr: u64) -> PathBuf {
    markers_dir(root).join(format!("PR-{pr}"))
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// One review-in-progress marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Marker {
    pub pr: u64,
    /// Head the reviewer is looking at; empty = unknown (covers every head).
    pub head_sha: String,
    pub spec: Option<String>,
    /// Who is reviewing (free text: seat / surface).
    pub by: String,
    pub host: String,
    /// Holder pid; `0` = no process to watch (TTL only).
    pub pid: u32,
    /// Kernel start time of `pid`, so a recycled pid does not keep a dead
    /// reviewer's marker alive. `None` on markers written by older binaries
    /// (and on pid-0 claims); liveness then degrades to a bare pid probe.
    // trace:TASK-1750 | ai:claude
    pub pid_start: Option<String>,
    pub started_at: u64,
    /// Subsecond ordering; absent on legacy markers, which remain conservative.
    pub started_at_nanos: Option<u32>,
    pub ttl_secs: u64,
    // trace:BUG-3078 | ai:codex
    pub session: String,
}

impl Marker {
    /// A marker for a review this process runs for its whole duration.
    pub(crate) fn for_this_process(
        pr: u64,
        head_sha: Option<&str>,
        spec: Option<&str>,
        by: &str,
    ) -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Marker {
            pr,
            head_sha: head_sha.unwrap_or("").trim().to_string(),
            spec: spec.map(str::to_string),
            by: by.to_string(),
            host: crate::coordination::hostname(),
            pid: std::process::id(),
            pid_start: aida_core::liveness::process_start_identity(std::process::id()),
            started_at: now.as_secs(),
            started_at_nanos: Some(now.subsec_nanos()),
            ttl_secs: PID_BACKED_TTL_SECS,
            session: String::new(),
        }
    }

    /// Short human description, used by refusals and `aida awaiting`.
    pub(crate) fn describe(&self) -> String {
        let age = now_secs().saturating_sub(self.started_at);
        let head = if self.head_sha.is_empty() {
            "an unrecorded head".to_string()
        } else {
            format!("head {}", self.head_sha.chars().take(9).collect::<String>())
        };
        let left = self.ttl_secs.saturating_sub(age).div_ceil(60);
        let holder = if self.pid == 0 {
            format!("claimed; expires in {left}m")
        } else {
            format!("pid {} on {}; expires in {left}m", self.pid, self.host)
        };
        format!(
            "{} started reviewing {head} {}m ago ({holder})",
            self.by,
            age / 60
        )
    }
}

fn serialize(m: &Marker) -> String {
    format!(
        "pr={}\nhead_sha={}\nspec={}\nby={}\nhost={}\npid={}\npid_start={}\nstarted_at={}\nstarted_at_nanos={}\nttl_secs={}\nsession={}\n",
        m.pr,
        m.head_sha,
        m.spec.as_deref().unwrap_or(""),
        m.by.replace('\n', " "),
        m.host,
        m.pid,
        m.pid_start.as_deref().unwrap_or_default(),
        m.started_at,
        m.started_at_nanos.map(|n| n.to_string()).unwrap_or_default(),
        m.ttl_secs,
        m.session,
    )
}

/// Lenient parse — a garbled field falls back to a value that still expires
/// via the TTL (started_at 0 ⇒ long expired) rather than wedging.
fn parse(pr: u64, body: &str) -> Marker {
    let mut m = Marker {
        pr,
        head_sha: String::new(),
        spec: None,
        by: "a reviewer".to_string(),
        host: String::new(),
        pid: 0,
        pid_start: None,
        started_at: 0,
        started_at_nanos: None,
        ttl_secs: CLAIM_TTL_SECS,
        session: String::new(),
    };
    for line in body.lines() {
        if let Some((k, v)) = line.split_once('=') {
            let v = v.trim();
            match k.trim() {
                "head_sha" => m.head_sha = v.to_string(),
                "spec" if !v.is_empty() => m.spec = Some(v.to_string()),
                "by" if !v.is_empty() => m.by = v.to_string(),
                "host" => m.host = v.to_string(),
                "pid" => m.pid = v.parse().unwrap_or(0),
                "pid_start" if !v.is_empty() => m.pid_start = Some(v.to_string()),
                "started_at" => m.started_at = v.parse().unwrap_or(0),
                "started_at_nanos" => {
                    m.started_at_nanos = v.parse::<u32>().ok().filter(|n| *n < 1_000_000_000)
                }
                "ttl_secs" => m.ttl_secs = v.parse().unwrap_or(CLAIM_TTL_SECS),
                "session" => m.session = v.to_string(),
                _ => {}
            }
        }
    }
    m
}

/// The value of `name` in a marker's text; a second line with it is refused,
/// since `parse` would keep only the last one.
// trace:BUG-2822 trace:BUG-3143 | ai:claude
pub(crate) fn single_field<'a>(body: &'a str, name: &str) -> anyhow::Result<Option<&'a str>> {
    let mut values = body.lines().filter_map(|line| {
        let (key, value) = line.split_once('=')?;
        (key.trim() == name).then(|| value.trim())
    });
    let first = values.next();
    anyhow::ensure!(values.next().is_none(), "duplicate {name} in review marker");
    Ok(first)
}

/// Refuse duplicate review admission only for a conclusive verdict at the
/// exact head. Waiting remains eligible for the fresh review it requires.
// trace:BUG-2530 | ai:codex
pub(crate) fn refuse_conclusive_head(
    root: &Path,
    pr: u64,
    head: Option<&str>,
) -> anyhow::Result<()> {
    if let Some(v) = conclusive_head(root, pr, head) {
        // trace:BUG-2557 | ai:claude
        anyhow::bail!(
            "PR-{pr} already has a {} verdict at this exact head; a duplicate review is unnecessary. \
             If the review contract changed after that verdict, an advisor can admit one fresh \
             review at this head with `--rereview <reason>`",
            v.kind.label()
        );
    }
    Ok(())
}

/// BUG-2557: an advisor admits one fresh review at a head that already
/// carries a conclusive verdict — for when the review contract (the review
/// story's coverage, say) changed after that verdict — instead of pushing an
/// empty commit and paying a full CI run. Recorded on the change's gate
/// ledger with the reason; [`refuse_conclusive_head`] admits a review while
/// the superseded verdict is still the head's newest, so the next recorded
/// verdict ends the admission. `Ok(None)` when the head has no conclusive
/// verdict (nothing to admit; nothing recorded).
// trace:BUG-2557 | ai:claude
pub(crate) fn admit_rereview(
    root: &Path,
    pr: u64,
    head: Option<&str>,
    reason: &str,
    by: &str,
) -> anyhow::Result<Option<&'static str>> {
    let reason = reason.trim();
    anyhow::ensure!(
        !reason.is_empty(),
        "`--rereview` needs a reason (what changed in the review contract after the verdict)"
    );
    let head = head
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "cannot admit a re-review of PR-{pr}: its current head could not be resolved"
            )
        })?;
    let Some(v) = conclusive_head(root, pr, Some(head)) else {
        return Ok(None);
    };
    let recorded_at = v
        .recorded_at
        .clone()
        .filter(|at| !at.trim().is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
            "cannot admit a re-review of PR-{pr}: its {} verdict carries no recording time, so a \
             later verdict could not be told apart from it; push a new commit instead",
            v.kind.label()
        )
        })?;
    let mut event = crate::gate::ledger::GateEvent::new(
        crate::gate::ledger::ChangeKey::pr(pr),
        crate::gate::ledger::EventBody::RereviewAdmitted {
            reason: reason.to_string(),
            by: by.to_string(),
            superseded_verdict: v.kind.label().to_string(),
            superseded_recorded_at: recorded_at,
        },
    );
    event.head = Some(head.to_string());
    crate::gate::ledger::record_event(root, event).map_err(|e| {
        anyhow::anyhow!(
            "could not record the re-review admission for PR-{pr} on the gate ledger: {e}"
        )
    })?;
    Ok(Some(v.kind.label()))
}

/// Has an advisor admitted a fresh review at `head` that supersedes `v`?
// trace:BUG-2557 | ai:claude
fn rereview_admitted(
    root: &Path,
    pr: u64,
    head: &str,
    v: &super::review_verdict::RecordedVerdict,
) -> bool {
    let Some(recorded_at) = v.recorded_at.as_deref().filter(|at| !at.trim().is_empty()) else {
        return false;
    };
    let Ok(store) = crate::gate::ledger::store_root(root) else {
        return false;
    };
    crate::gate::ledger::project::events(&store, crate::gate::ledger::ChangeKey::pr(pr))
        .iter()
        .any(|e| match &e.body {
            crate::gate::ledger::EventBody::RereviewAdmitted {
                superseded_verdict,
                superseded_recorded_at,
                ..
            } => {
                e.head
                    .as_deref()
                    .is_some_and(|h| super::review_verdict::same_reviewed_sha(h, head))
                    && superseded_verdict == v.kind.label()
                    && superseded_recorded_at == recorded_at
            }
            _ => false,
        })
}

// trace:BUG-2530 | ai:codex
fn conclusive_head(
    root: &Path,
    pr: u64,
    head: Option<&str>,
) -> Option<super::review_verdict::RecordedVerdict> {
    let head = head.filter(|h| !h.trim().is_empty())?;
    let key = format!("PR-{pr}");
    // Synced evidence has the same precedence as in the merge gates. In
    // particular, a remote refusal must not fall back to a local approval.
    let v = match super::review_publication::current_at_head(root, &[&key], head) {
        Some(remote) => super::review_verdict::parse_recorded_verdict(&remote.body)?,
        None => super::review_verdict::read_verdict_for_sha(root, &key, head)?,
    };
    let conclusive = v.kind.requires_changes()
        || super::review_approval::independent_approval_authorized(
            root,
            &[key],
            v.reviewed_branch.as_deref(),
            &v,
        );
    (v.reviewed_sha.as_deref() == Some(head)
        && conclusive
        && !rereview_admitted(root, pr, head, &v))
    .then_some(v)
}

/// An already-approved head cannot acquire a new blocking review merely
/// because an older launcher wrote a redundant claim. Leave the marker intact;
/// the ordinary approval/hold gates still validate all merge authority.
// trace:BUG-2530 | ai:codex
fn redundant_claim(root: &Path, m: &Marker, head: Option<&str>) -> bool {
    let Some(v) = conclusive_head(root, m.pr, head) else {
        return false;
    };
    m.head_sha == head.unwrap_or_default()
        && v.kind.approves()
        && v.attestation
            .as_ref()
            .is_some_and(|a| a.authorizes(v.reviewed_sha.as_deref(), v.kind))
        // A legacy second identifies an interval, not an instant. Only a
        // verdict strictly before that interval proves a redundant claim.
        && v.recorded_at
            .as_deref()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            .is_some_and(|at| {
                at.timestamp() >= 0 && match m.started_at_nanos {
                    Some(nanos) => (at.timestamp() as u64, at.timestamp_subsec_nanos())
                        < (m.started_at, nanos),
                    None => (at.timestamp() as u64) < m.started_at,
                }
            })
}

// trace:BUG-3078 | ai:codex
fn lock_markers(root: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let deadline = Instant::now() + Duration::from_secs(2);
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NONBLOCK)
        .open(markers_dir(root))?;
    super::kernel_deps::lock_exclusive_until(&file, deadline)?;
    Ok(file)
}

/// Write (or replace) the marker for `m.pr`.
pub(crate) fn write(root: &Path, m: &Marker) -> std::io::Result<PathBuf> {
    let _lock = std::fs::create_dir_all(markers_dir(root))
        .and_then(|()| lock_markers(root))
        .map_err(|e| {
            let message = format!("{}: {e}; try again", markers_dir(root).display());
            std::io::Error::new(e.kind(), message)
        })?;
    let path = marker_path(root, m.pr);
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, serialize(m))?;
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

/// Read the raw marker for `pr`, live or not.
pub(crate) fn read(root: &Path, pr: u64) -> Option<Marker> {
    std::fs::read_to_string(marker_path(root, pr))
        .ok()
        .map(|b| parse(pr, &b))
}

/// Upper bound for a [`read_snapshot`] marker body; a real marker is ~300 B.
pub(crate) const SNAPSHOT_MAX_BYTES: usize = 16 * 1024;

/// Checked single-snapshot marker read for review-watch dispatch admission.
/// The marker is opened ONCE (no symlink follow, non-blocking, regular file
/// owned by this uid, at most [`SNAPSHOT_MAX_BYTES`]) and the returned raw
/// body and parsed [`Marker`] come from that same bytes snapshot, so a
/// concurrent replacement cannot make field validation and parsing disagree,
/// and a FIFO swapped in cannot block the caller. `Ok(None)` only when no
/// marker exists; every other failure is an error so callers fail closed.
// trace:BUG-2822 | ai:claude
pub(crate) fn read_snapshot(root: &Path, pr: u64) -> anyhow::Result<Option<(String, Marker)>> {
    let path = marker_path(root, pr);
    // lstat never opens the path, so it cannot block; only NotFound is benign.
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let bytes = super::dispatch_io::read_bounded_regular_file(&path, SNAPSHOT_MAX_BYTES, false)?;
    let body = String::from_utf8(bytes)?;
    let marker = parse(pr, &body);
    Ok(Some((body, marker)))
}

/// Remove the marker for `pr`. Only absence is a successful no-op.
// trace:BUG-3078 | ai:codex
pub(crate) fn clear(root: &Path, pr: u64) -> std::io::Result<bool> {
    match lock_markers(root).and_then(|_lock| self::clear_locked(root, pr)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn clear_locked(root: &Path, pr: u64) -> std::io::Result<()> {
    std::fs::remove_file(marker_path(root, pr))
}

/// Every marker on disk (live or not), sorted by PR.
pub(crate) fn list(root: &Path) -> Vec<Marker> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(markers_dir(root)) {
        for e in entries.flatten() {
            let name = e.file_name();
            let Some(n) = name
                .to_str()
                .and_then(|s| s.strip_prefix("PR-"))
                .and_then(|s| s.parse::<u64>().ok())
            else {
                continue;
            };
            if let Some(m) = read(root, n) {
                out.push(m);
            }
        }
    }
    out.sort_by_key(|m| m.pr);
    out
}

/// `Some(reason)` when the marker no longer stands for a live review.
pub(crate) fn expired_reason(m: &Marker, our_host: &str, now: u64) -> Option<String> {
    if m.pid != 0
        && !m.host.is_empty()
        && m.host == our_host
        // trace:TASK-1750 | ai:claude
        && !aida_core::liveness::process_identity_is_alive(m.pid, m.pid_start.as_deref())
    {
        return Some(format!("its reviewer (pid {}) is no longer running", m.pid));
    }
    let age = now.saturating_sub(m.started_at);
    if age > m.ttl_secs {
        return Some(format!(
            "it is {}m old, past its {}m expiry",
            age / 60,
            m.ttl_secs / 60
        ));
    }
    None
}

/// Recorded ownership controls reviews; legacy/manual markers without a
/// matching record retain their own process-identity check and TTL expiry.
// trace:STORY-2325 | ai:codex
pub(crate) fn is_live_at(root: &Path, m: &Marker) -> bool {
    ownership_ended(root, m).is_none()
}

fn ownership_ended(root: &Path, m: &Marker) -> Option<String> {
    match super::kernel_deps::review_ownership_ended(root, m) {
        Some(ended) => ended,
        None => expired_reason(m, &crate::coordination::hostname(), now_secs()),
    }
}

#[cfg(test)]
pub(crate) fn is_live(m: &Marker) -> bool {
    expired_reason(m, &crate::coordination::hostname(), now_secs()).is_none()
}

/// Does a marker recorded at `marker_head` cover the PR's current head?
/// An empty side is unknown and fails closed (covers). Abbreviations match
/// by prefix.
pub(crate) fn covers_head(marker_head: &str, current_head: Option<&str>) -> bool {
    let a = marker_head.trim().to_ascii_lowercase();
    let Some(b) = current_head.map(|s| s.trim().to_ascii_lowercase()) else {
        return true;
    };
    if a.is_empty() || b.is_empty() {
        return true;
    }
    a.starts_with(&b) || b.starts_with(&a)
}

/// What a merge surface should do about the review marker for one PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MergeGate {
    /// No marker — merge.
    Clear,
    /// A live review is running at this head — refuse.
    UnderReview(Marker),
    /// A marker existed but had expired; it was removed. Merge, and say so.
    ExpiredCleared(Marker, String),
    /// A live marker for a DIFFERENT head — that review is not about what
    /// would merge. Merge, and say so.
    OtherHead(Marker),
}

/// Consult the marker for `pr` at merge time. `current_head` is called only
/// when a live marker exists (it may cost a forge round-trip); returning
/// `None` (head unknown) fails closed.
pub(crate) fn merge_gate(
    root: &Path,
    pr: u64,
    current_head: impl FnOnce() -> Option<String>,
) -> MergeGate {
    merge_gate_with(root, pr, current_head, true)
}

/// [`merge_gate`] for a read-only report: the same answer, but an expired
/// marker is left on disk (`ExpiredCleared` then means "would be cleared").
// trace:STORY-2824 | ai:claude
pub(crate) fn merge_gate_peek(
    root: &Path,
    pr: u64,
    current_head: impl FnOnce() -> Option<String>,
) -> MergeGate {
    merge_gate_with(root, pr, current_head, false)
}

fn merge_gate_with(
    root: &Path,
    pr: u64,
    current_head: impl FnOnce() -> Option<String>,
    clear_expired: bool,
) -> MergeGate {
    let Some(m) = read(root, pr) else {
        return MergeGate::Clear;
    };
    if let Some(reason) = ownership_ended(root, &m) {
        if clear_expired {
            let _ = clear(root, pr);
        }
        return MergeGate::ExpiredCleared(m, reason);
    }
    let head = current_head();
    if redundant_claim(root, &m, head.as_deref()) {
        return MergeGate::Clear;
    }
    if covers_head(&m.head_sha, head.as_deref()) {
        MergeGate::UnderReview(m)
    } else {
        MergeGate::OtherHead(m)
    }
}

/// Read-only lookup for `aida awaiting`: the description of a LIVE marker on
/// `pr` covering `current_head`, else `None`. Never removes anything.
pub(crate) fn live_description(root: &Path, pr: u64, current_head: Option<&str>) -> Option<String> {
    let m = read(root, pr)?;
    (is_live_at(root, &m)
        && covers_head(&m.head_sha, current_head)
        && !redundant_claim(root, &m, current_head))
    .then(|| m.describe())
}

/// [`live_description`] that tells a missing marker (`Ok(None)`) from one
/// that is there and could not be read (`Err`): a reader that must not act
/// on a guess waits on the second.
// trace:STORY-2768 | ai:claude
pub(crate) fn live_description_checked(
    root: &Path,
    pr: u64,
    current_head: Option<&str>,
) -> std::io::Result<Option<String>> {
    let body = match std::fs::read_to_string(marker_path(root, pr)) {
        Ok(body) => body,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let m = parse(pr, &body);
    Ok((is_live_at(root, &m)
        && covers_head(&m.head_sha, current_head)
        && !redundant_claim(root, &m, current_head))
    .then(|| m.describe()))
}

/// The refusal a merge surface prints for [`MergeGate::UnderReview`].
pub(crate) fn refusal_message(m: &Marker) -> String {
    format!(
        "PR-{pr} is under review — {desc}. Merging now could land seconds before a verdict \
         that refuses it. Wait for the verdict (`aida review record … --pr {pr}` clears this), \
         or, if that review was abandoned, release it with `aida review claim --pr {pr} --release` \
         and retry.",
        pr = m.pr,
        desc = m.describe(),
    )
}

/// The note a merge surface prints for the non-blocking outcomes.
pub(crate) fn proceed_note(gate: &MergeGate) -> Option<String> {
    match gate {
        MergeGate::ExpiredCleared(m, reason) => Some(format!(
            "removed an expired review-in-progress marker on PR-{} ({reason}) — proceeding",
            m.pr
        )),
        MergeGate::OtherHead(m) => Some(format!(
            "PR-{} has a review in progress for an older head ({}) — it does not cover the \
             head being merged; proceeding",
            m.pr,
            &m.head_sha[..m.head_sha.len().min(9)]
        )),
        _ => None,
    }
}

/// Release our marker or the claim left by the reviewer we waited for.
// trace:BUG-3078 | ai:codex
#[derive(Debug)]
pub(crate) struct MarkerGuard {
    root: PathBuf,
    marker: Marker,
    pub session: String,
    pub waited: bool,
}

impl Drop for MarkerGuard {
    fn drop(&mut self) {
        let Ok(_lock) = lock_markers(&self.root) else {
            return;
        };
        let Ok(Some((body, current))) = read_snapshot(&self.root, self.marker.pr) else {
            return;
        };
        // Reserializing also checks the on-disk PR and literal PID.
        if current == self.marker
            || (self.waited
                && current.pid == 0
                && !current.head_sha.is_empty()
                && current.head_sha == self.marker.head_sha
                && !current.host.is_empty()
                && current.host == self.marker.host
                && !current.session.is_empty()
                && current.session == self.session
                && body == serialize(&current))
        {
            #[cfg(test)]
            tests::before_delete(&self.root, self.marker.pr);
            let _ = self::clear_locked(&self.root, self.marker.pr);
        }
    }
}

/// Write `m` and return a guard that removes it when the review ends.
/// Best-effort: a write failure is reported by the caller as a warning, never
/// fails the review itself.
pub(crate) fn hold(root: &Path, m: Marker) -> std::io::Result<MarkerGuard> {
    write(root, &m)?;
    Ok(MarkerGuard {
        root: root.to_path_buf(),
        marker: m,
        session: String::new(),
        waited: false,
    })
}

#[cfg(test)]
#[path = "tests/review_marker_tests.rs"]
pub(crate) mod tests;

// trace:TASK-2335 | ai:agy
#[cfg(test)]
#[path = "tests/story_1405_review_marker_tests.rs"]
mod story_1405_review_marker_tests;
