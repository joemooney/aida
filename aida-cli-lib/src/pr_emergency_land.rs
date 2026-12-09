//! Operator emergency merge; protection restoration precedes all success reporting.
// trace:STORY-2732 | ai:codex
use crate::forge::{emergency_land::Client, ForgeKind};
use crate::gate::{
    kernel_deps::{DEPUTY_JOB_ENV, DEPUTY_SHELL_JOB_ENV},
    ledger::{self, ChangeForge, ChangeKey},
    merge_hold_core::{parse_hold_marker, MARKER_MISSING_REASON},
    review_verdict::{
        disposition_verdict, is_marked_unverifiable, list_verdict_directory,
        open_verdict_directory, read_verdict_body, read_verdict_entry, same_reviewed_sha,
        verdict_archive_dir, verdict_path, JsonObj, SHA_KEYS,
    },
};
use crate::merge_hold::{HOLD_CLEARED_LABEL, HOLD_LABEL, HOLD_RECORDED_LABEL};
use aida_core::seat_clone_detect::read_regular_file_result_with_limit;
use anyhow::{bail, ensure, Context, Result};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use std::io::Write;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::time::{Duration, Instant};

#[derive(clap::Args, Debug)]
pub struct EmergencyLandArgs {
    /// Open PR or MR to merge into the default branch.
    pub n: u64,
    /// Maximum added plus deleted lines.
    #[arg(long, default_value_t = 200)]
    pub max_lines: u64,
    /// Permit more than the line limit or ten files.
    #[arg(long)]
    pub allow_large: bool,
    /// Print the plan and precondition verdict without writes.
    #[arg(long)]
    pub dry_run: bool,
    /// Skip the bounded post-merge CI watch.
    #[arg(long)]
    pub no_watch: bool,
}

pub(crate) trait Forge {
    fn api(&mut self, method: &str, endpoint: &str) -> Result<Value>;
    fn live(&mut self, scope: &str, n: u64, deadline: Instant) -> Result<Value, EvidenceError>;
    fn interrupted(&self) -> bool;
    fn needs_lift(&self, backup: &Value) -> Result<bool>;
    fn lift(&mut self, scope: &str) -> Result<()>;
    fn restore_protection(&mut self, scope: &str) -> Result<()>;
    fn verify_protection(&mut self, scope: &str, backup: &Value) -> Result<()>;
    fn recovery_command(&self, scope: &str, backup: &Value) -> String;
    fn merge_sha(&mut self, scope: &str, n: u64) -> Result<String>;
    fn merge(&mut self, n: u64, title: &str, head: &str) -> Result<()>;
}

// The shared ship floor includes the operator's script-deputy PTY and its
// existing attribution policy; a piped stdout is not an authority decision.
pub(crate) fn operator_allowed(
    operator_present: bool,
    headless: bool,
    lane: bool,
    role: &str,
) -> bool {
    operator_present && !headless && !lane && !matches!(role, "implementer" | "reviewer")
}

fn preconditions(args: &EmergencyLandArgs, human: bool, pr: &Value, base: &str) -> Result<()> {
    ensure!(human, "emergency-land requires an operator terminal or attributed script-deputy job; lanes, headless and implementer/reviewer sessions are refused");
    ensure!(pr["state"] == "OPEN", "PR must be open");
    ensure!(
        pr["baseRefName"] == base,
        "PR must target the default branch"
    );
    ensure!(
        pr["mergeable"] == "MERGEABLE" && pr["mergeStateStatus"] != "DIRTY",
        "PR mergeability must be known and non-conflicting"
    );
    ensure!(pr["isDraft"] == false, "PR must not be a draft");
    let lines = pr["additions"]
        .as_u64()
        .context("missing additions")?
        .checked_add(pr["deletions"].as_u64().context("missing deletions")?)
        .context("diff size overflow")?;
    let files = pr["changedFiles"].as_u64().context("missing file count")?;
    ensure!(
        args.allow_large || (lines <= args.max_lines && files <= 10),
        "PR too large ({lines} lines, {files} files); inspect it and use --allow-large explicitly"
    );
    ensure!(
        pr["headRefOid"].as_str().is_some_and(|s| !s.is_empty()),
        "missing PR head"
    );
    ensure!(
        pr["title"].as_str().is_some_and(|s| !s.is_empty()),
        "missing PR title"
    );
    Ok(())
}

pub(crate) fn without_urls(mut value: Value) -> Value {
    match &mut value {
        Value::Object(map) => {
            map.retain(|key, _| key != "url" && !key.ends_with("_url"));
            for v in map.values_mut() {
                *v = without_urls(v.take());
            }
        }
        Value::Array(list) => {
            for v in list {
                *v = without_urls(v.take());
            }
        }
        _ => (),
    }
    value
}

struct Restore<'a, F: Forge> {
    forge: &'a mut F,
    endpoint: &'a str,
    backup: &'a Value,
    armed: bool,
}
impl<F: Forge> Restore<'_, F> {
    fn restore(&mut self) -> Result<()> {
        if self.armed {
            self.forge.restore_protection(self.endpoint)?;
            self.armed = false;
        }
        Ok(())
    }
    fn command(&self) -> String {
        self.forge.recovery_command(self.endpoint, self.backup)
    }
}
impl<F: Forge> Drop for Restore<'_, F> {
    fn drop(&mut self) {
        if self.armed {
            // Also runs on unwind. Never replace an in-flight panic with another panic.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.restore()));
            if !matches!(result, Ok(Ok(()))) {
                eprintln!("ERROR: protection restore failed; run: {}", self.command());
            }
        }
    }
}

// trace:TASK-4274 | ai:codex
const HOLD_BYTES: u64 = 1024 * 1024;
const ARCHIVE_LIMITS: (usize, usize) = (1000, 8 * 1024 * 1024);

fn local_restriction(
    root: &Path,
    change: ChangeKey,
    head: &str,
    archive_limits: (usize, usize),
) -> Result<Option<String>> {
    let root = ledger::store_root(root)
        .with_context(|| format!("cannot resolve hold ledger at {}", root.display()))?;
    let read = |key: ChangeKey| {
        ledger::checked::read_change_events(&root, key, &mut Default::default()).map_err(|error| {
            let path = ledger::ledger_dir(&root).join(format!("{}.jsonl", key.as_key()));
            anyhow::anyhow!("cannot read hold ledger {}: {error}", path.display())
        })
    };
    let events = read(change)?;
    // Local hold placement still uses PR keys on both forges.
    let pr = ChangeKey::pr(change.number);
    let pr_events = if change == pr { None } else { Some(read(pr)?) };
    let hold_events = pr_events.as_deref().unwrap_or(&events);
    let hold = ledger::hold::fold(hold_events);
    let marker = ledger::legacy::hold_marker_path(&root, pr.number);
    let marked = check_hold_marker(&marker, change.number, hold_events)
        .with_context(|| format!("cannot read merge-hold marker {}", marker.display()))?;
    let mr_open = change != pr && ledger::hold::fold(&events).open.is_some();
    if marked || hold.open.is_some() || mr_open {
        return Ok(Some("local merge hold".into()));
    }
    let clearance = || {
        let path = ledger::legacy::clearance_file_path(&root, change.number);
        // Legacy clearances had no size limit. Keep accepting those files.
        // trace:TASK-4274 | ai:codex
        read_regular_file_result_with_limit(&path, u64::MAX)
            .is_ok_and(|body| matches!(serde_json::from_str(&body), Ok(Value::Object(_))))
    };
    let last_placement = || {
        use crate::events::{read_all_with_archive, EventKind::MergeHoldChanged};
        read_all_with_archive(&root)
            .into_iter()
            .rev()
            .find_map(|event| match event.kind {
                MergeHoldChanged { pr, placed, .. } if u64::from(pr) == change.number => {
                    Some(placed)
                }
                _ => None,
            })
            == Some(true)
    };
    if hold.release.is_none() && (hold.on_ledger || !clearance()) && last_placement() {
        return Ok(Some(MARKER_MISSING_REASON.into()));
    }

    let short: String = head.chars().take(12).collect();
    let refusal = || format!("review refusal at {short}");
    let mut seen = std::collections::HashSet::new();
    let verdicts = ledger::project::change_verdict_events(events, &change.as_key());
    for event in verdicts.into_iter().rev() {
        if !event
            .head
            .as_deref()
            .is_some_and(|sha| same_reviewed_sha(sha, head))
        {
            continue;
        }
        let key = event
            .spec_key
            .map(|key| key.0.to_string())
            .or_else(|| event.spec.as_deref().map(str::to_ascii_uppercase));
        if seen.insert(key) && !disposition_verdict(event.verdict_record().unwrap()).approves() {
            return Ok(Some(refusal()));
        }
    }
    let mut refused = false;
    for key in std::iter::once(change).chain((change != pr).then_some(pr)) {
        match verdict_files_refuse(&root, &key.as_key(), head, archive_limits) {
            Ok(value) => refused |= value,
            Err(error) => {
                return Ok(Some(format!(
                    "cannot read local verdict files or they contradict: {error:#}"
                )));
            }
        }
    }
    Ok(refused.then(refusal))
}

fn check_hold_marker(path: &Path, pr: u64, events: &[ledger::event::GateEvent]) -> Result<bool> {
    use std::{io::Read, os::unix::fs::OpenOptionsExt};
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "non-regular merge-hold marker");
    let mut body = String::new();
    file.take(HOLD_BYTES + 1).read_to_string(&mut body)?;
    ensure!(
        body.len() as u64 <= HOLD_BYTES,
        "merge-hold marker exceeds byte limit"
    );
    let last = events
        .iter()
        .rev()
        .filter(|e| e.body.is_hold_transition())
        .find_map(|e| chrono::DateTime::parse_from_rfc3339(e.at.trim()).ok());
    let stale = last
        .zip(metadata.modified().ok())
        .is_some_and(|(last, modified)| chrono::DateTime::<chrono::Utc>::from(modified) <= last);
    Ok(!stale && parse_hold_marker(Ok(body), pr).is_some())
}

// trace:TASK-4274 | ai:codex
fn parse_verdict_body(body: &str) -> serde_json::Result<(JsonObj, bool)> {
    use serde::de::{Deserializer, MapAccess, Visitor};

    struct VerdictVisitor;
    impl<'de> Visitor<'de> for VerdictVisitor {
        type Value = (JsonObj, bool);

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a verdict object")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut entries: M) -> Result<Self::Value, M::Error> {
            let mut obj = JsonObj::new();
            let mut repeated_sha = false;
            while let Some((key, value)) = entries.next_entry::<String, Value>()? {
                repeated_sha |= SHA_KEYS.contains(&key.as_str()) && obj.contains_key(&key);
                obj.insert(key, value);
            }
            Ok((obj, repeated_sha))
        }
    }

    let mut parser = serde_json::Deserializer::from_str(body);
    let parsed = parser.deserialize_map(VerdictVisitor)?;
    parser.end()?;
    Ok(parsed)
}

fn verdict_head_match(obj: &JsonObj, head: &str) -> Result<Option<bool>> {
    let mut longest = "";
    for value in SHA_KEYS.iter().filter_map(|key| obj.get(*key)) {
        if value.is_null() {
            continue;
        }
        let sha = value
            .as_str()
            .context("verdict commit aliases contradict")?
            .trim();
        if sha.is_empty() {
            continue;
        }
        ensure!(
            sha.len() <= head.len()
                && same_reviewed_sha(sha, if longest.is_empty() { sha } else { longest }),
            "verdict commit aliases contradict or contain an invalid commit prefix"
        );
        if sha.len() > longest.len() {
            longest = sha;
        }
    }
    Ok((!longest.is_empty()).then(|| same_reviewed_sha(longest, head)))
}

fn has_verdict(obj: &JsonObj) -> bool {
    obj.get("verdict")
        .and_then(Value::as_str)
        .is_some_and(|word| !word.trim().is_empty())
}

fn verdict_files_refuse(
    root: &Path,
    key: &str,
    head: &str,
    archive_limits: (usize, usize),
) -> Result<bool> {
    let path = verdict_path(root, key);
    let current_refuses = match read_verdict_body(&path) {
        Ok(body) => {
            let (obj, repeated_sha) =
                parse_verdict_body(&body).with_context(|| path.display().to_string())?;
            ensure!(!repeated_sha, "repeated verdict SHA member in {path:?}");
            ensure!(has_verdict(&obj), "invalid verdict {}", path.display());
            let head_match =
                verdict_head_match(&obj, head).with_context(|| path.display().to_string())?;
            !disposition_verdict(&obj).approves()
                && (is_marked_unverifiable(&obj) || head_match.unwrap_or(true))
        }
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && matches!(std::fs::symlink_metadata(&path), Err(e) if e.kind() == std::io::ErrorKind::NotFound) =>
        {
            false
        }
        Err(error) => return Err(error).with_context(|| path.display().to_string()),
    };
    let archive = verdict_archive_dir(&path).context("invalid verdict archive path")?;
    let archived = archived_verdicts_refuse(
        &archive,
        head,
        archive_limits,
        #[cfg(test)]
        || {},
    )
    .with_context(|| archive.display().to_string())?;
    Ok(current_refuses || archived)
}

fn archived_verdicts_refuse(
    dir: &Path,
    head: &str,
    (entries, bytes): (usize, usize),
    #[cfg(test)] after_listing: impl FnOnce(),
) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let anchor = match open_verdict_directory(dir) {
        Ok(anchor) => anchor,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let names = list_verdict_directory(&anchor, entries)?;
    #[cfg(test)]
    after_listing();
    let mut refused = false;
    let mut total = 0;
    for name in names {
        let path = Path::new(&name);
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let name_matches = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|sha| same_reviewed_sha(sha, head));
        let invalid = || format!("invalid entry {name:?}");
        let body = read_verdict_entry(&anchor, &name).with_context(invalid)?;
        total += body.len();
        ensure!(total <= bytes, "verdict archive exceeds byte limit");
        let (obj, repeated_sha) = match parse_verdict_body(&body) {
            Ok(parsed) => parsed,
            Err(_) if !name_matches => continue,
            Err(error) => return Err(error).with_context(invalid),
        };
        ensure!(!repeated_sha, "{}: repeated verdict SHA member", invalid());
        let names_head = verdict_head_match(&obj, head).with_context(invalid)? == Some(true);
        ensure!(!names_head || has_verdict(&obj), "{}", invalid());
        let content_matches = names_head && !is_marked_unverifiable(&obj);
        ensure!(name_matches == content_matches, "{}", invalid());
        refused |= name_matches && !disposition_verdict(&obj).approves();
    }
    let original = anchor.metadata()?;
    let current = open_verdict_directory(dir)?.metadata()?;
    ensure!(
        (original.dev(), original.ino()) == (current.dev(), current.ino()),
        "archive directory replaced"
    );
    Ok(refused)
}

fn label_restriction(
    live: &Value,
    forge: ChangeForge,
    #[cfg(test)] delay: Duration,
) -> Result<Option<String>> {
    let labels = live["labels"]
        .as_array()
        .context("cannot read forge labels")?;
    let (mut active, mut recorded, mut cleared) = (false, false, false);
    for label in labels {
        let name = match forge {
            ChangeForge::Pr => label["name"].as_str(),
            ChangeForge::Mr => label.as_str(),
        };
        match name {
            Some(HOLD_LABEL) => active = true,
            Some(HOLD_RECORDED_LABEL) => recorded = true,
            Some(HOLD_CLEARED_LABEL) => cleared = true,
            Some(name) if !name.is_empty() => (),
            _ => bail!("incomplete forge label read"),
        }
    }
    #[cfg(test)]
    std::thread::sleep(delay);
    Ok((active || recorded != cleared).then(|| "forge merge-hold label".into()))
}

struct Admission<'a> {
    root: &'a Path,
    change: ChangeKey,
    reason: Option<String>,
    confirmed: bool,
    deputy: bool,
    limit: Duration,
    archive_limits: (usize, usize),
    #[cfg(test)]
    before_local: Option<Box<dyn FnOnce() + Send>>,
    #[cfg(test)]
    label_delay: Duration,
}

const TERMINAL_HELP: &str = "The operator can type aida pr emergency-land in their own terminal";

#[derive(Debug)]
pub(crate) enum EvidenceError {
    Interrupted(anyhow::Error),
    Unreadable(anyhow::Error),
    InvalidPin(anyhow::Error),
    LocalHold(anyhow::Error),
}

fn evidence_remaining(deadline: Instant, interrupted: bool) -> Result<Duration, EvidenceError> {
    if interrupted {
        return Err(EvidenceError::Interrupted(anyhow::anyhow!(
            "emergency evidence read interrupted"
        )));
    }
    deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .context("emergency evidence read budget exhausted")
        .map_err(EvidenceError::Unreadable)
}

// trace:TASK-4274 | ai:codex
pub(crate) fn wait_for_evidence<T: Send + 'static>(
    deadline: Instant,
    interrupted: impl Fn() -> bool,
    work: impl FnOnce(Arc<AtomicBool>) -> Result<T> + Send + 'static,
) -> Result<T, EvidenceError> {
    let stop = Arc::new(AtomicBool::new(false));
    let result = (|| {
        evidence_remaining(deadline, interrupted())?;
        let (send, receive) = mpsc::channel();
        let worker_stop = Arc::clone(&stop);
        std::thread::Builder::new()
            .spawn(move || {
                let _ = send.send(work(worker_stop));
            })
            .map_err(|error| EvidenceError::Unreadable(error.into()))?;
        loop {
            let remaining = evidence_remaining(deadline, interrupted())?;
            let reply = receive.recv_timeout(remaining.min(Duration::from_millis(50)));
            evidence_remaining(deadline, interrupted())?;
            match reply {
                Ok(result) => return result.map_err(EvidenceError::Unreadable),
                Err(mpsc::RecvTimeoutError::Timeout) => (),
                Err(error) => return Err(EvidenceError::Unreadable(error.into())),
            }
        }
    })();
    stop.store(true, Ordering::Relaxed);
    result
}

impl Admission<'_> {
    fn new(root: &Path, change: ChangeKey, deputy: bool) -> Admission<'_> {
        Admission {
            root,
            change,
            reason: None,
            confirmed: false,
            deputy,
            limit: Duration::from_secs(30),
            archive_limits: ARCHIVE_LIMITS,
            #[cfg(test)]
            before_local: None,
            #[cfg(test)]
            label_delay: Duration::ZERO,
        }
    }

    fn read_evidence(
        &mut self,
        forge: &mut impl Forge,
        scope: &str,
        pr: &Value,
        initial: bool,
    ) -> Result<(), EvidenceError> {
        let deadline = Instant::now() + self.limit;
        let (root, change) = (self.root.to_owned(), self.change);
        #[cfg(test)]
        let before_local = self.before_local.take();
        let head = pr["headRefOid"].as_str().unwrap().to_owned();
        let archive_limits = self.archive_limits;
        let read = move |_| {
            #[cfg(test)]
            if let Some(before_local) = before_local {
                before_local();
            }
            Ok(local_restriction(&root, change, &head, archive_limits))
        };
        // trace:TASK-4274 | ai:codex
        let local =
            wait_for_evidence(deadline, || forge.interrupted(), read).map_err(
                |error| match error {
                    EvidenceError::Unreadable(error) if initial => {
                        EvidenceError::LocalHold(error.context("hold read failed"))
                    }
                    other => other,
                },
            )?;
        let local = local.map_err(|error| EvidenceError::LocalHold(anyhow::anyhow!(
            "hold read failed: {error:#}. Follow any repair command shown. Otherwise, restore the file or have the hold placed again before the file is replaced."
        )));
        let live = match forge.live(scope, change.number, deadline) {
            Err(error) => return Err(local.err().unwrap_or(error)),
            Ok(live) => live,
        };
        for (field, name) in [("baseRefName", "target"), ("headRefOid", "head")] {
            let pin = live[field].as_str().filter(|value| !value.is_empty());
            let result = match pin {
                None => Err(anyhow::anyhow!("live {name} is unreadable")),
                Some(_) if live[field] != pr[field] => Err(anyhow::anyhow!("live {name} changed")),
                Some(_) => Ok(()),
            };
            result.map_err(EvidenceError::InvalidPin)?;
        }
        let labels = label_restriction(
            &live,
            change.forge,
            #[cfg(test)]
            self.label_delay,
        );
        let budget = evidence_remaining(deadline, forge.interrupted());
        let local = local?;
        budget?;
        let labels = labels.map_err(EvidenceError::Unreadable)?;
        self.reason = local.or(labels).or(self.reason.take());
        Ok(())
    }

    fn admit(
        &mut self,
        forge: &mut impl Forge,
        scope: &str,
        pr: &Value,
        dry_run: bool,
        mut reason_output: impl Write,
        confirm: impl FnOnce(Option<&str>) -> Result<String>,
    ) -> Result<()> {
        match self.read_evidence(forge, scope, pr, true) {
            Err(
                EvidenceError::InvalidPin(error)
                | EvidenceError::Interrupted(error)
                | EvidenceError::LocalHold(error),
            ) => return Err(error),
            Err(EvidenceError::Unreadable(error)) => self.reason = Some(format!("{error:#}")),
            Ok(()) => (),
        }
        if let Some(reason) = &self.reason {
            if dry_run {
                println!("Restricted: {reason}");
            } else {
                writeln!(reason_output, "Restricted: {reason}")?;
                confirm(Some("emergency-land"))
                    .with_context(|| format!("{reason}. {TERMINAL_HELP}"))?;
                self.confirmed = true;
            }
        } else {
            println!("Unrestricted: no local hold, local review refusal or forge hold label.");
        }
        Ok(())
    }
}

// trace:TASK-4274 | ai:codex
const STALE_ATTEMPT: chrono::TimeDelta = chrono::TimeDelta::hours(1);
const AUDIT_TAIL_BYTES: u64 = 1024 * 1024;

fn warn_unfinished_attempts(audit: &Path, now: DateTime<Utc>, mut out: impl Write) {
    let tail = (|| -> std::io::Result<Vec<u8>> {
        let file = std::fs::File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(audit)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(std::io::Error::other("expected a regular file"));
        }
        // Include the byte before the window to detect a record boundary.
        let start = metadata.len().saturating_sub(AUDIT_TAIL_BYTES + 1);
        let mut tail = vec![0; (metadata.len() - start) as usize];
        file.read_exact_at(&mut tail, start)?;
        if tail.len() as u64 > AUDIT_TAIL_BYTES {
            let end = tail.iter().position(|&byte| byte == b'\n');
            tail.drain(..end.map_or(tail.len(), |i| i + 1));
        }
        Ok(tail)
    })();
    let mut damaged = tail
        .as_ref()
        .is_err_and(|e| e.kind() != std::io::ErrorKind::NotFound);
    let mut rows = Vec::new();
    for line in tail.unwrap_or_default().split(|&byte| byte == b'\n') {
        match serde_json::from_slice::<Value>(line) {
            Ok(row) => rows.push(row),
            Err(_) => damaged |= !line.iter().all(u8::is_ascii_whitespace),
        }
    }
    let mut settled: std::collections::HashSet<_> = rows
        .iter()
        .filter(|row| row["kind"] == "result")
        .filter_map(|row| row["attempt_id"].as_str())
        .collect();
    for row in rows.iter().filter(|row| row["kind"] == "attempt") {
        let ts = row["ts"]
            .as_str()
            .and_then(|ts| ts.parse::<DateTime<Utc>>().ok());
        let (Some(id), Some(ts), Some(pr), Some(backup)) = (
            row["attempt_id"].as_str(),
            ts,
            row["pr"].as_u64(),
            row["backup_path"].as_str(),
        ) else {
            damaged = true;
            continue;
        };
        if now - ts > STALE_ATTEMPT && settled.insert(id) {
            let recovery = row["restore_command"].as_str().unwrap_or("no lift planned");
            let _ = writeln!(out, "WARNING: unfinished emergency-land attempt for PR {pr} at {ts}; backup: {backup}; {recovery}");
        }
    }
    if damaged {
        let path = audit.display();
        let _ = writeln!(
            out,
            "WARNING: damaged or unreadable emergency-land audit {path}"
        );
    }
}

fn append_audit(audit: &Path, row: &Value) -> Result<std::fs::File> {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(audit)?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "expected a regular file");
    let mut last = [0];
    let read_last = metadata.len() > 0
        && std::fs::File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(audit)
            .and_then(|reader| reader.read_exact_at(&mut last, metadata.len() - 1))
            .is_ok();
    let needs_separator = metadata.len() > 0 && (!read_last || last != [b'\n']);
    let separator = if needs_separator { "\n" } else { "" };
    file.write_all(format!("{separator}{row}\n").as_bytes())?;
    Ok(file)
}

#[cfg(test)]
thread_local! {
    static FAIL_ATTEMPT_SYNC: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

fn sync_attempt(file: &std::fs::File) -> Result<()> {
    #[cfg(test)]
    ensure!(
        FAIL_ATTEMPT_SYNC.get() != Some(file.metadata()?.is_dir()),
        "injected sync failure"
    );
    Ok(file.sync_all()?)
}

/// The finally boundary includes ambiguous policy-write failures and panics, not just merge errors.
fn land<F: Forge>(
    forge: &mut F,
    args: &EmergencyLandArgs,
    pr: &Value,
    endpoint: &str,
    backup: &Value,
    backup_path: &Path,
    operator: &str,
    admission: &mut Admission,
) -> Result<String> {
    if args.dry_run {
        return Ok(String::new());
    }
    let enabled = forge.needs_lift(backup)?;
    let audit = backup_path.with_file_name("audit.jsonl");
    let attempt_id = uuid::Uuid::new_v4();
    let attempt = json!({"kind": "attempt", "attempt_id": attempt_id,
        "ts": chrono::Utc::now().to_rfc3339(), "operator": operator,
        "restricted": admission.reason.is_some(), "restriction_reason": admission.reason,
        "caller": if admission.deputy { "deputy" } else { "terminal" },
        "pr": args.n, "head_sha": pr["headRefOid"], "backup_path": backup_path.display().to_string(),
        "restore_command": enabled.then(|| forge.recovery_command(endpoint, backup))});
    (|| -> Result<()> {
        sync_attempt(&append_audit(&audit, &attempt)?)?;
        // Persist the backup and audit entries and any newly created directories.
        for dir in audit.ancestors().skip(1).take(3) {
            sync_attempt(&std::fs::File::open(dir)?)?;
        }
        Ok(())
    })()
    .with_context(|| format!("nothing was lifted or merged: cannot record attempt in {audit:?}"))?;
    let mut guard = Restore {
        forge,
        endpoint,
        backup,
        armed: enabled,
    };
    let merged = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
        if enabled {
            guard.forge.lift(endpoint)?;
        }
        admission
            .read_evidence(guard.forge, endpoint, pr, false)
            .map_err(|error| match error {
                EvidenceError::Unreadable(error) => {
                    admission.reason.get_or_insert_with(|| format!("{error:#}"));
                    error
                }
                EvidenceError::LocalHold(error) => {
                    admission.reason = Some(format!("{error:#}"));
                    error
                }
                EvidenceError::InvalidPin(error) | EvidenceError::Interrupted(error) => error,
            })?;
        if let Some(reason) = &admission.reason {
            ensure!(admission.confirmed, "{reason}. {TERMINAL_HELP}");
        }
        guard.forge.merge(
            args.n,
            pr["title"].as_str().unwrap(),
            pr["headRefOid"].as_str().unwrap(),
        )
    }));
    let restore = guard.restore();
    let verified = guard.forge.verify_protection(endpoint, backup);
    let restoration = restore.and(verified);
    let merge_result = match merged {
        Ok(result) => result,
        Err(_) => Err(anyhow::anyhow!("emergency merge panicked")),
    };
    // Preserve actual merge evidence even after an ambiguous merge response.
    let sha = guard.forge.merge_sha(endpoint, args.n).unwrap_or_default();
    let record = json!({"kind": "result", "attempt_id": attempt_id,
        "ts": chrono::Utc::now().to_rfc3339(), "operator": operator,
        "restricted": admission.reason.is_some(), "restriction_reason": admission.reason,
        "caller": if admission.deputy { "deputy" } else { "terminal" },
        "pr": args.n, "head_sha": pr["headRefOid"], "merge_sha": sha,
        "skipped_required_checks": pr["required_checks"],
        "merge_result": merge_result.as_ref().err().map(ToString::to_string),
        "restore_result": restoration.as_ref().err().map(ToString::to_string).unwrap_or_else(|| "verified".into())});
    let audit_result = append_audit(&audit, &record).and_then(|file| Ok(file.sync_all()?));
    if let Err(error) = restoration {
        bail!(
            "ERROR: protection restoration could not be verified: {error:#}; run: {}",
            guard.command()
        );
    }
    audit_result.with_context(|| format!("emergency-land audit write failed for {audit:?}"))?;
    merge_result?;
    ensure!(
        !sha.is_empty(),
        "merge returned success but squash SHA is unavailable; inspect PR {}",
        args.n
    );
    Ok(sha)
}

// trace:TASK-3788 | ai:codex
pub(crate) fn run(args: &EmergencyLandArgs) -> Result<()> {
    let env = aida_core::exec_context::Environment::capture();
    let role = crate::role::effective_role();
    let human = operator_allowed(
        crate::pr_cmd::ship_interactive_tty(),
        env.var("AIDA_HEADLESS").unwrap_or("") == "1",
        env.var("AIDA_CONTAINMENT_POSTURE").unwrap_or("") == "native",
        &role,
    );
    ensure!(human, "emergency-land requires a human terminal or operator-attributed script deputy; never run directly from a lane, headless process or implementer/reviewer session");
    let root = crate::find_project_root()?;
    ensure!(
        aida_core::seat_clone_detect::seat_clone_root(&root).is_none(),
        "emergency-land is never callable from a lane clone; run from the operator checkout"
    );
    let dir = root.join(".aida/emergency-land");
    warn_unfinished_attempts(&dir.join("audit.jsonl"), Utc::now(), std::io::stderr());
    let kind = crate::forge::resolve_forge_kind(&root);
    crate::forge::emergency_land::supported(kind)?;
    let mut forge = Client::new(root.clone(), kind)?;
    let (pr, endpoint, backup, base) = if kind == ForgeKind::GitLab {
        let (pr, endpoint, backup, base) = forge.prepare_gitlab(args.n)?;
        preconditions(args, human, &pr, &base)?;
        (pr, endpoint, backup, base)
    } else {
        let (pr, endpoint, backup) = prepare_github(&mut forge, args, human)?;
        let base = pr["baseRefName"].as_str().unwrap().to_owned();
        (pr, endpoint, backup, base)
    };
    let hold_root = crate::pr_service::pr_ship_hold_root(&root);
    let deputy = [DEPUTY_JOB_ENV, DEPUTY_SHELL_JOB_ENV]
        .into_iter()
        .any(|key| env.get(key).is_some());
    let change_forge = match kind {
        ForgeKind::GitLab => ChangeForge::Mr,
        _ => ChangeForge::Pr,
    };
    let change = ChangeKey {
        forge: change_forge,
        number: args.n,
    };
    let mut admission = Admission::new(&hold_root, change, deputy);
    admission.admit(
        &mut forge,
        &endpoint,
        &pr,
        args.dry_run,
        std::io::stderr(),
        crate::gate::seat_authority::terminal_operator,
    )?;
    println!("Preconditions passed for change {}. Plan: save policy backup; {}; ALWAYS restore and verify; append audit and spec comment; {}.", args.n,
        if kind == ForgeKind::GitLab { "PUT pipeline requirement off only if enabled; GitLab merge API with squash and auto-merge disabled" } else { "DELETE enforce_admins only if enabled; gh pr merge --squash --admin" },
        if args.no_watch { "skip watch" } else { "watch merge-commit CI for up to 30 minutes" });
    if args.dry_run {
        println!("Dry run: no API or local writes.");
        return Ok(());
    }
    let operator = forge.api("GET", "user")?[if kind == ForgeKind::GitLab {
        "username"
    } else {
        "login"
    }]
    .as_str()
    .context("missing operator login")?
    .to_owned();
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!(
        "{}-PR-{}.protection.json",
        chrono::Utc::now().format("%Y%m%dT%H%M%S%.9fZ"),
        args.n
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    file.write_all(&serde_json::to_vec_pretty(&backup)?)?;
    file.sync_all()?;
    println!("Protection backup: {}", path.display());
    let mut signals = crate::forwarded_signals::Forwarding::install()?;
    let landed = land(
        &mut forge,
        args,
        &pr,
        &endpoint,
        &backup,
        &path,
        &operator,
        &mut admission,
    );
    let outcome = match &landed {
        Ok(sha) => format!("merged at {sha}; protection restored and verified"),
        Err(error) => format!("failed: {error:#}"),
    };
    let mut comment_failed = false;
    for spec in
        crate::pr_ship::extract_authorship_spec_ids_from_subject(pr["title"].as_str().unwrap())
    {
        let status = std::process::Command::new(crate::resolve_aida_exe())
            .current_dir(&root)
            .args([
                "comment",
                "add",
                &spec,
                &format!(
                    "Operator {operator} emergency-land PR {}: {outcome}. Audit: {}",
                    args.n,
                    dir.join("audit.jsonl").display()
                ),
            ])
            .status();
        if !matches!(status, Ok(status) if status.success()) {
            eprintln!("ERROR: emergency-land spec audit comment failed for {spec}");
            comment_failed = true;
        }
    }
    let sha = landed?;
    ensure!(
        !comment_failed,
        "merged and restored, but spec audit comment failed"
    );
    println!(
        "Merged PR {} at {sha}; protection restored and verified.",
        args.n
    );
    if signals.take().is_some() {
        bail!("interrupted; protection restored; inspect merge {sha}");
    }
    if !args.no_watch {
        watch(&forge, &endpoint, &base, &sha, &mut signals)?;
    }
    Ok(())
}

fn prepare_github(
    forge: &mut Client,
    args: &EmergencyLandArgs,
    human: bool,
) -> Result<(Value, String, Value)> {
    let repo = forge.json(&["repo", "view", "--json", "nameWithOwner,defaultBranchRef"])?;
    let name = repo["nameWithOwner"]
        .as_str()
        .context("missing repository")?;
    let base = repo["defaultBranchRef"]["name"]
        .as_str()
        .context("missing default branch")?;
    let mut pr = forge.json(&["pr", "view", &args.n.to_string(), "--json", "state,baseRefName,mergeable,mergeStateStatus,isDraft,additions,deletions,changedFiles,headRefOid,title"])?;
    preconditions(args, human, &pr, base)?;
    let checks = forge.command(&[
        "pr",
        "checks",
        &args.n.to_string(),
        "--required",
        "--json",
        "name,state",
    ]);
    // `gh pr checks` exits 8 for pending and 1 for failed checks. Use the API
    // protection contexts + head check runs instead of dropping that evidence.
    let endpoint = format!("repos/{name}/branches/{}/protection", encode(base));
    let backup = forge.api("GET", &endpoint)?;
    ensure!(
        backup["enforce_admins"]["enabled"].is_boolean(),
        "missing admin enforcement evidence"
    );
    pr["required_checks"] = match checks {
        Ok(text) => serde_json::from_str(&text)?,
        Err(_) => required_checks(forge, name, &pr, &backup)?,
    };
    Ok((pr, endpoint, backup))
}

pub(crate) fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn required_checks(
    forge: &mut impl Forge,
    repo: &str,
    pr: &Value,
    backup: &Value,
) -> Result<Value> {
    let head = pr["headRefOid"].as_str().context("missing head")?;
    let runs = forge.api(
        "GET",
        &format!("repos/{repo}/commits/{head}/check-runs?per_page=100"),
    )?;
    let statuses = forge.api(
        "GET",
        &format!("repos/{repo}/commits/{head}/status?per_page=100"),
    )?;
    let mut rows = Vec::new();
    if let Some(contexts) = backup["required_status_checks"]["contexts"].as_array() {
        for context in contexts {
            let name = context.as_str().context("invalid required check context")?;
            let run = runs["check_runs"]
                .as_array()
                .and_then(|rs| rs.iter().find(|r| r["name"] == name));
            let status = statuses["statuses"]
                .as_array()
                .and_then(|rs| rs.iter().find(|r| r["context"] == name));
            rows.push(json!({"name": name, "state": run.map(|r| json!({"status":r["status"],"conclusion":r["conclusion"]})).or_else(|| status.map(|r| r["state"].clone())).unwrap_or(json!("unknown"))}));
        }
    }
    Ok(json!(rows))
}

// trace:TASK-3788 | ai:codex
pub(crate) fn gitlab_revert_command(commit: &Value, sha: &str) -> Result<String> {
    ensure!(commit["id"] == sha, "commit does not match merge SHA");
    let parents = commit["parent_ids"]
        .as_array()
        .context("missing commit parents")?;
    ensure!(
        !parents.is_empty()
            && parents
                .iter()
                .all(|p| p.as_str().is_some_and(|s| !s.is_empty())),
        "invalid commit parents"
    );
    Ok(format!(
        "git revert {}{sha}",
        if parents.len() > 1 { "-m 1 " } else { "" }
    ))
}

fn watch(
    forge: &Client,
    scope: &str,
    base: &str,
    sha: &str,
    signals: &mut crate::forwarded_signals::Forwarding,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(30 * 60);
    loop {
        if signals.take().is_some() {
            bail!("CI watch interrupted; protection already restored");
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(
            !remaining.is_zero(),
            "CI watch timed out after 30 minutes; inspect merge {sha}"
        );
        let runs: Value = if forge.kind == ForgeKind::GitLab {
            // glab ci status is branch-scoped. Query pipelines by exact merge SHA
            // so a newer default-branch pipeline cannot substitute its evidence.
            let rows: Value = serde_json::from_str(&forge.command_with_budget(
                &[
                    "api",
                    "-X",
                    "GET",
                    &format!(
                        "{scope}/pipelines?sha={}&ref={}&per_page=100",
                        encode(sha),
                        encode(base)
                    ),
                ],
                remaining,
            )?)?;
            gitlab_ci_runs(&rows, sha)?
        } else {
            serde_json::from_str(&forge.command_with_budget(
                &[
                    "run",
                    "list",
                    "--commit",
                    sha,
                    "--limit",
                    "100",
                    "--json",
                    "status,conclusion",
                ],
                remaining,
            )?)?
        };
        let runs = runs.as_array().context("invalid CI run list")?;
        let state = classify_ci_runs(runs);
        if state == CiState::Red {
            let revert = forge.revert_command(scope, sha)
                .context("Post-merge CI is red; cannot determine revert topology; inspect the merge commit parents")?;
            bail!("Post-merge CI is red. Revert through a new PR: git fetch origin && git switch -c revert-emergency-{} origin/HEAD && {} && git push -u origin HEAD && {}; then aida pr emergency-land <REVERT-PR>. No automatic revert was made.", &sha[..sha.len().min(12)], revert, if forge.kind == ForgeKind::GitLab { "glab mr create --fill" } else { "gh pr create --fill" });
        }
        if state == CiState::Green {
            println!("Merge-commit CI completed successfully.");
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("CI watch timed out after 30 minutes; inspect merge {sha}");
        }
        println!(
            "Watching merge {sha}: {} CI runs, waiting (30-minute bound).",
            runs.len()
        );
        std::thread::sleep(
            Duration::from_secs(10).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}

// trace:TASK-3788 | ai:codex
fn gitlab_ci_runs(rows: &Value, sha: &str) -> Result<Value> {
    let mut runs = Vec::new();
    for row in rows.as_array().context("invalid GitLab pipeline list")? {
        ensure!(row["sha"] == sha, "pipeline does not match merge commit");
        let status = row["status"].as_str().context("missing pipeline status")?;
        let (state, conclusion) = match status {
            "success" => ("completed", "success"),
            "failed" | "canceled" | "skipped" | "manual" => ("completed", "failure"),
            "created"
            | "waiting_for_resource"
            | "preparing"
            | "pending"
            | "running"
            | "scheduled" => ("in_progress", ""),
            _ => bail!("unknown GitLab pipeline status: {status}"),
        };
        runs.push(json!({"status":state, "conclusion":conclusion}));
    }
    Ok(json!(runs))
}

#[derive(Debug, PartialEq, Eq)]
enum CiState {
    Red,
    Green,
    Pending,
}

// Only an explicit success-like conclusion counts as green. A completed run
// with any other conclusion (startup_failure, stale, unknown, null) is red, so
// the skill never reports success without the revert guidance.
// trace:STORY-2732 | ai:claude
fn classify_ci_runs(runs: &[Value]) -> CiState {
    let completed = |r: &&Value| r["status"] == "completed";
    let ok = |r: &&Value| {
        matches!(
            r["conclusion"].as_str(),
            Some("success" | "skipped" | "neutral")
        )
    };
    if runs.iter().filter(completed).any(|r| !ok(&r)) {
        CiState::Red
    } else if !runs.is_empty() && runs.iter().all(|r| completed(&r)) {
        CiState::Green
    } else {
        CiState::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // trace:STORY-2732 | ai:claude
    #[test]
    fn pr_emergency_land_ci_watch_classifies_conclusions() {
        let run = |status: &str, conclusion: Value| serde_json::json!({"status": status, "conclusion": conclusion});
        let done = |c: &str| run("completed", Value::from(c));
        assert_eq!(classify_ci_runs(&[]), CiState::Pending);
        assert_eq!(
            classify_ci_runs(&[done("success"), done("skipped"), done("neutral")]),
            CiState::Green
        );
        assert_eq!(
            classify_ci_runs(&[done("success"), run("in_progress", Value::Null)]),
            CiState::Pending
        );
        for bad in [
            "failure",
            "timed_out",
            "cancelled",
            "action_required",
            "startup_failure",
            "stale",
            "something_new",
        ] {
            assert_eq!(
                classify_ci_runs(&[done("success"), done(bad)]),
                CiState::Red,
                "{bad}"
            );
        }
        assert_eq!(
            classify_ci_runs(&[run("completed", Value::Null)]),
            CiState::Red
        );
        assert_eq!(
            classify_ci_runs(&[run("completed", Value::Null), run("queued", Value::Null)]),
            CiState::Red
        );
    }
    // Exercise the production GitLab adapter through a fake command boundary.
    // trace:TASK-3788 | ai:codex
    #[derive(Default)]
    struct GitLabState {
        calls: Vec<Vec<String>>,
        enabled: bool,
        nullable_skipped: bool,
        armed_pipeline: Option<&'static str>,
        merged: bool,
        fail_merge: bool,
        panic_merge: bool,
        fail_lift: bool,
        fail_restore: bool,
        mismatch: bool,
        fail_verify: bool,
    }
    fn gitlab_fake(state: GitLabState) -> (Client, std::rc::Rc<std::cell::RefCell<GitLabState>>) {
        let state = std::rc::Rc::new(std::cell::RefCell::new(state));
        let shared = state.clone();
        let client = Client::fake(ForgeKind::GitLab, move |args| {
            let mut s = shared.borrow_mut();
            s.calls.push(args.iter().map(|s| s.to_string()).collect());
            let value = match args {
                ["api", "-X", "PUT", "projects/group%2Frepo", "-f", field] => {
                    if *field == "only_allow_merge_if_pipeline_succeeds=false" {
                        s.enabled = false;
                        ensure!(!s.fail_lift, "lost PUT response");
                    } else {
                        assert_eq!(*field, "only_allow_merge_if_pipeline_succeeds=true");
                        ensure!(!s.fail_restore, "restore failed");
                        s.enabled = true;
                    }
                    Value::Null
                }
                ["api", "-X", "GET", "projects/:id"] => {
                    json!({"id":42, "path_with_namespace":"group/repo", "default_branch":"main",
                        "only_allow_merge_if_pipeline_succeeds":s.enabled,
                        "allow_merge_on_skipped_pipeline":if s.nullable_skipped { Value::Null } else { json!(false) },
                        "only_allow_merge_if_all_discussions_are_resolved":true})
                }
                ["api", "-X", "GET", "projects/group%2Frepo/merge_requests/7/changes"] => {
                    json!({"sha":"head", "changes_count":"1", "overflow":false,
                        "changes":[{"diff":"@@ -1 +1 @@\n-old\n+new\n"}]})
                }
                ["api", "-X", "GET", "projects/group%2Frepo"] => {
                    ensure!(!s.fail_verify, "verify unavailable");
                    json!({"only_allow_merge_if_pipeline_succeeds":s.enabled,
                        "allow_merge_on_skipped_pipeline":if s.nullable_skipped { Value::Null } else { json!(false) },
                        "only_allow_merge_if_all_discussions_are_resolved":!s.mismatch})
                }
                ["api", "-X", "GET", "projects/group%2Frepo/merge_requests/7"] => {
                    json!({"state":if s.merged { "merged" } else { "opened" },
                        "merge_commit_sha":if s.merged { json!("merge123") } else { Value::Null },
                        "squash_commit_sha":if s.merged { json!("squash123") } else { Value::Null },
                        "merge_when_pipeline_succeeds":s.armed_pipeline.is_some(),
                        "head_pipeline":{"status":s.armed_pipeline},
                        "target_project_id":42,"target_branch":"main","changes_count":"1","labels":[],
                        "detailed_merge_status":if s.armed_pipeline == Some("running") { "ci_still_running" } else { "ci_must_pass" },
                        "has_conflicts":false,"draft":false,"sha":"head","diff_refs":{"head_sha":"head"},
                        "title":pr()["title"]})
                }
                ["api", "-X", "PUT", "projects/:id/merge_requests/7/merge", "-f", "squash=true", "-f", "auto_merge=false", "-f", "merge_when_pipeline_succeeds=false", "-f", "sha=head", "-f", message] =>
                {
                    assert_eq!(
                        *message,
                        format!("squash_commit_message={}", pr()["title"].as_str().unwrap())
                    );
                    assert!(
                        !s.enabled,
                        "pipeline-success policy must be off during merge"
                    );
                    assert!(!s.panic_merge, "merge panic");
                    ensure!(!s.fail_merge, "GitLab: approval required");
                    s.merged = true;
                    s.armed_pipeline = None;
                    Value::Null
                }
                _ => panic!("unexpected glab command: {args:?}"),
            };
            Ok(value.to_string())
        });
        (client, state)
    }
    fn gitlab_exercise(
        state: GitLabState,
        args: &EmergencyLandArgs,
        human: bool,
        pr: &Value,
    ) -> (Result<String>, std::rc::Rc<std::cell::RefCell<GitLabState>>) {
        let backup = json!({"only_allow_merge_if_pipeline_succeeds":state.enabled,
            "allow_merge_on_skipped_pipeline":if state.nullable_skipped { Value::Null } else { json!(false) },
            "only_allow_merge_if_all_discussions_are_resolved":true});
        let armed = state.armed_pipeline.is_some();
        let (mut client, shared) = gitlab_fake(state);
        // Already-armed cases go through the actual adapter preparation too,
        // with the server reporting an opened MR behind running or failed CI.
        let prepared;
        let pr = if armed {
            let (change, scope, saved, base) = client.prepare_gitlab(args.n).unwrap();
            assert_eq!(scope, "projects/group%2Frepo");
            assert_eq!(saved, backup);
            assert_eq!(base, "main");
            prepared = change;
            &prepared
        } else {
            pr
        };
        let dir = tempfile::tempdir().unwrap();
        let result = preconditions(args, human, pr, "main").and_then(|()| {
            land(
                &mut client,
                args,
                pr,
                "projects/group%2Frepo",
                &backup,
                &dir.path().join("backup.json"),
                "operator",
                &mut Admission::new(dir.path(), ChangeKey::parse("MR-7").unwrap(), false),
            )
        });
        if !shared.borrow().calls.is_empty() {
            let audit = audit_result(&dir.path().join("audit.jsonl"));
            assert_eq!(
                audit["merge_sha"],
                if shared.borrow().merged {
                    "merge123"
                } else {
                    ""
                }
            );
            assert_eq!(audit["skipped_required_checks"], pr["required_checks"]);
        } else {
            assert!(!dir.path().join("audit.jsonl").exists());
        }
        (result, shared)
    }
    #[test]
    fn pr_emergency_land_gitlab_happy_and_already_off() {
        for enabled in [true, false] {
            let (result, state) = gitlab_exercise(
                GitLabState {
                    enabled,
                    ..Default::default()
                },
                &args(),
                true,
                &pr(),
            );
            assert_eq!(result.unwrap(), "merge123");
            let state = state.borrow();
            assert_eq!(state.enabled, enabled);
            let writes: Vec<_> = state
                .calls
                .iter()
                .filter(|c| c.get(2).is_some_and(|a| a == "PUT") && c[3] == "projects/group%2Frepo")
                .collect();
            assert_eq!(writes.len(), if enabled { 2 } else { 0 });
            if enabled {
                assert_eq!(
                    state.calls[0][5],
                    "only_allow_merge_if_pipeline_succeeds=false"
                );
                assert_eq!(
                    state.calls[3][5],
                    "only_allow_merge_if_pipeline_succeeds=true"
                );
            }
        }
    }
    // trace:TASK-3788 | ai:codex
    #[test]
    fn pr_emergency_land_gitlab_nullable_policy_and_armed_pipeline() {
        for enabled in [true, false] {
            for pipeline in ["running", "failed"] {
                for fail_merge in [false, true] {
                    let (result, shared) = gitlab_exercise(
                        GitLabState {
                            enabled,
                            nullable_skipped: true,
                            armed_pipeline: Some(pipeline),
                            fail_merge,
                            ..Default::default()
                        },
                        &args(),
                        true,
                        &pr(),
                    );
                    assert_eq!(result.is_ok(), !fail_merge);
                    let state = shared.borrow();
                    assert_eq!(state.enabled, enabled);
                    assert_eq!(
                        state.armed_pipeline,
                        if fail_merge { Some(pipeline) } else { None }
                    );
                    let writes: Vec<_> = state
                        .calls
                        .iter()
                        .filter(|c| c[2] == "PUT" && c[3] == "projects/group%2Frepo")
                        .collect();
                    assert_eq!(writes.len(), if enabled { 2 } else { 0 });
                    assert!(state.calls.iter().any(|c| c[3].ends_with("/merge")));
                }
            }
        }
    }

    #[test]
    fn pr_emergency_land_gitlab_policy_rejects_missing_invalid_and_changed_null() {
        use crate::forge::emergency_land::policy;
        let valid = json!({"only_allow_merge_if_pipeline_succeeds":false,
            "allow_merge_on_skipped_pipeline":null,
            "only_allow_merge_if_all_discussions_are_resolved":true});
        assert_eq!(policy(&valid).unwrap(), valid);
        for field in valid.as_object().unwrap().keys() {
            let mut missing = valid.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(policy(&missing).is_err());
            for value in [json!("false"), json!(0), json!([])] {
                let mut invalid = valid.clone();
                invalid[field] = value;
                assert!(policy(&invalid).is_err());
            }
            if field != "allow_merge_on_skipped_pipeline" {
                let mut invalid = valid.clone();
                invalid[field] = Value::Null;
                assert!(policy(&invalid).is_err());
            }
        }
        let (mut client, _) = gitlab_fake(GitLabState::default());
        assert!(client
            .verify_protection("projects/group%2Frepo", &valid)
            .is_err());
    }

    #[test]
    fn pr_emergency_land_gitlab_revert_uses_actual_commit_parents() {
        for (parents, expected) in [
            (json!(["base", "squash"]), "git revert -m 1 abc123"),
            (json!(["base"]), "git revert abc123"),
        ] {
            let client = Client::fake(ForgeKind::GitLab, move |args| {
                assert_eq!(
                    args,
                    [
                        "api",
                        "-X",
                        "GET",
                        "projects/group%2Frepo/repository/commits/abc123"
                    ]
                );
                Ok(json!({"id":"abc123", "parent_ids":parents}).to_string())
            });
            assert_eq!(
                client
                    .revert_command("projects/group%2Frepo", "abc123")
                    .unwrap(),
                expected
            );
        }
        for commit in [
            json!({"id":"abc123"}),
            json!({"id":"other", "parent_ids":["base"]}),
            json!({"id":"abc123", "parent_ids":[]}),
            json!({"id":"abc123", "parent_ids":[null]}),
        ] {
            assert!(gitlab_revert_command(&commit, "abc123").is_err());
        }
    }

    #[test]
    fn pr_emergency_land_gitlab_merge_failure_panic_and_ambiguous_lift_restore() {
        for mode in 0..3 {
            let (result, state) = gitlab_exercise(
                GitLabState {
                    enabled: true,
                    fail_merge: mode == 0,
                    panic_merge: mode == 1,
                    fail_lift: mode == 2,
                    ..Default::default()
                },
                &args(),
                true,
                &pr(),
            );
            assert!(result.is_err());
            if mode == 0 {
                assert!(result
                    .unwrap_err()
                    .to_string()
                    .contains("approval required"));
            }
            let state = state.borrow();
            assert!(state.enabled);
            assert!(state.calls.iter().any(|c| c
                .last()
                .is_some_and(|s| s == "only_allow_merge_if_pipeline_succeeds=true")));
            if mode == 2 {
                assert!(!state.calls.iter().any(|c| c[3].ends_with("/merge")));
            }
        }
    }
    #[test]
    fn pr_emergency_land_gitlab_restore_and_verify_failures_show_recovery() {
        for mode in 0..3 {
            let (result, _) = gitlab_exercise(
                GitLabState {
                    enabled: true,
                    fail_restore: mode == 0,
                    mismatch: mode == 1,
                    fail_verify: mode == 2,
                    ..Default::default()
                },
                &args(),
                true,
                &pr(),
            );
            assert!(result.unwrap_err().to_string().contains(
                "glab api -X PUT projects/group%2Frepo -f only_allow_merge_if_pipeline_succeeds=true"));
        }
    }
    #[test]
    fn pr_emergency_land_gitlab_disabled_mismatch_recovery_preserves_original_setting() {
        let (result, state) = gitlab_exercise(
            GitLabState {
                mismatch: true,
                ..Default::default()
            },
            &args(),
            true,
            &pr(),
        );
        assert!(result.unwrap_err().to_string().contains(
            "glab api -X PUT projects/group%2Frepo -f only_allow_merge_if_pipeline_succeeds=false"
        ));
        assert!(!state
            .borrow()
            .calls
            .iter()
            .any(|c| c.get(2).is_some_and(|s| s == "PUT") && c[3] == "projects/group%2Frepo"));
    }
    #[test]
    fn pr_emergency_land_gitlab_refusals_and_dry_run_make_no_calls() {
        let mut cases = vec![(false, pr())];
        for (field, value) in [
            ("state", json!("CLOSED")),
            ("baseRefName", json!("other")),
            ("mergeable", json!("UNKNOWN")),
            ("isDraft", json!(true)),
            ("additions", json!(201)),
            ("changedFiles", json!(11)),
        ] {
            let mut p = pr();
            p[field] = value;
            cases.push((true, p));
        }
        for (human, p) in cases {
            let (result, state) = gitlab_exercise(GitLabState::default(), &args(), human, &p);
            assert!(result.is_err());
            assert!(state.borrow().calls.is_empty());
        }
        let mut a = args();
        a.dry_run = true;
        let (result, state) = gitlab_exercise(
            GitLabState {
                enabled: true,
                ..Default::default()
            },
            &a,
            true,
            &pr(),
        );
        assert!(result.is_ok());
        assert!(state.borrow().calls.is_empty());
        assert!(crate::forge::emergency_land::supported(ForgeKind::None)
            .unwrap_err()
            .to_string()
            .contains("no forge-side protection to lift; push the fix normally"));
    }
    #[test]
    fn pr_emergency_land_gitlab_normalization_and_ci_are_fail_closed() {
        use crate::forge::emergency_land::{gitlab_change, policy};
        let mr = json!({"overflow":false,"changes_count":"1",
            "changes":[{"diff":"@@ -1 +1 @@\n-old\n+new\n"}],
            "state":"opened","target_branch":"main","detailed_merge_status":"ci_must_pass",
            "has_conflicts":false,"draft":false,"sha":"head","diff_refs":{"head_sha":"head"},"title":"fix","head_pipeline":{"status":"running"}});
        // The full preparation uses only read APIs, encodes nested project paths
        // and retains only the three policy fields.
        for enabled in [true, false] {
            for skipped in [json!(false), Value::Null] {
                let expected_skipped = skipped.clone();
                let observed = mr.clone();
                let mut client = Client::fake(ForgeKind::GitLab, move |args| {
                    Ok(match args {
                ["api", "-X", "GET", "projects/:id"] => json!({
                    "id":42, "path_with_namespace":"group/sub/repo", "default_branch":"main",
                    "only_allow_merge_if_pipeline_succeeds":enabled,
                    "allow_merge_on_skipped_pipeline":skipped,
                    "only_allow_merge_if_all_discussions_are_resolved":true, "unrelated":"ignored"}),
                ["api", "-X", "GET", "projects/group%2Fsub%2Frepo/merge_requests/7"]
                | ["api", "-X", "GET", "projects/group%2Fsub%2Frepo/merge_requests/7/changes"] => {
                    let mut response = observed.clone(); response["target_project_id"] = json!(42); response
                }
                _ => panic!("unexpected preparation command: {args:?}"),
            }.to_string())
                });
                let (prepared, scope, backup, base) = client.prepare_gitlab(7).unwrap();
                assert_eq!(scope, "projects/group%2Fsub%2Frepo");
                assert_eq!(base, "main");
                assert_eq!(backup.as_object().unwrap().len(), 3);
                assert_eq!(prepared, gitlab_change(&mr).unwrap());
                assert_eq!(backup["allow_merge_on_skipped_pipeline"], expected_skipped);
                assert_eq!(client.needs_lift(&backup).unwrap(), enabled);
            }
        }
        let normalized = gitlab_change(&mr).unwrap();
        preconditions(&args(), true, &normalized, "main").unwrap();
        assert_eq!(normalized["additions"], 1);
        assert_eq!(normalized["deletions"], 1);
        for (key, value) in [
            ("overflow", json!(true)),
            ("overflow", Value::Null),
            ("changes_count", json!("1000+")),
            ("changes_count", json!("2")),
        ] {
            let mut bad = mr.clone();
            bad[key] = value;
            assert!(gitlab_change(&bad).is_err());
        }
        for (key, value) in [
            ("has_conflicts", json!(true)),
            ("detailed_merge_status", json!("checking")),
            ("detailed_merge_status", json!("future_state")),
        ] {
            let mut bad = mr.clone();
            bad[key] = value;
            assert!(preconditions(&args(), true, &gitlab_change(&bad).unwrap(), "main").is_err());
        }
        let mut stale = mr.clone();
        stale["diff_refs"]["head_sha"] = json!("old");
        assert!(gitlab_change(&stale).is_err());
        assert!(policy(&json!({"only_allow_merge_if_pipeline_succeeds":true})).is_err());
        assert_eq!(
            classify_ci_runs(
                gitlab_ci_runs(&json!([]), "abc123")
                    .unwrap()
                    .as_array()
                    .unwrap()
            ),
            CiState::Pending
        );
        for (status, expected) in [
            ("success", CiState::Green),
            ("running", CiState::Pending),
            ("failed", CiState::Red),
            ("canceled", CiState::Red),
            ("manual", CiState::Red),
        ] {
            let runs =
                gitlab_ci_runs(&json!([{"sha":"abc123","status":status}]), "abc123").unwrap();
            assert_eq!(classify_ci_runs(runs.as_array().unwrap()), expected);
        }
        assert!(gitlab_ci_runs(&json!([{"sha":"other","status":"success"}]), "abc123").is_err());
        assert!(gitlab_ci_runs(&json!([{"sha":"abc123","status":"future"}]), "abc123").is_err());
    }

    #[derive(Default)]
    struct Fake {
        calls: Vec<String>,
        enabled: bool,
        fail_merge: bool,
        fail_restore: bool,
        mismatch: bool,
        panic_merge: bool,
        fail_lift: bool,
        live: Option<Value>,
        interrupted: bool,
        live_delay: Duration,
        late_field: Option<&'static str>,
        late_hold: Option<std::path::PathBuf>,
        after_lift: Option<Box<dyn FnOnce() -> Result<()>>>,
        before_merge: Option<Box<dyn FnOnce() -> Result<()>>>,
    }
    impl Forge for Fake {
        fn api(&mut self, method: &str, endpoint: &str) -> Result<Value> {
            self.calls.push(format!("{method} {endpoint}"));
            if endpoint.ends_with("/pulls/7") {
                return Ok(json!({"merged":true,"merge_commit_sha":"abc123"}));
            }
            match method {
                "DELETE" => {
                    self.enabled = false;
                    ensure!(!self.fail_lift, "lost lift response");
                }
                "POST" => {
                    ensure!(!self.fail_restore, "restore failed");
                    self.enabled = true;
                }
                _ => (),
            }
            Ok(
                json!({"enforce_admins":{"enabled":self.enabled}, "extra":self.mismatch, "url":"different"}),
            )
        }
        fn live(&mut self, _: &str, _: u64, deadline: Instant) -> Result<Value, EvidenceError> {
            assert!(
                deadline > Instant::now() && deadline - Instant::now() <= Duration::from_secs(30)
            );
            std::thread::sleep(self.live_delay);
            let mut live = self.live.clone().unwrap_or_else(pr);
            if live.is_null() {
                return Err(EvidenceError::Unreadable(anyhow::anyhow!(
                    "forge label read failed"
                )));
            }
            if let Some(field) = self.late_field.filter(|_| !self.calls.is_empty()) {
                live[field] = json!("other");
            }
            Ok(live)
        }
        fn interrupted(&self) -> bool {
            self.interrupted
        }
        fn needs_lift(&self, backup: &Value) -> Result<bool> {
            backup["enforce_admins"]["enabled"]
                .as_bool()
                .context("missing enabled")
        }
        fn lift(&mut self, scope: &str) -> Result<()> {
            if let Some(path) = &self.late_hold {
                std::fs::write(path, "new hold")?;
            }
            self.api("DELETE", &format!("{scope}/enforce_admins"))?;
            if let Some(edit) = self.after_lift.take() {
                edit()?;
            }
            Ok(())
        }
        fn restore_protection(&mut self, scope: &str) -> Result<()> {
            self.api("POST", &format!("{scope}/enforce_admins"))?;
            Ok(())
        }
        fn verify_protection(&mut self, scope: &str, backup: &Value) -> Result<()> {
            let after = self.api("GET", scope)?;
            ensure!(
                without_urls(after) == without_urls(backup.clone()),
                "protection differs from backup"
            );
            Ok(())
        }
        fn recovery_command(&self, scope: &str, _: &Value) -> String {
            format!("gh api -X POST {scope}/enforce_admins")
        }
        fn merge_sha(&mut self, _: &str, n: u64) -> Result<String> {
            Ok(
                self.api("GET", &format!("repos/o/r/pulls/{n}"))?["merge_commit_sha"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned(),
            )
        }
        fn merge(&mut self, _: u64, _: &str, _: &str) -> Result<()> {
            if let Some(check) = self.before_merge.take() {
                check()?;
            }
            self.calls.push("MERGE".into());
            assert!(!self.panic_merge, "merge panic");
            ensure!(!self.fail_merge, "merge failed");
            Ok(())
        }
    }
    fn args() -> EmergencyLandArgs {
        EmergencyLandArgs {
            n: 7,
            max_lines: 200,
            allow_large: false,
            dry_run: false,
            no_watch: true,
        }
    }
    fn pr() -> Value {
        json!({"state":"OPEN","baseRefName":"main","mergeable":"MERGEABLE","mergeStateStatus":"CLEAN","isDraft":false,"additions":1,"deletions":1,"changedFiles":1,"headRefOid":"head","labels":[],"title":"fix (STORY-2732)","required_checks":[{"name":"build","state":"pending"}]})
    }
    fn audit_result(path: &Path) -> Value {
        let body = std::fs::read_to_string(path).unwrap();
        let (attempt, result) = body.trim_end().split_once('\n').unwrap();
        let attempt: Value = serde_json::from_str(attempt).unwrap();
        let result: Value = serde_json::from_str(result).unwrap();
        assert_eq!(attempt["kind"], "attempt");
        assert_eq!(result["kind"], "result");
        assert!(attempt["attempt_id"].is_string());
        assert_eq!(attempt["attempt_id"], result["attempt_id"]);
        result
    }

    #[test]
    fn task_4274_attempt_precedes_lift() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let after_lift = move || {
            let row: Value = serde_json::from_str(&std::fs::read_to_string(path)?)?;
            ensure!(
                row["kind"] == "attempt" && row["pr"] == 7,
                "missing attempt"
            );
            Ok(())
        };
        let mut fake = Fake {
            enabled: true,
            after_lift: Some(Box::new(after_lift)),
            ..Fake::default()
        };
        let mut admission = Admission::new(dir.path(), ChangeKey::pr(7), false);
        let backup = json!({"enforce_admins":{"enabled":true},"extra":false});
        let mut run =
            |fake: &mut Fake| land_fixture(fake, &pr(), "protection", &backup, &mut admission);
        run(&mut fake).unwrap();
        for (kind, directory) in [("file", false), ("directory", true)] {
            fake.calls.clear();
            FAIL_ATTEMPT_SYNC.set(Some(directory));
            let result = run(&mut fake);
            FAIL_ATTEMPT_SYNC.set(None);
            let error = result.expect_err(kind);
            assert!(fake.calls.is_empty());
            assert!(error.to_string().contains("nothing was lifted or merged"));
            assert_eq!(error.root_cause().to_string(), "injected sync failure");
        }
        let path = dir.path().join("audit.jsonl");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        fake.calls.clear();
        let error = run(&mut fake).unwrap_err().to_string();
        assert!(fake.calls.is_empty());
        assert!(error.contains("nothing was lifted or merged") && error.contains("audit.jsonl"));
    }

    #[test]
    fn task_4274_attempt_precedes_merge_and_result_survives_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let rotated = path.with_extension("old");
        let (current, old) = (path.clone(), rotated.clone());
        let mut forge = Fake {
            before_merge: Some(Box::new(move || {
                let attempt: Value = serde_json::from_slice(&std::fs::read(&current)?)?;
                ensure!(attempt["kind"] == "attempt", "missing attempt at merge");
                Ok(std::fs::rename(current, old)?)
            })),
            ..Fake::default()
        };
        let mut admission = Admission::new(dir.path(), ChangeKey::pr(7), false);
        let backup = json!({"enforce_admins":{"enabled":false},"extra":false});
        land_fixture(&mut forge, &pr(), "protection", &backup, &mut admission).unwrap();
        assert_eq!(forge.calls[0], "MERGE");
        let attempt: Value = serde_json::from_slice(&std::fs::read(rotated).unwrap()).unwrap();
        let result: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(result["kind"], "result");
        assert_eq!(result["attempt_id"], attempt["attempt_id"]);
    }

    #[test]
    fn task_4274_write_only_audit() {
        use std::os::unix::fs::PermissionsExt;
        // Root bypasses the permission checks this test exercises.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        std::fs::write(&path, "{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o200)).unwrap();
        let mut admission = Admission::new(dir.path(), ChangeKey::pr(7), false);
        let backup = json!({"enforce_admins":{"enabled":false},"extra":false});
        let mut forge = Fake::default();
        land_fixture(&mut forge, &pr(), "protection", &backup, &mut admission).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let body = std::fs::read_to_string(path).unwrap();
        let rows: Vec<Value> = body
            .lines()
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let kinds: Vec<_> = rows.iter().map(|row| &row["kind"]).collect();
        assert_eq!(kinds, [&Value::Null, &json!("attempt"), &json!("result")]);
    }

    #[test]
    fn task_4274_attempt_tail_warnings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        let now = chrono::Utc::now();
        let ts = now - STALE_ATTEMPT - chrono::TimeDelta::seconds(1);
        let attempt = json!({"kind":"attempt","attempt_id":"a","pr":7,"ts":ts,"backup_path":"backup.json","restore_command":"gh api restore"});
        let result = json!({"kind":"result","attempt_id":"a"});
        let oversized = json!({"legacy": "x".repeat(AUDIT_TAIL_BYTES as usize)});
        for (body, at, warning) in [
            (format!("{attempt}\n"), now, "backup.json; gh api restore"),
            (format!("{attempt}\n"), ts, ""),
            (format!("{attempt}\n{result}\n"), now, ""),
            (format!("{oversized}\nx\n"), now, "audit.jsonl"),
            (format!("{oversized}\n{result}\n"), now, ""),
        ] {
            std::fs::write(&path, body).unwrap();
            let mut out = Vec::new();
            warn_unfinished_attempts(&path, at, &mut out);
            let out = String::from_utf8(out).unwrap();
            assert_eq!(out.lines().count(), usize::from(!warning.is_empty()));
            assert!(out.contains(warning), "{out}");
        }
    }

    fn land_fixture(
        client: &mut impl Forge,
        pr: &Value,
        scope: &str,
        backup: &Value,
        admission: &mut Admission,
    ) -> Result<String> {
        let backup_path = admission.root.join("backup.json");
        land(
            client,
            &args(),
            pr,
            scope,
            backup,
            &backup_path,
            "operator",
            admission,
        )
    }
    fn exercise(
        fake: &mut Fake,
        args: &EmergencyLandArgs,
        human: bool,
        pr: &Value,
    ) -> Result<String> {
        preconditions(args, human, pr, "main")?;
        let dir = tempfile::tempdir()?;
        let backup =
            json!({"enforce_admins":{"enabled":fake.enabled},"extra":false,"url":"original"});
        let result = land(
            fake,
            args,
            pr,
            "repos/o/r/branches/main/protection",
            &backup,
            &dir.path().join("backup.json"),
            "operator",
            &mut Admission::new(dir.path(), ChangeKey::pr(7), false),
        );
        if args.dry_run {
            assert!(!dir.path().join("audit.jsonl").exists());
            return result;
        }
        let audit = audit_result(&dir.path().join("audit.jsonl"));
        assert_eq!(audit["skipped_required_checks"], pr["required_checks"]);
        assert_eq!(
            audit["restore_result"] == "verified",
            !fake.fail_restore && !fake.mismatch
        );
        result
    }
    #[test]
    fn pr_emergency_land_restrictions_before_and_after_lift() {
        for (case, refusal) in [
            ("ordinary", ""),
            ("marker", "local merge hold"),
            ("GitLab PR hold", "local merge hold"),
            ("GitLab MR hold", "local merge hold"),
            ("label", "forge merge-hold label"),
            ("damaged", "cannot read hold ledger"),
            ("directory marker", "non-regular merge-hold marker"),
            ("oversize marker", "merge-hold marker exceeds byte limit"),
            ("failed read", "forge label read failed"),
            ("terminal", ""),
            ("late hold", "local merge hold"),
            ("late target", "live target changed"),
            ("late head", "live head changed"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let marker = ledger::legacy::hold_marker_path(root, 7);
            std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
            let ledger_dir = ledger::ledger_dir(root);
            std::fs::create_dir_all(&ledger_dir).unwrap();
            ledger::bindings::bootstrap(root).unwrap();
            let mut fake = Fake {
                enabled: true,
                ..Default::default()
            };
            let p = pr();
            let mut live = p.clone();
            let change = if case.starts_with("GitLab") {
                ChangeKey::parse("MR-7").unwrap()
            } else {
                ChangeKey::pr(7)
            };
            match case {
                "marker" => std::fs::write(&marker, "manual hold").unwrap(),
                "terminal" | "oversize marker" => {
                    std::fs::File::create(&marker)
                        .unwrap()
                        .set_len(HOLD_BYTES + u64::from(case == "oversize marker"))
                        .unwrap();
                }
                "GitLab PR hold" | "GitLab MR hold" => {
                    let key = if case == "GitLab PR hold" {
                        "PR-7"
                    } else {
                        "MR-7"
                    };
                    let hold = crate::gate::merge_hold_core::parse_hold_marker(
                        Ok("manual hold".into()),
                        7,
                    )
                    .unwrap();
                    let event = json!({"v":1,"seq":1,"at":"2026-12-08T02:00:00Z",
                        "change":key,"kind":"hold","hold":hold});
                    std::fs::write(
                        ledger_dir.join(format!("{key}.jsonl")),
                        format!("{event}\n"),
                    )
                    .unwrap();
                }
                "label" => live["labels"] = json!([{"name":HOLD_LABEL}]),
                "failed read" => live = Value::Null,
                "late hold" => fake.late_hold = Some(marker),
                "late target" => fake.late_field = Some("baseRefName"),
                "late head" => fake.late_field = Some("headRefOid"),
                "damaged" => std::fs::write(ledger_dir.join("PR-7.jsonl"), "{\n").unwrap(),
                "directory marker" => std::fs::create_dir(marker).unwrap(),
                _ => (),
            }
            fake.live = Some(live);
            let terminal = case == "terminal";
            let mut admission =
                Admission::new(root, change, !terminal && case != "oversize marker");
            let scope = "repos/o/r/branches/main/protection";
            let late = case.starts_with("late");
            let mut asked = 0;
            let output = root.join("stderr");
            let admitted = admission.admit(
                &mut fake,
                scope,
                &p,
                false,
                std::fs::File::create(&output).unwrap(),
                |word| {
                    asked += 1;
                    assert_eq!(word, Some("emergency-land"));
                    let reason = terminal.then_some("local merge hold").unwrap_or(refusal);
                    let written = std::fs::read_to_string(&output).unwrap();
                    assert!(
                        written.starts_with("Restricted: ") && written.contains(reason),
                        "{case}: {written}"
                    );
                    ensure!(terminal, "deputy refused");
                    Ok("operator".into())
                },
            );
            assert!(fake.calls.is_empty(), "{case}");
            let denied = !refusal.is_empty() && !late;
            let local_error = matches!(case, "damaged" | "directory marker" | "oversize marker");
            assert_eq!(asked, usize::from(terminal || (denied && !local_error)));
            if denied {
                let error = admitted.unwrap_err().to_string();
                assert!(error.contains(refusal), "{case}: {error}");
                continue;
            }
            admitted.unwrap();
            let log = root.join("audit.jsonl");
            let policy = json!({"enforce_admins":{"enabled":true},"extra":false});
            let result = land_fixture(&mut fake, &p, scope, &policy, &mut admission);
            let record = audit_result(&log);
            assert_eq!(record["caller"] == "terminal", terminal);
            let held = terminal || case == "late hold";
            assert_eq!(record["restricted"], held);
            let why = held.then_some("local merge hold");
            assert_eq!(record["restriction_reason"].as_str(), why);
            assert_eq!(record["restore_result"], "verified");
            assert!(fake.enabled && fake.calls.iter().any(|call| call.starts_with("POST")));
            assert_eq!(fake.calls.iter().any(|call| call == "MERGE"), !late);
            assert_eq!(result.is_err(), !refusal.is_empty(), "{case}: {result:?}");
            if late {
                assert!(record["merge_result"].as_str().unwrap().contains(refusal));
            }
        }
    }
    const REVIEWED_HEAD: &str = "a123456789012345678901234567890123456789";

    fn write_evidence(path: &Path, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    #[test]
    fn task_4274_s6_local_timeout_is_hard() {
        let dir = tempfile::tempdir().unwrap();
        for dry_run in [false, true] {
            let mut forge = Fake {
                enabled: true,
                ..Fake::default()
            };
            let mut admission = Admission::new(dir.path(), ChangeKey::pr(7), false);
            let limit = Duration::from_millis(50);
            admission.limit = limit;
            admission.before_local = Some(Box::new(move || std::thread::sleep(limit * 2)));
            let error = admission
                .admit(
                    &mut forge,
                    "policy",
                    &pr(),
                    dry_run,
                    std::io::sink(),
                    |_| panic!("local timeout prompted"),
                )
                .unwrap_err();
            assert!(format!("{error:#}")
                .contains("hold read failed: emergency evidence read budget exhausted"));
            assert!(forge.enabled && forge.calls.is_empty());
        }
    }

    #[test]
    fn task_4274_s6_archive_reads_listed_directory() {
        let root = tempfile::tempdir().unwrap();
        let dir = verdict_path(root.path(), "PR-7").with_extension("");
        let wrong = "bbbbbbb";
        let name = format!("{wrong}.json");
        let body = |sha| json!({"verdict":"request-changes","reviewed_sha":sha}).to_string();
        write_evidence(&dir.join(&name), &body(REVIEWED_HEAD));
        let error = archived_verdicts_refuse(&dir, REVIEWED_HEAD, ARCHIVE_LIMITS, || {
            std::fs::rename(&dir, dir.with_extension("old")).unwrap();
            write_evidence(&dir.join(&name), &body(wrong));
        })
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&format!("invalid entry {name:?}")),
            "{error:#}"
        );
    }

    #[test]
    fn task_4274_s6_archive_refuses_symlink() {
        let root = tempfile::tempdir().unwrap();
        let dir = verdict_path(root.path(), "PR-7").with_extension("");
        let target = root.path().join("target.json");
        let name = "bbbbbbb.json";
        write_evidence(
            &target,
            r#"{"verdict":"approved","reviewed_sha":"bbbbbbb"}"#,
        );
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&target, dir.join(name)).unwrap();
        let error =
            archived_verdicts_refuse(&dir, REVIEWED_HEAD, ARCHIVE_LIMITS, || {}).unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&format!("invalid entry {name:?}")),
            "{error:#}"
        );
    }

    #[test]
    fn task_4274_s6_verdict_sha_aliases() {
        let root = tempfile::tempdir().unwrap();
        let path = verdict_path(root.path(), "PR-7");
        let read = || verdict_files_refuse(root.path(), "PR-7", REVIEWED_HEAD, ARCHIVE_LIMITS);
        for (first, second) in [("invalid", ""), ("bbbbbbb", REVIEWED_HEAD)] {
            let body = json!({"verdict":"request-changes","reviewed_sha":first,"head_sha":second});
            write_evidence(&path, &body.to_string());
            let error = read().unwrap_err();
            assert!(format!("{error:#}").contains("contradict"));
        }
        let short = &REVIEWED_HEAD[..7];
        let conflicting = format!("{short}bbbbbbb");
        let body = |first, second, third| {
            json!({"verdict":"request-changes","reviewed_sha":first,"head_sha":second,"head":third})
                .to_string()
        };
        write_evidence(&path, &body(short, REVIEWED_HEAD, " "));
        assert!(read().unwrap());
        write_evidence(&path, &body("bbbbbbb", "BBBBBBBB", ""));
        assert!(!read().unwrap());
        let archive = path.with_extension("");
        write_evidence(
            &archive.join("bbbbbbb.json"),
            &body(short, &conflicting, REVIEWED_HEAD),
        );
        let error = read().unwrap_err();
        assert!(format!("{error:#}").contains("invalid entry"));
    }

    #[test]
    fn task_4274_s6_r2_shared_prefix_uses_longest() {
        let short = &REVIEWED_HEAD[..7];
        let old = format!("{short}b{}", &REVIEWED_HEAD[8..]);
        for sha in [old.as_str(), REVIEWED_HEAD] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let path = verdict_path(root, "PR-7");
            let body = json!({"verdict":"request-changes","reviewed_sha":sha,"head_sha":short});
            let read = || verdict_files_refuse(root, "PR-7", REVIEWED_HEAD, ARCHIVE_LIMITS);
            write_evidence(&path, &body.to_string());
            assert_eq!(read().unwrap(), sha == REVIEWED_HEAD);
            std::fs::remove_file(&path).unwrap();
            write_evidence(
                &path.with_extension("").join(format!("{sha}.json")),
                &body.to_string(),
            );
            assert_eq!(read().unwrap(), sha == REVIEWED_HEAD);
        }
    }

    #[test]
    fn task_4274_s6_r2_malformed_this_head_and_other_verdict_sources() {
        let head = REVIEWED_HEAD;
        let short = &head[..12];
        let other = "b123456789012345678901234567890123456789";
        let file = |kind, reviewed_sha: Option<&str>, pending, hour| {
            json!({"verdict":kind,"sweep_pending":pending,"reviewed_sha":reviewed_sha,
                "recorded_at":format!("2026-12-08T0{hour}:00:00Z")})
            .to_string()
        };
        let refuse = file("request-changes", Some(head), false, 1);
        let approve = file("approved", Some(head), false, 2);
        let pending = file("approved", Some(head), true, 2);
        let wrong = file("approved", Some(other), false, 3);
        let no_sha = file("approved", None, false, 3);
        let unknown = file("request-changes", None, false, 1);
        let old = file("request-changes", Some(other), false, 1);
        let refusal = "review refusal at a12345678901";
        let damaged = "cannot read local verdict files";
        let refused = [(head, refuse.as_str())];
        let approved = [(head, approve.as_str())];
        let rounds = [(head, refuse.as_str()), (head, approve.as_str())];
        let conflict = [(head, refuse.as_str()), (short, wrong.as_str())];
        let bad_record = json!({"reviewed_sha":head}).to_string();
        let duplicate = format!(
            r#"{{"verdict":"request-changes","reviewed_sha":"{head}","reviewed_sha":"{other}"}}"#
        );
        let malformed = json!({"reviewed_sha":head,"unverifiable":"true"}).to_string();
        let marked = json!({"reviewed_sha":head,"unverifiable":"true","verdict":"request-changes"})
            .to_string();
        let overlong = file("request-changes", Some(&format!("{other}a")), false, 1);
        let cases: &[(_, _, &[(&str, &str)], &[(&str, &str)], _)] = &[
            ("marked malformed", "", &[], &[(other, &malformed)], damaged),
            ("ledger full", "", &[(head, &refuse)], &[], refusal),
            ("ledger short", "", &[(short, &refuse)], &[], refusal),
            ("ledger other", "", &[(other, &old)], &[], ""),
            ("superseded", "", &rounds, &[], ""),
            ("ledger provisional", "", &[(head, &pending)], &[], refusal),
            ("ledger final", "", &[(head, &approve)], &[], ""),
            ("current refusal", &refuse, &[], &[], refusal),
            ("current damaged", "{", &[], &[], damaged),
            ("current no hash", &unknown, &[], &[], refusal),
            ("current final", &approve, &[], &[], ""),
            ("current provisional", &pending, &[], &[], refusal),
            ("current other", &old, &[], &[], ""),
            ("current duplicate SHA", &duplicate, &[], &[], damaged),
            (
                "archive duplicate SHA",
                "",
                &[],
                &[(other, &duplicate)],
                damaged,
            ),
            ("current SHA-1 overflow", &overlong, &[], &[], damaged),
            ("archive refusal", "", &[], &[(head, &refuse)], refusal),
            ("archive damaged", "", &[], &[(head, "{")], damaged),
            ("archive wrong hash", "", &[], &[(head, &wrong)], damaged),
            ("archive no hash", "", &[], &[(head, &no_sha)], damaged),
            ("archive misnamed", "", &[], &[(other, &approve)], damaged),
            ("missing verdict", "", &[], &[(other, &bad_record)], damaged),
            ("marked valid", "", &[], &[(other, &marked)], ""),
            ("other damage", "", &[], &[(other, "{")], ""),
            ("archive provisional", "", &[], &[(head, &pending)], refusal),
            ("archive final", "", &[], &[(head, &approve)], ""),
            ("conflict", "", &[], &conflict, damaged),
            ("archive + current", &approve, &[], &refused, refusal),
            ("archive + ledger", "", &approved, &refused, refusal),
            ("ledger + current", &approve, &refused, &[], refusal),
            ("MR-7", &refuse, &[], &[], refusal),
            ("PR-7 on GitLab", &refuse, &[], &[], refusal),
        ];
        for &(case, current, events, archive, expected) in cases {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let change = ChangeKey::parse(if case.contains("GitLab") || case == "MR-7" {
                "MR-7"
            } else {
                "PR-7"
            })
            .unwrap();
            let path = verdict_path(root, if case == "MR-7" { "MR-7" } else { "PR-7" });
            if !current.is_empty() {
                write_evidence(&path, current);
            }
            for (name, body) in archive {
                write_evidence(&path.with_extension("").join(format!("{name}.json")), body);
            }
            if !events.is_empty() {
                let body: String = events
                    .iter()
                    .enumerate()
                    .map(|(i, (sha, body))| {
                        let record: Value = serde_json::from_str(body).unwrap();
                        let event = json!({"v":1,"seq":i+1,"at":record["recorded_at"],
                        "change":"PR-7","kind":"verdict","head":sha,"record":record});
                        format!("{event}\n")
                    })
                    .collect();
                write_evidence(&ledger::ledger_dir(root).join("PR-7.jsonl"), &body);
                ledger::bindings::bootstrap(root).unwrap();
            }
            let mut p = pr();
            p["headRefOid"] = json!(head);
            let mut forge = Fake {
                enabled: true,
                live: Some(p.clone()),
                ..Fake::default()
            };
            let mut admission = Admission::new(root, change, true);
            let mut asked = false;
            let result =
                admission.admit(&mut forge, "policy", &p, false, std::io::sink(), |word| {
                    assert_eq!(word, Some("emergency-land"));
                    asked = true;
                    bail!("deputy refused")
                });
            assert!(forge.calls.is_empty(), "{case}");
            assert_eq!(asked, !expected.is_empty(), "{case}: {result:?}");
            if asked {
                assert!(result.unwrap_err().to_string().contains(expected), "{case}");
            } else {
                result.unwrap();
                let backup = json!({"enforce_admins":{"enabled":true},"extra":false});
                land_fixture(&mut forge, &p, "policy", &backup, &mut admission).unwrap();
                assert!(forge.calls.iter().any(|call| call == "MERGE"), "{case}");
            }
        }
    }

    #[test]
    fn pr_emergency_land_local_hold_read_errors() {
        for marker in [false, true] {
            for dry in [false, true] {
                for live in [
                    pr(),
                    Value::Null,
                    json!({"baseRefName":"main","headRefOid":"wrong"}),
                ] {
                    let dir = tempfile::tempdir().unwrap();
                    let root = dir.path();
                    std::fs::create_dir_all(ledger::ledger_dir(root)).unwrap();
                    ledger::bindings::bootstrap(root).unwrap();
                    let path = if marker {
                        ledger::legacy::hold_marker_path(root, 7)
                    } else {
                        ledger::ledger_dir(root).join("PR-7.jsonl")
                    };
                    std::fs::create_dir_all(&path).unwrap();
                    let changed = live["headRefOid"] == "wrong";
                    let mut forge = Fake {
                        live: Some(live),
                        ..Fake::default()
                    };
                    let error = Admission::new(root, ChangeKey::pr(7), true)
                        .admit(&mut forge, "policy", &pr(), dry, std::io::sink(), |_| {
                            panic!("asked")
                        })
                        .unwrap_err()
                        .to_string();
                    if changed {
                        assert_eq!(error, "live head changed");
                    } else {
                        assert!(
                            error.contains("hold read failed")
                                && error.contains(path.to_str().unwrap()),
                            "{error}"
                        );
                        assert!(error.contains("restore the file"), "{error}");
                        assert!(
                            !error.contains("move") && !error.contains("delete"),
                            "{error}"
                        );
                    }
                    assert!(forge.calls.is_empty());
                }
            }
        }
    }

    #[test]
    fn pr_emergency_land_legacy_hold_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let local = || local_restriction(root, ChangeKey::pr(7), REVIEWED_HEAD, ARCHIVE_LIMITS);
        let reason = || local().unwrap();
        let marker = ledger::legacy::hold_marker_path(root, 7);
        std::fs::create_dir_all(&marker).unwrap();
        assert!(local().is_err());
        std::fs::remove_dir(&marker).unwrap();
        write_evidence(&marker, "restored marker");
        assert_eq!(reason().as_deref(), Some("local merge hold"));
        let event = json!({"kind":{"event":"MergeHoldChanged","pr":7,"placed":true},"ts":"2026-12-08T00:00:00Z"});
        write_evidence(&crate::events::events_path(root), &event.to_string());
        std::fs::remove_file(&marker).unwrap();
        assert_eq!(reason().as_deref(), Some(MARKER_MISSING_REASON));
        write_evidence(&ledger::legacy::clearance_file_path(root, 7), "{}");
        assert_eq!(reason(), None);
        let clearance = ledger::legacy::clearance_file_path(root, 7);
        let padding = " ".repeat(HOLD_BYTES as usize);
        write_evidence(&clearance, &format!("{{}}{padding}"));
        assert_eq!(reason(), None, "large legacy clearance");
        write_evidence(&clearance, &format!("{{!{padding}"));
        assert_eq!(reason().as_deref(), Some(MARKER_MISSING_REASON));
        let release = json!({"v":1,"seq":1,"at":"2040-01-01T00:00:00Z","change":"PR-7","kind":"hold-release","clearance":{}});
        write_evidence(
            &ledger::ledger_dir(root).join("PR-7.jsonl"),
            &format!("{release}\n"),
        );
        ledger::bindings::bootstrap(root).unwrap();
        std::fs::remove_file(ledger::legacy::clearance_file_path(root, 7)).unwrap();
        assert_eq!(reason(), None);
        write_evidence(&marker, "old marker");
        assert_eq!(reason(), None);
        std::fs::File::open(&marker)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(2_300_000_000))
            .unwrap();
        assert_eq!(reason().as_deref(), Some("local merge hold"));
    }

    fn assert_hard_marker_error(root: &Path) {
        let mut forge = Fake::default();
        let mut admission = Admission::new(root, ChangeKey::pr(7), false);
        assert!(matches!(
            admission.read_evidence(&mut forge, "policy", &pr(), true),
            Err(EvidenceError::LocalHold(_))
        ));
        let error = admission
            .admit(&mut forge, "policy", &pr(), false, std::io::sink(), |_| {
                panic!("hard marker errors must not prompt")
            })
            .unwrap_err();
        assert!(error.to_string().contains("hold read failed"), "{error:#}");
        assert!(forge.calls.is_empty());
    }

    #[test]
    fn pr_emergency_land_marker_symlink_is_hard_error() {
        let dir = tempfile::tempdir().unwrap();
        let marker = ledger::legacy::hold_marker_path(dir.path(), 7);
        let target = marker.with_extension("target");
        write_evidence(&target, "manual hold");
        std::os::unix::fs::symlink(&target, &marker).unwrap();
        assert_hard_marker_error(dir.path());
    }

    #[test]
    fn pr_emergency_land_marker_fifo_is_hard_error() {
        let dir = tempfile::tempdir().unwrap();
        let marker = ledger::legacy::hold_marker_path(dir.path(), 7);
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        rustix::fs::mkfifoat(rustix::fs::CWD, &marker, rustix::fs::Mode::RUSR).unwrap();
        // Leave the reader detached so a blocked FIFO open cannot hold up the test process.
        let (done, received) = mpsc::channel();
        let root = dir.path().to_owned();
        std::thread::spawn(move || {
            assert_hard_marker_error(&root);
            done.send(()).unwrap();
        });
        received
            .recv_timeout(Duration::from_secs(10))
            .expect("FIFO marker did not return a hard local error within 10 seconds");
    }

    #[test]
    fn pr_emergency_land_post_lift_verdicts_and_hold_read_errors() {
        for key in ["PR-7", "MR-7"] {
            for case in [
                "late refusal",
                "damaged verdict",
                "label then error",
                "hold then error",
                "oversize after lift",
                "directory after lift",
                "entry limit",
                "byte limit",
            ] {
                let dir = tempfile::tempdir().unwrap();
                let root = dir.path();
                let ledger_path = ledger::ledger_dir(root).join(format!("{key}.jsonl"));
                std::fs::create_dir_all(ledger_path.parent().unwrap()).unwrap();
                ledger::bindings::bootstrap(root).unwrap();
                let file = verdict_path(root, key);
                let mut p = pr();
                p["headRefOid"] = json!(REVIEWED_HEAD);
                let mut live = p.clone();
                if case == "label then error" {
                    live["labels"] = if key == "PR-7" {
                        json!([{"name":HOLD_LABEL}])
                    } else {
                        json!([HOLD_LABEL])
                    };
                }
                if case == "hold then error" {
                    write_evidence(&ledger::legacy::hold_marker_path(root, 7), "manual hold");
                }
                if case == "damaged verdict" {
                    write_evidence(&file, "{");
                }
                let marker = ledger::legacy::hold_marker_path(root, 7);
                let mut error_path = ledger_path;
                if case.ends_with("after lift") {
                    error_path = marker.clone();
                }
                if case == "directory after lift" {
                    write_evidence(&marker, "manual hold");
                }
                if case.ends_with("limit") {
                    let (count, ext) = if case == "entry limit" {
                        (1001, "")
                    } else {
                        (2, ".json")
                    };
                    for n in 0..count {
                        write_evidence(&file.with_extension("").join(format!("{n}{ext}")), "{}");
                    }
                }
                let path = error_path.clone();
                let mut forge = Fake {
                    enabled: true,
                    live: Some(live),
                    after_lift: Some(Box::new(move || {
                        if case == "oversize after lift" {
                            std::fs::create_dir_all(path.parent().unwrap())?;
                            std::fs::File::create(path)?.set_len(HOLD_BYTES + 1)?;
                        } else if case == "directory after lift" {
                            std::fs::remove_file(&path)?;
                            std::fs::create_dir(path)?;
                        } else if case.ends_with("error") {
                            std::fs::create_dir_all(path)?;
                        } else if case == "late refusal" {
                            let body =
                                json!({"verdict":"request-changes","reviewed_sha":REVIEWED_HEAD});
                            write_evidence(&file, &body.to_string());
                        }
                        Ok(())
                    })),
                    ..Fake::default()
                };
                let mut admission = Admission::new(root, ChangeKey::parse(key).unwrap(), false);
                if case == "byte limit" {
                    admission.archive_limits.1 = 3;
                }
                let mut asked = false;
                admission
                    .admit(&mut forge, "policy", &p, false, std::io::sink(), |word| {
                        assert_eq!(word, Some("emergency-land"));
                        asked = true;
                        Ok("operator".into())
                    })
                    .unwrap();
                assert_eq!(
                    asked,
                    !matches!(case, "late refusal" | "oversize after lift")
                );
                if case.ends_with("limit") {
                    assert!(admission.reason.as_deref().unwrap().contains(case));
                }
                let backup = json!({"enforce_admins":{"enabled":true},"extra":false});
                let result = land_fixture(&mut forge, &p, "policy", &backup, &mut admission);
                let merged = case == "damaged verdict" || case.ends_with("limit");
                assert_eq!(result.is_ok(), merged, "{key} {case}: {result:?}");
                assert_eq!(forge.calls.iter().any(|call| call == "MERGE"), merged);
                let audit = audit_result(&root.join("audit.jsonl"));
                assert!(forge.enabled && audit["restore_result"] == "verified");
                if !merged {
                    let error = result.unwrap_err().to_string();
                    if case == "late refusal" {
                        assert!(error.contains("review refusal at a12345678901"), "{error}");
                        assert_eq!(
                            audit["restriction_reason"],
                            "review refusal at a12345678901"
                        );
                    } else {
                        assert!(
                            error.contains("hold read failed")
                                && error.contains(error_path.to_str().unwrap()),
                            "{error}"
                        );
                        assert_eq!(audit["restriction_reason"], error);
                    }
                    assert_eq!(audit["restricted"], true);
                    assert_eq!(audit["merge_result"], error);
                }
            }
        }
    }

    type WireFixture = (
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        Value,
    );

    fn wire_fixture(gitlab: bool) -> WireFixture {
        if gitlab {
            (
                "projects/o%2Fr",
                "projects/o%2Fr/merge_requests/7",
                "projects/o%2Fr",
                "MR-7",
                json!({"only_allow_merge_if_pipeline_succeeds":true,"allow_merge_on_skipped_pipeline":false,
                        "only_allow_merge_if_all_discussions_are_resolved":true}),
            )
        } else {
            (
                "repos/o/r/branches/main/protection",
                "repos/o/r/pulls/7",
                "repos/o/r/branches/main/protection/enforce_admins",
                "PR-7",
                json!({"enforce_admins":{"enabled":true}}),
            )
        }
    }

    fn policy_args(gitlab: bool, protection: &'static str, enabled: bool) -> Vec<&'static str> {
        if gitlab {
            let field = if enabled {
                "only_allow_merge_if_pipeline_succeeds=true"
            } else {
                "only_allow_merge_if_pipeline_succeeds=false"
            };
            vec!["api", "-X", "PUT", protection, "-f", field]
        } else {
            vec![
                "api",
                "-X",
                if enabled { "POST" } else { "DELETE" },
                protection,
            ]
        }
    }

    fn within(mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready() {
            assert!(Instant::now() < deadline, "watchdog expired");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn pr_emergency_land_pending_reads_restore() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        use crate::forwarded_signals::tests::{EXCLUSIVE, GATE};
        let _gate = GATE.write().unwrap_or_else(|error| error.into_inner());
        EXCLUSIVE.with(|flag| flag.set(true));
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                EXCLUSIVE.with(|flag| flag.set(false));
            }
        }
        let _reset = Reset;
        // The exact-test subprocess may inherit ignored signals from the launcher.
        for signal in [libc::SIGINT, libc::SIGTERM] {
            assert_ne!(
                unsafe { libc::signal(signal, libc::SIG_DFL) },
                libc::SIG_ERR
            );
        }
        let (finished, done) = mpsc::channel::<()>();
        std::thread::spawn(move || {
            if done.recv_timeout(Duration::from_secs(10)) == Err(mpsc::RecvTimeoutError::Timeout) {
                eprintln!("land watchdog expired");
                std::process::exit(101);
            }
        });
        for (kind, signal, local) in [
            (ForgeKind::GitHub, Some(libc::SIGINT), false),
            (ForgeKind::GitLab, Some(libc::SIGTERM), false),
            (ForgeKind::GitHub, None, false),
            (ForgeKind::GitLab, None, false),
            (ForgeKind::GitHub, Some(libc::SIGINT), true),
        ] {
            eprintln!("testing {kind:?}, signal {signal:?}, local {local}");
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let gitlab = kind == ForgeKind::GitLab;
            let (scope, endpoint, protection, change, backup) = wire_fixture(gitlab);
            let [lift, restore] =
                [false, true].map(|on| policy_args(gitlab, protection, on).join(" "));
            let cli = root.join("forge");
            crate::test_exec::write_executable(
                &cli,
                format!(
                    r#"#!/bin/sh
printf '%s\n' "$*" >> calls
case "$*" in
  '{lift}') ;;
  '{restore}') touch restored ;;
  'api -X GET {scope}') echo '{backup}' ;;
  'api -X GET {endpoint}')
    if test -f restored; then echo '{{}}'; else echo $$ > pid; exec sleep 60; fi ;;
  *) exit 1 ;;
esac
"#
                ),
            );
            let mut client = Client::with_cli(root.to_owned(), kind, cli).unwrap();
            let mut admission = Admission::new(root, ChangeKey::parse(change).unwrap(), false);
            admission.confirmed = true;
            if signal.is_none() {
                admission.limit = Duration::from_millis(300);
            }
            let (release, blocked) = mpsc::channel::<()>();
            let pid_path = root.join("pid");
            let signaller = signal.filter(|_| !local).map(|signal| {
                let path = pid_path.clone();
                std::thread::spawn(move || {
                    within(|| std::fs::read_to_string(&path).is_ok_and(|pid| pid.ends_with('\n')));
                    assert_eq!(unsafe { libc::kill(libc::getpid(), signal) }, 0);
                })
            });
            if local {
                admission.before_local = Some(Box::new(move || {
                    assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGINT) }, 0);
                    let _ = blocked.recv();
                }));
            }
            let error =
                land_fixture(&mut client, &pr(), scope, &backup, &mut admission).unwrap_err();
            let reason = signal.map_or("budget exhausted", |_| "interrupted");
            assert!(error.to_string().contains(reason), "{error:#}");
            if let Some(signaller) = signaller {
                signaller.join().unwrap();
            }
            drop(release);
            let row = audit_result(&root.join("audit.jsonl"));
            assert_eq!(row["restore_result"], "verified");
            assert!(row["merge_result"].as_str().unwrap().contains(reason));
            let read = format!("api -X GET {endpoint}\n");
            let live_call = if local { "" } else { &read };
            let expected = format!(
                "{lift}\n{live_call}{restore}\napi -X GET {scope}\napi -X GET {endpoint}\n"
            );
            assert_eq!(
                std::fs::read_to_string(root.join("calls")).unwrap(),
                expected
            );
            if !local {
                let pid = std::fs::read_to_string(pid_path).unwrap();
                let pid: libc::pid_t = pid.trim().parse().unwrap();
                within(|| unsafe { libc::kill(pid, 0) } == -1);
            }
        }
        finished.send(()).unwrap();
    }

    #[test]
    fn pr_emergency_land_wait_leaves_blocked_worker() {
        for signal in [false, true] {
            let (release, blocked) = mpsc::channel::<()>();
            let (started, running) = mpsc::channel();
            let (send, recv) = mpsc::channel();
            std::thread::spawn(move || {
                send.send(wait_for_evidence(
                    Instant::now() + Duration::from_millis(300),
                    || signal && running.try_recv().is_ok(),
                    move |stop| {
                        started.send(()).unwrap();
                        let _ = blocked.recv();
                        assert!(stop.load(Ordering::Relaxed));
                        Ok(())
                    },
                ))
                .unwrap();
            });
            let result = recv
                .recv_timeout(Duration::from_secs(10))
                .expect("wait joined its worker");
            assert_eq!(matches!(result, Err(EvidenceError::Interrupted(_))), signal);
            assert!(result.is_err());
            release.send(()).unwrap();
        }
    }

    #[test]
    fn pr_emergency_land_first_and_last_evidence_decisions() {
        let dir = tempfile::tempdir().unwrap();
        let scope = "protection";
        let mut fake = Fake {
            interrupted: true,
            ..Fake::default()
        };
        for dry_run in [false, true] {
            let mut admission = Admission::new(dir.path(), ChangeKey::pr(7), false);
            let error = admission
                .admit(&mut fake, scope, &pr(), dry_run, std::io::sink(), |_| {
                    panic!("asked after interruption")
                })
                .unwrap_err();
            assert!(error.to_string().contains("interrupted"));
        }
        for late_labels in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut admission = Admission::new(dir.path(), ChangeKey::pr(7), false);
            admission.limit = Duration::from_millis(300);
            let delay = Duration::from_millis(350);
            let mut fake = Fake {
                enabled: true,
                ..Fake::default()
            };
            if late_labels {
                admission.label_delay = delay;
            } else {
                fake.live_delay = delay;
            }
            admission
                .admit(&mut fake, scope, &pr(), false, std::io::sink(), |_| {
                    Ok("operator".into())
                })
                .unwrap();
            assert!(admission.confirmed);
            let backup = json!({"enforce_admins":{"enabled":true},"extra":false});
            let result = land_fixture(&mut fake, &pr(), scope, &backup, &mut admission);
            assert!(result.unwrap_err().to_string().contains("budget exhausted"));
            assert!(fake.enabled && !fake.calls.iter().any(|call| call == "MERGE"));
        }
    }

    #[test]
    fn pr_emergency_land_live_adapters() {
        use std::{cell::RefCell, collections::VecDeque, rc::Rc};
        for kind in [ForgeKind::GitHub, ForgeKind::GitLab] {
            let gitlab = kind == ForgeKind::GitLab;
            let (scope, endpoint, protection, change, backup) = wire_fixture(gitlab);
            let policy_write = |enabled| policy_args(gitlab, protection, enabled);
            let label = |name: &str| {
                if gitlab {
                    json!(name)
                } else {
                    json!({"name":name})
                }
            };
            let wire = |labels: Option<Value>| {
                let mut reply = if gitlab {
                    json!({"target_branch":"main","sha":"head"})
                } else {
                    json!({"base":{"ref":"main"},"head":{"sha":"head"}})
                };
                if let Some(labels) = labels {
                    reply["labels"] = labels;
                }
                reply
            };
            let held = || json!([label(HOLD_LABEL)]);
            let unavailable = "cannot read live target, head and labels";
            let hold = "forge merge-hold label";
            let malformed = Some(wire(Some(json!([label(HOLD_LABEL), 7]))));
            let mut cases = vec![(true, false, malformed, true, "incomplete forge label read")];
            for late in [false, true] {
                cases.push((late, false, None, true, unavailable));
                let missing = Some(wire(None));
                cases.push((late, false, missing, true, "cannot read forge labels"));
            }
            for (names, restricted) in [
                (vec![HOLD_LABEL], true),
                (vec![HOLD_RECORDED_LABEL], true),
                (vec![HOLD_CLEARED_LABEL], true),
                (vec![HOLD_RECORDED_LABEL, HOLD_CLEARED_LABEL], false),
                (
                    vec![HOLD_LABEL, HOLD_RECORDED_LABEL, HOLD_CLEARED_LABEL],
                    true,
                ),
            ] {
                let labels = Value::Array(names.into_iter().map(label).collect());
                let reply = Some(wire(Some(labels)));
                let reason = if restricted { hold } else { "" };
                cases.push((false, false, reply, restricted, reason));
            }
            for (name, object, key) in if gitlab {
                [("target", "", "target_branch"), ("head", "", "sha")]
            } else {
                [("target", "/base", "ref"), ("head", "/head", "sha")]
            } {
                let (changed, unreadable) = match name {
                    "target" => ("live target changed", "live target is unreadable"),
                    _ => ("live head changed", "live head is unreadable"),
                };
                for (replacement, expected) in [
                    (None, unreadable),
                    (Some(json!("")), unreadable),
                    (Some(json!(7)), unreadable),
                    (Some(json!("other")), changed),
                ] {
                    let reply = |labels| {
                        let mut live = wire(labels);
                        let fields = live.pointer_mut(object).unwrap().as_object_mut().unwrap();
                        fields.remove(key);
                        if let Some(value) = &replacement {
                            fields.insert(key.into(), value.clone());
                        }
                        live
                    };
                    for dry in [false, true] {
                        for labels in [None, Some(held())] {
                            cases.push((false, dry, Some(reply(labels)), false, expected));
                        }
                    }
                    cases.push((true, false, Some(reply(Some(json!([])))), true, expected));
                }
            }
            for (late, dry, reply, should_ask, expected) in cases {
                let case =
                    format!("{kind:?}, after lift: {late}, dry run: {dry}, reply: {reply:?}");
                let mut calls = VecDeque::new();
                let mut expect =
                    |args: &[&'static str], reply| calls.push_back((args.to_vec(), reply));
                let read = ["api", "-X", "GET", endpoint];
                if late {
                    expect(&read, Some(wire(Some(held()))));
                    expect(&policy_write(false), Some(Value::Null));
                    expect(&read, reply);
                    expect(&policy_write(true), Some(Value::Null));
                    expect(&["api", "-X", "GET", scope], Some(backup.clone()));
                    expect(&read, Some(wire(Some(json!([])))));
                } else {
                    expect(&read, reply);
                }
                let calls = Rc::new(RefCell::new(calls));
                let replies = calls.clone();
                let mut client = Client::fake(kind, move |args| {
                    let (wanted, reply) = replies
                        .borrow_mut()
                        .pop_front()
                        .expect("unexpected forge call");
                    assert_eq!(args, wanted);
                    Ok(reply.context("forge unavailable")?.to_string())
                });
                let dir = tempfile::tempdir().unwrap();
                let mut admission =
                    Admission::new(dir.path(), ChangeKey::parse(change).unwrap(), false);
                let mut asked = false;
                let admitted =
                    admission.admit(&mut client, scope, &pr(), dry, std::io::sink(), |_| {
                        asked = true;
                        Ok("operator".into())
                    });
                let log = dir.path().join("audit.jsonl");
                if late {
                    admitted.unwrap();
                    let result = land_fixture(&mut client, &pr(), scope, &backup, &mut admission);
                    assert!(result.unwrap_err().to_string().contains(expected), "{case}");
                    let record = audit_result(&log);
                    assert_eq!(record["restore_result"], "verified");
                    assert_eq!(record["merge_result"], expected, "{case}");
                } else if should_ask || expected.is_empty() {
                    assert!(admitted.is_ok(), "{kind:?}: {expected}: {admitted:?}");
                    match &admission.reason {
                        Some(reason) => assert!(!expected.is_empty() && reason.contains(expected)),
                        None => assert!(expected.is_empty(), "{case}: expected {expected}"),
                    }
                } else {
                    assert_eq!(
                        admitted
                            .expect_err("invalid target or head was admitted")
                            .to_string(),
                        expected,
                        "{case}, asked: {asked}"
                    );
                }
                assert_eq!(asked, should_ask, "{case}: {expected}");
                assert!(calls.borrow().is_empty(), "{kind:?}: {expected}");
            }
        }
    }
    #[test]
    fn pr_emergency_land_operator_gate() {
        assert!(operator_allowed(true, false, false, "operator"));
        for role in ["implementer", "reviewer"] {
            assert!(!operator_allowed(true, false, false, role));
        }
        for facts in [
            (false, false, false),
            (true, true, false),
            (true, false, true),
        ] {
            assert!(!operator_allowed(facts.0, facts.1, facts.2, "advisor"));
        }
    }
    #[test]
    fn pr_emergency_land_deputy_admission_keeps_lane_and_headless_refusals() {
        // `ship_interactive_tty` supplies this attested floor for script-deputy
        // jobs even though stdout is captured by the deputy transcript.
        let deputy_floor = true;
        let mut f = Fake {
            enabled: true,
            ..Default::default()
        };
        exercise(
            &mut f,
            &args(),
            operator_allowed(deputy_floor, false, false, "advisor"),
            &pr(),
        )
        .unwrap();
        assert!(f.enabled);
        for (headless, lane) in [(true, false), (false, true)] {
            let mut f = Fake::default();
            assert!(exercise(
                &mut f,
                &args(),
                operator_allowed(deputy_floor, headless, lane, "advisor"),
                &pr()
            )
            .is_err());
            assert!(f.calls.is_empty());
        }
    }
    #[test]
    fn pr_emergency_land_skill_reaches_claude_and_portable_inventory() {
        use aida_core::scaffolding::{inventory::portable_skill_inventory, ScaffoldConfig};
        let inventory = portable_skill_inventory(&ScaffoldConfig::default());
        let skill = &inventory["aida-emergency-fix"];
        assert_eq!(
            skill.skill_md_source(),
            Some("skills-portable/aida-emergency-fix.md")
        );
        assert!(aida_core::templates::EMBEDDED_TEMPLATES
            .contains_key("skills/aida-emergency-fix/SKILL.md"));
    }
    #[test]
    fn pr_emergency_land_happy_path() {
        let mut f = Fake {
            enabled: true,
            ..Default::default()
        };
        assert_eq!(exercise(&mut f, &args(), true, &pr()).unwrap(), "abc123");
        assert_eq!(
            f.calls
                .iter()
                .map(|s| s.split_whitespace().next().unwrap())
                .collect::<Vec<_>>(),
            ["DELETE", "MERGE", "POST", "GET", "GET"]
        );
        assert!(f.enabled);
    }
    #[test]
    fn task_4274_attempt_merge_failure_and_panic_restore() {
        for panic in [false, true] {
            let mut f = Fake {
                enabled: true,
                fail_merge: !panic,
                panic_merge: panic,
                ..Default::default()
            };
            assert!(exercise(&mut f, &args(), true, &pr()).is_err());
            assert!(f.enabled);
        }
        let mut f = Fake {
            enabled: true,
            fail_lift: true,
            ..Default::default()
        };
        assert!(exercise(&mut f, &args(), true, &pr()).is_err());
        assert!(f.enabled);
        assert!(!f.calls.iter().any(|c| c == "MERGE"));
    }
    #[test]
    fn pr_emergency_land_already_disabled_never_posts() {
        let mut f = Fake::default();
        exercise(&mut f, &args(), true, &pr()).unwrap();
        assert!(!f
            .calls
            .iter()
            .any(|c| c.starts_with("POST") || c.starts_with("DELETE")));
        assert!(!f.enabled);
    }
    #[test]
    fn pr_emergency_land_restore_failure_and_mismatch_print_recovery() {
        for mismatch in [false, true] {
            let mut f = Fake {
                enabled: true,
                mismatch,
                fail_restore: !mismatch,
                ..Default::default()
            };
            let err = exercise(&mut f, &args(), true, &pr())
                .unwrap_err()
                .to_string();
            assert!(err.contains("ERROR"));
            assert!(
                err.contains("gh api -X POST repos/o/r/branches/main/protection/enforce_admins")
            );
        }
    }
    #[test]
    fn pr_emergency_land_refusals_and_dry_run_do_not_write() {
        let mut cases = Vec::new();
        cases.push((false, pr())); // all production non-human/headless/role evidence maps to this input
        for (field, value) in [
            ("state", json!("CLOSED")),
            ("baseRefName", json!("other")),
            ("mergeable", json!("CONFLICTING")),
            ("mergeable", json!("UNKNOWN")),
            ("additions", json!(201)),
            ("changedFiles", json!(11)),
        ] {
            let mut p = pr();
            p[field] = value;
            cases.push((true, p));
        }
        for (human, p) in cases {
            let mut f = Fake::default();
            assert!(exercise(&mut f, &args(), human, &p).is_err());
            assert!(f.calls.is_empty());
        }
        let mut a = args();
        a.dry_run = true;
        let mut f = Fake::default();
        exercise(&mut f, &a, true, &pr()).unwrap();
        assert!(f.calls.is_empty());
        a.allow_large = true;
        let mut p = pr();
        p["changedFiles"] = json!(20);
        p["additions"] = json!(1000);
        exercise(&mut f, &a, true, &p).unwrap();
        assert!(f.calls.is_empty());
    }
}
