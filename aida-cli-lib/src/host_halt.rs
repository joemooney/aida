//! The host halt record, read only: `coordination/host-halts/<host>.toml`
//! halts one host and `coordination/host-halt-fleet.toml` every host. The
//! reader takes the store its caller resolved. An absent record is clear;
//! a present one halts, and one that cannot be read refuses (fail closed).
// trace:STORY-3537 | ai:claude

use crate::host_halt_args::{HostArgs, HostCommand};
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use std::path::Path;

/// Exit code of a launch refused because its host is halted.
pub(crate) const EXIT_CODE: i32 = 38;
const HOST_DIR: &str = "coordination/host-halts";
const FLEET: &str = "coordination/host-halt-fleet.toml";
const MAX_BYTES: u64 = 4096;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HaltRecord {
    version: u32,
    scope: String,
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

/// The one reader: `None` when clear, else why launches are refused.
pub(crate) fn status(store: &Path) -> Option<String> {
    let unreadable = |path: &Path, e: &str| {
        let path = path.display();
        Some(format!(
            "host halt state unreadable at {path}: {e}; launches refused"
        ))
    };
    // An empty or unrelated directory is no evidence of clearance. trace:STORY-3537 | ai:claude
    if let Err(e) = verify_store(store) {
        return unreadable(store, &e);
    }
    let Some(host) = sysinfo::System::host_name().and_then(|raw| valid_host(&raw)) else {
        return unreadable(&store.join(HOST_DIR), "this host has no valid name");
    };
    let host_rel = format!("{HOST_DIR}/{host}.toml");
    for (rel, stem) in [(host_rel.as_str(), Some(host.as_str())), (FLEET, None)] {
        match read_record(store, rel).and_then(|raw| raw.map(|r| parse(&r, stem)).transpose()) {
            Ok(None) => {}
            Ok(Some(record)) => return Some(message(&record)),
            Err(e) => return unreadable(&store.join(rel), &e),
        }
    }
    None
}

/// The OS host name, lowercased, when it is a safe file stem.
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
    let record: HaltRecord = toml::from_str(text).map_err(|e| toml_error(text, &e))?;
    let scope_ok = match stem {
        Some(stem) => record.scope == "host" && record.host.as_deref() == Some(stem),
        None => record.scope == "fleet" && record.host.is_none(),
    };
    let text_ok = |s: &str, max: usize| {
        !s.trim().is_empty() && s.len() <= max && !s.chars().any(char::is_control)
    };
    if record.version != 1 || !scope_ok {
        Err("unsupported version, or scope or host does not match the file".into())
    } else if !text_ok(&record.actor, 256) || !text_ok(&record.reason, 512) {
        Err("actor or reason is empty, too long or has control characters".into())
    } else {
        Ok(record)
    }
}

/// A typed parse error with its location. toml's Display echoes the record's
/// source line verbatim, so only the bounded, escaped message is rendered.
// trace:STORY-3537 | ai:claude
fn toml_error(text: &str, e: &toml::de::Error) -> String {
    let at = e.span().map_or(String::new(), |span| {
        let before = text.get(..span.start).unwrap_or(text);
        let line = before.matches('\n').count() + 1;
        let col = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
        format!(" at line {line} column {col}")
    });
    let msg: String = e
        .message()
        .chars()
        .flat_map(char::escape_default)
        .take(160)
        .collect();
    format!("malformed TOML{at}: {msg}")
}

/// The store must look like an AIDA store (a plain `objects/` directory).
// trace:STORY-3537 | ai:claude
#[cfg(unix)]
fn verify_store(store: &Path) -> Result<(), String> {
    use rustix::fs::{openat, Mode, OFlags, CWD};
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY;
    let dir = openat(CWD, store, flags, Mode::empty())
        .map_err(|e| format!("the store is unavailable: {e}"))?;
    openat(&dir, "objects", flags | OFlags::NOFOLLOW, Mode::empty())
        .map(drop)
        .map_err(|_| "not a verified AIDA store (no objects directory)".into())
}

#[cfg(not(unix))]
fn verify_store(_: &Path) -> Result<(), String> {
    Err("no safe reader on this platform".into())
}

fn message(record: &HaltRecord) -> String {
    let who = record
        .host
        .as_ref()
        .map_or("all hosts".into(), |h| format!("host {h}"));
    let since = record
        .started_at
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let (actor, reason) = (&record.actor, &record.reason);
    format!("{who} halted by {actor} since {since}: {reason}; launches refused")
}

/// The record at `rel` under `store`: `Ok(None)` only when a component is absent inside
/// a directory opened without following links; a link, FIFO or other non-file errs.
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
    let mode = fstat(&fd).map_err(|e| e.to_string())?.st_mode;
    if FileType::from_raw_mode(mode) != FileType::RegularFile {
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

/// Without descriptor-relative reads, halt state is never trusted.
#[cfg(not(unix))]
fn read_record(_: &Path, _: &str) -> Result<Option<Vec<u8>>, String> {
    Err("no safe reader on this platform".into())
}

/// The early, storeless call continues to the resolved-store call.
fn run_host(
    matches: &clap::ArgMatches,
    ctx: &crate::cmdkit::DispatchCtx,
) -> Result<crate::cmdkit::Flow> {
    use crate::cmdkit::{Flow, StoreCtx};
    let args = <HostArgs as clap::FromArgMatches>::from_arg_matches(matches)?;
    let store_path = match &ctx.store {
        None => return Ok(Flow::Continue),
        Some(StoreCtx::Git { store_path, .. } | StoreCtx::Distributed { store_path, .. }) => {
            *store_path
        }
        Some(StoreCtx::Legacy { .. }) => anyhow::bail!("aida host needs the git-canonical store"),
    };
    let HostCommand::Status { check } = args.inner;
    match (status(store_path), check) {
        (Some(why), true) => return Err(HostHalted(why).into()),
        (Some(why), false) => println!("HALTED: {why}"),
        (None, _) => println!("not halted: agent launches on this host may run"),
    }
    Ok(Flow::Return)
}

pub(crate) static HOST: crate::cmdkit::CommandReg = crate::cmdkit::CommandReg {
    name: "host",
    help_after: "history",
    command: <HostArgs as clap::CommandFactory>::command,
    policy: |_| crate::cmdkit::CmdPolicy {
        stakeholder: crate::stakeholder_role::StakeholderAction::Read,
        per_write_auto_push: false,
        skip_role_restore_prompt: false,
        team_identity_write: false,
    },
    run: crate::cmdkit::Handler::Store(run_host),
};

#[cfg(test)]
mod story_3537_host_halt_tests {
    #[test]
    fn host_halt_parse_refuses_another_host_scope_or_field() {
        let tail = "actor = 'a'\nreason = 'r'\nstarted_at = '2026-12-14T00:00:00Z'";
        let parse = |head: &str, stem| super::parse(format!("{head}\n{tail}").as_bytes(), stem);
        assert!(parse("version = 1\nscope = 'host'\nhost = 'dell1'", Some("dell1")).is_ok());
        assert!(parse("version = 1\nscope = 'host'\nhost = 'imac'", Some("dell1")).is_err());
        assert!(parse("version = 1\nscope = 'fleet'\nhost = 'dell1'", None).is_err());
        assert!(parse("version = 1\nscope = 'fleet'\nextra = 1", None).is_err());
        assert_eq!(super::valid_host(" Dell1 ").as_deref(), Some("dell1"));
        assert!(super::valid_host("../x").is_none() && super::valid_host("").is_none());
    }

    // trace:STORY-3537 | ai:claude
    #[test]
    fn host_halt_parse_error_escapes_control_bytes_and_names_the_line() {
        let raw = "version = 1\nscope = '\u{1b}]0;x\u{7}\u{1b}[2J'\n\"\u{1b}[31m\" = 1\n";
        let err = super::parse(raw.as_bytes(), None).unwrap_err();
        assert!(err.starts_with("malformed TOML at line 2"), "{err}");
        assert!(!err.chars().any(char::is_control), "{err:?}");
        let err = super::parse(b"version = 1\n\"\x1b[31m\" = 1\n", None).unwrap_err();
        assert!(
            !err.chars().any(char::is_control) && err.len() < 220,
            "{err:?}"
        );
    }
}
