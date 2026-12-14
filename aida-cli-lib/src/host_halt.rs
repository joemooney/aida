//! The host halt record and its writers: `coordination/host-halts/<host>.toml`
//! halts one host and `coordination/host-halt-fleet.toml` every host. The
//! store is pinned once per invocation. An absent record is clear;
//! a present one halts, and one that cannot be read refuses (fail closed).
// trace:STORY-3537 | ai:claude

use crate::host_halt_args::{HostArgs, HostCommand};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::path::{Path, PathBuf};

/// Exit code of a launch refused because its host is halted.
pub(crate) const EXIT_CODE: i32 = 38;
const HOST_DIR: &str = "coordination/host-halts";
const FLEET: &str = "coordination/host-halt-fleet.toml";
const MAX_BYTES: u64 = 4096;
const ROSTER: (&str, u64) = ("registry/team.toml", 1 << 20); // trace:STORY-3537 | ai:claude

#[derive(Debug, Deserialize, Serialize)]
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

/// One resolved store, opened once: the directory handle every read, write
/// and authority check uses, and its canonical path. trace:STORY-3537 | ai:claude
pub(crate) struct Pinned {
    dir: File,
    path: PathBuf,
}

fn unreadable(path: &Path, e: &str) -> String {
    let path = path.display();
    format!("host halt state unreadable at {path}: {e}; launches refused")
}

/// The one reader, over the pinned store: `None` when clear, else why
/// launches are refused.
pub(crate) fn status(pin: &Pinned) -> Option<String> {
    let Some(host) = this_host() else {
        return Some(unreadable(&pin.path, "this host has no valid name"));
    };
    let host_rel = format!("{HOST_DIR}/{host}.toml");
    for (rel, stem) in [(host_rel.as_str(), Some(host.as_str())), (FLEET, None)] {
        match read_record(&pin.dir, rel, MAX_BYTES)
            .and_then(|raw| raw.map(|r| parse(&r, stem)).transpose())
        {
            Ok(None) => {}
            Ok(Some(record)) => return Some(message(&record)),
            Err(e) => return Some(unreadable(&pin.path.join(rel), &e)),
        }
    }
    None
}

fn this_host() -> Option<String> {
    sysinfo::System::host_name().and_then(|raw| valid_host(&raw))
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

/// Resolve `store` once. An empty or unrelated directory is no evidence of
/// clearance, so the store must hold a plain `objects/` directory.
// trace:STORY-3537 | ai:claude
#[cfg(unix)]
pub(crate) fn pin(store: &Path) -> Result<Pinned, String> {
    use rustix::fs::{openat, Mode, OFlags, CWD};
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY;
    let dir = openat(CWD, store, flags, Mode::empty())
        .map_err(|e| format!("the store is unavailable: {e}"))?;
    openat(&dir, "objects", flags | OFlags::NOFOLLOW, Mode::empty())
        .map_err(|_| "not a verified AIDA store (no objects directory)".to_string())?;
    // Shown and used to find the owning root; authority still compares the handle.
    let path = std::fs::canonicalize(store).map_err(|e| format!("the store moved: {e}"))?;
    let pinned = Pinned {
        dir: File::from(dir),
        path,
    };
    // trace:STORY-3537 | ai:claude
    pinned
        .is_at(&pinned.path)
        .then_some(pinned)
        .ok_or_else(|| "the store moved".into())
}

#[cfg(not(unix))]
pub(crate) fn pin(_: &Path) -> Result<Pinned, String> {
    Err("no safe reader on this platform".into())
}

impl Pinned {
    /// Is `path`, links followed, this very directory?
    #[cfg(unix)]
    fn is_at(&self, path: &Path) -> bool {
        match (rustix::fs::fstat(&self.dir), rustix::fs::stat(path)) {
            (Ok(a), Ok(b)) => (a.st_dev, a.st_ino) == (b.st_dev, b.st_ino),
            _ => false,
        }
    }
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

/// The record at `rel` under `root`: `Ok(None)` only when a component is absent inside
/// a directory opened without following links; a link, FIFO or other non-file errs.
#[cfg(unix)]
fn read_record(root: &File, rel: &str, max: u64) -> Result<Option<Vec<u8>>, String> {
    use rustix::fs::{fstat, openat, FileType, Mode, OFlags};
    use rustix::io::Errno;
    use std::io::Read;
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let (dirs, name) = rel.rsplit_once('/').unwrap_or(("", rel));
    let Some(dir) = walk(root, dirs, false)? else {
        return Ok(None);
    };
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
        .take(max + 1)
        .read_to_end(&mut raw)
        .map_err(|e| e.to_string())?;
    if raw.len() as u64 > max {
        return Err(format!("larger than {max} bytes"));
    }
    Ok(Some(raw))
}

/// Open `dirs` under `root` one component at a time, never following a link.
/// `create` makes a missing component; otherwise a missing one is `None`.
// trace:STORY-3537 | ai:claude
#[cfg(unix)]
fn walk(root: &File, dirs: &str, create: bool) -> Result<Option<File>, String> {
    use rustix::fs::{mkdirat, openat, Mode, OFlags};
    use rustix::io::Errno;
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW;
    let mut dir = root.try_clone().map_err(|e| e.to_string())?;
    for part in dirs.split('/').filter(|p| !p.is_empty()) {
        let mut opened = openat(&dir, part, flags, Mode::empty());
        if create && matches!(opened, Err(Errno::NOENT)) {
            let _ = mkdirat(&dir, part, Mode::from_raw_mode(0o755));
            opened = openat(&dir, part, flags, Mode::empty());
        }
        dir = match opened {
            Ok(fd) => File::from(fd),
            Err(Errno::NOENT) => return Ok(None),
            Err(e) => return Err(format!("{part} is not a plain directory: {e}")),
        };
    }
    Ok(Some(dir))
}

/// Without descriptor-relative reads, halt state is never trusted.
#[cfg(not(unix))]
fn read_record(_: &File, _: &str, _: u64) -> Result<Option<Vec<u8>>, String> {
    Err("no safe reader on this platform".into())
}

/// Authorize `control` against the authority root that owns the pinned
/// store: the project whose configured store is this very directory. A
/// grant valid only for another root (the invoking checkout, say) is refused
/// here, before anything is written. An advisor must also be listed in the
/// roster read through the pinned handle, and may never resume the fleet
/// (human operator only). trace:STORY-3537 | ai:claude
#[cfg(unix)]
fn authorize(pin: &Pinned, control: &str, fleet_clear: bool) -> Result<String> {
    let owns = |root: &Path| {
        aida_core::store_locate::locate_distributed_store_from(root).is_ok_and(|s| pin.is_at(&s))
    };
    let shown = pin.path.display();
    let root = (pin.path.parent())
        .filter(|root| owns(root))
        .with_context(|| format!("{control}: no project owns the store at {shown}; refused"))?;
    let (actor, grant) = crate::review_watch::control_caller(root, control)?;
    if let Some(grant) = grant {
        let fleet = "resuming every host is for a human operator only";
        anyhow::ensure!(!fleet_clear, "{control} --all: {fleet}; refused");
        let roster = read_record(&pin.dir, ROSTER.0, ROSTER.1).ok().flatten();
        let roster = roster.and_then(|raw| String::from_utf8(raw).ok());
        let roster = roster.and_then(|t| toml::from_str::<aida_core::team::TeamRoster>(&t).ok());
        let seats = roster.and_then(|r| r.seats_for(&grant.principal));
        let canon = aida_core::team::canonical_role;
        let listed = seats.is_some_and(|s| s.iter().any(|seat| canon(seat) == grant.seat));
        let unlisted = "the pinned store's roster does not list this advisor";
        anyhow::ensure!(listed, "{control}: {unlisted}; refused");
    }
    anyhow::ensure!(owns(root), "{control}: the store changed; refused");
    Ok(actor)
}

/// Write `name` in `dir`: a temporary file, fsync, then rename inside `dir`.
/// An existing entry that is not a regular file (a link) is never replaced.
// trace:STORY-3537 | ai:claude
#[cfg(unix)]
fn write_in(dir: &File, name: &str, text: &str) -> Result<()> {
    use rustix::fs::{fsync, openat, renameat, statat, unlinkat, AtFlags, FileType, Mode, OFlags};
    use std::io::Write;
    match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile => {
            anyhow::bail!("{name} in the store is not a regular file; refused")
        }
        Ok(_) | Err(rustix::io::Errno::NOENT) => {}
        Err(e) => anyhow::bail!("cannot inspect {name}: {e}"),
    }
    let tmp = format!(".{name}.{}.tmp", std::process::id());
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut file = File::from(openat(dir, &tmp, flags, Mode::from_raw_mode(0o644))?);
    let written = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all());
    let written = written.and_then(|()| Ok(renameat(dir, &tmp, dir, name)?));
    if written.is_err() {
        let _ = unlinkat(dir, &tmp, AtFlags::empty());
    }
    written?;
    Ok(fsync(dir)?)
}

/// Halt (`reason` set) or clear this host (`all` = the fleet), through the
/// pinned store. A clear never removes a record it cannot read (AC5:
/// resuming is explicit; fail closed).
// trace:STORY-3537 | ai:claude
#[cfg(unix)]
pub(crate) fn change(pin: &Pinned, all: bool, reason: Option<&str>) -> Result<String> {
    let control = ["aida host clear", "aida host halt"][usize::from(reason.is_some())];
    let host = (!all)
        .then(|| this_host().context("this host has no valid name; refused"))
        .transpose()?;
    // The temporary file and every check sit under the store writer lock, so a
    // concurrent push never stages a half-written entry. trace:STORY-3537 | ai:claude
    aida_core::db::with_store_write_lock(&pin.path, || locked(pin, host, reason, control))
}

#[cfg(unix)]
fn locked(
    pin: &Pinned,
    host: Option<String>,
    reason: Option<&str>,
    control: &str,
) -> Result<String> {
    let all = host.is_none();
    let actor = authorize(pin, control, all && reason.is_none())?;
    let (rel, who) = match &host {
        Some(h) => (format!("{HOST_DIR}/{h}.toml"), format!("host {h}")),
        None => (FLEET.to_string(), "all hosts".to_string()),
    };
    let (dirs, name) = rel.rsplit_once('/').context("no directory")?;
    let dir = walk(&pin.dir, dirs, reason.is_some()).map_err(anyhow::Error::msg)?;
    let path = pin.path.join(&rel);
    if let Some(reason) = reason {
        let (scope, started_at) = (if all { "fleet" } else { "host" }.into(), Utc::now());
        let reason = reason.trim().into();
        let record = HaltRecord {
            version: 1,
            scope,
            host,
            actor,
            reason,
            started_at,
        };
        let text = toml::to_string(&record)?;
        parse(text.as_bytes(), record.host.as_deref()).map_err(anyhow::Error::msg)?;
        let dir = dir.context("the halt directory was not created")?;
        write_in(&dir, name, &text)?;
        let done = message(&record);
        return Ok(format!("{done}; recorded at {}", path.display()));
    }
    let Some(dir) = dir else {
        return Ok(format!("{who} is not halted"));
    };
    match read_record(&dir, name, MAX_BYTES)
        .and_then(|r| r.map(|r| parse(&r, host.as_deref())).transpose())
    {
        Ok(None) => return Ok(format!("{who} is not halted")),
        Ok(Some(_)) => {}
        Err(e) => {
            let why = unreadable(&path, &e);
            let fix = "it is never cleared unread: inspect it, then repair or remove it by hand";
            return Err(HostHalted(format!("{why}; {who} stays halted ({fix})")).into());
        }
    }
    rustix::fs::unlinkat(&dir, name, rustix::fs::AtFlags::empty())
        .with_context(|| format!("cannot remove {}; {who} stays halted", path.display()))?;
    rustix::fs::fsync(&dir)?;
    Ok(format!("cleared the halt on {who} (by {actor})"))
}

#[cfg(not(unix))]
pub(crate) fn change(_: &Pinned, _: bool, _: Option<&str>) -> Result<String> {
    anyhow::bail!("no safe writer on this platform")
}

/// The early, storeless call continues to the resolved-store call, which
/// pins that store once for everything this invocation reads and writes.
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
    // trace:STORY-3537 | ai:claude
    let pinned = pin(store_path).map_err(|e| unreadable(store_path, &e));
    let (all, reason) = match args.inner {
        HostCommand::Status { check } => {
            match (pinned.map_or_else(Some, |p| status(&p)), check) {
                (Some(why), true) => return Err(HostHalted(why).into()),
                (Some(why), false) => println!("HALTED: {why}"),
                (None, _) => println!("not halted: agent launches on this host may run"),
            }
            return Ok(Flow::Return);
        }
        HostCommand::Halt { all, reason } => (all, Some(reason)),
        HostCommand::Clear { all } => (all, None),
    };
    let pinned = pinned.map_err(HostHalted)?;
    println!("{}", change(&pinned, all, reason.as_deref())?);
    Ok(Flow::Return)
}

pub(crate) static HOST: crate::cmdkit::CommandReg = crate::cmdkit::CommandReg {
    name: "host",
    help_after: "history",
    command: <HostArgs as clap::CommandFactory>::command,
    policy: |matches| crate::cmdkit::CmdPolicy {
        stakeholder: match matches.subcommand_name() {
            Some("halt" | "clear") => crate::stakeholder_role::StakeholderAction::Write,
            _ => crate::stakeholder_role::StakeholderAction::Read,
        },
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

    /// The writer's must-fail cases through `change` with a real advisor
    /// grant: a grant for another store's root writes nothing; a linked
    /// component or record is refused and the outside file is unchanged; a
    /// malformed record is never cleared; and a store link swapped after the
    /// pin still reads and writes the pinned store. trace:STORY-3537 | ai:claude
    #[cfg(unix)]
    #[test]
    fn host_halt_change_is_confined_authorized_and_pinned() {
        use super::{change, pin, status};
        use std::{fs, os::unix::fs::symlink};
        if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (a, b, home) = (root.join("a"), root.join("b"), root.join("home"));
        let (sa, sb) = (a.join(".aida-store"), b.join(".aida-store"));
        fs::create_dir_all(sb.join("objects")).unwrap();
        fs::create_dir_all(b.join(".aida")).unwrap();
        let config = "store_path = '.aida-store'\n";
        fs::write(b.join(".aida/config.toml"), config).unwrap();
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&home).unwrap();
        let home = Some(home.to_str().unwrap());
        let unset = "AIDA_AGENT_NAME AIDA_AGENT_TYPE AIDA_SESSION_ID AIDA_HEADLESS".split(' ');
        let mut pins = vec![("HOME", home), ("AIDA_HOME", home)];
        pins.extend(unset.map(|key| (key, None)));
        // The advisor grant's roster lives in A's store only. Minted again
        // under the pinned home, where the grant check reads it.
        let mut env =
            crate::test_env::AmbientGuard::hermetic_with_seat_and(&a, "advisor", &[], &pins);
        let user = crate::test_env::HERMETIC_TEST_USER;
        let grant =
            crate::gate::seat_authority::test_support::mint_grant_for(&a, user, "advisor", &[]);
        env.set_key(crate::gate::seat_authority::GRANT_ENV, &grant);
        let fleet = |s: &std::path::Path| s.join("coordination/host-halt-fleet.toml");

        // A grant for A's root, used on B's store: refused, nothing written.
        let err = change(&pin(&sb).unwrap(), true, Some("x")).unwrap_err();
        assert!(
            format!("{err:#}").contains("requires an advisor grant"),
            "{err:#}"
        );
        assert!(!sb.join("coordination").exists());

        let outside = root.join("outside");
        fs::create_dir(&outside).unwrap();
        let external = outside.join("host-halt-fleet.toml");
        fs::write(&external, "external").unwrap();
        let _ = fs::remove_dir_all(sa.join("coordination"));
        symlink(&outside, sa.join("coordination")).unwrap();
        let refused = |want: &str| {
            let err = change(&pin(&sa).unwrap(), true, Some("x")).unwrap_err();
            assert!(format!("{err:#}").contains(want), "{err:#}");
        };
        refused("coordination is not a plain directory");
        fs::remove_file(sa.join("coordination")).unwrap();
        fs::create_dir(sa.join("coordination")).unwrap();
        symlink(&external, fleet(&sa)).unwrap();
        refused("host-halt-fleet.toml in the store is not a regular file");
        assert_eq!(fs::read_to_string(&external).unwrap(), "external");
        fs::remove_file(fleet(&sa)).unwrap();

        let host = super::this_host().expect("a valid host name"); // trace:STORY-3537 | ai:claude
        let mine = sa.join(format!("coordination/host-halts/{host}.toml"));
        fs::create_dir_all(mine.parent().unwrap()).unwrap();
        fs::write(&mine, "version = 1\nscope = 'host'\n").unwrap();
        let err = change(&pin(&sa).unwrap(), false, None).unwrap_err();
        assert!(err.is::<super::HostHalted>(), "{err:#}");
        assert!(err.to_string().contains("stays halted") && mine.is_file());
        fs::remove_file(&mine).unwrap();

        let link = root.join("store-link");
        symlink(&sa, &link).unwrap();
        let pinned = pin(&link).unwrap();
        fs::remove_file(&link).unwrap();
        symlink(&sb, &link).unwrap();
        change(&pinned, true, Some("incident 42")).unwrap();
        assert!(fleet(&sa).is_file() && !fleet(&sb).exists());
        assert!(status(&pinned).unwrap().contains("incident 42"));
        assert_eq!(status(&pin(&link).unwrap()), None);

        // trace:STORY-3537 | ai:claude
        // Bare halt and clear route to this host's record; the fleet record is a control.
        let has = |out: anyhow::Result<String>, want: &str| {
            let text = out.unwrap_or_else(|e| format!("refused: {e:#}"));
            assert!(text.contains(want), "{want:?} not in {text}");
        };
        let (h, clear) = (
            format!("host {host} halted"),
            format!("cleared the halt on host {host}"),
        );
        has(change(&pinned, false, Some("drill 8")), &h);
        assert!(fs::read_to_string(&mine).unwrap().contains("host = "));
        let fleet_text = fs::read_to_string(fleet(&sa)).unwrap();
        assert!(status(&pinned).unwrap().starts_with(&h));
        has(change(&pinned, false, None), &clear);
        assert!(!mine.exists() && fs::read_to_string(fleet(&sa)).unwrap() == fleet_text);

        // An advisor never resumes the fleet: a human operator only.
        has(
            change(&pinned, true, None),
            "refused: aida host clear --all: resuming",
        );
        assert!(status(&pinned).unwrap().contains("incident 42"));
        fs::remove_file(fleet(&sa)).unwrap();

        // The roster is read through the pinned handle: one that resolves
        // only by following a link is refused, nothing written.
        let team = sa.join("registry/team.toml");
        fs::rename(&team, outside.join("team.toml")).unwrap();
        symlink(outside.join("team.toml"), &team).unwrap();
        has(
            change(&pinned, false, Some("x")),
            "the pinned store's roster",
        );
        assert!(!mine.exists());
        fs::remove_file(&team).unwrap();
        fs::rename(outside.join("team.toml"), &team).unwrap();

        // Every write waits for the shared store writer lock.
        env.set_key("AIDA_STORE_LOCK_TIMEOUT_SECS", "1");
        let (held, release) = (std::sync::mpsc::channel(), std::sync::mpsc::channel::<()>());
        let store = sa.clone();
        let holder = std::thread::spawn(move || {
            aida_core::db::with_store_write_lock(&store, || {
                held.0.send(()).unwrap();
                Ok(release.1.recv().ok())
            })
        });
        held.1.recv().unwrap();
        assert!(change(&pinned, false, Some("x")).is_err() && !mine.exists());
        release.0.send(()).unwrap();
        holder.join().unwrap().unwrap();
        change(&pinned, false, Some("x")).unwrap();
        assert!(mine.is_file());
    }
}
