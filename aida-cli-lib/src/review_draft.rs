//! Data-only standalone reviewer handoff. Authority stays in the launcher.
// trace:BUG-2564 | ai:codex
use crate::gate::{review_authority as ra, review_verdict as rv, seat_authority as sa};
use anyhow::{ensure, Context, Result};
use std::os::unix::fs::MetadataExt;
use std::{
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    time::SystemTime,
};

const LIMIT: u64 = 1024 * 1024;
// The launch directory's files. trace:BUG-2707 | ai:claude
/// The parent's record of the launch: PR, head and blocking policy.
const LAUNCH_FILE: &str = "launch.json";
/// What the reviewer writes and `aida review submit-draft` validates.
const DRAFT_FILE: &str = "draft.json";
/// A closed schema: unknown authority fields and duplicate fields are errors.
#[derive(Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReviewerDraft {
    version: u32,
    pub(crate) pr: u64,
    pub(crate) reviewed_sha: String,
    pub(crate) verdict: String,
    pub(crate) summary: String,
    #[serde(default)]
    pub(crate) needs: Vec<rv::ReviewNeed>,
    pub(crate) findings: Vec<String>,
}

impl ReviewerDraft {
    /// The gate-owned view the legacy-conflict check compares.
    // trace:BUG-2564 | ai:claude
    pub(crate) fn facts(&self) -> crate::gate::review_verdict::DraftFacts<'_> {
        crate::gate::review_verdict::DraftFacts {
            pr: self.pr,
            verdict: &self.verdict,
            reviewed_sha: &self.reviewed_sha,
            findings: &self.findings,
            needs: &self.needs,
        }
    }

    pub(crate) fn record_findings(&self) -> Vec<String> {
        if self.findings.is_empty()
            && rv::VerdictKind::parse(&self.verdict) != rv::VerdictKind::Waiting
        {
            vec![String::new()]
        } else {
            self.findings.clone()
        }
    }
}

/// The parent retains this directory descriptor across the vendor execution.
/// A new UUID directory makes an old launch's draft ineligible on resume.
pub(crate) struct LaunchDraft {
    dir: File,
    path: PathBuf,
    pr: u64,
    head: String,
    since: SystemTime,
    /// The launching project's blocking policy, kept by the launcher. The
    /// copy in `launch.json` is reviewer-writable and only feeds the
    /// reviewer's in-session check. trace:BUG-2707 | ai:claude
    policy: crate::gate::kernel_deps::review_blocking::Effective,
    /// The launching project's landing policy, which decides whether a
    /// WAITING draft must name a specific dependency. trace:STORY-2897 | ai:claude
    landing: crate::landing_policy::LandingPolicy,
}

/// The landing facts a WAITING draft is validated under, as written into
/// `launch.json`. trace:STORY-2897 | ai:claude
fn landing_snapshot(landing: &crate::landing_policy::LandingPolicy) -> serde_json::Value {
    serde_json::json!({"mode": landing.mode.as_str(), "ci_gated_checks": landing.ci_gated_checks})
}

/// The inverse of [`landing_snapshot`]. Absent or unrecognised data fails
/// closed: review-gated, with the default aggregate checks.
// trace:STORY-2897 | ai:claude
fn landing_from_snapshot(value: &serde_json::Value) -> crate::landing_policy::LandingPolicy {
    use crate::landing_policy::{LandingMode, LandingPolicy, DEFAULT_CI_GATED_CHECKS};
    let mut landing = LandingPolicy {
        mode: LandingMode::ReviewGated,
        ci_gated_checks: DEFAULT_CI_GATED_CHECKS
            .iter()
            .map(|c| c.to_string())
            .collect(),
        ..LandingPolicy::default()
    };
    let mode = value
        .get("mode")
        .and_then(|m| m.as_str())
        .map(LandingMode::parse);
    let checks: Option<Vec<String>> = value
        .get("ci_gated_checks")
        .and_then(|c| serde_json::from_value(c.clone()).ok());
    if let (Some(Ok(mode)), Some(checks)) = (mode, checks) {
        landing.mode = mode;
        landing.ci_gated_checks = checks;
    }
    landing
}

impl LaunchDraft {
    /// `policy` is the launching (parent) project's blocking policy. It is
    /// written into the launch directory so the reviewer's submission is
    /// decided under it wherever the reviewer runs.
    // trace:BUG-2707 | ai:claude
    pub(crate) fn prepare(
        worktree: &Path,
        pr: u64,
        head: String,
        policy: &crate::gate::kernel_deps::review_blocking::Effective,
        landing: &crate::landing_policy::LandingPolicy,
    ) -> Result<Self> {
        ensure!(full_sha(&head), "review launch requires a full head SHA");
        let root = worktree.canonicalize()?.join(".aida/review-verdicts");
        std::fs::create_dir_all(&root)?;
        // Pin the verdict root before creating the exclusive child directory.
        let parent = rv::open_verdict_directory(&root)?;
        let name = format!("draft-{}", uuid::Uuid::new_v4());
        use std::os::fd::AsRawFd;
        let cname = std::ffi::CString::new(name.as_bytes())?;
        ensure!(
            unsafe { libc::mkdirat(parent.as_raw_fd(), cname.as_ptr(), 0o700) } == 0,
            "cannot create exclusive review draft directory: {}",
            std::io::Error::last_os_error()
        );
        let dir = rv::open_verdict_entry(&parent, std::ffi::OsStr::new(&name), libc::O_DIRECTORY)?;
        let record = serde_json::json!({"version": 1, "pr": pr, "head": head,
            "policy": crate::gate::kernel_deps::review_blocking::to_snapshot(policy),
            "landing": landing_snapshot(landing)});
        write_in(&dir, LAUNCH_FILE, record.to_string().as_bytes())
            .context("cannot write the review launch record")?;
        // Use the same filesystem clock as the future draft, rather than
        // wall time: cached kernel timestamps can lag a just-read clock.
        let since = dir.metadata()?.modified()?;
        Ok(Self {
            dir,
            path: root.join(name).join(DRAFT_FILE),
            pr,
            head,
            since,
            policy: policy.clone(),
            landing: landing.clone(),
        })
    }

    /// A launch whose parent project is the review tree itself.
    #[cfg(test)]
    pub(crate) fn prepare_local(worktree: &Path, pr: u64, head: String) -> Result<Self> {
        let policy = crate::gate::kernel_deps::review_blocking::effective(worktree);
        Self::prepare(
            worktree,
            pr,
            head,
            &policy,
            &crate::landing_policy::load(worktree),
        )
    }

    /// The launch directory: the one argument of `aida review submit-draft`.
    fn launch_dir(&self) -> &Path {
        self.path.parent().unwrap_or(&self.path)
    }

    /// Shell-quoted validation command for this launch.
    // trace:BUG-2707 | ai:claude
    pub(crate) fn submit_command(&self) -> String {
        format!(
            "aida review submit-draft {}",
            aida_core::work_binding::shell_quote(&self.launch_dir().to_string_lossy())
        )
    }

    // trace:BUG-2707 | ai:claude
    pub(crate) fn prompt(&self, prompt: &str) -> String {
        format!(
            "{prompt}\n\nStandalone reviewer handoff (supersedes in-sandbox recording), on fresh and resumed reviews alike: write your verdict as UTF-8 JSON data to the absolute path `{path}`, then validate it by running this command exactly as written: {command}\nIf validation refuses, correct the draft and run the command again. Do not run `aida review record`. If a legacy record attempt was refused, still submit this draft for validation. After you exit, the parent validates the current draft and records it under this launch's reviewer grant. Contract: {{\"version\":1,\"pr\":{pr},\"reviewed_sha\":\"{head}\",\"verdict\":\"approved|request-changes|rejected|waiting\",\"summary\":\"complete summary\",\"findings\":[\"complete finding text\"]}}. Include every finding. For review-gated WAITING include needs, an array of objects with kind (test, artifact, check or actor) and detail. Any unresolved finding means request-changes: an approved draft may carry only findings written as deferred follow-ups, and the submission refuses any other approved draft. No additional fields, recorder identity, grant, attestation, receipt, covered specs, commands or ledger paths. Review exactly the named full SHA. Exit only after the submission command has accepted the draft; then give a brief final response. Never claim the parent has recorded it.",
            path = self.path().display(),
            command = self.submit_command(),
            pr = self.pr,
            head = self.head,
        )
    }

    /// Collect the launch's draft. The launcher decides here, on its own
    /// authority: nothing the reviewer can write (a draft, a receipt, the
    /// launch record's policy) stands in for this validation. The reviewer's
    /// `aida review submit-draft` applies the same checks earlier only so
    /// that it can still correct the draft.
    // trace:BUG-2707 | ai:claude
    pub(crate) fn read(&self) -> Result<ReviewerDraft> {
        let file = rv::open_verdict_entry(&self.dir, std::ffi::OsStr::new(DRAFT_FILE), 0)
            .context("missing or unreadable reviewer draft")?;
        let (body, meta) = read_bounded(file)?;
        ensure!(
            meta.modified()? >= self.since,
            "rejected stale launch draft"
        );
        validate_draft(&body, self.pr, &self.head, &self.policy, &self.landing)
    }

    /// Recheck the current bytes, record the verdict, and mark the draft consumed
    /// under one lock. Only a missing draft permits the legacy collector.
    pub(crate) fn collect<T>(
        &self,
        record: impl FnOnce(ReviewerDraft) -> Result<T>,
    ) -> Result<Option<T>> {
        let _lock = LaunchLock::hold(&self.dir)?;
        let data = match self.read() {
            Ok(data) => data,
            Err(e)
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                return Ok(None)
            }
            Err(e) => return Err(e),
        };
        let collected = record(data)?;
        if let Err(e) = self.consumed() {
            eprintln!("warning: verdict is durable but draft consumption marker failed: {e:#}");
        }
        Ok(Some(collected))
    }

    /// Write `body` straight to `draft.json`, as a reviewer that skips the
    /// submission can, to exercise what the parent's own read decides.
    #[cfg(test)]
    pub(crate) fn place(&self, body: &str) {
        std::fs::write(&self.path, body).unwrap();
    }

    /// Write `body` as the current draft and submit it, as a reviewer does.
    #[cfg(test)]
    pub(crate) fn submit(&self, body: &str) -> Result<ReviewerDraft> {
        std::fs::write(self.path(), body).unwrap();
        submit_draft(self.launch_dir())
    }

    // trace:BUG-3154 | ai:codex
    pub(crate) fn validate_current_head(&self, current: Option<&str>) -> Result<()> {
        ensure!(
            current == Some(self.head.as_str()),
            "review head advanced; a fresh review is required"
        );
        Ok(())
    }

    /// Mark consumed only after the canonical ledger and collector succeeded.
    /// Both names are relative to the descriptor held since before spawn.
    pub(crate) fn consumed(&self) -> Result<()> {
        use std::os::fd::AsRawFd;
        let from = c"draft.json"; // DRAFT_FILE
        let to = c"recorded.json";
        let rc = unsafe {
            libc::renameat(
                self.dir.as_raw_fd(),
                from.as_ptr(),
                self.dir.as_raw_fd(),
                to.as_ptr(),
            )
        };
        if rc != 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(e.into());
            }
        }
        Ok(())
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

/// The unconsumed reviewer handoffs (`draft-*/draft.json`) a review checkout
/// still holds. A recorded draft is renamed to `recorded.json`, so any
/// `draft.json` left here is a draft the parent never recorded (a failed
/// recording or a rejected draft) and is the only copy of its findings.
/// Teardown keeps the checkout while this is non-empty, and treats an
/// unreadable verdict directory (`Err`) the same way.
// trace:BUG-2684 | ai:claude
pub(crate) fn unconsumed_drafts(worktree: &Path) -> Result<Vec<PathBuf>> {
    // Report the same canonical path `LaunchDraft::prepare` handed the reviewer.
    let root = worktree
        .canonicalize()
        .unwrap_or_else(|_| worktree.to_path_buf())
        .join(".aida/review-verdicts");
    let entries = match std::fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("cannot inspect {}", root.display())),
    };
    let mut drafts = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("cannot inspect {}", root.display()))?;
        if !entry.file_name().to_string_lossy().starts_with("draft-") {
            continue;
        }
        let draft = entry.path().join(DRAFT_FILE);
        match std::fs::symlink_metadata(&draft) {
            Ok(_) => drafts.push(draft),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("cannot inspect {}", draft.display())),
        }
    }
    drafts.sort();
    Ok(drafts)
}

/// The folder in the review checkout of `key` (`PR-7`) that still holds a
/// draft nobody recorded.
// trace:BUG-3143 | ai:claude
pub(crate) fn left_in_checkout(root: &Path, key: &str) -> Option<PathBuf> {
    let (forge, n) = crate::session_start::parse_review_scope(key)?;
    crate::queue_cmd::default_review_checkouts(root, &forge.local_branch_for(n))
        .ok()?
        .into_iter()
        .find(|tree| unconsumed_drafts(tree).is_ok_and(|drafts| !drafts.is_empty()))
        .map(|tree| tree.join(".aida/review-verdicts"))
}

/// No marker, or one of this computer whose process has ended. A marker that
/// names a field twice, or has a line that is no field, tells nothing.
// trace:BUG-3143 | ai:claude
pub(crate) fn starter_gone(root: &Path, n: u64) -> bool {
    match crate::gate::review_marker::read_snapshot(root, n) {
        Ok(Some((body, m))) => m.pid_start.as_deref().is_some_and(|start| {
            let once = |name: &&str| {
                matches!(
                    crate::gate::review_marker::single_field(&body, name),
                    Ok(Some(_))
                )
            };
            // A marker carries no namespace: same computer, same process table.
            let namespace = aida_core::pid_observer::current_pid_namespace();
            m.pid != 0
                && ["pid", "pid_start", "host"].iter().all(once)
                && body.lines().all(|line| line.contains('='))
                && m.host == crate::coordination::hostname()
                && matches!(
                    aida_core::proc_identity::observe_legacy_registry(
                        m.pid,
                        Some(start),
                        namespace
                    ),
                    aida_core::proc_identity::Verdict::Dead(_)
                )
        }),
        other => matches!(other, Ok(None)),
    }
}

// trace:BUG-3143 | ai:codex
pub(crate) fn save_left(root: &Path, tree: &Path, label: &str, current: &str) -> Result<()> {
    use crate::events::{Event, EventKind};
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    let drafts = unconsumed_drafts(tree)?;
    if drafts.is_empty() {
        return Ok(());
    }
    let dir = root.join(".aida/review-left");
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true).mode(0o700).create(&dir)?;
    let output = rv::open_verdict_directory(&dir)?;
    output.set_permissions(std::fs::Permissions::from_mode(0o700))?;
    for draft in drafts {
        let parent = draft.parent().unwrap();
        // trace:BUG-3143 | ai:claude
        let launch = parent.file_name().and_then(|n| n.to_str()).filter(|n| {
            let plain = |r: &str| {
                r.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            };
            n.strip_prefix("draft-").is_some_and(plain)
        });
        let input = rv::open_verdict_directory(parent)?;
        let record = rv::open_verdict_entry(&input, LAUNCH_FILE.as_ref(), 0).map(read_bounded);
        let record: Option<serde_json::Value> = record
            .ok()
            .and_then(|r| serde_json::from_str(&r.ok()?.0).ok());
        let launched = record.as_ref().and_then(|r| r["head"].as_str());
        let file = rv::open_verdict_entry(&input, DRAFT_FILE.as_ref(), 0)?;
        let (bytes, _) = read_bytes(file)?;
        let head = launched.filter(|h| full_sha(h)).unwrap_or(current);
        let name = format!("{label}-{}", head.get(..12).context("short head")?);
        let name = launch.map_or(name.clone(), |launch| format!("{name}-{launch}"));
        let mut temp = tempfile::NamedTempFile::new_in(&dir)?;
        temp.write_all(&bytes)?;
        let mut path = dir.join(format!("{name}.json"));
        for suffix in 1.. {
            let fresh = match rv::rename_no_replace(temp.path(), &path) {
                Ok(()) => true,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => false,
                Err(e) => return Err(e.into()),
            };
            let copy = rv::open_verdict_entry(&output, path.file_name().unwrap(), 0)?;
            let (saved, _) = read_bytes(copy.try_clone()?)?;
            if saved != bytes && !fresh {
                path = dir.join(format!("{name}-{suffix}.json"));
                continue;
            }
            ensure!(saved == bytes, "draft copy verification failed");
            copy.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            if fresh && launched == Some(current) {
                let left = match std::str::from_utf8(&bytes).map(parse_draft) {
                    Ok(Ok(_)) => ". Its unproven findings",
                    _ => " and left an unreadable draft",
                };
                let text = format!(
                    "A review of {} at {head} ended without being recorded{left}, not a verdict: {}. A new review starts.",
                    label.replace('-', " "), path.display()
                );
                eprintln!("{text}");
                let run = launch.unwrap_or("review-left");
                let event = Event::new(None, run, EventKind::ReviewLeft { text });
                crate::events::emit(root, &event);
            }
            break;
        }
    }
    Ok(())
}

/// `Some(why kept)` when teardown of `worktree` would discard an unrecorded
/// reviewer draft (or the drafts cannot be inspected); `None` when it holds
/// none. trace:BUG-2684 | ai:claude
pub(crate) fn unconsumed_draft_retention(worktree: &Path) -> Option<String> {
    match unconsumed_drafts(worktree) {
        Ok(drafts) if drafts.is_empty() => None,
        Ok(drafts) => Some(format!(
            "it holds an unrecorded reviewer draft at {}; record it (or remove it deliberately) before the checkout can be removed",
            drafts
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )),
        Err(e) => Some(format!("its reviewer drafts could not be inspected ({e:#})")),
    }
}

/// The closed-schema checks every draft passes, wherever it is read: the
/// launcher's collection and the reviewer's own submission share them.
// trace:BUG-2707 | ai:claude
fn parse_draft(body: &str) -> Result<ReviewerDraft> {
    let draft: ReviewerDraft =
        serde_json::from_str(body).context("rejected malformed reviewer draft")?;
    ensure!(draft.version == 1, "reviewer draft version or PR mismatch");
    ensure!(
        full_sha(&draft.reviewed_sha),
        "reviewer draft does not match the full launch head"
    );
    ensure!(
        !draft.summary.trim().is_empty(),
        "reviewer draft requires a complete summary"
    );
    ensure!(
        rv::VerdictKind::parse(&draft.verdict) != rv::VerdictKind::Unknown,
        "unrecognized reviewer draft verdict"
    );
    ensure!(
        rv::VerdictKind::parse(&draft.verdict) != rv::VerdictKind::Waiting
            || draft.findings.is_empty(),
        "waiting cannot carry substantive findings"
    );
    ensure!(
        draft.findings.iter().all(|f| !f.trim().is_empty()),
        "empty draft finding"
    );
    Ok(draft)
}

/// Read an already opened file after checking the handle itself: a bounded,
/// singly linked regular file. Nothing is looked up by path again, so the
/// file cannot be swapped or grown between the check and the read.
// trace:BUG-2707 | ai:claude
fn read_bounded(file: File) -> Result<(String, std::fs::Metadata)> {
    let (bytes, meta) = read_bytes(file)?;
    Ok((String::from_utf8(bytes)?, meta))
}

fn read_bytes(file: File) -> Result<(Vec<u8>, std::fs::Metadata)> {
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1 && meta.len() <= LIMIT,
        "rejected reviewer draft: expected bounded singly linked regular file"
    );
    let mut body = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut body)?;
    ensure!(
        body.len() as u64 <= LIMIT,
        "reviewer draft exceeds size limit"
    );
    Ok((body, meta))
}

/// Serializes one launch's submissions and its collection: an exclusive
/// advisory lock on the launch directory itself, which a reviewer cannot
/// unlink or replace the way it could a lock file. It is released on drop
/// and when the holder dies. The wait is bounded, so a holder that never
/// lets go turns into a refusal, not a launcher that never returns.
// trace:BUG-2707 | ai:claude
struct LaunchLock<'a>(&'a File);

/// A submission holds the lock for a few file operations.
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

impl<'a> LaunchLock<'a> {
    fn hold(dir: &'a File) -> Result<Self> {
        use std::os::fd::AsRawFd;
        let deadline = std::time::Instant::now() + LOCK_WAIT;
        loop {
            // SAFETY: `dir` is an open descriptor for the whole call.
            if unsafe { libc::flock(dir.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Self(dir));
            }
            let e = std::io::Error::last_os_error();
            match e.kind() {
                std::io::ErrorKind::Interrupted => {}
                std::io::ErrorKind::WouldBlock if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                std::io::ErrorKind::WouldBlock => anyhow::bail!(
                    "the review launch directory stayed locked by another draft submission for {} seconds",
                    LOCK_WAIT.as_secs()
                ),
                _ => return Err(e).context("cannot lock the review launch directory"),
            }
        }
    }
}

impl Drop for LaunchLock<'_> {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        // SAFETY: the borrowed descriptor is still open.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

fn c_name(name: &str) -> Result<std::ffi::CString> {
    Ok(std::ffi::CString::new(name)?)
}

/// Atomically (re)place `name` inside the held directory `dir`. The
/// temporary file has a name no other writer uses and is created
/// exclusively, so overlapping writers never publish each other's bytes.
// trace:BUG-2707 | ai:claude
fn write_in(dir: &File, name: &str, body: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd};
    let tmp = c_name(&format!(".{name}.{}.tmp", uuid::Uuid::new_v4()))?;
    let to = c_name(name)?;
    // SAFETY: `dir` stays open across each call and both names are
    // NUL-terminated; the created descriptor is owned exactly once by `File`.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            tmp.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    ensure!(
        fd >= 0,
        "cannot create {name}: {}",
        std::io::Error::last_os_error()
    );
    let mut file = unsafe { File::from_raw_fd(fd) };
    let placed = (|| -> Result<()> {
        file.write_all(body)?;
        file.sync_all()?;
        ensure!(
            unsafe { libc::renameat(dir.as_raw_fd(), tmp.as_ptr(), dir.as_raw_fd(), to.as_ptr()) }
                == 0,
            "cannot place {name}: {}",
            std::io::Error::last_os_error()
        );
        Ok(())
    })();
    if placed.is_err() {
        // SAFETY: as above; only this call's own temporary file is removed.
        unsafe { libc::unlinkat(dir.as_raw_fd(), tmp.as_ptr(), 0) };
    }
    placed
}

/// Validate the current reviewer draft without changing the launch directory.
pub(crate) fn submit_draft(launch_dir: &Path) -> Result<ReviewerDraft> {
    use crate::gate::kernel_deps::review_blocking as rb;
    let name = |n: &str| std::ffi::OsString::from(n);
    let dir = rv::open_verdict_directory(launch_dir).with_context(|| {
        format!(
            "no review launch directory at {}: pass the directory the launch prompt named",
            launch_dir.display()
        )
    })?;
    let _lock = LaunchLock::hold(&dir)?;
    let launch = rv::open_verdict_entry(&dir, &name(LAUNCH_FILE), 0)
        .map_err(anyhow::Error::from)
        .and_then(read_bounded)
        .and_then(|(body, _)| Ok(serde_json::from_str::<serde_json::Value>(&body)?))
        .with_context(|| {
            format!(
                "{} is not a review launch directory (no readable {LAUNCH_FILE}): pass the directory the launch prompt named",
                launch_dir.display()
            )
        })?;
    let (Some(pr), Some(head)) = (
        launch.get("pr").and_then(|v| v.as_u64()),
        launch.get("head").and_then(|v| v.as_str()),
    ) else {
        anyhow::bail!(
            "the review launch record in {} is unreadable",
            launch_dir.display()
        );
    };
    // Absent or unrecognised policy data fails closed.
    let effective = rb::from_snapshot(launch.get("policy").unwrap_or(&serde_json::Value::Null));
    let landing = landing_from_snapshot(launch.get("landing").unwrap_or(&serde_json::Value::Null));
    let draft_path = launch_dir.join(DRAFT_FILE);
    let file = rv::open_verdict_entry(&dir, &name(DRAFT_FILE), 0).with_context(|| {
        format!(
            "no draft to submit at {}: write the draft JSON there, then run this command again",
            draft_path.display()
        )
    })?;
    let (body, _) = read_bounded(file)?;
    validate_draft(&body, pr, head, &effective, &landing)
}

fn validate_draft(
    body: &str,
    pr: u64,
    head: &str,
    effective: &crate::gate::kernel_deps::review_blocking::Effective,
    landing: &crate::landing_policy::LandingPolicy,
) -> Result<ReviewerDraft> {
    let draft = parse_draft(body)?;
    ensure!(
        draft.pr == pr,
        "reviewer draft names PR {}, but this launch reviews PR {pr}: set \"pr\" to {pr}",
        draft.pr
    );
    ensure!(
        draft.reviewed_sha == head,
        "reviewer draft names reviewed_sha {}, but this launch reviews {head}: review that commit and set \"reviewed_sha\" to it",
        draft.reviewed_sha
    );
    if let Some(why) = rv::approval_refusal(effective, &draft.verdict, &draft.record_findings()) {
        anyhow::bail!(why);
    }
    // The same needs rule the parent's record applies, so a draft it would
    // refuse is refused while the reviewer still runs. trace:STORY-2897 | ai:claude
    crate::validate_verdict_needs(
        || landing.clone(),
        rv::VerdictKind::parse(&draft.verdict),
        &draft.needs,
    )?;
    Ok(draft)
}

/// `aida review submit-draft`: a standalone reviewer submits its draft.
// trace:BUG-2707 | ai:claude
pub(crate) fn handle_submit_draft(launch_dir: &Path) -> Result<()> {
    let draft = submit_draft(launch_dir)?;
    println!(
        "{} reviewer draft accepted: {} with {} finding{}; the launcher records it after you exit",
        crate::glyph(crate::glyphs::Glyph::Check),
        draft.verdict,
        draft.findings.len(),
        if draft.findings.len() == 1 { "" } else { "s" },
    );
    Ok(())
}

fn full_sha(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Constructed only from the grant returned by the parent-side spawn, never
/// from child data. The grant's unique session is the recorder identity;
/// its process/key binding is retained separately as presentation evidence.
pub(crate) struct VerifiedReviewer {
    grant: sa::SeatGrant,
    launcher: String,
    session: String,
    handoff: Option<(String, String)>,
}

impl VerifiedReviewer {
    pub(crate) fn from_launch(
        root: &Path,
        child: &str,
        launcher: &str,
        since: SystemTime,
        session: &str,
    ) -> Result<Self> {
        let grant = sa::grant_check_for(root, child, &crate::current_user_id(None))
            .into_valid()
            .context("reviewer child grant is invalid")?;
        ensure!(
            SystemTime::from(grant.issued_at) >= since,
            "stale launch reviewer grant"
        );
        let result = Self {
            grant,
            launcher: launcher.to_string(),
            session: session.to_string(),
            handoff: None,
        };
        result.revalidate(root)?;
        Ok(result)
    }

    pub(crate) fn with_draft(
        mut self,
        launch: &LaunchDraft,
        draft: &ReviewerDraft,
    ) -> Result<Self> {
        use sha2::{Digest, Sha256};
        ensure!(
            draft.pr == launch.pr && draft.reviewed_sha == launch.head,
            "draft launch mismatch"
        );
        let id = launch
            .path
            .parent()
            .and_then(Path::file_name)
            .context("missing draft launch identity")?
            .to_string_lossy()
            .to_string();
        let digest = format!("{:x}", Sha256::digest(serde_json::to_vec(draft)?));
        self.handoff = Some((id, digest));
        Ok(self)
    }

    /// This launch's handoff identity for the legacy-conflict check: its
    /// draft launch stamp and its reviewer grant.
    // trace:BUG-2564 | ai:claude
    pub(crate) fn own_handoff(&self) -> Option<rv::OwnHandoff<'_>> {
        self.handoff.as_ref().map(|(launch, _)| rv::OwnHandoff {
            launch,
            grant: &self.grant.id,
        })
    }

    pub(crate) fn handoff_stamp(&self) -> Option<serde_json::Value> {
        self.handoff
            .as_ref()
            .map(|(id, digest)| serde_json::json!({"version":1,"launch":id,"sha256":digest}))
    }

    pub(crate) fn check_replay(&self, root: &Path, key: &str) -> Result<Option<rv::JsonObj>> {
        let Some((id, digest)) = &self.handoff else {
            return Ok(None);
        };
        let current = rv::read_current_verdict_object(&rv::verdict_path(root, key))?;
        let current_id = current
            .get("reviewer_draft")
            .and_then(|v| v.get("launch"))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let change =
            crate::gate::ledger::ChangeKey::parse(key).context("draft must name a change")?;
        let records = crate::gate::ledger::project::change_verdict_records_checked(root, change)
            .map_err(anyhow::Error::msg)?;
        let mut recorded = false;
        for record in records {
            if let Some(stamp) = record
                .get("reviewer_draft")
                .filter(|v| v.get("launch").and_then(|v| v.as_str()) == Some(id.as_str()))
            {
                ensure!(
                    stamp.get("sha256").and_then(|v| v.as_str()) == Some(digest.as_str()),
                    "this launch already recorded a different draft"
                );
                recorded = true;
                ensure!(
                    current_id.as_deref() == Some(id.as_str()),
                    "this draft was already recorded and a newer review exists; refusing replay"
                );
            }
        }
        Ok(recorded.then_some(current))
    }

    pub(crate) fn revalidate(&self, root: &Path) -> Result<()> {
        let grant = sa::grant_check_for(root, &self.grant.id, &crate::current_user_id(None))
            .into_valid()
            .context("reviewer child grant expired, revoked or invalid")?;
        ensure!(
            grant.seat == "reviewer"
                && grant.id != self.launcher
                && grant.parent_grant_id.as_deref() == Some(self.launcher.as_str()),
            "reviewer grant is not this launcher's independent reviewer child"
        );
        ensure!(
            !self.session.trim().is_empty(),
            "missing launched reviewer session identity"
        );
        ensure!(
            !grant.session_id.is_empty()
                && grant.session_id == self.grant.session_id
                && grant.binding == self.grant.binding
                && grant.subject == self.grant.subject,
            "reviewer grant binding changed"
        );
        ensure!(
            sa::presenter_rejection(&grant, &sa::presenter_tokens_for(&grant)).is_none(),
            "launcher cannot present the issued reviewer grant"
        );
        let launcher = sa::current_grant(root).context("launcher's grant is invalid")?;
        ensure!(
            launcher.id == self.launcher && launcher.session_id != grant.session_id,
            "launcher's authority changed"
        );
        let identity = self.identity();
        let current = ra::RecorderIdentity::current(&ra::visible_leases(root));
        ensure!(
            !ra::identities_overlap(&identity.tokens, &current.tokens),
            "reviewer identity overlaps launcher identity"
        );
        Ok(())
    }

    pub(crate) fn identity(&self) -> ra::RecorderIdentity {
        ra::RecorderIdentity {
            tokens: vec![
                format!("session:{}", self.session),
                format!("session:{}", self.grant.session_id),
            ],
        }
    }
    pub(crate) fn grant(&self) -> &sa::SeatGrant {
        &self.grant
    }
    pub(crate) fn recorded_by(&self) -> String {
        format!("reviewer:{}", self.grant.session_id)
    }
}

// Bounded same-launch attempts for recording a validated draft under the
// launch's own reviewer grant. trace:BUG-2564 | ai:claude
const MAX_HANDOFF_ATTEMPTS: u32 = 3;

/// Bounded same-launch attempts for recording a validated draft.
pub(crate) fn handoff_attempts() -> u32 {
    MAX_HANDOFF_ATTEMPTS
}

/// The wait before the given retry (1-based attempt that just failed).
pub(crate) fn handoff_backoff(attempt: u32) -> std::time::Duration {
    if cfg!(test) {
        return std::time::Duration::ZERO;
    }
    std::time::Duration::from_secs(if attempt <= 1 { 2 } else { 5 })
}

// trace:BUG-2864 | ai:codex
pub(crate) fn retry_hold(pr: u64, mut arm: impl FnMut() -> io::Result<bool>) -> Result<bool> {
    for attempt in 1..handoff_attempts() {
        if let Ok(placed) = arm() {
            return Ok(placed);
        }
        std::thread::sleep(handoff_backoff(attempt));
    }
    arm().with_context(|| format!("PR-{pr}: refusal is recorded but the merge hold is missing; run `aida merge-hold add {pr}`. A person must clear that hold."))
}

#[cfg(test)]
mod standalone_review_verdict_draft_tests {
    use super::*;
    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
    fn payload() -> serde_json::Value {
        serde_json::json!({"version":1,"pr":59,"reviewed_sha":HEAD,
            "verdict":"request-changes","summary":"complete rationale","findings":["blocking defect"]})
    }
    fn fixture() -> (tempfile::TempDir, LaunchDraft) {
        let tmp = tempfile::tempdir().unwrap();
        let launch = LaunchDraft::prepare_local(tmp.path(), 59, HEAD.into()).unwrap();
        (tmp, launch)
    }
    fn write(launch: &LaunchDraft, value: &serde_json::Value) {
        launch.place(&value.to_string());
    }
    #[test]
    fn standalone_review_verdict_draft_preserves_complete_data_and_prompt_path() {
        let (_tmp, launch) = fixture();
        write(&launch, &payload());
        let draft = launch.read().unwrap();
        assert_eq!(draft.findings, ["blocking defect"]);
        assert_eq!(draft.summary, "complete rationale");
        assert_eq!(draft.reviewed_sha, HEAD);
        for prompt in ["fresh review", "resumed review"] {
            let rendered = launch.prompt(prompt);
            assert!(rendered.contains(launch.path.to_str().unwrap()));
            assert!(rendered.contains("Do not run `aida review record`"));
            assert!(rendered.contains("still submit this draft"));
        }
    }
    // trace:BUG-2707 | ai:claude
    fn policy(text: &str) -> crate::gate::kernel_deps::review_blocking::Effective {
        crate::gate::kernel_deps::review_blocking::from_config_text(text)
    }
    const TIERS: &str = "[review]\nblocking_tiers = [\"p1\", \"p2\"]\n";
    /// A launch whose parent project runs under `config`.
    fn launch_under(config: &str) -> (tempfile::TempDir, LaunchDraft) {
        let tmp = tempfile::tempdir().unwrap();
        let launch = LaunchDraft::prepare(
            tmp.path(),
            59,
            HEAD.into(),
            &policy(config),
            &crate::landing_policy::LandingPolicy::default(),
        )
        .unwrap();
        (tmp, launch)
    }
    fn approved(findings: serde_json::Value) -> serde_json::Value {
        let mut value = payload();
        value["verdict"] = "approved".into();
        value["findings"] = findings;
        value
    }
    fn finding(tier: &str, extra: serde_json::Value) -> String {
        let mut detail = serde_json::json!({"text": format!("{tier} observation"),
            "severity": "minor", "blocking_tier": tier});
        for (k, v) in extra.as_object().unwrap() {
            detail[k] = v.clone();
        }
        detail.to_string()
    }
    fn refusal(launch: &LaunchDraft, value: &serde_json::Value) -> String {
        format!("{:#}", launch.submit(&value.to_string()).unwrap_err())
    }
    /// The 2026-11-20 shape (#4364, #4377): APPROVED carrying p3 and style
    /// findings as plain follow-up notes. The submission refuses it while the
    /// reviewer still runs, names the findings and says what to change;
    /// nothing is accepted, so the parent's read refuses too. The corrected
    /// draft is then accepted through the same entry point.
    // trace:BUG-2707 | ai:claude
    #[test]
    fn bug_2707_approved_draft_with_unresolved_findings_is_refused_at_submission() {
        for (name, findings, config) in [
            (
                "plain text",
                serde_json::json!(["P3: rename the helper", "style: wrap the long line"]),
                "",
            ),
            (
                "tiered but no deferral",
                serde_json::json!([
                    finding("p3", serde_json::json!({})),
                    finding("style", serde_json::json!({}))
                ]),
                "",
            ),
            (
                "deferral without a rationale",
                serde_json::json!([finding("p3", serde_json::json!({"disposition":"deferred"}))]),
                "",
            ),
            (
                "plain text under a list",
                serde_json::json!(["P3: rename the helper", "style: wrap the long line"]),
                TIERS,
            ),
            (
                "listed class under a list",
                serde_json::json!([
                    finding("style", serde_json::json!({})),
                    finding(
                        "p2",
                        serde_json::json!({"disposition":"deferred","rationale":"later"})
                    )
                ]),
                TIERS,
            ),
        ] {
            let (tmp, launch) = launch_under(config);
            let draft = approved(findings);
            let err = refusal(&launch, &draft);
            assert!(err.contains("reviewer draft refused"), "{name}: {err}");
            assert!(err.contains("unresolved finding"), "{name}: {err}");
            assert!(err.contains("\"request-changes\""), "{name}: {err}");
            assert!(err.contains("Never drop a finding"), "{name}: {err}");
            // Nothing was accepted: the parent has no submission to record,
            // and the refused draft is kept for whoever recovers the review.
            assert!(launch.path.exists(), "{name}");
            let read = format!("{:#}", launch.read().unwrap_err());
            assert_eq!(read, err, "{name}");
            assert_eq!(
                unconsumed_drafts(tmp.path()).unwrap(),
                [launch.path.clone()],
                "{name}"
            );
            // The reviewer corrects the draft and resubmits through the same
            // operation, which now accepts it.
            let mut fixed = draft.clone();
            fixed["verdict"] = "request-changes".into();
            let accepted = launch.submit(&fixed.to_string()).unwrap();
            assert_eq!(accepted.verdict, "request-changes", "{name}");
            let read = launch.read().unwrap();
            assert_eq!(read.findings, accepted.findings, "{name}");
            assert_eq!(
                unconsumed_drafts(tmp.path()).unwrap(),
                [launch.path.clone()],
                "{name}"
            );
        }
        // Only the finding the recorder would not defer is named.
        let (_tmp, launch) = launch_under(TIERS);
        let err = refusal(
            &launch,
            &approved(serde_json::json!([
                finding("style", serde_json::json!({})),
                finding("p2", serde_json::json!({}))
            ])),
        );
        assert!(
            err.contains("1 unresolved finding (#2 \"p2 observation\": in blocking class p2)"),
            "{err}"
        );
    }
    /// The launcher decides at collection, on the policy it kept: nothing a
    /// reviewer can write into the launch directory stands in for that. A
    /// contradictory approval written straight to `draft.json` is refused
    /// with the remedy, whatever else the directory holds, including a
    /// forged acceptance receipt and a launch record rewritten to a lenient
    /// policy. A consistent draft written the same way is collected.
    // trace:BUG-2707 | ai:claude
    #[test]
    fn bug_2707_launcher_validates_the_collected_draft_under_its_own_policy() {
        use sha2::{Digest, Sha256};
        let contradictory = approved(serde_json::json!(["P3: rename the helper"])).to_string();
        let (_tmp, launch) = launch_under("");
        launch.place(&contradictory);
        // The receipt shape an earlier revision trusted.
        let sha = format!("{:x}", Sha256::digest(contradictory.as_bytes()));
        std::fs::write(
            launch.path.with_file_name("submitted.json"),
            serde_json::json!({"version": 1, "sha256": sha}).to_string(),
        )
        .unwrap();
        let err = launch
            .collect::<()>(|_| panic!("contradictory approval recorded"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("reviewer draft refused"), "{err}");
        assert!(err.contains("1 unresolved finding"), "{err}");
        assert!(err.contains("\"request-changes\""), "{err}");
        // An accepted submission followed by a raw overwrite is refused too.
        let (_tmp, launch) = launch_under("");
        launch.submit(&payload().to_string()).unwrap();
        assert!(launch.read().is_ok());
        launch.place(&contradictory);
        let err = launch
            .collect::<()>(|_| panic!("edited approval recorded"))
            .unwrap_err();
        assert!(err.to_string().contains("1 unresolved finding"));
        // The parent blocks p2. The reviewer rewrites the launch record to a
        // policy with no list: its own submission now accepts the approval,
        // and the launcher, which never reads that record, still refuses it.
        let deferred = serde_json::json!({"disposition":"deferred","rationale":"later is fine"});
        let draft = approved(serde_json::json!([finding("p2", deferred)])).to_string();
        let (_tmp, launch) = launch_under(TIERS);
        assert!(launch.submit(&draft).is_err());
        let record = launch.path.with_file_name(LAUNCH_FILE);
        let mut value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&record).unwrap()).unwrap();
        value["policy"] = crate::gate::kernel_deps::review_blocking::to_snapshot(&policy(""));
        std::fs::write(&record, value.to_string()).unwrap();
        submit_draft(launch.launch_dir()).unwrap();
        let err = format!("{:#}", launch.read().unwrap_err());
        assert!(err.contains("in blocking class p2"), "{err}");
        // A consistent draft needs no provenance: it is validated and collected.
        let (_tmp, launch) = launch_under("");
        launch.place(&payload().to_string());
        assert_eq!(launch.read().unwrap().verdict, "request-changes");
    }
    #[test]
    fn bug_2707_collection_holds_lock_while_recording() {
        use std::os::fd::AsRawFd;
        let (_tmp, launch) = fixture();
        write(&launch, &payload());
        let contender = File::open(launch.launch_dir()).unwrap();
        let try_lock =
            || unsafe { libc::flock(contender.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        launch
            .collect(|_| {
                assert_eq!(try_lock(), -1);
                assert_eq!(
                    std::io::Error::last_os_error().kind(),
                    std::io::ErrorKind::WouldBlock
                );
                assert!(launch.path.exists());
                Ok(())
            })
            .unwrap()
            .unwrap();
        assert!(launch.path.with_file_name("recorded.json").exists());
        assert_eq!(try_lock(), 0);
    }

    /// The default-policy remedy states the rule the recorder applies: an
    /// explicit deferral needs severity, disposition and a one-line
    /// rationale, and no `blocking_tier`. The skill's own example is accepted.
    // trace:BUG-2707 | ai:claude
    #[test]
    fn bug_2707_default_policy_remedy_matches_the_recorder_rule() {
        let (tmp, launch) = launch_under("");
        let err = refusal(
            &launch,
            &approved(serde_json::json!(["P3: rename the helper"])),
        );
        assert!(err.contains("\"disposition\":\"deferred\""), "{err}");
        assert!(err.contains("\"rationale\""), "{err}");
        assert!(!err.contains("blocking_tier"), "{err}");
        let example = r#"{"text":"Document the fallback","severity":"cosmetic","disposition":"deferred","rationale":"The implemented behavior is correct and tested"}"#;
        let skill = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../aida-core/templates/skills/aida-review.md"),
        )
        .unwrap();
        assert!(
            skill.contains(example),
            "the skill no longer shows this example"
        );
        assert!(
            serde_json::from_str::<serde_json::Value>(example).unwrap()["blocking_tier"].is_null()
        );
        let accepted = launch
            .submit(&approved(serde_json::json!([example])).to_string())
            .unwrap();
        assert_eq!(accepted.verdict, "approved");
        // trace:TASK-3257 | ai:codex
        let recorded = rv::build_verdict_object(
            tmp.path(),
            &rv::verdict_path(tmp.path(), "TASK-3257"),
            Some("approved"),
            None,
            None,
            None,
            &accepted.record_findings(),
            "reviewer",
        )
        .unwrap();
        assert!(rv::disposition_verdict(&recorded).approves());
        assert_eq!(
            recorded["finding_dispositions"][0]["disposition"],
            "deferred"
        );
        // A multi-line rationale is not a deferral, exactly as the recorder rules.
        let multi = serde_json::json!({"text":"t","severity":"minor","disposition":"deferred","rationale":"a\nb"}).to_string();
        assert!(launch
            .submit(&approved(serde_json::json!([multi])).to_string())
            .is_err());
    }
    /// Under a configured list, findings that block whatever the list says
    /// are named as such and never offered restructuring: request-changes is
    /// the only remedy. Restructuring is offered only for a finding with no
    /// registry tier.
    // trace:BUG-2707 | ai:claude
    #[test]
    fn bug_2707_intrinsically_blocking_findings_get_request_changes_only() {
        // Neither security nor test-gap is on this list.
        let config = "[review]\nblocking_tiers = [\"p1\"]\n";
        for (name, extra_tier, extra, what) in [
            (
                "security tier",
                "security-authority-bypass",
                serde_json::json!({}),
                "security or authority-bypass",
            ),
            (
                "security class on a p3",
                "p3",
                serde_json::json!({"class": "security"}),
                "security or authority-bypass",
            ),
            (
                "test gap in gate code",
                "test-gap",
                serde_json::json!({"file": "aida-cli-lib/src/gate/ship.rs"}),
                "test gap in gate",
            ),
            (
                "ADR-76 spelling",
                "mutation-kill",
                serde_json::json!({}),
                "test gap in gate",
            ),
        ] {
            let (_tmp, launch) = launch_under(config);
            let err = refusal(
                &launch,
                &approved(serde_json::json!([finding(extra_tier, extra)])),
            );
            assert!(err.contains("always blocking"), "{name}: {err}");
            assert!(err.contains(what), "{name}: {err}");
            assert!(
                err.contains("request-changes is the only remedy"),
                "{name}: {err}"
            );
            assert!(!err.contains("(b)"), "{name}: {err}");
            assert!(!err.contains("write it as"), "{name}: {err}");
        }
        // A listed class alone is not restructurable either.
        let (_tmp, launch) = launch_under(config);
        let err = refusal(
            &launch,
            &approved(serde_json::json!([finding("p1", serde_json::json!({}))])),
        );
        assert!(err.contains("in blocking class p1"), "{err}");
        assert!(!err.contains("(b)"), "{err}");
        // Mixed with an unclassified finding: restructuring is offered for
        // that one only, and the draft still needs request-changes.
        let err = refusal(
            &launch,
            &approved(serde_json::json!([
                finding("security", serde_json::json!({})),
                "style: wrap the long line"
            ])),
        );
        assert!(
            err.contains("#1 \"security observation\": always blocking"),
            "{err}"
        );
        assert!(
            err.contains("#2 \"style: wrap the long line\": no registry \"blocking_tier\""),
            "{err}"
        );
        assert!(
            err.contains("(b) only for a finding marked `no registry"),
            "{err}"
        );
        assert!(err.contains("request-changes is the only remedy"), "{err}");
        // An ordinary test gap outside sensitive code still defers.
        let (_tmp, launch) = launch_under(config);
        launch
            .submit(
                &approved(serde_json::json!([finding(
                    "test-gap",
                    serde_json::json!({"file": "docs/guide.md"})
                )]))
                .to_string(),
            )
            .unwrap();
    }
    /// The submission agrees with the recorder on everything it accepts.
    // trace:BUG-2707 | ai:claude
    #[test]
    fn bug_2707_consistent_drafts_are_accepted() {
        let deferred = serde_json::json!({"disposition":"deferred","rationale":"cosmetic; a follow-up is enough"});
        for (name, value, config) in [
            ("approved, no findings", approved(serde_json::json!([])), ""),
            (
                "approved, explicit deferrals",
                approved(serde_json::json!([
                    finding("p3", deferred.clone()),
                    finding("style", deferred.clone())
                ])),
                "",
            ),
            (
                "approved, below the list",
                approved(serde_json::json!([
                    finding("p3", serde_json::json!({})),
                    finding("style", serde_json::json!({}))
                ])),
                TIERS,
            ),
            ("request-changes, plain findings", payload(), ""),
            ("request-changes under a list", payload(), TIERS),
        ] {
            let (_tmp, launch) = launch_under(config);
            let body = value.to_string();
            let draft = launch
                .submit(&body)
                .unwrap_or_else(|e| panic!("{name}: {e:#}"));
            // The accepted bytes are the submitted bytes, and the parent reads them.
            assert_eq!(
                std::fs::read_to_string(&launch.path).unwrap(),
                body,
                "{name}"
            );
            assert_eq!(launch.read().unwrap().findings, draft.findings, "{name}");
            // What the submission accepts, the recorder's own decision accepts.
            let decided = crate::gate::kernel_deps::review_blocking::apply_policy(
                &policy(config),
                &draft.record_findings(),
                &[],
            );
            assert_eq!(
                rv::incoming_disposition(&draft.verdict, &decided),
                rv::VerdictKind::parse(&draft.verdict),
                "{name}"
            );
        }
    }
    /// A list that cannot be honoured blocks every finding, deferrals
    /// included, and the message offers request-changes only.
    // trace:BUG-2707 | ai:claude
    #[test]
    fn bug_2707_unreadable_policy_refuses_even_a_deferred_approval() {
        let config = "[review]\nblocking_tiers = [\"nonsense\"]\n";
        assert!(policy(config).fails_closed());
        let (_tmp, launch) = launch_under(config);
        let deferred = serde_json::json!({"disposition":"deferred","rationale":"later is fine"});
        let err = refusal(
            &launch,
            &approved(serde_json::json!([finding("p3", deferred)])),
        );
        assert!(err.contains("none can be deferred"), "{err}");
        assert!(!err.contains("(b)"), "{err}");
        launch
            .submit(&approved(serde_json::json!([])).to_string())
            .unwrap();
    }
    /// The policy is the launching project's, recorded in the launch: the
    /// same draft is decided the same way whichever checkout or directory
    /// the reviewer submits from, and a launch record that carries no
    /// readable policy fails closed.
    // trace:BUG-2707 | ai:claude
    #[test]
    fn bug_2707_submission_is_decided_by_the_parent_launch_policy() {
        use crate::gate::kernel_deps::review_blocking as rb;
        let deferred = serde_json::json!({"disposition":"deferred","rationale":"later is fine"});
        let draft = approved(serde_json::json!([finding("p2", deferred)]));
        // A checkout without the list (a private review clone, another
        // project) would pass this approval under its own policy.
        let elsewhere = policy("");
        assert_eq!(
            rv::approval_refusal(
                &elsewhere,
                "approved",
                &[draft["findings"][0].as_str().unwrap().to_string()]
            ),
            None
        );
        // The parent blocks p2: the submission refuses, with no reference to
        // the directory it runs from.
        let (_tmp, strict) = launch_under(TIERS);
        let err = refusal(&strict, &draft);
        assert!(err.contains("in blocking class p2"), "{err}");
        // The parent has no list: the same draft is accepted.
        let (_tmp, lenient) = launch_under("");
        lenient.submit(&draft.to_string()).unwrap();
        // The recorded policy round-trips every shape.
        for config in ["", TIERS, "[review]\nblocking_tiers = [\"nonsense\"]\n"] {
            let effective = policy(config);
            let restored = rb::from_snapshot(&rb::to_snapshot(&effective));
            assert_eq!(restored.policy, effective.policy, "{config}");
            assert_eq!(
                restored.fails_closed(),
                effective.fails_closed(),
                "{config}"
            );
        }
        // A launch record whose policy is missing or unrecognised fails closed.
        for policy_value in [
            serde_json::Value::Null,
            serde_json::json!({"blocking": "tiers", "tiers": ["typo"]}),
            serde_json::json!({"blocking": "tiers"}),
            serde_json::json!({"blocking": "later"}),
        ] {
            assert!(
                rb::from_snapshot(&policy_value).fails_closed(),
                "{policy_value}"
            );
            let (_tmp, launch) = launch_under("");
            let record = launch.path.with_file_name(LAUNCH_FILE);
            let mut value: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&record).unwrap()).unwrap();
            value["policy"] = policy_value.clone();
            std::fs::write(&record, value.to_string()).unwrap();
            let err = refusal(&launch, &draft);
            assert!(
                err.contains("none can be deferred"),
                "{policy_value}: {err}"
            );
        }
    }
    /// The submission applies the launcher's schema and launch binding, and
    /// each refusal leaves nothing accepted.
    // trace:BUG-2707 | ai:claude
    #[test]
    fn bug_2707_submission_applies_the_schema_and_launch_binding() {
        let (tmp, launch) = launch_under("");
        let mut wrong_pr = payload();
        wrong_pr["pr"] = 60.into();
        let err = refusal(&launch, &wrong_pr);
        assert!(err.contains("set \"pr\" to 59"), "{err}");
        let mut wrong_sha = payload();
        wrong_sha["reviewed_sha"] = "ffffffffffffffffffffffffffffffffffffffff".into();
        let err = refusal(&launch, &wrong_sha);
        assert!(
            err.contains(&format!("this launch reviews {HEAD}")),
            "{err}"
        );
        for (field, value) in [
            ("version", serde_json::json!(2)),
            ("reviewed_sha", serde_json::json!("0123456")),
            ("verdict", serde_json::json!("approved if green")),
            ("summary", serde_json::json!(" ")),
            ("recorded_by", serde_json::json!("forged")),
        ] {
            let mut data = payload();
            data[field] = value;
            assert!(launch.submit(&data.to_string()).is_err(), "{field}");
        }
        let mut waiting = payload();
        waiting["verdict"] = "waiting".into();
        assert!(launch.submit(&waiting.to_string()).is_err());
        std::fs::remove_file(&launch.path).unwrap();
        let err = format!("{:#}", submit_draft(launch.launch_dir()).unwrap_err());
        assert!(err.contains("no draft to submit at"), "{err}");
        assert!(err.contains("draft.json"), "{err}");
        // Not a launch directory.
        let err = format!("{:#}", submit_draft(tmp.path()).unwrap_err());
        assert!(err.contains("is not a review launch directory"), "{err}");
        let err = format!(
            "{:#}",
            submit_draft(&tmp.path().join("absent")).unwrap_err()
        );
        assert!(err.contains("no review launch directory"), "{err}");
    }
    /// The current draft is opened once, without following links or waiting
    /// on a FIFO, and the size and file-type checks are made on that handle.
    // trace:BUG-2707 | ai:claude
    #[test]
    fn bug_2707_submission_reads_one_bounded_no_follow_handle() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let watchdog = std::thread::spawn(move || {
            if matches!(
                wait.recv_timeout(std::time::Duration::from_secs(30)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ) {
                eprintln!("review draft submission FIFO test exceeded 30 seconds");
                std::process::exit(124);
            }
        });
        let (tmp, launch) = launch_under("");
        let pending = launch.path.clone();
        let submit = || submit_draft(launch.launch_dir());
        let other = tmp.path().join("other.json");
        std::fs::write(&other, payload().to_string()).unwrap();
        std::os::unix::fs::symlink(&other, &pending).unwrap();
        assert!(submit().is_err(), "symlink");
        std::fs::remove_file(&pending).unwrap();
        std::fs::hard_link(&other, &pending).unwrap();
        assert!(submit().is_err(), "hard link");
        std::fs::remove_file(&pending).unwrap();
        let name = std::ffi::CString::new(pending.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        // O_NONBLOCK must refuse without waiting for a FIFO writer.
        assert!(submit().is_err(), "fifo");
        std::fs::remove_file(&pending).unwrap();
        File::create(&pending).unwrap().set_len(LIMIT + 1).unwrap();
        assert!(submit().is_err(), "oversize");
        std::fs::remove_file(&pending).unwrap();
        assert!(!launch.path.exists());
        std::fs::write(&pending, payload().to_string()).unwrap();
        submit().unwrap();
        drop(done);
        watchdog.join().unwrap();
    }
    /// A review-gated WAITING draft is refused at submission, while the
    /// reviewer still runs, when it names no specific dependency, only an
    /// aggregate check, or a whitespace-padded detail (serde skips the
    /// trimming `FromStr` does). Stray needs on a non-waiting draft are
    /// refused under either mode. trace:STORY-2897 | ai:claude
    #[test]
    fn story_2897_submit_draft_validates_needs_under_the_launch_landing_policy() {
        use crate::landing_policy::{LandingMode, LandingPolicy};
        let gated = LandingPolicy {
            mode: LandingMode::ReviewGated,
            ci_gated_checks: vec!["Build".into()],
            ..LandingPolicy::default()
        };
        let tmp = tempfile::tempdir().unwrap();
        let launch =
            LaunchDraft::prepare(tmp.path(), 59, HEAD.into(), &policy(""), &gated).unwrap();
        let waiting = |needs: serde_json::Value| {
            let mut value = payload();
            value["verdict"] = "waiting".into();
            value["findings"] = serde_json::json!([]);
            value["needs"] = needs;
            value
        };
        for needs in [
            serde_json::json!([]),
            serde_json::json!([{"kind": "check", "detail": "Build"}]),
            serde_json::json!([{"kind": "test", "detail": " foo::bar "}]),
        ] {
            assert!(
                launch.submit(&waiting(needs.clone()).to_string()).is_err(),
                "{needs} must be refused at submission"
            );
            // The parent's own read applies the same rule.
            assert!(launch.read().is_err(), "{needs}");
        }
        let ok = waiting(serde_json::json!([{"kind": "test", "detail": "foo::bar"}]));
        assert_eq!(launch.submit(&ok.to_string()).unwrap().needs.len(), 1);
        let mut stray = payload();
        stray["needs"] = serde_json::json!([{"kind": "test", "detail": "foo::bar"}]);
        assert!(refusal(&launch, &stray).contains("only to a waiting verdict"));
        // A launch record with no landing data fails closed to review-gated.
        let (_t, legacy) = launch_under("");
        let path = legacy.launch_dir().join(LAUNCH_FILE);
        let mut record: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        record.as_object_mut().unwrap().remove("landing");
        std::fs::write(&path, record.to_string()).unwrap();
        assert!(legacy
            .submit(&waiting(serde_json::json!([])).to_string())
            .is_err());
    }
    /// The prompt's command survives a shell when the review tree's path
    /// holds whitespace and a quote, and every handoff instruction makes
    /// acceptance the condition for exiting.
    // trace:BUG-2707 | ai:claude
    #[cfg(unix)]
    #[test]
    fn bug_2707_prompt_command_is_shell_quoted_and_gates_exit_on_acceptance() {
        let tmp = tempfile::tempdir().unwrap();
        let tree = tmp.path().join("re view's $(tree) `x`");
        std::fs::create_dir_all(&tree).unwrap();
        let launch = LaunchDraft::prepare(
            &tree,
            59,
            HEAD.into(),
            &policy(""),
            &crate::landing_policy::LandingPolicy::default(),
        )
        .unwrap();
        let rendered = launch.prompt("fresh review");
        let command = launch.submit_command();
        assert!(rendered.contains(&command), "{rendered}");
        let argv = command
            .strip_prefix("aida review submit-draft ")
            .expect("the command names the subcommand first");
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", &format!("printf '%s\\n' {argv}")])
            .output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8(out.stdout)
                .unwrap()
                .trim_end_matches('\n'),
            launch.launch_dir().to_str().unwrap(),
            "one argument, uninterpreted"
        );
        // The same string, parsed by a shell, submits this launch's draft.
        std::fs::write(launch.path.clone(), payload().to_string()).unwrap();
        let out = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                &format!("for a in {argv}; do printf '%s\\n' \"$a\"; done | wc -l"),
            ])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), "1");
        submit_draft(launch.launch_dir()).unwrap();
        assert!(launch.read().is_ok());

        assert!(rendered.contains("Any unresolved finding means request-changes"));
        assert!(rendered.contains("Exit only after the submission command has accepted the draft"));
        assert!(
            !rendered.contains("Once the draft is written"),
            "{rendered}"
        );
        assert!(!rendered.contains("check-draft"), "{rendered}");
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../aida-core/templates");
        for doc in ["commands/aida-review.md", "skills/aida-review.md"] {
            let text = std::fs::read_to_string(root.join(doc)).unwrap();
            let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(flat.contains("aida review submit-draft"), "{doc}");
            assert!(
                flat.contains("Exit only after the submission is accepted"),
                "{doc}"
            );
            assert!(!flat.contains("there and exit"), "{doc}");
            assert!(!flat.contains("check-draft"), "{doc}");
        }
    }
    #[test]
    fn standalone_review_verdict_draft_rejects_wrong_missing_and_authority_fields() {
        let (_tmp, launch) = fixture();
        assert!(LaunchDraft::prepare_local(_tmp.path(), 59, String::new()).is_err());
        for field in [
            "reviewer_draft",
            "recorded_by",
            "recorder_attestation",
            "release_grant",
            "covered_specs",
            "ledger",
            "command",
        ] {
            let mut value = payload();
            value[field] = serde_json::json!({"grant_id":"forged"});
            write(&launch, &value);
            assert!(launch.read().is_err(), "{field}");
        }
        for (field, value) in [
            ("version", serde_json::json!(2)),
            ("pr", serde_json::json!(60)),
            ("reviewed_sha", serde_json::json!("0123456")),
            (
                "reviewed_sha",
                serde_json::json!("ffffffffffffffffffffffffffffffffffffffff"),
            ),
            ("verdict", serde_json::json!("approved if green")),
            ("summary", serde_json::json!("")),
        ] {
            let mut data = payload();
            data[field] = value;
            write(&launch, &data);
            assert!(launch.read().is_err(), "{field}");
        }
        for field in ["reviewed_sha", "findings", "summary", "pr"] {
            let mut data = payload();
            data.as_object_mut().unwrap().remove(field);
            write(&launch, &data);
            assert!(launch.read().is_err(), "{field}");
        }
        launch.place("{\"version\":1,\"version\":1}");
        assert!(launch.read().is_err());
    }
    #[test]
    fn standalone_review_verdict_draft_rejects_links_fifo_oversize_and_malformed() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let watchdog = std::thread::spawn(move || {
            if matches!(
                wait.recv_timeout(std::time::Duration::from_secs(30)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ) {
                eprintln!("review draft FIFO test exceeded 30 seconds");
                std::process::exit(124);
            }
        });
        use std::os::unix::fs::symlink;
        let (tmp, launch) = fixture();
        let other = tmp.path().join("other.json");
        std::fs::write(&other, serde_json::to_vec(&payload()).unwrap()).unwrap();
        symlink(&other, &launch.path).unwrap();
        assert!(launch.read().is_err());
        std::fs::remove_file(&launch.path).unwrap();
        std::fs::hard_link(&other, &launch.path).unwrap();
        assert!(launch.read().is_err());
        std::fs::remove_file(&launch.path).unwrap();
        let name = std::ffi::CString::new(launch.path.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        // O_NONBLOCK must refuse without waiting for a FIFO writer.
        assert!(launch.read().is_err());
        std::fs::remove_file(&launch.path).unwrap();
        let file = File::create(&launch.path).unwrap();
        file.set_len(LIMIT + 1).unwrap();
        assert!(launch.read().is_err());
        launch.place("{broken");
        assert!(launch.read().is_err());
        drop(done);
        watchdog.join().unwrap();
    }
    #[test]
    fn standalone_review_verdict_draft_pins_directory_and_excludes_old_launches() {
        let (tmp, first) = fixture();
        write(&first, &payload());
        let second = LaunchDraft::prepare_local(tmp.path(), 59, HEAD.into()).unwrap();
        assert!(first.validate_current_head(Some(HEAD)).is_ok());
        assert!(first.validate_current_head(None).is_err());
        assert!(first
            .validate_current_head(Some("ffffffffffffffffffffffffffffffffffffffff"))
            .is_err());
        assert_ne!(first.path, second.path);
        assert!(second.read().is_err());
        let dir = first.path.parent().unwrap();
        let moved = dir.with_extension("moved");
        std::fs::rename(dir, &moved).unwrap();
        std::fs::create_dir(dir).unwrap();
        let mut forged = payload();
        forged["summary"] = serde_json::json!("replacement");
        write(&first, &forged);
        assert_eq!(first.read().unwrap().summary, "complete rationale");
        let (_tmp, mut stale) = fixture();
        write(&stale, &payload());
        stale.since = SystemTime::now() + std::time::Duration::from_secs(60);
        assert!(stale.read().is_err());
    }
}

#[cfg(test)]
mod standalone_review_verdict_parent_tests {
    use super::*;
    use aida_core::DatabaseBackend;

    struct Fixture {
        tmp: tempfile::TempDir,
        _env: crate::test_env::EnvVarsGuard,
        root: PathBuf,
        head: String,
        parent: String,
        child: String,
        since: SystemTime,
        review_target: (&'static str, &'static str),
    }
    impl Fixture {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().join("project");
            let home = tmp.path().join("home");
            std::fs::create_dir_all(&root).unwrap();
            std::fs::create_dir_all(&home).unwrap();
            let mut env = crate::test_env::EnvVarsGuard::apply(&[
                ("HOME", Some(home.to_str().unwrap())),
                ("AIDA_HOME", Some(home.to_str().unwrap())),
                ("AIDA_PROJECT_ROOT", Some(root.to_str().unwrap())),
                ("AIDA_DRIVE_ROOT", Some(root.to_str().unwrap())),
                ("AIDA_REVIEW_VERDICT_FILE", None),
                ("AIDA_SESSION_GRANT", None),
                ("AIDA_CONTAINED", None),
                ("AIDA_STANDALONE_IMPLEMENTER", None),
                ("AIDA_SESSION_ID", None),
                ("AIDA_AGENT_TYPE", Some("codex")),
                ("AIDA_AGENT_NAME", Some("stub-reviewer")),
                // The stub `ssh` on PATH must win over a host override.
                // trace:BUG-2925 | ai:claude
                ("GIT_SSH_COMMAND", None),
                ("GIT_SSH", None),
            ]);
            let head = crate::test_git::commit_fixture(&root);
            // This local fixture supplies its own default-branch evidence.
            // trace:BUG-2925 | ai:claude
            for args in [
                ["update-ref", "refs/remotes/origin/main", "HEAD"],
                [
                    "symbolic-ref",
                    "refs/remotes/origin/HEAD",
                    "refs/remotes/origin/main",
                ],
            ] {
                assert!(crate::test_git::git_command()
                    .arg("-C")
                    .arg(&root)
                    .args(args)
                    .status()
                    .unwrap()
                    .success());
            }
            let parent = sa::test_support::mint_grant_for(
                &root,
                &crate::current_user_id(None),
                "advisor",
                &["reviewer"],
            );
            env.set_key(sa::GRANT_ENV, &parent);
            let since = SystemTime::now();
            let child = crate::launch::issue_launch_child(
                &root,
                "reviewer",
                &crate::current_user_id(None),
                false,
            )
            .unwrap()
            .id;
            let store = crate::detect_distributed_store_from(&root).unwrap();
            let backend = crate::test_env::home_fixture_cached_backend(
                &store,
                &aida_core::CachedGitBackend::default_cache_path(&store),
            )
            .unwrap();
            let mut req = aida_core::Requirement::new("reviewed change".into(), "fixture".into());
            req.spec_id = Some("STORY-77".into());
            req.status = aida_core::RequirementStatus::InProgress;
            backend.add_requirement(req).unwrap();
            Self {
                tmp,
                _env: env,
                root,
                head,
                parent,
                child,
                since,
                review_target: ("STORY-77", "change (STORY-77)"),
            }
        }
        fn reviewer(&self) -> Result<VerifiedReviewer> {
            VerifiedReviewer::from_launch(
                &self.root,
                &self.child,
                &self.parent,
                self.since,
                "independent-review-session",
            )
        }
        fn record(
            &self,
            verdict: &str,
            findings: &[String],
            reviewer: Option<&VerifiedReviewer>,
        ) -> Result<()> {
            crate::with_review_pr_subject(
                crate::ReviewPrSubject {
                    head_ref: "feature".into(),
                    commit_subjects: vec![self.review_target.1.into()],
                },
                || {
                    crate::handle_review_record_context_at(
                        self.root.clone(),
                        self.review_target.0,
                        verdict,
                        Some(&self.head),
                        Some("feature"),
                        Some("complete child rationale"),
                        findings,
                        &[],
                        Some(59),
                        false,
                        |_, _| Ok(self.head.clone()),
                        reviewer,
                    )
                },
            )
        }
    }
    #[cfg(unix)]
    #[test]
    fn standalone_review_verdict_parent_records_after_unbound_child_refusal_and_retries() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let mut f = Fixture::new();
        let launch = LaunchDraft::prepare_local(&f.root, 59, f.head.clone()).unwrap();
        let refused = ra::with_identity_source(ra::IdentitySource::default(), || {
            f.record("approved", &[], None)
        })
        .unwrap_err();
        assert!(
            format!("{refused:#}").contains("no identity AIDA can bind"),
            "{refused:#}"
        );
        // An external child needs only write access to its data file, no grant
        // selector, identity variables, model logs or command replay.
        let body = serde_json::json!({"version":1,"pr":59,"reviewed_sha":f.head,"verdict":"approved","summary":"complete child rationale","findings":[]});
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "cat > \"$1\"", "stub"])
            .arg(&launch.path)
            .env_clear()
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(body.to_string().as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
        let draft = launch.read().unwrap();
        let reviewer = f.reviewer().unwrap().with_draft(&launch, &draft).unwrap();
        // The full-CI fixture installs a synthetic GitHub origin. Later reads
        // must resolve against this local repository instead of contacting it.
        // trace:BUG-2925 | ai:claude
        let remote = f.tmp.path().join("fixture-remote.git");
        assert!(crate::test_git::git_command()
            .args(["clone", "--bare", "-q"])
            .arg(&f.root)
            .arg(&remote)
            .status()
            .unwrap()
            .success());
        crate::test_exec::write_executable(
            &f.root.join("ssh"),
            &format!(
                "#!/bin/sh\n[ \"$1\" = -G ] && exit 0\n\
                 for arg in \"$@\"; do last=$arg; done\n\
                 if [ \"$last\" != \"git-upload-pack 'o/r.git'\" ]; then\n\
                 touch '{}'\nexit 99\nfi\n\
                 exec git upload-pack '{}'\n",
                f.root.join(".aida/unexpected-ssh").display(),
                remote.display()
            ),
        );
        f._env
            .set_key("PATH", format!("{}:/usr/bin:/bin", f.root.display()));
        crate::review_watch::test_apply_recorded_full_ci(&f.root, 59, &f.head, || {
            let subject = crate::ReviewPrSubject {
                head_ref: "feature".into(),
                commit_subjects: vec!["change (STORY-77)".into()],
            };
            crate::with_review_pr_subject(subject, || {
                crate::record_reviewer_draft(f.root.clone(), "STORY-77", &draft, &reviewer)
            })
            .unwrap()
        });
        let checks = crate::queue_cmd::StandaloneVerdictChecks {
            project_root: &f.root,
            pr: 59,
            head_sha: Some(f.head.clone()),
            launcher_grant: Some(f.parent.clone()),
            child_grant: Some(f.child.clone()),
        };
        let sidecar = f.root.join(".aida/review-verdicts/STORY-77.json");
        std::fs::write(&sidecar, serde_json::json!({"verdict":"approved","reviewed_sha":f.head,"summary":"unstamped sidecar"}).to_string()).unwrap();
        // trace:BUG-2729 | ai:codex
        let collected = rv::verify_recorded_draft(
            &f.root,
            &rv::verdict_path(&f.root, "PR-59"),
            &["STORY-77".into()],
            f.since,
            &checks,
        )
        .unwrap();
        assert_eq!(
            collected.verdict.summary.as_deref(),
            Some("complete child rationale")
        );
        std::fs::remove_file(sidecar).unwrap();
        let recorded = rv::read_recorded_verdict(&f.root, "PR-59").unwrap();
        assert_eq!(recorded.reviewed_sha.as_deref(), Some(f.head.as_str()));
        assert_eq!(
            recorded.summary.as_deref(),
            Some("complete child rationale")
        );
        let att = recorded.attestation.unwrap();
        assert_eq!(att.grant_id.as_deref(), Some(f.child.as_str()));
        assert!(att
            .identity
            .contains(&"session:independent-review-session".into()));
        let before = crate::gate::ledger::project::verdict_records(&f.root, "PR-59").len();
        f.record(&draft.verdict, &draft.findings, Some(&reviewer))
            .unwrap();
        assert_eq!(
            crate::gate::ledger::project::verdict_records(&f.root, "PR-59").len(),
            before
        );
        assert!(
            launch.path.exists(),
            "draft retained for retry until durable collection"
        );
        let mut changed = launch.read().unwrap();
        changed.summary.push_str(" changed");
        let changed_context = f.reviewer().unwrap().with_draft(&launch, &changed).unwrap();
        assert!(
            f.record(&changed.verdict, &changed.findings, Some(&changed_context))
                .is_err(),
            "changed replay must refuse"
        );
        f.record(
            "request-changes",
            &["later review defect".into()],
            Some(&f.reviewer().unwrap()),
        )
        .unwrap();
        assert!(
            f.record(&draft.verdict, &draft.findings, Some(&reviewer))
                .is_err(),
            "older replay must not displace a later review"
        );
        assert!(
            !f.root.join(".aida/unexpected-ssh").exists(),
            "the synthetic forge fixture must query only its local upload-pack"
        );

        let _ = &f.tmp;
    }
    // trace:BUG-2864 | ai:codex
    #[test]
    fn bug_2864_refs_refusal_is_collected_and_held() -> Result<()> {
        if crate::test_env::run_path_isolated_test() {
            return Ok(());
        }
        use crate::gate::ledger::{project, ChangeKey};
        use crate::gate::merge_hold_core::{hold_lock_path, read_hold_record};
        let mut f = Fixture::new();
        f.review_target = ("PR-59", "change (Refs STORY-77)");
        let launch = LaunchDraft::prepare_local(&f.root, 59, f.head.clone())?;
        let body = serde_json::json!({"version":1,"pr":59,"reviewed_sha":f.head,
            "verdict":"request-changes","summary":"complete child rationale","findings":[]});
        launch.place(&body.to_string());
        let draft = launch.read()?;
        let reviewer = f.reviewer()?.with_draft(&launch, &draft)?;
        f.record(&draft.verdict, &draft.findings, Some(&reviewer))?;
        let path = rv::verdict_path(&f.root, "PR-59");
        let collected =
            rv::verify_recorded_draft(&f.root, &path, &[], f.since, &checks(&f)).unwrap();
        assert!(collected.verdict.kind.requires_changes());
        let events = || project::events(&f.root, ChangeKey::pr(59)).len();
        let before = events();
        let lock = hold_lock_path(&f.root, 59);
        std::fs::create_dir_all(&lock)?;
        let arm = || crate::merge_hold::arm_collected_refusal(&f.root, 59, &collected);
        let error = retry_hold(59, arm).unwrap_err().to_string();
        assert!(error.contains("refusal is recorded but the merge hold is missing"));
        assert!(error.contains("aida merge-hold add 59"));
        assert!(read_hold_record(&f.root, 59).is_none());
        assert!(retry_hold(59, || arm()
            .inspect_err(|_| std::fs::remove_dir(&lock).unwrap()))?);
        assert!(read_hold_record(&f.root, 59).is_some());
        f.record(&draft.verdict, &draft.findings, Some(&reviewer))?;
        assert_eq!(project::verdict_records(&f.root, "PR-59").len(), 1);
        assert_eq!(events(), before + 1);
        for (label, diagnostic) in [
            ("PR-60", "named change differs"),
            ("BUG-999", "could not park BUG-999"),
        ] {
            f.review_target.0 = label;
            let refused = f.record(&draft.verdict, &draft.findings, Some(&reviewer));
            assert!(refused.unwrap_err().to_string().contains(diagnostic));
        }
        Ok(())
    }
    fn checks(f: &Fixture) -> crate::queue_cmd::StandaloneVerdictChecks<'_> {
        crate::queue_cmd::StandaloneVerdictChecks {
            project_root: &f.root,
            pr: 59,
            head_sha: Some(f.head.clone()),
            launcher_grant: Some(f.parent.clone()),
            child_grant: Some(f.child.clone()),
        }
    }
    // trace:BUG-2829 | ai:codex
    #[test]
    fn bug_2829_collects_refs_refusal_after_deferred_delivery() -> Result<()> {
        if crate::test_env::run_path_isolated_test() {
            return Ok(());
        }
        let mut f = Fixture::new();
        f.review_target = ("PR-59", "change (Refs STORY-77)");
        let config = f.root.join(".aida/config.toml");
        let original = std::fs::read_to_string(&config).unwrap_or_default();
        std::fs::write(
            &config,
            format!("{original}\n[review]\ndeferred_findings = \"comment\"\n"),
        )?;
        crate::review_blocking::commit_config_for_test(&f.root);
        let launch = LaunchDraft::prepare_local(&f.root, 59, f.head.clone())?;
        let body = serde_json::json!({"version":1,"pr":59,"reviewed_sha":f.head,
            "verdict":"request-changes","summary":"complete child rationale",
            "findings":[deferred(1), "blocking defect"]});
        launch.place(&body.to_string());
        let collect = || {
            launch.collect(|draft| {
                let reviewer = f.reviewer()?.with_draft(&launch, &draft)?;
                f.record(&draft.verdict, &draft.record_findings(), Some(&reviewer))?;
                let path = rv::verdict_path(&f.root, "PR-59");
                rv::verify_recorded_draft(&f.root, &path, &[], f.since, &checks(&f))
                    .map_err(anyhow::Error::msg)
            })
        };
        let store = crate::detect_distributed_store_from(&f.root).unwrap();
        let lock = aida_core::db::store_write_lock_path(&store);
        let saved = lock.with_extension("saved");
        std::fs::rename(&lock, &saved)?;
        std::fs::create_dir(&lock)?;
        let Err(error) = collect() else {
            panic!("the store write failure must refuse collection");
        };
        assert!(format!("{error:#}").contains("deferred findings pending"));
        assert!(launch.path.exists());
        assert!(!launch.path.with_file_name("recorded.json").exists());
        std::fs::remove_dir(&lock)?;
        std::fs::rename(saved, lock)?;
        let collected = collect()?.expect("the retained refusal is collected");
        assert_eq!(collected.verdict.kind, rv::VerdictKind::RequestChanges);
        assert_eq!(
            collected.verdict.findings,
            ["P3 follow-up 1", "blocking defect"]
        );
        assert!(!launch.path.exists());
        assert!(launch.path.with_file_name("recorded.json").exists());
        assert!(crate::merge_hold::arm_collected_refusal(
            &f.root, 59, &collected
        )?);
        assert!(crate::gate::merge_hold_core::read_hold(&f.root, 59).is_some());
        Ok(())
    }
    fn deferred(n: u32) -> String {
        serde_json::json!({"text": format!("P3 follow-up {n}"), "severity": "minor",
            "disposition": "deferred", "rationale": "advisor deferred to a follow-up spec"})
        .to_string()
    }
    fn approved_with_deferred(f: &Fixture, launch: &LaunchDraft) -> ReviewerDraft {
        let body = serde_json::json!({"version":1,"pr":59,"reviewed_sha":f.head,"verdict":"approved",
            "summary":"complete child rationale","findings":[deferred(1), deferred(2)]});
        launch.place(&body.to_string());
        launch.read().unwrap()
    }
    /// The p18 shape (PR #4218, 2026-11-17): APPROVED with two deferred P3s
    /// whose delivery failed after the barrier was written. Retrying the same
    /// handoff completes the approval at the head; it never re-records the
    /// barrier.
    // trace:BUG-2564 | ai:claude
    #[test]
    fn standalone_review_verdict_parent_completes_deferred_approval_after_failed_delivery() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let f = Fixture::new();
        let launch = LaunchDraft::prepare_local(&f.root, 59, f.head.clone()).unwrap();
        let draft = approved_with_deferred(&f, &launch);
        let reviewer = f.reviewer().unwrap().with_draft(&launch, &draft).unwrap();
        crate::gate::ledger::FAIL_NEXT_FINDING_DELIVERY.with(|c| c.set(true));
        assert!(f
            .record(&draft.verdict, &draft.findings, Some(&reviewer))
            .is_err());
        let pending = rv::read_recorded_verdict(&f.root, "PR-59").unwrap();
        assert_eq!(
            pending.kind,
            rv::VerdictKind::RequestChanges,
            "barrier stands"
        );
        // The launch's own barrier is replay evidence, not a legacy conflict.
        rv::check_draft_legacy_conflicts(
            &f.root,
            &f.root,
            &rv::verdict_path(&f.root, "PR-59"),
            &["STORY-77".into()],
            f.since,
            &draft.facts(),
            reviewer.own_handoff().as_ref(),
            &checks(&f),
        )
        .unwrap();
        f.record(&draft.verdict, &draft.findings, Some(&reviewer))
            .unwrap();
        let path = rv::verdict_path(&f.root, "PR-59");
        let current = rv::read_current_verdict_object(&path).unwrap();
        assert_ne!(current.get("sweep_pending"), Some(&serde_json::json!(true)));
        let recorded = rv::read_recorded_verdict(&f.root, "PR-59").unwrap();
        assert_eq!(recorded.kind, rv::VerdictKind::Approved);
        assert_eq!(recorded.reviewed_sha.as_deref(), Some(f.head.as_str()));
        assert_eq!(recorded.findings, ["P3 follow-up 1", "P3 follow-up 2"]);
        rv::verify_recorded_draft(&f.root, &path, &["STORY-77".into()], f.since, &checks(&f))
            .unwrap();
        // A completed handoff replays as a no-op.
        let before = crate::gate::ledger::project::verdict_records(&f.root, "PR-59").len();
        f.record(&draft.verdict, &draft.findings, Some(&reviewer))
            .unwrap();
        assert_eq!(
            crate::gate::ledger::project::verdict_records(&f.root, "PR-59").len(),
            before
        );
    }
    /// One contract on both sides: the approved draft with plain p3 and style
    /// findings that the submission refuses is the draft the recorder
    /// refuses (nothing recorded), and the deferred approval the submission
    /// accepts is recorded as an approval.
    // trace:BUG-2707 | ai:claude
    #[test]
    fn bug_2707_submission_and_recorder_agree_on_approved_with_findings() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let f = Fixture::new();
        let launch = LaunchDraft::prepare_local(&f.root, 59, f.head.clone()).unwrap();
        let body = serde_json::json!({"version":1,"pr":59,"reviewed_sha":f.head,"verdict":"approved",
            "summary":"complete child rationale",
            "findings":["P3: rename the helper", "style: wrap the long line"]});
        let why = format!("{:#}", launch.submit(&body.to_string()).unwrap_err());
        assert!(why.contains("2 unresolved findings"), "{why}");
        assert!(
            launch.read().is_err(),
            "a refused draft is not a submission"
        );
        // Written straight to `draft.json`, the launcher refuses it as well.
        std::fs::remove_file(launch.path.clone()).unwrap();
        launch.place(&body.to_string());
        let read = format!("{:#}", launch.read().unwrap_err());
        assert!(read.contains("2 unresolved findings"), "{read}");
        // Had that draft reached the recorder, it would refuse it too.
        let draft = parse_draft(&body.to_string()).unwrap();
        let reviewer = f.reviewer().unwrap().with_draft(&launch, &draft).unwrap();
        let refused = f
            .record(&draft.verdict, &draft.record_findings(), Some(&reviewer))
            .unwrap_err();
        assert!(
            format!("{refused:#}").contains(rv::EXPLICIT_APPROVAL_REFUSAL),
            "{refused:#}"
        );
        assert!(rv::read_recorded_verdict(&f.root, "PR-59").is_none());

        let launch = LaunchDraft::prepare_local(&f.root, 59, f.head.clone()).unwrap();
        let body = serde_json::json!({"version":1,"pr":59,"reviewed_sha":f.head,"verdict":"approved",
            "summary":"complete child rationale","findings":[deferred(1), deferred(2)]});
        launch.submit(&body.to_string()).unwrap();
        let draft = launch.read().unwrap();
        let reviewer = f.reviewer().unwrap().with_draft(&launch, &draft).unwrap();
        f.record(&draft.verdict, &draft.record_findings(), Some(&reviewer))
            .unwrap();
        let recorded = rv::read_recorded_verdict(&f.root, "PR-59").unwrap();
        assert_eq!(recorded.kind, rv::VerdictKind::Approved);
        assert_eq!(recorded.findings, ["P3 follow-up 1", "P3 follow-up 2"]);
    }
    /// A completed request-changes draft whose p2 finding the `["p1"]` list
    /// deferred was recorded as an approval. Replaying that same launch after
    /// the list became invalid, unreadable or newly blocking re-decides the
    /// stored finding under the current policy: the record (and its routing)
    /// is request-changes, never the stale approval.
    // trace:STORY-2913 | ai:claude
    fn completed_replay_is_redecided(case: usize) {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        use crate::review_blocking::tests as policy;
        {
            let f = Fixture::new();
            // Layer the list onto the fixture's own configuration, which the
            // reviewer grant checks also read.
            let config = f.root.join(".aida/config.toml");
            let original = std::fs::read_to_string(&config).unwrap_or_default();
            let set = |tiers: &str| {
                std::fs::create_dir_all(config.parent().unwrap()).unwrap();
                std::fs::write(
                    &config,
                    format!("{original}\n[review]\nblocking_tiers = {tiers}\n"),
                )
                .unwrap();
                crate::review_blocking::commit_config_for_test(&f.root);
            };
            let (label, change): (&str, Box<dyn Fn()>) = match case {
                0 => ("invalid", Box::new(|| set("[\"p1\", \"typo\"]"))),
                1 => (
                    "unavailable",
                    Box::new(|| policy::publish_unreadable_config(&f.root)),
                ),
                _ => ("newly-blocking", Box::new(|| set("[\"p1\", \"p2\"]"))),
            };
            set("[\"p1\"]");
            let launch = LaunchDraft::prepare_local(&f.root, 59, f.head.clone()).unwrap();
            let body = serde_json::json!({"version":1,"pr":59,"reviewed_sha":f.head,
                "verdict":"request-changes","summary":"complete child rationale",
                "findings":[policy::p2_finding()]});
            launch.place(&body.to_string());
            let draft = launch.read().unwrap();
            let reviewer = f.reviewer().unwrap().with_draft(&launch, &draft).unwrap();
            f.record(&draft.verdict, &draft.findings, Some(&reviewer))
                .unwrap();
            let first = rv::read_recorded_verdict(&f.root, "PR-59").unwrap();
            assert_eq!(first.kind, rv::VerdictKind::Approved, "{label}");

            change();
            let replayed = f.record(&draft.verdict, &draft.findings, Some(&reviewer));
            let path = rv::verdict_path(&f.root, "PR-59");
            let current = rv::read_current_verdict_object(&path).unwrap();
            match replayed {
                Ok(()) => {
                    assert_eq!(current["verdict"], "request-changes", "{label}");
                    assert_eq!(
                        current["finding_dispositions"][0]["disposition"], "blocking",
                        "{label}"
                    );
                    assert!(
                        crate::gate::merge_hold_core::read_hold(&f.root, 59).is_some(),
                        "{label}: routing and the record agree"
                    );
                }
                Err(err) => panic!("{label}: replay must re-decide, not fail: {err:#}"),
            }
            assert!(
                !rv::read_recorded_verdict(&f.root, "PR-59")
                    .unwrap()
                    .kind
                    .approves(),
                "{label}"
            );
        }
    }
    #[test]
    fn story_2913_completed_replay_is_redecided_under_an_invalid_policy() {
        completed_replay_is_redecided(0);
    }
    #[test]
    fn story_2913_completed_replay_is_redecided_under_an_unavailable_policy() {
        completed_replay_is_redecided(1);
    }
    #[test]
    fn story_2913_completed_replay_is_redecided_under_a_newly_blocking_policy() {
        completed_replay_is_redecided(2);
    }
    /// The unit boundary: a record whose re-decided disposition is not the
    /// routed kind is refused, never rewritten.
    // trace:STORY-2913 | ai:claude
    #[test]
    fn story_2913_replay_whose_redecision_differs_from_routing_refuses() {
        use crate::review_blocking::tests as policy;
        let tmp = tempfile::tempdir().unwrap();
        policy::set_policy(tmp.path(), "[\"p1\", \"p2\"]");
        let now = crate::gate::kernel_deps::review_blocking::effective(tmp.path());
        let stale = serde_json::json!({"verdict":"approved","findings":["contained defect"],
            "finding_dispositions":[{"severity":"minor","blocking_tier":"p2",
                "disposition":"deferred","rationale":"later"}]});
        let err = rv::redecide_replay_record(
            stale.as_object().unwrap().clone(),
            &now,
            rv::VerdictKind::Approved,
        )
        .unwrap_err();
        assert!(err.contains("nothing was recorded"), "{err}");
    }
    /// C2: a record from another launch conflicts even when it was made by
    /// the same reviewer seat.
    // trace:BUG-2564 | ai:claude
    #[test]
    fn standalone_review_verdict_parent_other_launch_same_seat_still_conflicts() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let f = Fixture::new();
        let first = LaunchDraft::prepare_local(&f.root, 59, f.head.clone()).unwrap();
        let draft = approved_with_deferred(&f, &first);
        let own = f.reviewer().unwrap().with_draft(&first, &draft).unwrap();
        let other = LaunchDraft::prepare_local(&f.root, 59, f.head.clone()).unwrap();
        other.place(
            &serde_json::json!({"version":1,"pr":59,"reviewed_sha":f.head,"verdict":"request-changes",
                "summary":"another launch","findings":["blocking defect"]})
            .to_string(),
        );
        let other_draft = other.read().unwrap();
        let other_reviewer = f
            .reviewer()
            .unwrap()
            .with_draft(&other, &other_draft)
            .unwrap();
        f.record(
            &other_draft.verdict,
            &other_draft.findings,
            Some(&other_reviewer),
        )
        .unwrap();
        let err = rv::check_draft_legacy_conflicts(
            &f.root,
            &f.root,
            &rv::verdict_path(&f.root, "PR-59"),
            &["STORY-77".into()],
            f.since,
            &draft.facts(),
            own.own_handoff().as_ref(),
            &checks(&f),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("conflicts"), "{err:#}");
    }
    #[test]
    fn standalone_review_verdict_parent_refusal_preserves_findings_and_hold() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let f = Fixture::new();
        let reviewer = f.reviewer().unwrap();
        let findings = vec!["concrete blocking defect".into()];
        f.record("request-changes", &findings, Some(&reviewer))
            .unwrap();
        let recorded = rv::read_recorded_verdict(&f.root, "PR-59").unwrap();
        assert_eq!(recorded.findings, findings);
        assert!(crate::punt::ledger_path(&f.root).is_file());
        assert!(crate::gate::merge_hold_core::read_hold(&f.root, 59).is_some());
    }
    #[test]
    fn standalone_review_verdict_parent_rejects_bad_grants_and_launcher_identity() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let f = Fixture::new();
        let original = sa::read_grant(&f.child).unwrap();
        for edit in 0..7 {
            sa::test_support::rewrite_grant(&f.child, |g| match edit {
                0 => g.seat = "implementer".into(),
                1 => g.expires_at = chrono::Utc::now() - chrono::Duration::seconds(1),
                2 => g.revoked_at = Some(chrono::Utc::now()),
                3 => g.subject = "another-agent".into(),
                4 => g.binding.clear(),
                5 => g.session_id.clear(),
                _ => g.parent_grant_id = None,
            });
            assert!(f.reviewer().is_err(), "case {edit}");
            sa::test_support::put_grant(&original);
        }
        assert!(
            VerifiedReviewer::from_launch(&f.root, &f.parent, &f.parent, f.since, "session")
                .is_err()
        );
        assert!(VerifiedReviewer::from_launch(
            &f.root,
            &f.child,
            &f.parent,
            SystemTime::now() + std::time::Duration::from_secs(1),
            "session"
        )
        .is_err());
        ra::with_identity_source(
            ra::IdentitySource {
                session_ids: vec!["independent-review-session".into()],
                ..Default::default()
            },
            || assert!(f.reviewer().is_err()),
        );
    }
    #[test]
    fn standalone_review_verdict_parent_rejects_resumed_implementer_identity() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let f = Fixture::new();
        let reviewer = f.reviewer().unwrap();
        let author = serde_json::json!({"scope":"STORY-77","lease_id":"implemented-session",
            "branch":"feature","tokens":["session:independent-review-session"],
            "recorded_at":chrono::Utc::now().to_rfc3339()});
        std::fs::write(
            f.root.join(".aida/review-authorship.jsonl"),
            format!("{author}\n"),
        )
        .unwrap();
        let err = f.record("approved", &[], Some(&reviewer)).unwrap_err();
        assert!(
            format!("{err:#}").contains("cannot approve its own work"),
            "{err:#}"
        );
        assert!(rv::read_recorded_verdict(&f.root, "PR-59").is_none());
    }

    #[test]
    fn standalone_review_verdict_parent_rejects_conflicting_and_malformed_legacy_sources() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let f = Fixture::new();
        struct Checks;
        impl rv::VerdictCollectionChecks for Checks {
            fn check_record(&self, _: &rv::VerdictCandidate) -> std::result::Result<(), String> {
                Ok(())
            }
            fn check_identity(&self, id: &str) -> std::result::Result<(), String> {
                if id == "child" {
                    Ok(())
                } else {
                    Err("wrong reviewer grant".into())
                }
            }
        }
        let dir = f.root.join(".aida/review-verdicts");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("STORY-77.json");
        let draft = ReviewerDraft {
            version: 1,
            needs: Vec::new(),
            pr: 59,
            reviewed_sha: f.head.clone(),
            verdict: "approved".into(),
            summary: "ok".into(),
            findings: vec![],
        };
        let check = || {
            rv::check_draft_legacy_conflicts(
                &f.root,
                &f.root,
                &dir.join("PR-59.json"),
                &["STORY-77".into()],
                f.since,
                &draft.facts(),
                None,
                &Checks,
            )
        };
        for value in [
            serde_json::json!({"verdict":"request-changes","reviewed_sha":f.head,"findings":["defect"]}),
            serde_json::json!({"verdict":"approved","reviewed_sha":f.head,"recorder_attestation":{"grant_id":"launcher"}}),
        ] {
            std::fs::write(&path, value.to_string()).unwrap();
            assert!(check().is_err());
        }
        std::fs::write(&path, "{broken").unwrap();
        assert!(check().is_err());
        std::fs::write(&path,serde_json::json!({"verdict":"approved","reviewed_sha":f.head,"recorder_attestation":{"grant_id":"child"}}).to_string()).unwrap();
        assert!(check().is_ok());
        assert!(rv::read_recorded_verdict(&f.root, "PR-59").is_none());
    }
    #[test]
    fn standalone_review_verdict_parent_retries_record_and_publication_failure_without_rounds() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let f = Fixture::new();
        let launch = LaunchDraft::prepare_local(&f.root, 59, f.head.clone()).unwrap();
        let data = serde_json::json!({"version":1,"pr":59,"reviewed_sha":f.head,"verdict":"approved","summary":"complete child rationale","findings":[]});
        launch.place(&data.to_string());
        let reviewer = f
            .reviewer()
            .unwrap()
            .with_draft(&launch, &launch.read().unwrap())
            .unwrap();
        let ledger = f.root.join(".aida/gate-ledger");
        std::fs::write(&ledger, "blocked ledger directory").unwrap();
        assert!(f.record("approved", &[], Some(&reviewer)).is_err());
        assert!(
            launch.read().is_ok(),
            "failed recording retains the recoverable draft"
        );
        std::fs::remove_file(&ledger).unwrap();
        let publication = f.root.join(".aida/review-publisher.json");
        std::fs::write(&publication, "{invalid publisher configuration").unwrap();
        f.record("approved", &[], Some(&reviewer)).unwrap();
        let before = crate::gate::ledger::project::verdict_records(&f.root, "PR-59").len();
        assert!(rv::read_recorded_verdict(&f.root, "PR-59")
            .unwrap()
            .kind
            .approves());
        // Canonical evidence survives publication failure; retrying after repair
        // uses the same launch identity and does not append another round.
        std::fs::remove_file(publication).unwrap();
        f.record("approved", &[], Some(&reviewer)).unwrap();
        assert_eq!(
            crate::gate::ledger::project::verdict_records(&f.root, "PR-59").len(),
            before
        );
        launch.consumed().unwrap();
        assert!(!launch.path.exists());
        assert!(launch.path.with_file_name("recorded.json").exists());
    }
    #[test]
    fn standalone_review_verdict_parent_waiting_draft_clears_findings_and_retains_hold() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let f = Fixture::new();
        let reviewer = f.reviewer().unwrap();
        f.record("request-changes", &["fixed defect".into()], Some(&reviewer))
            .unwrap();
        let draft = ReviewerDraft {
            version: 1,
            needs: Vec::new(),
            pr: 59,
            reviewed_sha: f.head.clone(),
            verdict: "waiting".into(),
            summary: "operator must supply canary before a fresh review".into(),
            findings: vec![],
        };
        assert!(draft.record_findings().is_empty());
        f.record(&draft.verdict, &draft.record_findings(), Some(&reviewer))
            .unwrap();
        let v = rv::read_recorded_verdict(&f.root, "PR-59").unwrap();
        assert_eq!(v.kind, rv::VerdictKind::Waiting);
        assert!(v.findings.is_empty());
        assert!(crate::gate::merge_hold_core::read_hold(&f.root, 59).is_some());
    }
    /// BUG-3123 (g): a retried handoff replays the launch's completed record
    /// and its copied attestation; the ship check judges the copy before
    /// anything is written: its seat, its proof, its commit and its author.
    /// The reviewer child's own copy replays as before, also when a merge has
    /// closed the record meanwhile.
    // trace:BUG-3123 | ai:claude
    #[test]
    fn bug_3123_a_replayed_approval_asks_the_copied_seat() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let f = Fixture::new();
        let launch = LaunchDraft::prepare_local(&f.root, 59, f.head.clone()).unwrap();
        let draft = approved_with_deferred(&f, &launch);
        let reviewer = f.reviewer().unwrap().with_draft(&launch, &draft).unwrap();
        f.record(&draft.verdict, &draft.findings, Some(&reviewer))
            .unwrap();
        let path = rv::verdict_path(&f.root, "PR-59");
        let completed = rv::read_current_verdict_object(&path).unwrap();
        let put = |obj: &rv::JsonObj| {
            rv::write_verdict_object(&path, obj).unwrap();
            rv::write_verdict_atomic(&path, &serde_json::to_string(obj).unwrap()).unwrap();
        };
        let claim = crate::gate::review_marker::Marker::for_this_process(59, None, None, "r");
        crate::gate::review_marker::write(&f.root, &claim).unwrap();
        let zeros = "0".repeat(40);
        let session = ["session:bug3123-person".to_string()];
        let other = ra::write_human_receipt(&zeros, "STORY-77", &session, false, true).unwrap();
        let earlier = crate::test_git::git_command()
            .arg("-C")
            .arg(&f.root)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
            .args(["commit-tree", "HEAD^{tree}", "-m", "an earlier head"])
            .output()
            .unwrap();
        let earlier = String::from_utf8(earlier.stdout)
            .unwrap()
            .trim()
            .to_string();
        assert_eq!(earlier.len(), 40);
        let lease = format!(
            "id = \"bug3123author\"\nscope = \"STORY-77\"\nslug = \"story-77\"\nowner = \"t\"\n\
             worktree_path = \"/none\"\nbranch = \"story-77\"\nhostname = \"h\"\nstarted_at = \"{}\"\n",
            chrono::Utc::now().to_rfc3339()
        );
        let lease: crate::SessionLease = toml::from_str(&lease).unwrap();
        ra::as_launcher(|| ra::record_authoring_lease(&f.root, &lease));
        let at = |sha: &str| serde_json::json!({"reviewed_sha": sha});
        let person = |receipt: &str| serde_json::json!({"seat": "product", "human_at_tty": true, "receipt_id": receipt});
        let mut for_other = person(&other);
        for_other["sha"] = zeros.clone().into();
        let unproved = "did not re-validate";
        let copies = [
            (
                serde_json::json!({"seat": "product"}),
                at(&f.head),
                "a `product` seat cannot",
            ),
            (
                person(&uuid::Uuid::new_v4().to_string()),
                at(&f.head),
                unproved,
            ),
            (person(&other), at(&f.head), unproved),
            (
                serde_json::json!({"seat": "review-publication", "grant_id": null,
                    "receipt_id": "publication:bug3123-unsigned"}),
                at(&f.head),
                unproved,
            ),
            // The receipt is genuine, but for another commit than the review.
            (for_other, at(&f.head), "at the terminal for this commit"),
            // Genuine in itself, but for another commit than the draft.
            (
                serde_json::json!({"sha": earlier}),
                at(&earlier),
                "it reviewed another commit",
            ),
            (
                serde_json::json!({"identity": ["session:bug3123author"]}),
                at(&f.head),
                "a session that wrote the change",
            ),
        ];
        for (edit, review, refusal) in copies {
            let mut forged = completed.clone();
            let att = forged[rv::ATTESTATION_KEY].as_object_mut().unwrap();
            for (key, value) in edit.as_object().unwrap() {
                att.insert(key.clone(), value.clone());
            }
            att.retain(|_, v| !v.is_null());
            forged.extend(review.as_object().unwrap().clone());
            put(&forged);
            let replayed = reviewer.check_replay(&f.root, "PR-59").unwrap();
            assert_eq!(replayed.as_ref(), Some(&forged), "{edit}");
            let before = kept(&f.root);
            let err = f
                .record(&draft.verdict, &draft.findings, Some(&reviewer))
                .unwrap_err();
            let err = format!("{err:#}");
            assert!(err.contains(refusal), "{edit}: {err}");
            assert!(err.ends_with(rv::APPROVAL_ROUTES), "{edit}: {err}");
            assert_eq!(kept(&f.root), before, "{edit}");
        }
        put(&completed);
        f.record(&draft.verdict, &draft.findings, Some(&reviewer))
            .unwrap();
        let recorded = rv::read_recorded_verdict(&f.root, "PR-59").unwrap();
        assert_eq!(recorded.kind, rv::VerdictKind::Approved);
        let seat = recorded.attestation.and_then(|a| a.seat);
        assert_eq!(seat.as_deref(), Some("reviewer"));
        assert!(crate::gate::review_marker::read(&f.root, 59).is_none());
        crate::gate::review_marker::write(&f.root, &claim).unwrap();
        let mut closed = completed.clone();
        closed.insert("closed_by_merge".into(), "0123abc".into());
        put(&closed);
        f.record(&draft.verdict, &draft.findings, Some(&reviewer))
            .unwrap();
    }

    /// The verdict file, the ledger and the claim, byte for byte.
    fn kept(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut todo = vec![
            rv::verdict_path(root, "PR-59"),
            crate::gate::ledger::ledger_dir(root),
            crate::gate::review_marker::marker_path(root, 59),
        ];
        let mut out = Vec::new();
        while let Some(p) = todo.pop() {
            match std::fs::read_dir(&p) {
                Ok(dir) => todo.extend(dir.map(|e| e.unwrap().path())),
                Err(_) => out.push((p.clone(), std::fs::read(&p).unwrap())),
            }
        }
        out.sort();
        out
    }
}

// trace:BUG-3143 | ai:claude
#[cfg(test)]
#[path = "tests/bug_3143_left_review_tests.rs"]
mod bug_3143_left_review_tests;
