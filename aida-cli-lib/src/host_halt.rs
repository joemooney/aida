//! The host halt: a store-backed record that refuses agent launches on one
//! host (`coordination/host-halts/<host>.toml`) or on every host
//! (`coordination/host-halt-fleet.toml`). The reader takes the store its
//! caller already resolved; it never locates one. An absent record is clear;
//! a present record that says halted, or cannot be read, refuses.
// trace:STORY-3537 | ai:claude

use std::path::Path;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::host_halt_args::{HostArgs, HostCommand};

/// Exit code of a launch refused because its host is halted.
pub(crate) const EXIT_CODE: i32 = 38;
const HOST_DIR: &str = "coordination/host-halts";
const FLEET: &str = "coordination/host-halt-fleet.toml";
const MAX_BYTES: u64 = 4096;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct HaltRecord {
    version: u32,
    scope: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    host: Option<String>,
    actor: String,
    reason: String,
    started_at: DateTime<Utc>,
}

/// A launch refused by a halt, or by halt state that could not be read.
#[derive(Debug)]
pub(crate) struct HostHalted(pub(crate) String);

impl std::fmt::Display for HostHalted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HostHalted {}

/// Refuse a launch while `store`, the caller's resolved store, halts this host.
pub(crate) fn refuse_launch(store: &Path) -> Result<()> {
    status(store).map_or(Ok(()), |why| Err(HostHalted(why).into()))
}

/// The one reader: `None` when clear, else why launches are refused.
pub(crate) fn status(store: &Path) -> Option<String> {
    let unreadable = |path: &Path, e: &str| {
        Some(format!(
            "host halt state unreadable at {}: {e}; launches refused",
            path.display()
        ))
    };
    match std::fs::metadata(store) {
        Ok(meta) if meta.is_dir() => {}
        // A file store (YAML/SQLite) has no coordination area, and a store
        // that does not exist holds no record.
        Ok(_) => return None,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => return unreadable(store, &e.to_string()),
    }
    // A host without a valid name cannot be named by a host record (the
    // writer refuses one), so only the fleet record applies to it.
    let host = this_host();
    let host_rel = host.as_ref().map(|h| format!("{HOST_DIR}/{h}.toml"));
    for (rel, stem) in [(host_rel.as_deref(), host.as_deref()), (Some(FLEET), None)] {
        let Some(rel) = rel else { continue };
        match read_record(store, rel).and_then(|raw| raw.map(|r| parse(&r, stem)).transpose()) {
            Ok(None) => {}
            Ok(Some(record)) => return Some(message(&record)),
            Err(e) => return unreadable(&store.join(rel), &e),
        }
    }
    None
}

/// This host's name from the OS, lowercased, when it is a safe file stem.
pub(crate) fn this_host() -> Option<String> {
    sysinfo::System::host_name().and_then(|raw| valid_host(&raw))
}

fn valid_host(raw: &str) -> Option<String> {
    let host = raw.trim().to_ascii_lowercase();
    let safe = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
    (host.len() <= 253
        && host.starts_with(|c: char| c.is_ascii_alphanumeric())
        && !host.contains("..")
        && host.chars().all(safe))
    .then_some(host)
}

fn parse(raw: &[u8], stem: Option<&str>) -> Result<HaltRecord, String> {
    let text = std::str::from_utf8(raw).map_err(|e| e.to_string())?;
    let record: HaltRecord = toml::from_str(text).map_err(|e| e.to_string())?;
    let scope_ok = match stem {
        Some(stem) => record.scope == "host" && record.host.as_deref() == Some(stem),
        None => record.scope == "fleet" && record.host.is_none(),
    };
    let text_ok = |s: &str, max: usize| {
        !s.trim().is_empty() && s.len() <= max && !s.chars().any(char::is_control)
    };
    if record.version != 1 {
        Err(format!("unsupported version {}", record.version))
    } else if !scope_ok {
        Err("scope or host does not match the file".into())
    } else if !text_ok(&record.actor, 256) || !text_ok(&record.reason, 512) {
        Err("actor or reason is empty, too long or has control characters".into())
    } else {
        Ok(record)
    }
}

fn message(record: &HaltRecord) -> String {
    let (who, clear) = match &record.host {
        Some(host) => (format!("host {host}"), format!("aida host clear {host}")),
        None => ("all hosts".into(), "aida host clear --all".into()),
    };
    let since = record
        .started_at
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let (actor, reason) = (&record.actor, &record.reason);
    format!("{who} halted by {actor} since {since}: {reason}; clear with '{clear}'")
}

/// The record at `rel` under `store`: `Ok(None)` only when a component is
/// absent inside a directory opened without following links.
#[cfg(unix)]
fn read_record(store: &Path, rel: &str) -> Result<Option<Vec<u8>>, String> {
    use rustix::fs::{fstat, openat, FileType, Mode, OFlags, CWD};
    use rustix::io::Errno;
    use std::io::Read;
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let dir_flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY;
    let mut dir = openat(CWD, store, dir_flags, Mode::empty())
        .map_err(|e| format!("cannot open the store: {e}"))?;
    let (dirs, name) = rel.rsplit_once('/').unwrap_or(("", rel));
    for part in dirs.split('/').filter(|p| !p.is_empty()) {
        dir = match openat(&dir, part, flags | OFlags::DIRECTORY, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(e) => return Err(format!("{part} is not a plain directory: {e}")),
        };
    }
    let fd = match openat(&dir, name, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    if FileType::from_raw_mode(fstat(&fd).map_err(|e| e.to_string())?.st_mode)
        != FileType::RegularFile
    {
        return Err("not a regular file".into());
    }
    let mut raw = Vec::new();
    std::fs::File::from(fd)
        .take(MAX_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|e| e.to_string())?;
    if raw.len() as u64 > MAX_BYTES {
        return Err(format!("larger than {MAX_BYTES} bytes"));
    }
    Ok(Some(raw))
}

/// Without descriptor-relative reads, anything at the path refuses.
#[cfg(not(unix))]
fn read_record(store: &Path, rel: &str) -> Result<Option<Vec<u8>>, String> {
    match std::fs::symlink_metadata(store.join(rel)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        _ => Err("halt state present on a platform without safe reads".into()),
    }
}

/// Write (`reason` set) or remove the halt for `host` (`None` = every host),
/// committed in the store under its write lock, then pushed. A halt whose
/// commit fails stays on disk, so this host stays halted; a clear whose
/// commit fails puts the record back.
fn change(root: &Path, store: &Path, host: Option<String>, reason: Option<&str>) -> Result<String> {
    use aida_core::git_ops;
    let rel = host
        .as_ref()
        .map_or(FLEET.into(), |h| format!("{HOST_DIR}/{h}.toml"));
    let who = host
        .as_ref()
        .map_or("all hosts".into(), |h| format!("host {h}"));
    let path = store.join(&rel);
    let control = if reason.is_some() {
        "aida host halt"
    } else {
        "aida host clear"
    };
    let done = aida_core::db::with_store_write_lock(store, || {
        let repo = git_ops::probe_git_repo(store)?;
        anyhow::ensure!(
            repo,
            "the store at {} is not a Git repository",
            store.display()
        );
        let actor = crate::review_watch::control_actor(root, control)?;
        let Some(reason) = reason else {
            use crate::gate::seat_authority::{grant_check, GrantCheck};
            anyhow::ensure!(
                host.is_some() || matches!(grant_check(root), GrantCheck::Absent),
                "clearing the fleet halt requires an operator at an interactive terminal"
            );
            let prior = match std::fs::read(&path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(format!("{who} is not halted"));
                }
                prior => prior.with_context(|| format!("cannot read {}", path.display()))?,
            };
            std::fs::remove_file(&path)?;
            if let Err(e) = git_ops::commit_paths(store, &format!("host: clear {who}"), &[&rel]) {
                aida_core::fs_atomic::write_atomic(&path, prior)?;
                return Err(e.context(format!("{who} is still halted ({})", path.display())));
            }
            return Ok(format!("cleared the halt on {who}"));
        };
        let scope = if host.is_some() { "host" } else { "fleet" }.into();
        let (reason, started_at) = (reason.trim().into(), Utc::now());
        let record = HaltRecord {
            version: 1,
            scope,
            host: host.clone(),
            actor,
            reason,
            started_at,
        };
        let text = toml::to_string(&record)?;
        parse(text.as_bytes(), host.as_deref()).map_err(anyhow::Error::msg)?;
        std::fs::create_dir_all(path.parent().context("record path has no parent")?)?;
        aida_core::fs_atomic::write_atomic(&path, text)?;
        git_ops::add(store, &[&rel])
            .and_then(|()| git_ops::commit_paths(store, &format!("host: halt {who}"), &[&rel]))
            .context("the halt holds here, but it is not committed; peers have not seen it")?;
        Ok(message(&record))
    })?;
    crate::publication_completion::propagate_store_writes(store, control)?;
    Ok(done)
}

fn run_host(
    matches: &clap::ArgMatches,
    ctx: &crate::cmdkit::DispatchCtx,
) -> Result<crate::cmdkit::Flow> {
    let args = <HostArgs as clap::FromArgMatches>::from_arg_matches(matches)?;
    let Some(crate::cmdkit::StoreCtx::Git { store_path, .. }) = &ctx.store else {
        anyhow::bail!("aida host needs the git-canonical store");
    };
    let (target, reason) = match &args.inner {
        HostCommand::Halt { target, reason } => (target, Some(reason.as_str())),
        HostCommand::Clear { target } => (target, None),
        HostCommand::Status { check } => {
            match (status(store_path), check) {
                (Some(why), true) => return Err(HostHalted(why).into()),
                (Some(why), false) => println!("HALTED: {why}"),
                (None, _) => println!("not halted: agent launches on this host may run"),
            }
            return Ok(crate::cmdkit::Flow::Continue);
        }
    };
    let host = match (&target.host, target.all) {
        (_, true) => None,
        (Some(raw), false) => {
            Some(valid_host(raw).with_context(|| format!("invalid host `{raw}`"))?)
        }
        (None, false) => Some(this_host().context("this host has no valid name; pass HOST")?),
    };
    let root = crate::worktree_gc::find_main_worktree_root()?;
    println!("{}", change(&root, store_path, host, reason)?);
    Ok(crate::cmdkit::Flow::Continue)
}

pub(crate) static HOST: crate::cmdkit::CommandReg = crate::cmdkit::CommandReg {
    name: "host",
    help_after: "history",
    command: <HostArgs as clap::CommandFactory>::command,
    policy: |matches| crate::cmdkit::CmdPolicy {
        stakeholder: match matches.subcommand_name() {
            Some("status") => crate::stakeholder_role::StakeholderAction::Read,
            _ => crate::stakeholder_role::StakeholderAction::Write,
        },
        per_write_auto_push: false,
        skip_role_restore_prompt: false,
        team_identity_write: false,
    },
    run: crate::cmdkit::Handler::Store(run_host),
};

#[cfg(test)]
#[path = "tests/story_3537_host_halt_tests.rs"]
mod story_3537_host_halt_tests;
