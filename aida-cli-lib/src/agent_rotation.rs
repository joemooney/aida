//! Context rotation for `aida agent new --rotate` (STORY-101).
//!
//! A foreground launch can supervise its child across context rotations:
//! when the child exits after writing a fresh seat handoff, the launcher
//! relaunches the same vendor in the same worktree under the same handle and
//! lease, with the handoff loaded at SessionStart. An exit without a fresh
//! handoff, or after `aida session handoff --final`, is a real exit.
//!
//! This module holds the pure policy (what counts as a fresh handoff, the
//! crash and window guards), the operator countdown, and the relay-run glue
//! that keeps one mail recipient across generations (STORY-1843's relay
//! protocol, driven in-process: the launcher is the relay controller).
// trace:STORY-B6B1278890774EF993D2EBC327862470-101 | ai:claude

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use std::io::Write;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;

/// The generation (1-based) a supervised child runs as.
pub(crate) const GENERATION_ENV: &str = "AIDA_ROTATION_GENERATION";

// trace:TASK-4359 | ai:codex
pub(crate) const REPORT_STOP_ENV: &str = "AIDA_REPORT_STOP";

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReportStopEvidence {
    pub(crate) version: u8,
    pub(crate) launch: Uuid,
    pub(crate) session: String,
    pub(crate) received: DateTime<Utc>,
}

pub(crate) fn report_stop_path(root: &Path, launch: Uuid) -> Option<(std::fs::File, PathBuf)> {
    let leaf = format!("report-stop-{launch}.json");
    let parent =
        crate::punt::seat_handshake_parent(root, &root.join(".aida").join(&leaf), false).ok()??;
    let path = PathBuf::from(format!("/proc/self/fd/{}", parent.as_raw_fd())).join(leaf);
    Some((parent, path))
}

#[rustfmt::skip]
pub(crate) fn receive_report_stop(env: &aida_core::exec_context::Environment, payload: &str) -> Option<()> {
    let received = Utc::now();
    let launch = Uuid::parse_str(env.var(REPORT_STOP_ENV).ok()?).ok()?;
    let payload: serde_json::Value = serde_json::from_str((payload.len() < 128 * 1024).then_some(payload)?).ok()?;
    let session = payload["session_id"].as_str().filter(|id| !id.trim().is_empty())?;
    let evidence = ReportStopEvidence { version: 1, launch, session: session.into(), received };
    write_report_stop(&crate::find_project_root().ok()?, &evidence)
}

pub(crate) fn write_report_stop(root: &Path, evidence: &ReportStopEvidence) -> Option<()> {
    let (_parent, path) = report_stop_path(root, evidence.launch)?;
    let mut temp = tempfile::NamedTempFile::new_in(path.parent()?).ok()?;
    serde_json::to_writer(&mut temp, evidence).ok()?;
    temp.persist(path).ok()?;
    Some(())
}

// trace:STORY-4089 | ai:codex
pub(crate) const RUN_ENV: &str = "AIDA_ROTATION_RUN";
/// The fresh handoff file a relaunched child loads at SessionStart.
pub(crate) const HANDOFF_ENV: &str = "AIDA_ROTATION_HANDOFF";
/// The native session id of the generation a relaunched child replaces.
pub(crate) const PREVIOUS_SESSION_ENV: &str = "AIDA_ROTATION_PREVIOUS_SESSION";
/// The `written=` stamp of [`HANDOFF_ENV`]'s file, as its log record names it.
pub(crate) const HANDOFF_STAMP_ENV: &str = "AIDA_ROTATION_HANDOFF_STAMP";
/// The seat the supervisor reads handoffs for. The child's handoff commands
/// and its SessionStart hook resolve their seat from it, so all three agree.
pub(crate) const SEAT_ENV: &str = "AIDA_ROTATION_SEAT";

/// PURE: the seat a supervised launch rotates on: its role, else the agent
/// type (a launch without `--role`).
pub(crate) fn supervisor_seat(role: Option<&str>, agent_type: &str) -> String {
    role.map(str::trim)
        .filter(|r| !r.is_empty())
        .map(|r| crate::canonical_role_name(&r.to_ascii_lowercase()))
        .unwrap_or_else(|| agent_type.to_string())
}

/// PURE: whether `agent_type` can be supervised across rotations.
// trace:STORY-B6B1278890774EF993D2EBC327862470-150 | ai:claude
pub(crate) fn rotation_supported(agent_type: &str) -> bool {
    matches!(agent_type, "claude" | "codex")
}

/// PURE: whether a launch is supervised. Claude and Codex only; an explicit
/// `--rotate` always is, while `[agents.<vendor>] rotate = true` only applies
/// when stdin is a terminal, so a scripted or piped launch never relaunches
/// unless it asked to.
// trace:STORY-B6B1278890774EF993D2EBC327862470-150 | ai:claude
pub(crate) fn rotation_enabled(
    agent_type: &str,
    explicit: bool,
    config_default: bool,
    stdin_is_tty: bool,
) -> bool {
    rotation_supported(agent_type) && (explicit || (config_default && stdin_is_tty))
}

/// PURE: the native session id a generation's handoff must carry. Claude's
/// is seeded at launch; Codex's thread id is known only after startup, when
/// its SessionStart hook records it on the generation's registry row
/// (`learned`). With neither, freshness falls back to `ts >= spawn` plus the
/// handle match.
// trace:STORY-B6B1278890774EF993D2EBC327862470-150 | ai:claude
pub(crate) fn generation_session_id(seeded: Option<&str>, learned: Option<&str>) -> Option<String> {
    seeded
        .or(learned)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// PURE: a launch that resumes a session (`--resume`). An explicit
/// `--rotate` refuses it rather than being dropped; the config default is
/// simply off for the resumed session (`Ok`).
pub(crate) fn refuse_rotating_resume(explicit_rotate: bool) -> std::result::Result<(), String> {
    if explicit_rotate {
        return Err(
            "`--rotate` cannot supervise a resumed session; drop `--resume` to start a \
                    new supervised session, or drop `--rotate` to resume unsupervised"
                .into(),
        );
    }
    Ok(())
}

/// Relaunch limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RotationPolicy {
    /// At most this many relaunches per `window`.
    pub max_relaunches: usize,
    pub window: chrono::Duration,
    /// An exit sooner than this after spawn, with no fresh handoff, is a crash.
    pub crash_within: chrono::Duration,
    /// Seconds of the "relaunching in Ns" countdown.
    pub countdown_secs: u64,
}

impl Default for RotationPolicy {
    fn default() -> Self {
        Self {
            max_relaunches: 3,
            window: chrono::Duration::minutes(10),
            crash_within: chrono::Duration::seconds(60),
            countdown_secs: 5,
        }
    }
}

/// One record of `.aida/handoff/<seat>/log.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub(crate) struct HandoffRecord {
    pub ts: DateTime<Utc>,
    pub seat: String,
    #[serde(default)]
    pub event: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub handle: Option<String>,
    #[serde(default)]
    pub native_session_id: Option<String>,
    #[serde(default, rename = "final")]
    pub final_: bool,
    /// The supervised generation that wrote it.
    // trace:STORY-4089 | ai:claude
    #[serde(default)]
    pub generation: Option<u64>,
    // trace:STORY-4089 | ai:codex
    #[serde(default)]
    pub rotation_run: Option<Uuid>,
}

/// The generation being judged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GenerationRun<'a> {
    pub seat: &'a str,
    pub handle: &'a str,
    /// The generation's native session id: seeded by the launcher (Claude),
    /// or the thread the child's hook recorded (Codex); see
    /// [`generation_session_id`].
    pub native_session_id: Option<&'a str>,
    pub spawned_at: DateTime<Utc>,
}

/// PURE: the newest handoff this generation wrote. Seat and handle must
/// match, the record must be written at or after the spawn, and it must carry
/// this generation's seeded session id when the vendor exposes one. A sibling
/// seat's, another handle's, an older session's, or one written before this
/// generation started (a resumed conversation keeps its id) never matches.
pub(crate) fn fresh_handoff<'r>(
    records: &'r [HandoffRecord],
    run: &GenerationRun<'_>,
) -> Option<&'r HandoffRecord> {
    records.iter().rev().find(|r| {
        r.event == "handoff"
            && r.seat == run.seat
            && r.handle.as_deref() == Some(run.handle)
            // trace:STORY-HOME-1158 | ai:claude
            && r.ts >= run.spawned_at
            && match (run.native_session_id, r.native_session_id.as_deref()) {
                (Some(own), Some(theirs)) => own == theirs,
                (Some(_), None) => false,
                (None, _) => true,
            }
    })
}

/// What the supervisor does after a generation exits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RotationDecision {
    /// No fresh handoff: a real exit.
    Exit,
    /// A fresh `--final` handoff: a real exit, as the agent asked.
    Final,
    /// A fast exit without a handoff: never relaunched.
    Crash { after_secs: i64 },
    /// The window already holds `max_relaunches` relaunches.
    Limit { relaunches: usize, window_mins: i64 },
    /// Relaunch with exactly this handoff, identified by its log stamp.
    Relaunch {
        handoff: PathBuf,
        stamp: DateTime<Utc>,
    },
}

/// PURE: decide after a generation exits. `relaunches` are the times of
/// earlier relaunches in this run. A non-zero exit with a fresh handoff
/// still relaunches: the handoff states the agent's intent.
pub(crate) fn rotation_decision(
    run: &GenerationRun<'_>,
    exited_at: DateTime<Utc>,
    records: &[HandoffRecord],
    relaunches: &[DateTime<Utc>],
    policy: &RotationPolicy,
) -> RotationDecision {
    let Some(fresh) = fresh_handoff(records, run) else {
        let ran = exited_at.signed_duration_since(run.spawned_at);
        if ran < policy.crash_within {
            return RotationDecision::Crash {
                after_secs: ran.num_seconds().max(0),
            };
        }
        return RotationDecision::Exit;
    };
    if fresh.final_ {
        return RotationDecision::Final;
    }
    let recent = relaunches
        .iter()
        .filter(|at| exited_at.signed_duration_since(**at) < policy.window)
        .count();
    if recent >= policy.max_relaunches {
        return RotationDecision::Limit {
            relaunches: recent,
            window_mins: policy.window.num_minutes(),
        };
    }
    RotationDecision::Relaunch {
        handoff: PathBuf::from(&fresh.path),
        stamp: fresh.ts,
    }
}

/// The `written=` timestamp in a handoff file's header comment.
fn header_stamp(content: &str) -> Option<DateTime<Utc>> {
    let header = content.lines().next()?;
    let rest = header.strip_prefix("<!-- seat handoff:")?;
    let written = rest
        .split_whitespace()
        .find_map(|kv| kv.strip_prefix("written="))?;
    DateTime::parse_from_rfc3339(written)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

// trace:STORY-2653 | ai:codex
fn bounded_rotation_file(path: &Path, limit: u64) -> std::io::Result<String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > limit {
        return Err(std::io::Error::other(
            "rotation evidence is not a bounded regular file",
        ));
    }
    let mut content = String::new();
    file.take(limit + 1).read_to_string(&mut content)?;
    if content.len() as u64 > limit {
        return Err(std::io::Error::other(
            "rotation evidence grew beyond its limit",
        ));
    }
    Ok(content)
}

/// The largest handoff the rotation monitor reads.
// trace:STORY-4089 | ai:claude
const HANDOFF_READ_CAP: usize = 32_000;

/// The marker and heading that open the appended rotation context.
const ROTATION_CONTEXT_HEAD: &str =
    "\n<!-- automatic rotation context -->\n## Session goal evidence\n";

/// The assembled handoff: `content`, then the rotation context. Over the
/// monitor's read limit, only the goal-evidence paragraph shrinks, last and
/// at a char boundary, so the result is never longer than the plain join. The
/// cut note counts inside the limit; the final file never exceeds it.
// trace:STORY-4089 | ai:claude
fn fit_handoff(content: &str, goal: &str, rest: &str) -> String {
    const NOTE: &str = "\n[goal evidence cut to fit the handoff]\n";
    let fixed = content.len() + ROTATION_CONTEXT_HEAD.len() + rest.len();
    let room = HANDOFF_READ_CAP.saturating_sub(fixed);
    let cut = goal.len() > room;
    let note = if cut && room >= NOTE.len() { NOTE } else { "" };
    let goal = &goal[..goal.floor_char_boundary(room - note.len())];
    let out = format!("{content}{ROTATION_CONTEXT_HEAD}{goal}{note}{rest}");
    // trace:STORY-4089 | ai:claude — fixed sections alone over the limit.
    out[..out.floor_char_boundary(HANDOFF_READ_CAP)].to_string()
}

/// The handoff a relaunched generation loads: exactly the file the
/// supervisor matched, and only while its header still carries the stamp the
/// supervisor saw. `Err` is the one-line reason nothing is loaded. A newer
/// handoff on the same seat (a sibling session's) never stands in for it.
pub(crate) fn matched_handoff(path: &str, stamp: &str) -> std::result::Result<String, String> {
    let path = path.trim();
    if path.is_empty() {
        return Err("the supervisor named no handoff file".into());
    }
    let want = DateTime::parse_from_rfc3339(stamp.trim())
        .map(|t| t.with_timezone(&Utc))
        .map_err(|_| format!("the handoff stamp `{}` is not a timestamp", stamp.trim()))?;
    let content = match bounded_rotation_file(Path::new(path), HANDOFF_READ_CAP as u64) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("the matched handoff {path} is gone"));
        }
        Err(e) => return Err(format!("the matched handoff {path} is unreadable: {e}")),
    };
    match header_stamp(&content) {
        Some(got) if got == want => Ok(content),
        Some(got) => Err(format!(
            "the handoff at {path} now carries stamp {} instead of {}",
            got.to_rfc3339(),
            want.to_rfc3339()
        )),
        None => Err(format!("the handoff at {path} has no stamp")),
    }
}

// trace:STORY-2653 | ai:codex
#[derive(serde::Serialize, serde::Deserialize)]
struct TurnRotation {
    session: String,
    notice: DateTime<Utc>,
    boundary: Option<DateTime<Utc>>,
}

fn turn_path(root: &Path, seat: &str, handle: &str, generation: u64) -> Option<PathBuf> {
    let seat = crate::seat_rotation::sanitize_seat(seat).ok()?;
    // Handles are data, never path components supplied unchecked by a hook.
    let handle = crate::seat_rotation::sanitize_seat(handle).ok()?;
    Some(
        root.join(".aida/handoff")
            .join(seat)
            .join(format!(".rotation-{handle}-{generation}.json")),
    )
}

/// The Antigravity conversation a supervised generation bound, beside its
/// turn state, keyed by both supervisor run and generation.
// trace:STORY-4089 | ai:codex
fn binding_path(
    root: &Path,
    seat: &str,
    handle: &str,
    generation: u64,
    run: Option<Uuid>,
) -> Option<PathBuf> {
    let extension = run.map_or_else(
        || "conversation".into(),
        |run| format!("{run}.conversation"),
    );
    turn_path(root, seat, handle, generation).map(|p| p.with_extension(extension))
}

/// The conversation this generation bound, if any.
// trace:STORY-4089 | ai:claude
pub(crate) fn bound_conversation(
    root: &Path,
    seat: &str,
    handle: &str,
    generation: u64,
    run: Option<Uuid>,
) -> Option<String> {
    let raw =
        bounded_rotation_file(&binding_path(root, seat, handle, generation, run)?, 64).ok()?;
    crate::vendors::agy_rotation::checked_conversation_id(&raw)
        .ok()
        .map(str::to_string)
}

/// Remove the binding after the supervisor has read the exited generation.
// trace:STORY-4089 | ai:claude
pub(crate) fn clear_binding(root: &Path, seat: &str, handle: &str, generation: u64, run: Uuid) {
    if let Some(path) = binding_path(root, seat, handle, generation, Some(run)) {
        let _ = std::fs::remove_file(path);
    }
}

/// A supervised Antigravity hook binds its generation to the payload's
/// conversation, first writer wins. A different conversation later is an
/// `Err` and nothing is rebound. Unsupervised hooks bind nothing.
// trace:STORY-4089 | ai:claude
pub(crate) fn bind_hook_conversation(
    root: &Path,
    seat: &str,
    payload: &str,
    writer: &crate::seat_rotation::HandoffWriter,
) -> Result<()> {
    let (Some(handle), Some(generation)) = (writer.handle.as_deref(), writer.generation) else {
        return Ok(());
    };
    // trace:STORY-4089 | ai:codex — an already running supervisor may predate run IDs.
    let run = writer.rotation_run;
    let value: serde_json::Value = serde_json::from_str(payload)?;
    let raw = value["conversationId"].as_str().unwrap_or_default();
    let id =
        crate::vendors::agy_rotation::checked_conversation_id(raw).map_err(anyhow::Error::msg)?;
    let path = binding_path(root, seat, handle, generation, run).context("unsafe rotation seat")?;
    let parent = path.parent().expect("binding parent").strip_prefix(root)?;
    let dir = crate::review_prepare::confined_dir(root, parent.iter(), true)?;
    let name = path.file_name().expect("binding name");
    use rustix::fs::{self, AtFlags, Mode, OFlags};
    let tmp = format!(".rotation-{}.tmp", Uuid::new_v4());
    dir.verify_confined()?;
    let file = fs::openat(
        &dir,
        tmp.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?;
    let linked = (|| -> std::io::Result<_> {
        dir.verify_confined()?;
        std::fs::File::from(file).write_all(id.as_bytes())?;
        dir.verify_confined()?;
        Ok(fs::linkat(&dir, tmp.as_str(), &dir, name, AtFlags::empty()))
    })();
    if dir.verify_confined().is_ok() {
        let _ = fs::unlinkat(&dir, tmp.as_str(), AtFlags::empty());
    }
    dir.verify_write()?;
    match linked? {
        Ok(()) => return Ok(()),
        Err(rustix::io::Errno::EXIST) => {}
        Err(error) => return Err(error.into()),
    }
    if bound_conversation(root, seat, handle, generation, run).as_deref() == Some(id) {
        return Ok(());
    }
    let message = format!(
        "rotation: refused to rebind generation {generation} of {handle} to conversation {id}"
    );
    let record = serde_json::json!({
        "ts": Utc::now(), "seat": seat, "event": "binding-refused",
        "generation": generation, "rotation_run": run, "handle": handle, "message": message,
    });
    append_binding_refusal(&dir, &record).context(message.clone())?;
    anyhow::bail!("{message}");
}

// trace:STORY-4089 | ai:codex
fn append_binding_refusal(
    dir: &crate::review_prepare::PinnedDir,
    record: &serde_json::Value,
) -> Result<()> {
    use rustix::fs::{openat, Mode, OFlags};
    use std::os::unix::fs::MetadataExt;
    dir.verify_confined()?;
    let mut log = std::fs::File::from(openat(
        dir,
        "binding-refusals.jsonl",
        OFlags::WRONLY
            | OFlags::APPEND
            | OFlags::CREATE
            | OFlags::NOFOLLOW
            | OFlags::NONBLOCK
            | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    let metadata = log.metadata()?;
    // SAFETY: geteuid has no arguments or preconditions.
    let owner = unsafe { libc::geteuid() };
    anyhow::ensure!(
        metadata.is_file() && metadata.nlink() == 1 && metadata.uid() == owner,
        "binding refusal log must be a singly linked regular file owned by the current user"
    );
    dir.verify_confined()?;
    // Separate diagnostics from the handoff tail. A leading delimiter isolates a torn row.
    log.write_all(format!("\n{record}\n").as_bytes())?;
    Ok(dir.verify_write()?)
}

/// PURE: [`rotation_decision`] for a vendor whose generation is known only
/// by its binding: with none, a real exit, never a timestamp match.
// trace:STORY-4089 | ai:claude
pub(crate) fn bound_rotation_decision(
    run: &GenerationRun<'_>,
    exited_at: DateTime<Utc>,
    records: &[HandoffRecord],
    relaunches: &[DateTime<Utc>],
    policy: &RotationPolicy,
) -> RotationDecision {
    match run.native_session_id {
        None => RotationDecision::Exit,
        Some(_) => rotation_decision(run, exited_at, records, relaunches, policy),
    }
}

fn read_turn(path: &Path) -> Option<TurnRotation> {
    serde_json::from_str(&bounded_rotation_file(path, 4096).ok()?).ok()
}

/// Called at the existing hook entry boundary. Stop only stamps a boundary;
/// the launcher owns signalling and reaping its own child.
// trace:STORY-2653 | ai:codex
pub(crate) fn hook_turn(
    root: &Path,
    seat: &str,
    payload: &str,
    notice_active: bool,
    writer: &crate::seat_rotation::HandoffWriter,
) -> Result<()> {
    let value: serde_json::Value = serde_json::from_str(payload)?;
    let Some(session) = value
        .get("session_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    else {
        return Ok(());
    };
    let (Some(handle), Some(generation)) = (writer.handle.as_deref(), writer.generation) else {
        return Ok(());
    };
    let Some(path) = turn_path(root, seat, handle, generation) else {
        return Ok(());
    };
    let now = Utc::now();
    let mut state = read_turn(&path).filter(|s| s.session == session);
    if value.get("hook_event_name").and_then(|v| v.as_str()) == Some("Stop") {
        let Some(mut current) = state else {
            return Ok(());
        };
        let records = read_handoff_log(root, seat);
        let run = GenerationRun {
            seat,
            handle,
            native_session_id: Some(session),
            spawned_at: current.notice,
        };
        let Some(handoff) =
            fresh_handoff(&records, &run).filter(|h| !h.final_ && h.ts > current.notice)
        else {
            return Ok(());
        };
        let handoff_path = root.join(&handoff.path);
        let mut content =
            matched_handoff(&handoff_path.to_string_lossy(), &handoff.ts.to_rfc3339())
                .map_err(anyhow::Error::msg)?;
        if !content.contains("<!-- automatic rotation context -->") {
            let grant = crate::gate::seat_authority::current_grant_id();
            let (goal, rest) = rotation_context(&value, grant.as_deref());
            content = fit_handoff(&content, &goal, &rest);
            let tmp = handoff_path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
            std::fs::write(&tmp, &content)?;
            std::fs::rename(tmp, &handoff_path)?;
            // The supervisor loads this exact stamped file. Leave latest.md
            // alone: a concurrent sibling may have published a newer handoff.
        }
        current.boundary = Some(now);
        state = Some(current);
    } else if notice_active && state.is_none() {
        state = Some(TurnRotation {
            session: session.into(),
            notice: now,
            boundary: None,
        });
    } else {
        // A compacted/below-ceiling turn disarms the earlier notice. Missing
        // usage evidence also fails closed rather than extending old intent.
        if !notice_active && state.is_some() {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        return Ok(());
    }
    std::fs::create_dir_all(path.parent().expect("turn parent"))?;
    let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    std::fs::write(&tmp, serde_json::to_vec(&state.expect("turn state"))?)?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

/// Snapshot only goal tool arguments, never arbitrary transcript text or
/// process environments. Missing evidence is explicit, not a claim of no goal.
/// Returns the goal-evidence paragraph (after [`ROTATION_CONTEXT_HEAD`]) and
/// the sections that follow it.
// trace:STORY-2653 | ai:codex
fn rotation_context(payload: &serde_json::Value, grant: Option<&str>) -> (String, String) {
    fn goals(value: &serde_json::Value, found: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(map) => {
                if let Some(name) = map.get("name").and_then(|v| v.as_str()) {
                    if matches!(
                        name.rsplit('.').next(),
                        Some("create_goal" | "update_goal" | "Goal")
                    ) {
                        let args = map.get("arguments").or_else(|| map.get("input"));
                        if let Some(args) = args {
                            if matches!(name.rsplit('.').next(), Some("create_goal" | "Goal")) {
                                found.clear();
                            }
                            found.push(format!("{name}: {args}"));
                        }
                    }
                }
                for value in map.values() {
                    goals(value, found);
                }
            }
            serde_json::Value::Array(values) => {
                for value in values {
                    goals(value, found);
                }
            }
            _ => {}
        }
    }
    let mut found = Vec::new();
    // trace:STORY-4089 | ai:claude — the shared tail, at the literal path;
    // any invalid UTF-8 in it leaves the goal state unknown.
    let path = payload.get("transcript_path").and_then(|v| v.as_str());
    let tail = path.and_then(|p| crate::seat_rotation::TranscriptTail::read(Path::new(p)));
    let text = tail.as_ref().and_then(|t| t.strict_text()).unwrap_or("");
    for line in text.lines() {
        if let Ok(value) = serde_json::from_str(line) {
            goals(&value, &mut found);
        }
    }
    let mut out = String::new();
    if found.is_empty() {
        out.push_str("Goal state unknown: no goal tool record in the bounded transcript tail. Recover any session goal from the previous session before continuing.\n");
    } else {
        out.push_str("Recent goal tool records (evidence only; verify current state and recreate any active session goal):\n");
        // Keep the latest creation as well as subsequent updates when possible.
        let evidence = found.join("\n");
        let mut end = evidence.len().min(4096);
        while !evidence.is_char_boundary(end) {
            end -= 1;
        }
        out.push_str(&evidence[..end]);
        if end < evidence.len() {
            out.push_str("\n[goal evidence truncated; recover from previous session]");
        }
        out.push('\n');
    }
    let goal = out;
    // trace:BUG-2579 | ai:claude
    let mut out =
        queued_deputy_jobs_section(crate::deputy_shell::base_dir().ok().as_deref(), grant);
    out.push_str("\n## Processes sharing the outgoing grant\nBest-effort local procfs snapshot; processes are not rebound. Restart needed watchers under the new grant.\n");
    let Some(grant) = grant else {
        out.push_str("Grant unavailable; process inventory unknown.\n");
        return (goal, out);
    };
    let Ok(entries) = std::fs::read_dir("/proc") else {
        out.push_str("Procfs unavailable; process inventory unknown.\n");
        return (goal, out);
    };
    let mut pids = Vec::new();
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        if crate::ps_integrate::read_pid_environ_vars(pid).is_some_and(|vars| {
            vars.get(crate::gate::seat_authority::GRANT_ENV)
                .map(String::as_str)
                == Some(grant)
        }) {
            pids.push(pid);
        }
    }
    pids.sort_unstable();
    for pid in pids.iter().take(32) {
        let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
        let comm: String = comm.chars().filter(|c| !c.is_control()).take(80).collect();
        out.push_str(&format!("- PID {pid} ({comm})\n"));
    }
    if pids.is_empty() {
        out.push_str("No readable matching process environment observed.\n");
    }
    if pids.len() > 32 {
        out.push_str("[process list truncated]\n");
    }
    (goal, out)
}

/// The handoff's list of deputy jobs the outgoing session queued and that
/// have not run yet, so the successor can keep or cancel each one.
// trace:BUG-2579 | ai:claude
pub(crate) fn queued_deputy_jobs_section(base: Option<&Path>, grant: Option<&str>) -> String {
    let mut out = String::from(
        "\n## Queued deputy jobs of the outgoing session\nNot yet run. Check each with `aida deputy shell list --name <deputy>`; keep it, or cancel it with `aida deputy shell cancel <id> --name <deputy>`.\n",
    );
    let (Some(base), Some(grant)) = (base, grant) else {
        out.push_str("Grant or deputy home unavailable; queued jobs unknown.\n");
        return out;
    };
    let jobs = crate::deputy_shell::queued_jobs_for_grant(base, grant);
    if jobs.is_empty() {
        out.push_str("None.\n");
    }
    for (deputy, id, first) in jobs.iter().take(32) {
        let first: String = first.chars().filter(|c| !c.is_control()).collect();
        out.push_str(&format!("- {id} (deputy {deputy}): {first}\n"));
    }
    if jobs.len() > 32 {
        out.push_str("[job list truncated]\n");
    }
    out
}

// trace:TASK-4359 | ai:codex
/// End the pinned child, leaving its actual wait status to the launcher.
pub(crate) fn end_pinned_child(pidfd: &OwnedFd, stop: &AtomicBool) -> bool {
    let stopped = || stop.load(Ordering::SeqCst);
    if stopped() || pidfd_exited(pidfd) || !send_pinned_signal(pidfd, libc::SIGTERM) {
        return false;
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while !stopped() && !pidfd_exited(pidfd) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            send_pinned_signal(pidfd, libc::SIGKILL);
            break;
        }
        std::thread::sleep(remaining.min(Duration::from_millis(50)));
    }
    true
}

fn pidfd_exited(pidfd: &OwnedFd) -> bool {
    let mut poll_fd = libc::pollfd {
        fd: pidfd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // Readable before reap and hung up after reap. Fail closed on poll errors.
    (unsafe { libc::poll(&mut poll_fd, 1, 0) }) != 0
}

fn send_pinned_signal(pidfd: &OwnedFd, signal: libc::c_int) -> bool {
    #[cfg(test)]
    PINNED_SENDS.with_borrow_mut(|sends| {
        let now = Instant::now();
        eprintln!("pidfd attempt {signal}");
        if let Some((_, term)) = sends.first() {
            eprintln!("pidfd grace millis {}", (now - *term).as_millis());
        }
        sends.push((signal, now));
    });
    (unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            signal,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    }) == 0
}

#[cfg(test)]
thread_local! {
    pub(crate) static REPORT_BEFORE_SPAWN: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
    pub(crate) static PINNED_SENDS: std::cell::RefCell<Vec<(libc::c_int, Instant)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

// trace:TASK-4359 | ai:codex
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Shutdown {
    ReportStop,
    Rotation,
}

#[cfg(target_os = "linux")]
pub(crate) struct ReportTurn {
    pub(crate) stop: Arc<crate::launch_sequence::ReportStop<'static>>,
    pub(crate) checkout: PathBuf,
    pub(crate) request: crate::next_spec_request::RequestPresence,
}

#[cfg(test)]
type PollCheckpoint = Box<dyn FnMut(Option<&OwnedFd>) + Send>;

#[cfg(test)]
thread_local! {
    pub(crate) static REPORT_POLL: std::cell::RefCell<Option<PollCheckpoint>> = const { std::cell::RefCell::new(None) };
    pub(crate) static REFUSE_REPORT_PIN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A bounded poller independent of vendor Stop decisions. It never signals a
/// PID discovered from disk: only the pidfd-pinned child this launcher spawned.
// trace:STORY-2653 | ai:codex
pub(crate) struct TurnMonitor {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<Option<Shutdown>>>,
}

impl TurnMonitor {
    pub(crate) fn start(
        root: PathBuf,
        rotation: Option<(String, u64)>,
        handle: String,
        spawned_at: DateTime<Utc>,
        child_pid: u32,
        expected_session: Option<String>,
        // The seat the relay mints for each generation, when it mints one:
        // its grant's life is watched while the generation runs.
        // trace:BUG-2585 | ai:claude
        granted_seat: Option<String>,
        #[cfg(target_os = "linux")] report: Option<ReportTurn>,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        // A pidfd pins the child identity even if wait() reaps it before the
        // monitor joins. Never fall back to signalling a recyclable numeric PID.
        use std::os::fd::FromRawFd;
        let open = || unsafe { libc::syscall(libc::SYS_pidfd_open, child_pid, 0) };
        #[cfg(not(test))]
        let fd = open();
        #[cfg(test)]
        let fd = if REFUSE_REPORT_PIN.get() { -1 } else { open() };
        #[cfg(test)]
        let mut checkpoint = REPORT_POLL.take();
        let pidfd = (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd as i32) });
        #[cfg(target_os = "linux")]
        let identity = pidfd
            .as_ref()
            .and(report.as_ref())
            .and_then(|_| aida_core::proc_identity::ProcIdentity::capture(child_pid).ok());
        let thread = std::thread::spawn(move || {
            let Some(pidfd) = pidfd else {
                eprintln!("warning: rotation cannot pin child identity; automatic exit disabled");
                #[cfg(test)]
                if let Some(checkpoint) = &mut checkpoint {
                    checkpoint(None);
                }
                return None;
            };
            #[cfg(target_os = "linux")]
            let check_report = || -> Option<Shutdown> {
                use crate::agent_registry::{agent_id, registry_path, AgentRegistryEntry};
                let report = report.as_ref()?;
                let identity = identity.as_ref()?;
                let vendor = crate::vendors::codex_profile().launch_name;
                let id = agent_id(vendor, child_pid);
                let text = bounded_rotation_file(&registry_path(&root, &id), 64 * 1024).ok()?;
                let row: AgentRegistryEntry = toml::from_str(&text).ok()?;
                (row.id == id
                    && row.name.as_deref() == Some(&handle)
                    && row.worktree_path == report.checkout
                    && row.ended_at.is_none()
                    && row.process_identity().as_ref() == Some(identity))
                .then_some(())?;
                let session = row.native_session_id.or(row.claude_session_id)?;
                let evidence = report.stop.observe(Some(&session), Utc::now())?;
                let parent = report.stop.parent();
                let leaf = format!("/proc/self/fd/{}/next-spec.json", parent.as_raw_fd());
                let request = std::fs::symlink_metadata(&leaf).ok()?;
                let fallback = (row.last_active_at != row.started_at)
                    .then_some(row.last_active_at)
                    .unwrap_or(spawned_at);
                let turn = if let Some(dir) = crate::presence::turn_clock_dir() {
                    let key = session.replace(
                        |c: char| !c.is_ascii_alphanumeric() && !matches!(c, '.' | '_' | '-'),
                        "_",
                    );
                    let key = key.trim_matches('.');
                    let key = if key.is_empty() { "unknown" } else { key };
                    let path = dir.join(format!("{key}.toml"));
                    match bounded_rotation_file(&path, 64 * 1024) {
                        Ok(text) => {
                            let clock: crate::presence::TurnClock = toml::from_str(&text).ok()?;
                            clock.last_seen.parse().ok()?
                        }
                        Err(e) => match e.raw_os_error() {
                            Some(libc::ENOENT | libc::ENAMETOOLONG) => fallback,
                            _ => return None,
                        },
                    }
                } else {
                    fallback
                };
                report.request.fresh(parent).then_some(())?;
                // trace:TASK-4359 | ai:codex — the request must precede Stop reception in the active turn.
                let written = DateTime::<Utc>::from(request.modified().ok()?);
                (turn..=evidence.received)
                    .contains(&written)
                    .then_some(Shutdown::ReportStop)
            };
            #[cfg(not(target_os = "linux"))]
            let check_report = || None;
            let rotation = rotation.and_then(|(seat, generation)| {
                turn_path(&root, &seat, &handle, generation).map(|path| (seat, generation, path))
            });
            let granted_seat = granted_seat.filter(|_| rotation.is_some());
            // trace:BUG-2585 | ai:claude
            let mut hold_announced = false;
            let mut last_grant_check: Option<std::time::Instant> = None;
            let cause = 'poll: loop {
                if stopped.load(Ordering::SeqCst) || pidfd_exited(&pidfd) {
                    return None;
                }
                if let Some(report) = check_report() {
                    break report;
                }
                #[cfg(test)]
                if let Some(checkpoint) = &mut checkpoint {
                    checkpoint(Some(&pidfd));
                }
                // Mail ahead of the relay grant's expiry, once a minute at most.
                if let Some(granted) = granted_seat
                    .as_deref()
                    .filter(|_| last_grant_check.is_none_or(|at| at.elapsed().as_secs() >= 60))
                {
                    last_grant_check = Some(std::time::Instant::now());
                    crate::relay_grant::warn_ahead(&root, &handle, granted, Utc::now());
                }
                if let Some((seat, _, state)) =
                    rotation.as_ref().and_then(|(seat, generation, path)| {
                        let state = read_turn(path)?;
                        (state.notice >= spawned_at
                            && state.boundary.is_some_and(|b| b > state.notice))
                        .then_some((seat, generation, state))
                    })
                {
                    let session = expected_session.clone().or_else(|| {
                        crate::agent_registry::load_entries(&root)
                            .into_iter()
                            .find(|(_, row)| {
                                row.pid == child_pid && row.name.as_deref() == Some(&handle)
                            })
                            .and_then(|(_, row)| row.native_session_id.or(row.claude_session_id))
                    });
                    if session.as_deref() == Some(state.session.as_str()) {
                        let records = read_handoff_log(&root, seat);
                        let run = GenerationRun {
                            seat,
                            handle: &handle,
                            native_session_id: Some(&state.session),
                            spawned_at,
                        };
                        if let Some(handoff) = fresh_handoff(&records, &run).filter(|h| {
                            !h.final_ && h.ts > state.notice && Some(h.ts) <= state.boundary
                        }) {
                            let handoff_path = root.join(&handoff.path);
                            if matched_handoff(
                                &handoff_path.to_string_lossy(),
                                &handoff.ts.to_rfc3339(),
                            )
                            .is_ok()
                            {
                                // An expired relay grant cannot mint the next
                                // generation: keep this session and say how
                                // to renew, then look again.
                                // trace:BUG-2585 | ai:claude
                                if granted_seat.as_deref().is_some_and(|granted| {
                                    crate::relay_grant::hold_before_end(
                                        &root,
                                        &handle,
                                        granted,
                                        &mut hold_announced,
                                    )
                                }) {
                                    for _ in 0..100 {
                                        if stopped.load(Ordering::SeqCst) || pidfd_exited(&pidfd) {
                                            return None;
                                        }
                                        if let Some(report) = check_report() {
                                            break 'poll report;
                                        }
                                        std::thread::sleep(std::time::Duration::from_millis(50));
                                        #[cfg(test)]
                                        let _ = checkpoint.as_mut().map(|poll| poll(Some(&pidfd)));
                                    }
                                    continue;
                                }
                                if stopped.load(Ordering::SeqCst) || pidfd_exited(&pidfd) {
                                    return None;
                                }
                                break check_report().unwrap_or(Shutdown::Rotation);
                            }
                        }
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            };
            let term_sent = end_pinned_child(&pidfd, &stopped);
            if let (true, Shutdown::Rotation, Some((_, generation, _))) =
                (term_sent, cause, rotation)
            {
                eprintln!(
                    "rotation: fresh handoff at turn boundary; ending {handle} #{generation}"
                );
            }
            term_sent.then_some(cause)
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }
    // trace:TASK-4359 | ai:codex
    pub(crate) fn finish(mut self) -> Option<Shutdown> {
        self.stop_and_join()
    }

    fn stop_and_join(&mut self) -> Option<Shutdown> {
        self.stop.store(true, Ordering::SeqCst);
        self.thread
            .take()
            .and_then(|thread| thread.join().ok().flatten())
    }
}

impl Drop for TurnMonitor {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

/// How a supervised run ended.
#[derive(Debug)]
pub(crate) enum RotationOutcome {
    /// The last generation's exit (a real exit, a crash or a limit stop).
    Exited(std::process::ExitStatus),
    /// The operator stopped the relaunch countdown; the lease is released.
    Cancelled,
}

/// The policy a supervisor runs under, and a probe called in each gap
/// between generations (after the countdown, before the next spawn) with
/// the generation about to start. The probe is a no-op outside tests.
pub(crate) struct Supervision<'a> {
    pub policy: RotationPolicy,
    pub on_gap: &'a mut dyn FnMut(u64),
    /// Wait one second in production, or advance the hold fixture in tests.
    pub tick: &'a mut dyn FnMut(),
}

/// PURE: the line the supervisor prints for a decision that stops it.
pub(crate) fn stop_message(handle: &str, generation: u64, decision: &RotationDecision) -> String {
    match decision {
        RotationDecision::Exit => format!("{handle} #{generation} exited without a fresh handoff"),
        RotationDecision::Final => {
            format!("{handle} #{generation} wrote a final handoff; not relaunching")
        }
        RotationDecision::Crash { after_secs } => format!(
            "stopped: {handle} #{generation} exited after {after_secs}s without a handoff; \
             not relaunching"
        ),
        RotationDecision::Limit {
            relaunches,
            window_mins,
        } => format!(
            "stopped: {relaunches} relaunches in {window_mins} min (limit); \
             {handle} is not relaunched again"
        ),
        RotationDecision::Relaunch { .. } => {
            format!("relaunching {handle} #{}", generation + 1)
        }
    }
}

/// Read a seat's handoff log. Unparseable lines are skipped.
pub(crate) fn read_handoff_log(project_root: &Path, seat: &str) -> Vec<HandoffRecord> {
    let Ok(seat) = crate::seat_rotation::sanitize_seat(seat) else {
        return Vec::new();
    };
    let path = project_root
        .join(".aida")
        .join("handoff")
        .join(seat)
        .join("log.jsonl");
    use std::io::{Read, Seek, SeekFrom};
    use std::os::unix::fs::OpenOptionsExt;
    let read_tail = || -> std::io::Result<String> {
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(std::io::Error::other("handoff log is not regular"));
        }
        let start = metadata.len().saturating_sub(1024 * 1024);
        file.seek(SeekFrom::Start(start))?;
        let mut content = String::new();
        file.take(1024 * 1024).read_to_string(&mut content)?;
        if start > 0 {
            content = content
                .split_once('\n')
                .map(|(_, tail)| tail.to_string())
                .unwrap_or_default();
        }
        Ok(content)
    };
    read_tail()
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l.trim()).ok())
        .collect()
}

/// Run the "relaunching in Ns" countdown. Returns `false` when `stop` was
/// raised (Ctrl-C) before it finished.
pub(crate) fn countdown(
    handle: &str,
    next_generation: u64,
    secs: u64,
    stop: &AtomicBool,
    tick: &mut dyn FnMut(),
    out: &mut dyn Write,
) -> bool {
    for left in (1..=secs).rev() {
        if stop.load(Ordering::SeqCst) {
            let _ = writeln!(out);
            return false;
        }
        let _ = write!(
            out,
            "\rrelaunching {handle} #{next_generation} in {left}s, Ctrl-C to stop "
        );
        let _ = out.flush();
        tick();
    }
    let _ = writeln!(out);
    !stop.load(Ordering::SeqCst)
}

/// A Ctrl-C/SIGTERM flag for the countdown, active while it is held.
pub(crate) struct StopFlag {
    pub flag: Arc<AtomicBool>,
    ids: Vec<signal_hook::SigId>,
}

impl StopFlag {
    pub(crate) fn install() -> Result<Self> {
        let flag = Arc::new(AtomicBool::new(false));
        let mut ids = Vec::new();
        for sig in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
            ids.push(
                signal_hook::flag::register(sig, Arc::clone(&flag))
                    .context("installing the rotation countdown's Ctrl-C handler")?,
            );
        }
        Ok(Self { flag, ids })
    }
}

impl Drop for StopFlag {
    fn drop(&mut self) {
        for id in self.ids.drain(..) {
            signal_hook::low_level::unregister(id);
        }
    }
}

/// The relay run that keeps one mail recipient across generations. The
/// launcher is its controller and holds its run lock for the whole run.
pub(crate) struct RotationRun {
    project_root: PathBuf,
    pub run_id: String,
    capability: String,
    lock_path: PathBuf,
    _lock: std::fs::File,
    ended: bool,
    /// For a restore: the one line on the mail it did not hand over.
    pub(crate) restore_note: Option<String>,
}

/// Role and seat mail recorded for the old session is not handed over.
// trace:STORY-HOME-1158 | ai:claude
pub(crate) const RESTORE_NOTE: &str = "mail to the role or the seat from before the crash is not handed over; it stays in the mailbox";

impl RotationRun {
    #[cfg(test)]
    pub(crate) fn bind(project_root: &Path, handle: &str) -> Result<Self> {
        Self::bind_for_role(project_root, handle, None)
    }

    /// Bind `handle` as a relay run owned by this process. The launch's own
    /// unbound reservation of `handle` is released first, so the run takes
    /// the label over.
    // trace:BUG-2638 | ai:codex
    pub(crate) fn bind_for_role(
        project_root: &Path,
        handle: &str,
        role: Option<&str>,
    ) -> Result<Self> {
        Self::bind_restoring(project_root, handle, role, false)
    }

    /// A `restore` hands the unread mail of the handle's old recipient ID to
    /// the new run; any error after the bind releases the run.
    // trace:STORY-HOME-1158 | ai:claude
    pub(crate) fn bind_restoring(
        project_root: &Path,
        handle: &str,
        role: Option<&str>,
        restore: bool,
    ) -> Result<Self> {
        use fs2::FileExt;
        // trace:BUG-2639 | ai:codex
        crate::agent_registry::maintain_allocation_records(project_root)?;
        let pid = std::process::id();
        let dir = crate::agent_registry::agents_dir(project_root).join("rotation-locks");
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let lock_path = dir.join(format!("{}.lock", uuid::Uuid::new_v4()));
        let mut lock = std::fs::File::create(&lock_path)
            .with_context(|| format!("creating {}", lock_path.display()))?;
        writeln!(lock, "{pid}")?;
        lock.flush()?;
        lock.lock_exclusive()
            .context("taking the rotation run lock")?;
        let held = crate::agent_handle::load_reservation(project_root, handle);
        let own = held
            .as_ref()
            .filter(|r| r.launcher_pid == Some(pid) && r.native_session_id.is_none());
        // A restore takes no launch reservation: it binds from the handle's
        // old recipient ID. trace:STORY-HOME-1158 | ai:claude
        anyhow::ensure!(
            !restore || own.is_none(),
            "this launch reserved `{handle}` itself; a restore takes no reservation, so nothing is restored"
        );
        if let Some(own) = own {
            crate::agent_handle::release_unbound(project_root, own)?;
        }
        let old = held
            .as_ref()
            .filter(|_| restore)
            .map(|r| r.recipient_id.as_str());
        let outcome = crate::relay_mail::bind_reusing(
            project_root,
            handle,
            pid,
            &lock_path,
            crate::relay_mail::PROTOCOL,
            None,
            role,
            old,
        )
        .with_context(|| format!("holding handle {handle} for rotation"))?;
        let errors = outcome.reuse.as_ref().map(|r| r.handover_errors.join("; "));
        let mut run = Self {
            project_root: project_root.to_path_buf(),
            run_id: outcome.run,
            capability: outcome.capability,
            lock_path,
            _lock: lock,
            ended: false,
            restore_note: old.map(|_| RESTORE_NOTE.to_string()),
        };
        // Every error after the bind releases the run and its lock.
        let errors = errors.filter(|e| !e.is_empty());
        let mut handed = errors.map_or(Ok(()), |e| {
            Err(anyhow::anyhow!(
                "the seat's unread mail was not all handed over: {e}"
            ))
        });
        if handed.is_ok() && old.is_some() {
            handed = crate::relay_mail::clear_handover_from(project_root, &run.run_id);
        }
        if let Err(e) = handed {
            run.block(&e)?;
            return Err(e);
        }
        Ok(run)
    }

    /// Bind the next generation's seeded native session to the run.
    pub(crate) fn bind_child(
        &self,
        native_session_id: Option<&str>,
        containment: &str,
    ) -> Result<u64> {
        // Rotate outside the namespace lock, archiving ended history automatically.
        // trace:BUG-2639 | ai:codex
        crate::agent_registry::maintain_allocation_records(&self.project_root)?;
        let outcome = retry_allocation_after_gc(
            || {
                crate::relay_mail::child_bind_as(
                    &self.project_root,
                    &self.run_id,
                    &self.capability,
                    native_session_id,
                    Some(containment),
                )
            },
            || crate::agent_registry::maintain_allocation_records(&self.project_root),
        )?;
        Ok(outcome.generation)
    }

    // trace:BUG-2639 | ai:codex
    pub(crate) fn block(&mut self, error: &anyhow::Error) -> Result<()> {
        crate::relay_mail::end_with_detail(
            &self.project_root,
            &self.run_id,
            &self.capability,
            crate::relay_mail::TerminalReason::Blocked,
            Some(format!("{error:#}")),
        )?;
        self.ended = true;
        Ok(())
    }

    /// Record the run's terminal generation. Idempotent.
    pub(crate) fn end(&mut self, reason: crate::relay_mail::TerminalReason) {
        if self.ended {
            return;
        }
        self.ended = true;
        if let Err(e) =
            crate::relay_mail::end(&self.project_root, &self.run_id, &self.capability, reason)
        {
            eprintln!("warning: rotation run {} not ended: {e:#}", self.run_id);
        }
    }
}

impl Drop for RotationRun {
    fn drop(&mut self) {
        self.end(crate::relay_mail::TerminalReason::Exit);
        let _ = std::fs::remove_file(&self.lock_path);
    }
}

/// A live rotation's position, as `aida agent ls` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RotationStatus {
    /// The generation now bound (1 for the first child).
    pub generation: u64,
    pub registry_id: Option<String>,
    pub native_session_id: Option<String>,
    /// When the current generation replaced the previous one.
    pub last_rotated_at: Option<DateTime<Utc>>,
    /// What contains the current generation; `None` when an older supervisor
    /// did not record it.
    // trace:BUG-2996 | ai:claude
    pub containment: Option<String>,
}

/// PURE: a run's status from its child bindings, newest last.
pub(crate) fn rotation_status(
    children: &[crate::relay_mail::ChildBinding],
) -> Option<RotationStatus> {
    let last = children.last()?;
    // Run generation 1 is the bind; each child bind advances it by one.
    let generation = last.generation.saturating_sub(1).max(1);
    Some(RotationStatus {
        generation,
        registry_id: None,
        native_session_id: None,
        last_rotated_at: (generation >= 2).then_some(last.bound_at),
        containment: last.containment.clone(),
    })
}

/// Live relay runs by label (the handle they hold).
pub(crate) fn rotation_census(
    project_root: &Path,
) -> std::collections::BTreeMap<String, RotationStatus> {
    let (runs, _warnings) = crate::relay_mail::accepting_runs(project_root);
    runs.into_iter()
        .filter_map(|run| {
            let record = crate::relay_mail::load_run(project_root, &run.run_id).ok()??;
            // trace:BUG-2996 | ai:codex
            let reservation = crate::agent_handle::load_reservation(project_root, &run.label)?;
            if reservation.recipient_id != run.run_id {
                return None;
            }
            let mut status = rotation_status(&record.children)?;
            status.registry_id = reservation.registry_id;
            status.native_session_id = reservation.native_session_id;
            Some((run.label, status))
        })
        .collect()
}

/// PURE: the `aida agent ls` handle cell for a rotated session: `h #3`.
pub(crate) fn ls_handle_label(handle: &str, status: Option<&RotationStatus>) -> String {
    match status {
        Some(s) if s.generation >= 2 => format!("{handle} #{}", s.generation),
        _ => handle.to_string(),
    }
}

/// PURE: the trailing `ls` note: how AIDA contained a rotating seat's current
/// generation (only on its own row, `current`), and when it last rotated.
pub(crate) fn ls_rotation_note(
    status: Option<&RotationStatus>,
    current: bool,
    now: DateTime<Utc>,
) -> String {
    // trace:BUG-2996 | ai:claude
    let containment = status.and_then(|s| s.containment.as_deref());
    let mut note = match containment.filter(|_| current) {
        // The vendor's own settings can still contain it.
        Some("none") => "  containment:not by AIDA".to_string(),
        Some(by) => format!("  containment:{by}"),
        None => String::new(),
    };
    if let Some(at) = status.and_then(|s| s.last_rotated_at) {
        note.push_str(&format!(
            "  rotated {} ago",
            crate::agent_registry::humanize_elapsed(crate::agent_registry::elapsed_secs_clamped(
                now, at
            ))
        ));
    }
    note
}

/// Serializes command-level supervisor tests: a supervisor forwards a
/// SIGINT the test process receives to its child, so one test's Ctrl-C
/// would kill another test's running generation.
// trace:STORY-B6B1278890774EF993D2EBC327862470-150 | ai:claude
#[cfg(test)]
pub(crate) fn supervisor_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
#[path = "tests/agent_rotation_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "tests/story_home_1054_s1a2_binding_tests.rs"]
mod story_home_1054_s1a2_tests;

// Retry only the prescribed allocation-budget refusal, once, after safe GC.
// trace:BUG-2639 | ai:codex
fn retry_allocation_after_gc<T>(
    mut attempt: impl FnMut() -> Result<T>,
    mut gc: impl FnMut() -> Result<()>,
) -> Result<T> {
    match attempt() {
        Err(error) if format!("{error:#}").contains("handle allocation record budget exceeded") => {
            gc().with_context(|| {
                format!("automatic agent gc after allocation refusal ({error:#})")
            })?;
            attempt().context("allocation retry after automatic agent gc failed")
        }
        result => result,
    }
}

#[cfg(test)]
mod allocation_retry_tests {
    use super::*;

    // trace:BUG-2639 | ai:codex
    #[test]
    fn bug_2639_gc_once_and_retry_once() {
        let mut attempts = 0;
        let mut collections = 0;
        let result: Result<()> = retry_allocation_after_gc(
            || {
                attempts += 1;
                anyhow::bail!("handle allocation record budget exceeded; run aida agent gc")
            },
            || {
                collections += 1;
                Ok(())
            },
        );
        assert!(result.is_err());
        assert_eq!(attempts, 2);
        assert_eq!(collections, 1);
    }

    #[test]
    fn bug_2639_retry_recovers_after_gc() {
        let mut attempts = 0;
        let mut collections = 0;
        let value = retry_allocation_after_gc(
            || {
                attempts += 1;
                if attempts == 1 {
                    anyhow::bail!("handle allocation record budget exceeded");
                }
                Ok(42)
            },
            || {
                collections += 1;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(value, 42);
        assert_eq!((attempts, collections), (2, 1));
    }

    #[test]
    fn bug_2639_gc_failure_retains_both_diagnostics_without_retry() {
        let mut attempts = 0;
        let result: Result<()> = retry_allocation_after_gc(
            || {
                attempts += 1;
                anyhow::bail!("handle allocation record budget exceeded")
            },
            || anyhow::bail!("archive write refused"),
        );
        let diagnostic = format!("{:#}", result.unwrap_err());
        assert!(diagnostic.contains("handle allocation record budget exceeded"));
        assert!(diagnostic.contains("archive write refused"));
        assert_eq!(attempts, 1);
    }

    #[test]
    fn bug_2639_unrelated_refusal_does_not_gc() {
        let result: Result<()> = retry_allocation_after_gc(
            || anyhow::bail!("ownership refused"),
            || panic!("unexpected gc"),
        );
        assert!(result.is_err());
    }
}
