//! Published per-spec timing records (STORY-1480, ADR-64 Option B).
//!
//! The live event feed (`.aida/events.jsonl`) is per-clone and gitignored, so
//! phase evidence recorded on one machine is invisible everywhere else. When
//! a spec reaches a terminal state (Done via `aida queue done`, Completed via
//! any `completion.rs` caller including the merge-trailer auto-bump), the
//! terminal clone publishes the spec's lifecycle events into the store
//! worktree at `timings/<TYPE>/<shard>/<ID>.json` — sharded exactly like
//! `objects/`, never UNDER `objects/`, whose scanners load every `*.yaml`
//! there as a requirement. The publish commits the record itself, under the
//! store write lock, so a completion never leaves the store worktree dirty
//! (BUG-2178: the mandate's exclusion read refuses any uncommitted store
//! change); `aida db sync` carries the commit onto the `aida-store` orphan
//! branch, so any clone can rebuild the spec's timeline after `aida pull`.
//!
//! Publishes are union-merges: the auto-bump often completes a spec on a
//! different machine than the one that did the work (any clone's `aida pull`
//! flips Done → Completed), so the Done-time publish from the work machine
//! carries the events and a later publish only adds. Publication is
//! best-effort like every event-stream write — a failure never blocks a
//! terminal transition, and an existing record this binary cannot read is
//! never clobbered.
// trace:STORY-1480 | ai:claude

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::events::{Event, EventKind};

/// Bumped only when a reader of the published record must change.
pub(crate) const SCHEMA_VERSION: u32 = 1;

/// One terminal-state publish that touched the record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PublishStamp {
    /// When this publish happened.
    pub(crate) at: DateTime<Utc>,
    /// The terminal path that triggered it, e.g. `done`, `queue-done`,
    /// `auto-bump`.
    pub(crate) closed_by: String,
    /// Publisher's node id from `.aida/node.toml`, when registered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) node_id: Option<String>,
    /// Publisher's hostname from `.aida/node.toml`, when registered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) hostname: Option<String>,
}

/// The on-store record: the spec's lifecycle events as the publishing
/// clone(s) witnessed them, plus the publish trail.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct TimingRecord {
    pub(crate) schema_version: u32,
    pub(crate) spec: String,
    pub(crate) publishes: Vec<PublishStamp>,
    pub(crate) events: Vec<Event>,
}

/// Whether an event kind belongs in a published timing record. Lifecycle
/// evidence only — inbox, shift and cron noise stays local (STORY-1480's
/// explicit boundary). Exhaustive on purpose: a future kind forces a
/// publish-or-not decision here instead of silently leaking or vanishing.
// trace:STORY-1480 | ai:claude
pub(crate) fn lifecycle_publishable(kind: &EventKind) -> bool {
    use EventKind::*;
    match kind {
        RunStarted
        | PhaseEntered { .. }
        | CiTerminal { .. }
        | PhaseDonePr { .. }
        | SpecShelved { .. }
        | SpecSkipped { .. }
        | SpecRetried { .. }
        | SpecReDriven { .. }
        | SpecRequeued { .. }
        | ReclassifiedNeedsHuman { .. }
        | PuntFiled { .. }
        | AdvisorEscalated { .. }
        | PrMerged { .. }
        | MergeHoldChanged { .. }
        | ReviewVerdictRecorded { .. }
        | DispositionChanged { .. }
        | ExecutionModeChanged { .. }
        | SpecCompleted { .. }
        | RunCompleted { .. }
        | QueueDrained { .. }
        | UnshippedWorkDetected { .. }
        | PlanRecorded { .. }
        | GateHeld { .. } => true,
        // STORY-1698: the mandate's audit copy stays local; the store is
        // never its record. trace:STORY-1698 | ai:claude
        RelayParentGrantRenewal { .. }
        | MandateChanged { .. }
        // STORY-1700: the drive ledger likewise stays local.
        // trace:STORY-1700 | ai:claude
        | MandateDriveAction { .. }
        | MandateDriveDue { .. }
        // STORY-1887: an operator batch-ship step stays local too.
        // trace:STORY-1887 | ai:claude
        | ShipBatchStep { .. }
        // A watcher wake is coordination, not lifecycle evidence.
        // trace:TASK-1945 | ai:claude
        | ReviewWatchReady { .. }
        // The landing-mode audit stays local, as the mandate's does.
        // trace:STORY-2897 | ai:claude
        | LandModeChanged { .. }
        // trace:STORY-2748 | ai:codex
        | ActivityHeartbeat { .. }
        // trace:TASK-HOME-2111 | ai:claude
        | UncontainedLaunch { .. }
        | StoreGcSkippedLowMemory
        | UnreadMail
        | CompeteOutcome { .. }
        | CronJobFired { .. }
        | CronJobFailed { .. }
        | MailReceived { .. }
        | ShiftTick { .. }
        | CompletionWithheld { .. }
        | Unknown => false,
    }
}

/// Publish (or extend) the spec's timing record in the default store
/// worktree, `<project_root>/.aida-store`. Best-effort: `None` means nothing
/// was written, never an error the caller must handle.
// trace:STORY-1480 | ai:claude
pub(crate) fn publish(project_root: &Path, spec_id: &str, closed_by: &str) -> Option<PathBuf> {
    let store_root = project_root.join(".aida-store");
    if !store_root.join("objects").is_dir() {
        return None;
    }
    publish_to_store(&store_root, project_root, spec_id, closed_by)
}

/// [`publish`] with the store worktree named explicitly (the testable form).
///
/// In a git store the read-merge-write and a commit of only the record run
/// as one store-writer transaction, so no completion leaves the record
/// untracked for some later commit to sweep up. A failed lock or commit is
/// reported on stderr and never fails the caller's transition.
// trace:STORY-1480 | ai:claude
// trace:BUG-2178 | ai:claude
pub(crate) fn publish_to_store(
    store_root: &Path,
    project_root: &Path,
    spec_id: &str,
    closed_by: &str,
) -> Option<PathBuf> {
    // The record is derived from the local feed; the feed's kill switch
    // (test hermeticity, BUG-770) covers the derived store write too.
    if crate::events::events_disabled() {
        return None;
    }
    let rel = aida_core::object_store::relative_timing_record_path(spec_id).ok()?;
    if !aida_core::git_ops::is_git_repo(store_root) {
        return write_record(store_root, project_root, spec_id, &rel, closed_by);
    }
    let mut written = None;
    let mut ran = false;
    let locked = |f: &mut dyn FnMut() -> anyhow::Result<()>| -> anyhow::Result<()> {
        #[cfg(test)]
        if FAIL_LOCK.with(|f| f.get()) {
            anyhow::bail!("injected store write lock failure");
        }
        aida_core::db::with_store_write_lock(store_root, f)
    };
    let result = locked(&mut || {
        ran = true;
        written = write_record(store_root, project_root, spec_id, &rel, closed_by);
        if written.is_some() {
            commit_record(store_root, spec_id, &rel, closed_by)?;
        }
        Ok(())
    });
    if let Err(e) = result {
        // TASK-1413: a lock failure (timeout, or a store mid-rebase / on a
        // detached HEAD) stops the closure before the write. Fall back to the
        // uncommitted write, as before BUG-2178, so this machine's events
        // still reach other clones at the next store sync.
        // trace:TASK-1954 trace:TASK-1413 | ai:claude
        if !ran {
            written = write_record(store_root, project_root, spec_id, &rel, closed_by);
            eprintln!(
                "warning: timing record for {spec_id} written but not committed to the store (store write lock unavailable): {e:#}"
            );
        } else {
            eprintln!("warning: timing record for {spec_id} not committed to the store: {e:#}");
        }
    }
    written
}

#[cfg(test)]
thread_local! {
    /// Test seam: fail the record's commit after the write.
    static FAIL_COMMIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Test seam: fail to take the store write lock, before the write.
    // trace:TASK-1413 | ai:claude
    static FAIL_LOCK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Stage and commit only the record at `rel`, leaving every other store
/// change alone. A record already committed unchanged stages nothing and
/// makes no commit; one left untracked by an older binary is swept up here.
// trace:BUG-2178 | ai:claude
fn commit_record(
    store_root: &Path,
    spec_id: &str,
    rel: &str,
    closed_by: &str,
) -> anyhow::Result<()> {
    #[cfg(test)]
    if FAIL_COMMIT.with(|f| f.get()) {
        anyhow::bail!("injected timing record commit failure");
    }
    // A contained session cannot write the store's history; the host's next
    // store sync commits the record.
    if aida_core::git_ops::store_commit_deferred_to_host(store_root) {
        aida_core::git_ops::notice_store_commit_deferred(store_root);
        return Ok(());
    }
    aida_core::git_ops::add_all(store_root, rel)?;
    let unchanged = aida_core::git_ops::host_git_command(store_root)
        .args(["diff", "--cached", "--quiet", "--", rel])
        .status()?;
    if unchanged.success() {
        return Ok(());
    }
    aida_core::git_ops::commit_paths(
        store_root,
        &format!("timing: publish {spec_id} record ({closed_by})"),
        &[rel],
    )
}

/// Read, union-merge and write the record at `rel` without committing it.
// trace:STORY-1480 | ai:claude
fn write_record(
    store_root: &Path,
    project_root: &Path,
    spec_id: &str,
    rel: &str,
    closed_by: &str,
) -> Option<PathBuf> {
    let path = store_root.join(rel);

    let mut fresh: Vec<Event> = Vec::new();
    for feed in [
        crate::events::events_archive_path(project_root),
        crate::events::events_path(project_root),
    ] {
        let Ok(body) = std::fs::read_to_string(&feed) else {
            continue;
        };
        for line in body.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let Ok(ev) = serde_json::from_str::<Event>(line) else {
                continue;
            };
            if ev
                .spec
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(spec_id))
                && lifecycle_publishable(&ev.kind)
            {
                fresh.push(ev);
            }
        }
    }

    let mut record = match std::fs::read_to_string(&path) {
        Ok(body) => match serde_json::from_str::<TimingRecord>(&body) {
            Ok(r) => r,
            // A record this binary cannot read (newer schema, corruption) is
            // evidence someone else owns; never overwrite it.
            Err(_) => return None,
        },
        Err(_) => TimingRecord {
            schema_version: SCHEMA_VERSION,
            spec: aida_core::object_store::canonical_spec_id(spec_id),
            publishes: Vec::new(),
            events: Vec::new(),
        },
    };

    let mut seen: BTreeSet<String> = record
        .events
        .iter()
        .filter_map(|e| serde_json::to_string(e).ok())
        .collect();
    let before = record.events.len();
    for ev in fresh {
        let Ok(key) = serde_json::to_string(&ev) else {
            continue;
        };
        if seen.insert(key) {
            record.events.push(ev);
        }
    }
    if record.events.is_empty() {
        // Nothing instrumented anywhere: an empty record documents nothing
        // and would only churn the store once per completed spec.
        return None;
    }
    if record.events.len() == before && path.exists() {
        // No new evidence beyond what is already published (e.g. auto-bump
        // on a clone that saw none of the work): skip the write.
        return Some(path);
    }
    record.events.sort_by(|a, b| a.ts.cmp(&b.ts));

    let (node_id, hostname) = node_identity(project_root);
    record.publishes.push(PublishStamp {
        at: Utc::now(),
        closed_by: closed_by.to_string(),
        node_id,
        hostname,
    });

    let body = serde_json::to_string_pretty(&record).ok()?;
    std::fs::create_dir_all(path.parent()?).ok()?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, body.as_bytes()).ok()?;
    std::fs::rename(&tmp, &path).ok()?;
    Some(path)
}

/// The published events for one spec, plus reader notes. Missing record is
/// the common case and carries no note; an unreadable one is reported, since
/// cross-machine evidence it held is silently missing otherwise.
// trace:STORY-1480 | ai:claude
pub(crate) fn load_published(store_root: &Path, spec_id: &str) -> (Vec<Event>, Vec<String>) {
    let Ok(rel) = aida_core::object_store::relative_timing_record_path(spec_id) else {
        return (Vec::new(), Vec::new());
    };
    let path = store_root.join(rel);
    let Ok(body) = std::fs::read_to_string(&path) else {
        return (Vec::new(), Vec::new());
    };
    match serde_json::from_str::<TimingRecord>(&body) {
        Ok(r) => (r.events, Vec::new()),
        Err(_) => (
            Vec::new(),
            vec![
                "a published timing record exists for this spec but could not be read; \
                 cross-machine evidence it held is missing"
                    .to_string(),
            ],
        ),
    }
}

/// Merge the two sides of a store-pull conflict on one timing record
/// (BUG-2550: two clones auto-bump the same merge and both publish). Both
/// sides must be records this binary reads losslessly: the production
/// `TimingRecord` at [`SCHEMA_VERSION`], every event and publish typed, and
/// no field the typed record would drop. Anything else refuses, so the pull
/// falls back to manual resolution with both sides untouched. The result is
/// the union of events and publishes (exact-duplicate free, time ordered),
/// written as the publisher writes it. Returns the text and how many
/// entries their side added. Installed into aida-core by the CLI entry.
// trace:BUG-2550 | ai:claude
pub(crate) fn merge_conflicted(
    ours: Option<&str>,
    theirs: Option<&str>,
) -> anyhow::Result<(String, usize)> {
    fn read(side: &str, text: &str) -> anyhow::Result<TimingRecord> {
        let raw: serde_json::Value = serde_json::from_str(text)
            .map_err(|e| anyhow::anyhow!("{side} timing record does not parse: {e}"))?;
        let record: TimingRecord = serde_json::from_value(raw.clone())
            .map_err(|e| anyhow::anyhow!("{side} timing record is not readable: {e}"))?;
        anyhow::ensure!(
            record.schema_version == SCHEMA_VERSION,
            "{side} timing record has schema_version {}; this binary reads {SCHEMA_VERSION}",
            record.schema_version
        );
        anyhow::ensure!(
            serde_json::to_value(&record)? == raw,
            "{side} timing record carries content this binary would not preserve"
        );
        Ok(record)
    }
    fn render(record: &TimingRecord) -> anyhow::Result<String> {
        Ok(serde_json::to_string_pretty(record)?)
    }
    let (mut merged, theirs) = match (ours, theirs) {
        (Some(o), Some(t)) => (read("our", o)?, read("their", t)?),
        (Some(one), None) | (None, Some(one)) => return Ok((render(&read("the", one)?)?, 0)),
        (None, None) => anyhow::bail!("neither side has the timing record"),
    };
    anyhow::ensure!(
        merged.spec == theirs.spec,
        "timing record sides name different specs ({} vs {})",
        merged.spec,
        theirs.spec
    );
    let mut added = 0;
    let mut seen: BTreeSet<String> = merged
        .events
        .iter()
        .map(serde_json::to_string)
        .collect::<Result<_, _>>()?;
    for event in theirs.events {
        if seen.insert(serde_json::to_string(&event)?) {
            merged.events.push(event);
            added += 1;
        }
    }
    let mut seen: BTreeSet<String> = merged
        .publishes
        .iter()
        .map(serde_json::to_string)
        .collect::<Result<_, _>>()?;
    for stamp in theirs.publishes {
        if seen.insert(serde_json::to_string(&stamp)?) {
            merged.publishes.push(stamp);
            added += 1;
        }
    }
    merged.events.sort_by(|a, b| a.ts.cmp(&b.ts));
    merged.publishes.sort_by(|a, b| a.at.cmp(&b.at));
    Ok((render(&merged)?, added))
}

fn node_identity(project_root: &Path) -> (Option<String>, Option<String>) {
    let path = project_root.join(".aida").join("node.toml");
    match aida_core::node::NodeConfig::load(&path) {
        Ok(c) => (Some(c.node_id), Some(c.hostname)),
        Err(_) => (None, None),
    }
}

// ---------------------------------------------------------------------------
// Tests — tempdir fixtures only; no git, no real store.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;

    fn ev(ts: &str, spec: &str, kind: EventKind) -> Event {
        Event {
            ts: DateTime::parse_from_rfc3339(ts)
                .unwrap_or_else(|e| panic!("bad fixture timestamp {ts}: {e}"))
                .with_timezone(&Utc),
            spec: Some(spec.to_string()),
            run_uuid: String::new(),
            seat: None,
            kind,
        }
    }

    fn write_feed(project_root: &Path, events: &[Event]) {
        let dir = project_root.join(".aida");
        std::fs::create_dir_all(&dir).unwrap();
        let body: String = events
            .iter()
            .map(|e| serde_json::to_string(e).unwrap() + "\n")
            .collect();
        std::fs::write(dir.join("events.jsonl"), body).unwrap();
    }

    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().to_path_buf();
        let store = project.join(".aida-store");
        std::fs::create_dir_all(store.join("objects")).unwrap();
        (dir, project, store)
    }

    // trace:STORY-1480 | ai:claude
    #[test]
    fn publish_writes_lifecycle_events_and_filters_noise() {
        let (_g, project, store) = fixture();
        write_feed(
            &project,
            &[
                ev(
                    "2026-10-01T10:00:00Z",
                    "STORY-9",
                    EventKind::PhaseEntered {
                        idx: 1,
                        slug: "implementer".into(),
                        vendor: None,
                        seat: None,
                        model: None,
                        effort: None,
                        attempt: 1,
                    },
                ),
                // Inbox noise for the same spec: never published.
                ev(
                    "2026-10-01T10:01:00Z",
                    "STORY-9",
                    EventKind::MailReceived {
                        to: "advisor".into(),
                    },
                ),
                // Another spec: not this record's business.
                ev(
                    "2026-10-01T10:02:00Z",
                    "STORY-8",
                    EventKind::PrMerged { pr: 5 },
                ),
                ev(
                    "2026-10-01T11:00:00Z",
                    "STORY-9",
                    EventKind::PrMerged { pr: 7 },
                ),
            ],
        );
        let path = publish_to_store(&store, &project, "STORY-9", "done").expect("published");
        assert_eq!(path, store.join("timings/STORY/000/STORY-9.json"));
        let rec: TimingRecord =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(rec.schema_version, SCHEMA_VERSION);
        assert_eq!(rec.spec, "STORY-9");
        assert_eq!(
            rec.events.len(),
            2,
            "lifecycle events only: {:?}",
            rec.events
        );
        assert!(matches!(rec.events[0].kind, EventKind::PhaseEntered { .. }));
        assert!(matches!(rec.events[1].kind, EventKind::PrMerged { pr: 7 }));
        assert_eq!(rec.publishes.len(), 1);
        assert_eq!(rec.publishes[0].closed_by, "done");
    }

    // trace:STORY-1480 | ai:claude
    #[test]
    fn plan_recorded_is_lifecycle_evidence_and_publishes() {
        assert!(lifecycle_publishable(&EventKind::PlanRecorded {
            verified: false
        }));
        let (_g, project, store) = fixture();
        write_feed(
            &project,
            &[ev(
                "2026-10-01T09:00:00Z",
                "TASK-11",
                EventKind::PlanRecorded { verified: true },
            )],
        );
        let path = publish_to_store(&store, &project, "TASK-11", "done").expect("published");
        let rec: TimingRecord =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(matches!(
            rec.events[0].kind,
            EventKind::PlanRecorded { verified: true }
        ));
    }

    // trace:STORY-1480 | ai:claude
    #[test]
    fn publish_is_a_union_merge_not_an_overwrite() {
        let (_g, project, store) = fixture();
        // First machine published one event.
        write_feed(
            &project,
            &[ev(
                "2026-10-01T10:00:00Z",
                "TASK-3",
                EventKind::CiTerminal { green: true },
            )],
        );
        publish_to_store(&store, &project, "TASK-3", "done").expect("first publish");
        // "Another machine": same event plus a later one.
        write_feed(
            &project,
            &[
                ev(
                    "2026-10-01T10:00:00Z",
                    "TASK-3",
                    EventKind::CiTerminal { green: true },
                ),
                ev(
                    "2026-10-01T12:00:00Z",
                    "TASK-3",
                    EventKind::PrMerged { pr: 9 },
                ),
            ],
        );
        let path =
            publish_to_store(&store, &project, "TASK-3", "auto-bump").expect("second publish");
        let rec: TimingRecord =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(rec.events.len(), 2, "union, deduped: {:?}", rec.events);
        assert_eq!(rec.publishes.len(), 2);
        assert_eq!(rec.publishes[1].closed_by, "auto-bump");
    }

    // trace:STORY-1480 | ai:claude
    #[test]
    fn publish_with_nothing_new_skips_the_write() {
        let (_g, project, store) = fixture();
        write_feed(
            &project,
            &[ev(
                "2026-10-01T10:00:00Z",
                "TASK-4",
                EventKind::PrMerged { pr: 2 },
            )],
        );
        let path = publish_to_store(&store, &project, "TASK-4", "done").unwrap();
        let first = std::fs::read_to_string(&path).unwrap();
        // Re-publish with an identical feed: no new stamp, no content churn.
        let again = publish_to_store(&store, &project, "TASK-4", "queue-done").unwrap();
        assert_eq!(again, path);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), first);
    }

    // trace:STORY-1480 | ai:claude
    #[test]
    fn publish_without_events_or_store_is_a_no_op() {
        let (_g, project, store) = fixture();
        // No feed at all.
        assert!(publish_to_store(&store, &project, "TASK-5", "done").is_none());
        assert!(!store.join("timings").exists());
        // Feed with only noise for the spec.
        write_feed(
            &project,
            &[ev(
                "2026-10-01T10:00:00Z",
                "TASK-5",
                EventKind::ShiftTick {
                    launched: None,
                    reaped: 0,
                    recovered_stale_pid: None,
                    refused: vec![],
                    breaker: None,
                    escalated: vec![],
                    redriven: vec![],
                    reclassified: vec![],
                    mail_escalated: vec![],
                    redrive_held: None,
                },
            )],
        );
        assert!(publish_to_store(&store, &project, "TASK-5", "done").is_none());
        // `publish` (not `publish_to_store`) against a root with no store
        // worktree: silent no-op.
        assert!(publish(&project.join("nowhere"), "TASK-5", "done").is_none());
    }

    // trace:STORY-1480 | ai:claude
    #[test]
    fn unreadable_existing_record_is_never_clobbered() {
        let (_g, project, store) = fixture();
        write_feed(
            &project,
            &[ev(
                "2026-10-01T10:00:00Z",
                "TASK-6",
                EventKind::PrMerged { pr: 1 },
            )],
        );
        let rel = aida_core::object_store::relative_timing_record_path("TASK-6").unwrap();
        let path = store.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ not json").unwrap();
        assert!(publish_to_store(&store, &project, "TASK-6", "done").is_none());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
        let (events, notes) = load_published(&store, "TASK-6");
        assert!(events.is_empty());
        assert_eq!(notes.len(), 1, "unreadable record is reported: {notes:?}");
    }

    // trace:STORY-1480 | ai:claude
    #[test]
    fn load_published_roundtrips_what_publish_wrote() {
        let (_g, project, store) = fixture();
        write_feed(
            &project,
            &[
                ev(
                    "2026-10-01T10:00:00Z",
                    "BUG-77",
                    EventKind::CiTerminal { green: false },
                ),
                ev(
                    "2026-10-01T10:30:00Z",
                    "BUG-77",
                    EventKind::CiTerminal { green: true },
                ),
            ],
        );
        publish_to_store(&store, &project, "bug-77", "done").unwrap();
        let (events, notes) = load_published(&store, "BUG-77");
        assert!(notes.is_empty());
        assert_eq!(events.len(), 2);
        assert!(matches!(
            events[0].kind,
            EventKind::CiTerminal { green: false }
        ));
        // Missing record: empty, silent.
        let (none, no_notes) = load_published(&store, "BUG-78");
        assert!(none.is_empty() && no_notes.is_empty());
    }

    // -----------------------------------------------------------------------
    // BUG-2178: a publish into a git store commits its record, so no
    // completion leaves the store dirty for the mandate's exclusion read.
    // trace:BUG-2178 | ai:claude
    // -----------------------------------------------------------------------

    /// A committed git store at `<tmp>/.aida-store` plus a feed holding one
    /// lifecycle event for `spec`.
    fn git_fixture(spec: &str) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let (g, project, store) = fixture();
        aida_core::git_ops::init(&store).unwrap();
        aida_core::git_ops::configure_user(&store, "fixture", "fixture@localhost").unwrap();
        std::fs::write(store.join("metadata.yaml"), "version: 1\n").unwrap();
        aida_core::git_ops::add(&store, &["metadata.yaml"]).unwrap();
        aida_core::git_ops::commit(&store, "fixture").unwrap();
        write_feed(
            &project,
            &[ev("2026-10-18T11:00:00Z", spec, EventKind::RunStarted)],
        );
        (g, project, store)
    }

    fn store_git(store: &Path, args: &[&str]) -> String {
        let out = aida_core::git_ops::host_git_command(store)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed");
        String::from_utf8(out.stdout).unwrap()
    }

    fn porcelain(store: &Path) -> String {
        store_git(
            store,
            &["status", "--porcelain=v1", "--untracked-files=all"],
        )
    }

    // trace:BUG-2490 | ai:codex
    #[test]
    fn bug_2490_timing_commit_preserves_unmerged_index() {
        let (_g, _project, store) = git_fixture("BUG-9");
        let rel = "timings/conflicted.json";
        std::fs::create_dir_all(store.join("timings")).unwrap();
        std::fs::write(store.join(rel), "<<<<<<< unresolved\n").unwrap();
        let hash = store_git(&store, &["rev-parse", "HEAD:metadata.yaml"]);
        let mut child = aida_core::git_ops::host_git_command(&store)
            .args(["update-index", "--index-info"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        writeln!(
            child.stdin.take().unwrap(),
            "100644 {} 2\t{rel}",
            hash.trim()
        )
        .unwrap();
        assert!(child.wait().unwrap().success());
        let before = store_git(&store, &["ls-files", "--unmerged"]);
        let head = store_git(&store, &["rev-parse", "HEAD"]);
        let error = commit_record(&store, "BUG-9", rel, "test").unwrap_err();
        assert!(
            error.to_string().contains("unmerged store paths"),
            "{error:#}"
        );
        assert_eq!(store_git(&store, &["ls-files", "--unmerged"]), before);
        assert_eq!(store_git(&store, &["rev-parse", "HEAD"]), head);
    }

    // trace:BUG-2178 | ai:claude
    #[test]
    fn bug_2178_completion_leaves_store_worktree_clean() {
        let (_g, project, store) = git_fixture("BUG-9");
        assert_eq!(porcelain(&store), "");
        crate::completion::emit_spec_completed(&project, "BUG-9", "", None, "auto-bump");

        let rel = aida_core::object_store::relative_timing_record_path("BUG-9").unwrap();
        assert!(store.join(&rel).is_file(), "record published");
        assert_eq!(porcelain(&store), "", "completion left the store dirty");
        assert_eq!(store_git(&store, &["ls-files", "--", &rel]).trim(), rel);

        // A later publish with new evidence extends and commits the record
        // again; one with nothing new makes no commit.
        write_feed(
            &project,
            &[
                ev("2026-10-18T11:00:00Z", "BUG-9", EventKind::RunStarted),
                ev(
                    "2026-10-18T11:05:00Z",
                    "BUG-9",
                    EventKind::PrMerged { pr: 7 },
                ),
            ],
        );
        publish(&project, "BUG-9", "queue-done").expect("second publish");
        assert_eq!(porcelain(&store), "");
        let commits = store_git(&store, &["rev-list", "--count", "HEAD"]);
        publish(&project, "BUG-9", "queue-done").expect("unchanged publish");
        assert_eq!(store_git(&store, &["rev-list", "--count", "HEAD"]), commits);
    }

    /// The record commit carries only the record: unrelated store changes
    /// stay as they were, and a record an older binary left untracked is
    /// swept into the commit even when it holds nothing new.
    // trace:BUG-2178 | ai:claude
    #[test]
    fn bug_2178_commit_touches_only_the_record() {
        let (_g, project, store) = git_fixture("BUG-10");
        let rel = aida_core::object_store::relative_timing_record_path("BUG-10").unwrap();
        // An older binary's publish: written, never committed.
        write_record(&store, &project, "BUG-10", &rel, "done").unwrap();
        std::fs::write(store.join("unrelated.txt"), "x").unwrap();

        publish(&project, "BUG-10", "auto-bump").expect("published");
        assert_eq!(porcelain(&store), "?? unrelated.txt\n");
        assert_eq!(store_git(&store, &["ls-files", "--", &rel]).trim(), rel);
    }

    /// Completion records are published, but timing-only dirt is not mandate
    /// exclusion evidence. Canonical object dirt must still refuse.
    // trace:BUG-2178 | ai:claude
    // trace:BUG-2213 | ai:codex
    #[test]
    fn bug_2178_mandate_snapshot_reads_store_after_completion() {
        let (_g, project, store) = git_fixture("BUG-11");
        crate::completion::emit_spec_completed(&project, "BUG-11", "", None, "done");
        assert!(crate::gate::mandate_traces::store_snapshot(&store).is_ok());

        // An older binary may leave a timing record uncommitted; BUG-2213
        // permits that non-evidence dirt without weakening object checks.
        let rel = aida_core::object_store::relative_timing_record_path("BUG-12").unwrap();
        write_feed(
            &project,
            &[ev("2026-10-18T11:00:00Z", "BUG-12", EventKind::RunStarted)],
        );
        write_record(&store, &project, "BUG-12", &rel, "done").unwrap();
        assert!(crate::gate::mandate_traces::store_snapshot(&store).is_ok());

        std::fs::create_dir_all(store.join("objects")).unwrap();
        std::fs::write(store.join("objects/uncommitted.yaml"), "tags: [security]\n").unwrap();
        let err = crate::gate::mandate_traces::store_snapshot(&store).unwrap_err();
        assert!(
            err.is::<crate::gate::mandate_traces::StoreDirty>(),
            "{err:#}"
        );
    }

    /// A failed record commit is reported and never fails the completion:
    /// the record stays written for the next store sync to commit.
    // trace:BUG-2178 | ai:claude
    #[test]
    fn bug_2178_commit_failure_never_fails_the_completion() {
        let (_g, project, store) = git_fixture("BUG-13");
        FAIL_COMMIT.with(|f| f.set(true));
        let published = publish(&project, "BUG-13", "done");
        crate::completion::emit_spec_completed(&project, "BUG-13", "", None, "auto-bump");
        FAIL_COMMIT.with(|f| f.set(false));

        let rel = aida_core::object_store::relative_timing_record_path("BUG-13").unwrap();
        assert_eq!(published, Some(store.join(&rel)));
        assert!(store.join(&rel).is_file());
        assert!(
            porcelain(&store).contains(&rel),
            "record left for the next sync"
        );
    }

    /// TASK-1413: a store write lock that cannot be taken (timeout, or a
    /// store mid-rebase / detached) still writes the record, uncommitted.
    // trace:TASK-1954 trace:TASK-1413 | ai:claude
    #[test]
    fn task_1413_lock_failure_still_writes_the_record() {
        let (_g, project, store) = git_fixture("BUG-14");
        FAIL_LOCK.with(|f| f.set(true));
        let published = publish(&project, "BUG-14", "done");
        FAIL_LOCK.with(|f| f.set(false));

        let rel = aida_core::object_store::relative_timing_record_path("BUG-14").unwrap();
        assert_eq!(published, Some(store.join(&rel)));
        assert!(store.join(&rel).is_file(), "record dropped on lock failure");
        assert!(
            porcelain(&store).contains(&rel),
            "record left uncommitted for the next sync"
        );
    }

    // ---- BUG-2550: store-pull conflict merge ----------------------------

    fn completed(ts: &str, by: &str) -> Event {
        ev(
            ts,
            "BUG-9",
            EventKind::SpecCompleted {
                commit: "abc123".into(),
                pr: Some(42),
                closed_by: by.into(),
            },
        )
    }

    fn stamp(at: &str, by: &str) -> PublishStamp {
        PublishStamp {
            at: DateTime::parse_from_rfc3339(at)
                .unwrap()
                .with_timezone(&Utc),
            closed_by: by.into(),
            node_id: Some("node-1".into()),
            hostname: None,
        }
    }

    /// A record exactly as the publisher writes it.
    fn record_text(events: Vec<Event>, publishes: Vec<PublishStamp>) -> String {
        serde_json::to_string_pretty(&TimingRecord {
            schema_version: SCHEMA_VERSION,
            spec: "BUG-9".into(),
            publishes,
            events,
        })
        .unwrap()
    }

    fn two_machines() -> (String, String) {
        let done = ev("2026-11-12T03:00:00Z", "BUG-9", EventKind::RunStarted);
        let ours = record_text(
            vec![done.clone(), completed("2026-11-12T03:29:10Z", "auto-bump")],
            vec![
                stamp("2026-11-12T03:00:01Z", "queue-done"),
                stamp("2026-11-12T03:29:11Z", "auto-bump"),
            ],
        );
        let theirs = record_text(
            vec![done, completed("2026-11-12T03:28:00Z", "auto-bump")],
            vec![
                stamp("2026-11-12T03:00:01Z", "queue-done"),
                stamp("2026-11-12T03:28:01Z", "auto-bump"),
            ],
        );
        (ours, theirs)
    }

    // trace:BUG-2550 | ai:claude
    #[test]
    fn bug_2550_merge_unions_production_records_readable_by_load_published() {
        let (ours, theirs) = two_machines();
        let (merged, added) = merge_conflicted(Some(&ours), Some(&theirs)).unwrap();
        assert_eq!(added, 2, "their completion and their publish");
        let (_g, _project, store) = fixture();
        let rel = aida_core::object_store::relative_timing_record_path("BUG-9").unwrap();
        std::fs::create_dir_all(store.join(&rel).parent().unwrap()).unwrap();
        std::fs::write(store.join(&rel), &merged).unwrap();
        let (events, notes) = load_published(&store, "BUG-9");
        assert!(notes.is_empty(), "{notes:?}");
        let stamps: Vec<String> = events.iter().map(|e| e.ts.to_rfc3339()).collect();
        assert_eq!(
            stamps,
            [
                "2026-11-12T03:00:00+00:00",
                "2026-11-12T03:28:00+00:00",
                "2026-11-12T03:29:10+00:00"
            ]
        );
        let record: TimingRecord = serde_json::from_str(&merged).unwrap();
        assert_eq!(record.publishes.len(), 3);
        assert!(record.publishes.windows(2).all(|w| w[0].at <= w[1].at));
        // Idempotent: merging the result with either side adds nothing.
        assert_eq!(merge_conflicted(Some(&merged), Some(&theirs)).unwrap().1, 0);
    }

    // trace:BUG-2550 | ai:claude
    #[test]
    fn bug_2550_merge_refuses_what_the_reader_would_not_keep() {
        let (ours, theirs) = two_machines();
        let edit = |text: &str, f: &dyn Fn(&mut serde_json::Value)| {
            let mut v: serde_json::Value = serde_json::from_str(text).unwrap();
            f(&mut v);
            serde_json::to_string_pretty(&v).unwrap()
        };
        let refuses = |o: Option<&str>, t: Option<&str>, why: &str| {
            let err = merge_conflicted(o, t).expect_err(why);
            eprintln!("{why}: {err:#}");
        };
        // A null or untyped entry (the legacy fixture shape) is unreadable.
        let null_event = edit(&ours, &|v: &mut serde_json::Value| {
            v["events"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::Value::Null)
        });
        refuses(Some(&null_event), Some(&theirs), "events:[null]");
        let untyped = edit(&ours, &|v: &mut serde_json::Value| {
            v["events"][0]["kind"] = serde_json::json!({"type": "spec_done"})
        });
        refuses(Some(&untyped), Some(&theirs), "kind without `event`");
        let bad_publish = edit(&theirs, &|v: &mut serde_json::Value| {
            v["publishes"][0] = serde_json::json!({"closed_by": "x"})
        });
        refuses(Some(&ours), Some(&bad_publish), "publish without `at`");
        // Missing required fields.
        let no_spec = edit(&ours, &|v: &mut serde_json::Value| {
            v.as_object_mut().unwrap().remove("spec");
        });
        let no_spec_theirs = edit(&theirs, &|v: &mut serde_json::Value| {
            v.as_object_mut().unwrap().remove("spec");
        });
        refuses(
            Some(&no_spec),
            Some(&no_spec_theirs),
            "both sides lack `spec`",
        );
        let no_version = edit(&ours, &|v: &mut serde_json::Value| {
            v.as_object_mut().unwrap().remove("schema_version");
        });
        refuses(Some(&no_version), Some(&theirs), "missing schema_version");
        // The same unsupported version on both sides is still unsupported.
        let v2 = |t: &str| {
            edit(t, &|v: &mut serde_json::Value| {
                v["schema_version"] = serde_json::json!(2)
            })
        };
        refuses(Some(&v2(&ours)), Some(&v2(&theirs)), "both at schema 2");
        // A field this binary would drop on rewrite.
        let extra = edit(&theirs, &|v: &mut serde_json::Value| {
            v["provenance"] = serde_json::json!("future")
        });
        refuses(Some(&ours), Some(&extra), "unknown top-level field");
        let extra_publish = edit(&theirs, &|v: &mut serde_json::Value| {
            v["publishes"][0]["signature"] = serde_json::json!("s")
        });
        refuses(Some(&ours), Some(&extra_publish), "unknown publish field");
        // Different specs, and garbage.
        let other = edit(&theirs, &|v: &mut serde_json::Value| {
            v["spec"] = serde_json::json!("BUG-10")
        });
        refuses(Some(&ours), Some(&other), "different specs");
        refuses(Some(&ours), Some("<<<<<<< not json"), "conflict markers");
        refuses(None, None, "neither side");
        // One-sided conflicts (modify/delete) validate the surviving side too.
        refuses(Some(&null_event), None, "one-sided unreadable ours");
        refuses(None, Some(&extra), "one-sided unknown field theirs");
        let (kept, added) = merge_conflicted(None, Some(&theirs)).unwrap();
        assert_eq!((kept.as_str(), added), (theirs.as_str(), 0));
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=T", "-c", "user.email=t@example.com"])
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// BUG-2550 end to end: two clones auto-bump the same merge about 70 s
    /// apart and both publish the record. The second clone's store pull
    /// unions them through the installed typed merger, and the production
    /// reader sees every event.
    // trace:BUG-2550 | ai:claude
    #[test]
    fn bug_2550_store_pull_unions_duplicate_auto_bump_records() {
        aida_core::git_ops::install_timing_record_merger(merge_conflicted);
        let dir = tempfile::tempdir().unwrap();
        let hub = dir.path().join("hub.git");
        let (m1, m2) = (dir.path().join("m1"), dir.path().join("m2"));
        std::fs::create_dir_all(&hub).unwrap();
        git(&hub, &["init", "-q", "--bare", "-b", "aida-store"]);
        std::fs::create_dir_all(&m1).unwrap();
        git(&m1, &["init", "-q", "-b", "aida-store"]);
        let rel = aida_core::object_store::relative_timing_record_path("BUG-9").unwrap();
        let put = |root: &Path, text: &str, msg: &str| {
            std::fs::create_dir_all(root.join(&rel).parent().unwrap()).unwrap();
            std::fs::write(root.join(&rel), text).unwrap();
            git(root, &["add", &rel]);
            git(root, &["commit", "-q", "-m", msg]);
        };
        let seed = record_text(
            vec![ev("2026-11-12T03:00:00Z", "BUG-9", EventKind::RunStarted)],
            vec![stamp("2026-11-12T03:00:01Z", "queue-done")],
        );
        put(&m1, &seed, "seed");
        git(&m1, &["remote", "add", "origin", hub.to_str().unwrap()]);
        git(&m1, &["push", "-q", "origin", "aida-store"]);
        git(
            dir.path(),
            &[
                "clone",
                "-q",
                "-b",
                "aida-store",
                hub.to_str().unwrap(),
                "m2",
            ],
        );
        let (ours, theirs) = two_machines();
        put(&m1, &theirs, "auto-bump on machine 1");
        git(&m1, &["push", "-q", "origin", "aida-store"]);
        git(&m2, &["config", "user.name", "T"]);
        git(&m2, &["config", "user.email", "t@example.com"]);
        git(&m2, &["config", "commit.gpgsign", "false"]);
        put(&m2, &ours, "auto-bump on machine 2");

        let outcome = aida_core::git_ops::pull_rebase_auto_merge(&m2, "origin", "aida-store")
            .expect("duplicate auto-bump timing records must auto-merge");
        match outcome {
            aida_core::git_ops::StorePullOutcome::AutoMerged { notes } => assert!(
                notes.iter().any(|n| n.contains("timing record")),
                "{notes:?}"
            ),
            other => panic!("expected an auto-merge, got {other:?}"),
        }
        let (events, notes) = load_published(&m2, "BUG-9");
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(events.len(), 3, "both machines' completions survive");
    }

    /// BUG-2559: the two-host auto-bump scenario, ready for the second host
    /// to bring in the first one's publish. `seeded` puts an earlier record
    /// on the hub first (both hosts modify it); otherwise both hosts add the
    /// same new record file (add/add).
    // trace:BUG-2559 | ai:claude
    fn bug_2559_two_hosts(seeded: bool) -> (tempfile::TempDir, std::path::PathBuf) {
        aida_core::git_ops::install_timing_record_merger(merge_conflicted);
        let dir = tempfile::tempdir().unwrap();
        let hub = dir.path().join("hub.git");
        let (m1, m2) = (dir.path().join("m1"), dir.path().join("m2"));
        std::fs::create_dir_all(&hub).unwrap();
        git(&hub, &["init", "-q", "--bare", "-b", "aida-store"]);
        std::fs::create_dir_all(&m1).unwrap();
        git(&m1, &["init", "-q", "-b", "aida-store"]);
        let rel = aida_core::object_store::relative_timing_record_path("BUG-9").unwrap();
        let put = |root: &Path, text: &str, msg: &str| {
            std::fs::create_dir_all(root.join(&rel).parent().unwrap()).unwrap();
            std::fs::write(root.join(&rel), text).unwrap();
            git(root, &["add", &rel]);
            git(root, &["commit", "-q", "-m", msg]);
        };
        if seeded {
            let seed = record_text(
                vec![ev("2026-11-12T03:00:00Z", "BUG-9", EventKind::RunStarted)],
                vec![stamp("2026-11-12T03:00:01Z", "queue-done")],
            );
            put(&m1, &seed, "seed");
        } else {
            std::fs::write(m1.join("README"), "store\n").unwrap();
            git(&m1, &["add", "README"]);
            git(&m1, &["commit", "-q", "-m", "init"]);
        }
        git(&m1, &["remote", "add", "origin", hub.to_str().unwrap()]);
        git(&m1, &["push", "-q", "origin", "aida-store"]);
        git(
            dir.path(),
            &[
                "clone",
                "-q",
                "-b",
                "aida-store",
                hub.to_str().unwrap(),
                "m2",
            ],
        );
        let (ours, theirs) = two_machines();
        put(&m1, &theirs, "timing: publish BUG-9 record (auto-bump)");
        git(&m1, &["push", "-q", "origin", "aida-store"]);
        git(&m2, &["config", "user.name", "T"]);
        git(&m2, &["config", "user.email", "t@example.com"]);
        git(&m2, &["config", "commit.gpgsign", "false"]);
        put(&m2, &ours, "timing: publish BUG-9 record (auto-bump)");
        (dir, m2)
    }

    // trace:BUG-2559 | ai:claude
    fn bug_2559_assert_unioned(
        m2: &Path,
        outcome: aida_core::git_ops::StorePullOutcome,
        expected_events: usize,
    ) {
        match outcome {
            aida_core::git_ops::StorePullOutcome::AutoMerged { notes } => assert!(
                notes.iter().any(|n| n.contains("timing record")),
                "{notes:?}"
            ),
            other => panic!("expected an auto-merge, got {other:?}"),
        }
        let (events, notes) = load_published(m2, "BUG-9");
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(events.len(), expected_events, "both hosts' events survive");
    }

    /// BUG-2559: both hosts ADD the same new record file (no base version);
    /// the store pull-rebase still unions it.
    // trace:BUG-2559 | ai:claude
    #[test]
    fn bug_2559_store_pull_unions_a_record_both_hosts_added() {
        let (_dir, m2) = bug_2559_two_hosts(false);
        let outcome = aida_core::git_ops::pull_rebase_auto_merge(&m2, "origin", "aida-store")
            .expect("an add/add duplicate timing record must auto-merge");
        bug_2559_assert_unioned(&m2, outcome, 3);
    }

    /// BUG-2559: the hub reconcile (`aida remote reconcile`, a merge, not a
    /// rebase) unions a duplicate timing record instead of aborting, for
    /// both a modified and a newly added record.
    // trace:BUG-2559 | ai:claude
    #[test]
    fn bug_2559_reconcile_merge_unions_duplicate_timing_records() {
        for (seeded, expected) in [(true, 3), (false, 3)] {
            let (_dir, m2) = bug_2559_two_hosts(seeded);
            git(&m2, &["fetch", "-q", "origin"]);
            let outcome = aida_core::git_ops::merge_union_auto(
                &m2,
                "origin/aida-store",
                "reconcile multi-hub store",
            )
            .unwrap_or_else(|e| panic!("seeded={seeded}: reconcile must union: {e:#}"));
            bug_2559_assert_unioned(&m2, outcome, expected);
        }
    }
}
