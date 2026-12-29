//! A headless agent's usage limit as a typed outage: recorded on the host
//! with its reset time and refused at launch until then (then ignored).
// trace:STORY-3134 | ai:claude
use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Local, Utc};
use std::path::{Path, PathBuf};

/// How long an outage without a vendor-given reset time is held.
const UNKNOWN_RESET_HOLD_MINUTES: i64 = 60;
/// Only the log's tail is read; a usage-limit failure ends the run.
const TAIL_BYTES: u64 = 256 * 1024;

/// `VendorUnavailable { vendor, until }`, as recorded on the host.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Outage {
    pub(crate) vendor: String,
    pub(crate) until: DateTime<Utc>,
    /// Whether `until` came from the vendor rather than the default hold.
    pub(crate) until_known: bool,
    pub(crate) message: String,
    /// The lane whose run hit the limit, when a lane recorded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) lane: Option<String>,
}

impl Outage {
    pub(crate) fn new(vendor: &str, until: Option<DateTime<Utc>>, message: String) -> Self {
        let hold = Utc::now() + Duration::minutes(UNKNOWN_RESET_HOLD_MINUTES);
        let (vendor, until_known) = (vendor.to_string(), until.is_some());
        let until = until.unwrap_or(hold);
        Self {
            vendor,
            until,
            until_known,
            message,
            lane: None,
        }
    }

    fn until_text(&self) -> String {
        let until = self.until.with_timezone(&Local).format("%Y-%m-%d %H:%M %Z");
        let hold = if self.until_known {
            ""
        } else {
            " (no reset time given)"
        };
        format!("{until}{hold}")
    }

    /// The lane exit's lead: `agent usage limit: <vendor> until <reset>`.
    pub(crate) fn exit_note(&self) -> String {
        let (vendor, until) = (&self.vendor, self.until_text());
        format!(
            "agent usage limit: {vendor} until {until} ({})",
            self.message
        )
    }

    pub(crate) fn describe(&self) -> String {
        let (vendor, until, message) = (&self.vendor, self.until_text(), &self.message);
        format!("`{vendor}` is unavailable until {until} ({message})")
    }
}

/// The JSON events in the tail of a headless `log`; other lines are skipped.
pub(crate) fn tail_events(log: &Path) -> Option<Vec<serde_json::Value>> {
    Some(
        tail_text(log)?
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect(),
    )
}

/// The tail of a headless `log` as text.
pub(crate) fn tail_text(log: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(log).ok()?;
    let start = file.metadata().ok()?.len().saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    // The seek can land inside a UTF-8 sequence: read bytes, decode lossily.
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The record path for `vendor` (its session spelling).
fn path(main: &Path, vendor: &str) -> PathBuf {
    main.join(format!(".aida/vendor-outages/{vendor}.json"))
}

/// Record `outage` on the main checkout `main`, replacing any earlier one.
pub(crate) fn record(main: &Path, outage: &Outage) -> Result<()> {
    let path = path(main, &outage.vendor);
    std::fs::create_dir_all(path.parent().context("no record directory")?)?;
    let body = serde_json::to_vec_pretty(outage)?;
    aida_core::write_atomic(&path, body).with_context(|| format!("write {}", path.display()))
}

/// Refuse a launch on `vendor` while it has an unexpired outage recorded on
/// the main checkout of `root`. An unreadable record never refuses.
pub(crate) fn refuse_launch(root: &Path, vendor: &str) -> Result<()> {
    refuse_launch_at(root, vendor, Utc::now())
}

// trace:STORY-3134 | ai:codex
pub(crate) const LAUNCH_REFUSED_EXIT_CODE: i32 = 39;
#[derive(Debug)]
pub(crate) struct LaunchRefused(pub(crate) String);
impl std::fmt::Display for LaunchRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for LaunchRefused {}

pub(crate) fn refuse_launch_at(root: &Path, vendor: &str, now: DateTime<Utc>) -> Result<()> {
    let path = path(&crate::main_worktree_root_from(root), vendor);
    let read = std::fs::read(&path).ok();
    let outage = read.and_then(|raw| serde_json::from_slice::<Outage>(&raw).ok());
    match outage.filter(|o| o.until > now) {
        Some(o) => Err(LaunchRefused(format!(
            "{}. Launches and reviews on `{vendor}` are refused until then and resume on their \
             own after the reset. To retry earlier, remove {}.",
            o.describe(),
            path.display()
        ))
        .into()),
        None => Ok(()),
    }
}

/// Every unexpired outage recorded on the main checkout of `root`, by vendor.
/// Unreadable records are skipped, as [`refuse_launch`] skips them.
// trace:STORY-3134 | ai:claude
pub(crate) fn active(root: &Path) -> Vec<Outage> {
    let mut out: Vec<Outage> = recorded(root)
        .into_iter()
        .filter(|o| o.until > Utc::now())
        .collect();
    out.sort_by(|a, b| a.vendor.cmp(&b.vendor));
    out
}

/// Every readable outage record, expired or not.
fn recorded(root: &Path) -> Vec<Outage> {
    let dir = crate::main_worktree_root_from(root).join(".aida/vendor-outages");
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    let read = entries.filter_map(|e| serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok());
    read.collect()
}

/// The vendor a launch that named none runs on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Effective {
    Use(String),
    Fallback {
        primary: String,
        until: DateTime<Utc>,
        vendor: String,
    },
    Refused(Outage),
}

/// The primary while it is not out; the fallback while the primary is out and
/// the fallback is not; otherwise today's refusal. Outages expire at `until`.
// trace:STORY-3134 | ai:claude
pub(crate) fn effective_vendor(
    primary: &str,
    fallback: Option<&str>,
    outages: &[Outage],
    now: DateTime<Utc>,
) -> Effective {
    let out = |v: &str| outages.iter().find(|o| o.vendor == v && o.until > now);
    let Some(outage) = out(primary) else {
        return Effective::Use(primary.into());
    };
    match fallback.filter(|f| *f != primary && out(f).is_none()) {
        Some(f) => Effective::Fallback {
            primary: primary.into(),
            until: outage.until,
            vendor: f.into(),
        },
        None => Effective::Refused(outage.clone()),
    }
}

/// [`effective_vendor`] for `root`'s `[agents] fallback_vendor`. With none
/// set, a refusal sends the operator one notice per outage.
// trace:STORY-3134 | ai:claude
pub(crate) fn resolve(
    root: &Path,
    primary: &str,
    now: DateTime<Utc>,
    send: Notify,
) -> Result<Effective> {
    let configured = aida_core::agents_config::resolve_fallback_vendor(root)?;
    // A fallback `[agents] enabled` disables counts as unset; the notice
    // names it. trace:STORY-3134 | ai:claude
    let disabled = configured.filter(|f| !crate::vendors::usage_limit::enabled(root, f));
    let fallback = configured.filter(|_| disabled.is_none());
    let effective = effective_vendor(primary, fallback, &recorded(root), now);
    if let (Effective::Refused(outage), None) = (&effective, fallback) {
        let why = disabled.map(|f| {
            format!(
                "Fallback vendor {f} is disabled by `[agents] enabled`, so lanes and reviews wait"
            )
        });
        notice_once(root, outage, why.as_deref(), send);
    }
    Ok(effective)
}

/// Delivers an operator notice body.
pub(crate) type Notify<'a> = &'a dyn Fn(String) -> Result<()>;

/// review-watch's vendor for a PR at `head`: `Err(reason)` is a skip. A
/// fallback that implemented the PR head would not be an independent
/// reviewer, so the review waits for the primary.
// trace:STORY-3134 | ai:claude
pub(crate) fn review_vendor(
    root: &Path,
    primary: &str,
    head: &str,
    now: DateTime<Utc>,
    send: Notify,
) -> Result<std::result::Result<String, String>> {
    let (primary, until, vendor) = match resolve(root, primary, now, send)? {
        Effective::Fallback {
            primary,
            until,
            vendor,
        } => (primary, until, vendor),
        _ => return Ok(Ok(primary.into())),
    };
    let wrote = wrote_head(root, head, &vendor);
    if wrote == Some(false) {
        return Ok(Ok(vendor));
    }
    let until_text = until.with_timezone(&Local).format("%Y-%m-%d %H:%M %Z");
    let verb = if wrote.is_some() {
        "implemented"
    } else {
        "may have implemented"
    };
    let reason = format!(
        "fallback vendor {vendor} {verb} this PR; review waits for {primary} after {until_text}"
    );
    if let Some(outage) = recorded(root).into_iter().find(|o| o.vendor == primary) {
        notice_once(root, &outage, Some(&reason), send);
    }
    Ok(Err(reason))
}

/// Whether `vendor` wrote the commit at `head`, by its subject's tool tag;
/// `None` when the subject names no tool (it may have).
// trace:BUG-3078 | ai:claude
pub(crate) fn wrote_head(root: &Path, head: &str, vendor: &str) -> Option<bool> {
    let args = ["log", "-1", "--format=%s", "--end-of-options", head];
    let subject = crate::orchestrator_leases::git_output_checked(root, &args).ok()?;
    let tools = crate::field_study::parse_vendor(&subject)?;
    Some(tools.split('+').any(|t| profile_is(t, vendor)))
}

fn profile_is(tool: &str, vendor: &str) -> bool {
    aida_core::vendors::session_name(tool).is_ok_and(|t| t == vendor)
}

/// Send the operator one notice for `outage` (per vendor and `until`); a
/// marker beside the record stops repeats. A failed send is retried later.
// trace:STORY-3134 | ai:claude
fn notice_once(root: &Path, outage: &Outage, why: Option<&str>, send: Notify) {
    let main = crate::main_worktree_root_from(root);
    let marker = path(&main, &outage.vendor).with_extension("notified");
    let stamp = outage.until.to_rfc3339();
    if std::fs::read_to_string(&marker).is_ok_and(|s| s == stamp) {
        return;
    }
    let body = match why {
        Some(why) => format!("{}. {why}.", outage.describe()),
        None => format!(
            "{}. Lanes and reviews on it wait until then. To run them on another vendor \
             meanwhile, add to .aida/config.toml:\n\n[agents]\nfallback_vendor = {}\n",
            outage.describe(),
            aida_core::toml_quote::toml_string(crate::vendors::usage_limit::other_vendor(
                &outage.vendor
            ))
        ),
    };
    match send(body) {
        Ok(()) => {
            if let Err(e) = aida_core::write_atomic(&marker, stamp) {
                eprintln!("could not mark the outage notice sent: {e:#}");
            }
        }
        Err(e) => eprintln!("could not send the vendor outage notice: {e:#}"),
    }
}

/// Mail `body` to the operator's inbox, as the lane no-work alert does.
// trace:STORY-3134 | ai:claude
pub(crate) fn mail_operator(root: &Path, body: String) -> Result<()> {
    let subject = "Agent vendor out until its reset";
    mail(root, None, subject, "[aida lane launcher]", body)
}

/// Mail `body` to the seat address `to`, else to the operator's inbox.
// trace:BUG-3078 | ai:claude
pub(crate) fn mail(
    root: &Path,
    to: Option<String>,
    subject: &str,
    from: &str,
    body: String,
) -> Result<()> {
    use crate::mailbox_cmd::{MailboxCaller, MailboxTarget};
    let main = crate::main_worktree_root_from(root);
    let facts = crate::collect_mail_identity_facts_in(Some(&main));
    let to = match to {
        Some(to) => to,
        None => crate::lane_result::dispatch_inbox(&main, &facts).context("no operator inbox")?,
    };
    crate::mailbox_cmd::handle_mailbox_command(
        &crate::cli::MailboxCommand::Send {
            queue_for_role: to.starts_with("seat:"),
            to: Some(to),
            broadcast: false,
            body: Some(body),
            subject: Some(subject.into()),
            body_file: None,
            stdin: false,
            thread: None,
            in_reply_to: None,
            from: Some(from.into()),
            urgent: false,
            intent: "fyi".into(),
            relayed_from: None,
            allow_second_person: true,
        },
        MailboxTarget(
            &main.join(".aida-store"),
            MailboxCaller::Lane {
                explicit_report_to: false,
            },
        ),
    )
}

/// The `vendor-outage` findings `aida doctor` and `aida status --verbose` show: each
/// active outage with its reset time and the lane it came from.
// trace:STORY-3134 | ai:claude
pub(crate) fn doctor_findings(root: &Path) -> Vec<crate::doctor_root::DoctorFinding> {
    let main = crate::main_worktree_root_from(root);
    let finding = |o: Outage| {
        let lane = o.lane.as_deref().map(|l| format!(", hit by lane {l}"));
        let until = o.until_text();
        crate::doctor_root::DoctorFinding {
            category: "vendor-outage".into(),
            id: o.vendor.clone(),
            summary: format!(
                "`{}` hit its usage limit{}; launches and reviews on it are refused until {until}",
                o.vendor,
                lane.unwrap_or_default()
            ),
            action: format!(
                "none: it clears on its own at {until}; to retry earlier, remove {}",
                path(&main, &o.vendor).display()
            ),
            safe_heal: false,
        }
    };
    active(root).into_iter().map(finding).collect()
}

/// End a lane stopped by a usage limit with no retained lease, once its
/// committed work is on a remote (`end` is `session end`, whose own guard
/// refuses commits no remote has). Uncommitted edits keep the lease, so they
/// are never discarded. Returns whether the lease ended, and the note.
// trace:STORY-3134 | ai:claude
pub(crate) fn end_lane(uncommitted: Option<usize>, end: &dyn Fn() -> Result<()>) -> (bool, String) {
    match uncommitted {
        Some(0) => match end() {
            Ok(()) => (true, "lease released".into()),
            Err(e) => (false, format!("cleanup warning: {e:#}")),
        },
        Some(n) => (
            false,
            format!("lease kept: {n} uncommitted file(s) in the seat"),
        ),
        None => (false, "lease kept: the seat could not be read".into()),
    }
}

/// `message` led by the lane's usage-limit note, when it has one, so a stop
/// on a usage limit always names itself.
// trace:STORY-3134 | ai:claude
pub(crate) fn exit_message(note: Option<&str>, message: String) -> String {
    match note {
        Some(note) => format!("{note}; {message}"),
        None => message,
    }
}

#[cfg(test)]
#[path = "tests/story_3134_vendor_outage_tests.rs"]
mod story_3134_vendor_outage_tests;
