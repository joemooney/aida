//! Host/fleet HALT record (`coordination/host-halts/<host>.json` in the store)
//! and the check launchers run before each launch. An unreadable or corrupt
//! record blocks launches; an expired one lets them resume, with a notice.
// trace:STORY-HOME-909 | ai:claude

use anyhow::{bail, ensure, Context, Result};
use chrono::{DateTime, Utc};
use std::path::{Path, PathBuf};

#[path = "host_halt_args.rs"]
mod host_halt_args;
pub(crate) use host_halt_args::*;

/// Which record: one host, or the fleet (`--all`). A machine literally named
/// `all` is a host like any other.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Target {
    Host(String),
    Fleet,
}

impl Target {
    /// A lowercased host name that is safe as a record file name.
    pub(crate) fn host(raw: &str) -> Result<Self> {
        let h = raw.trim().to_ascii_lowercase();
        let ok = h
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
        ensure!(
            !h.is_empty() && ok && !h.starts_with(['.', '_']),
            "invalid host name {raw:?}"
        );
        Ok(Self::Host(h))
    }
    /// The `aida host resume` operand that lifts this record.
    fn arg(&self) -> &str {
        match self {
            Self::Host(h) => h,
            Self::Fleet => "--all",
        }
    }
    fn path(&self, store: &Path) -> PathBuf {
        let stem = match self {
            Self::Host(h) => h,
            Self::Fleet => "_all",
        };
        halts_dir(store).join(format!("{stem}.json"))
    }
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Host(h) => write!(f, "host {h}"),
            Self::Fleet => f.write_str("every host"),
        }
    }
}

/// `host` is `None` on the fleet record.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HaltRecord {
    pub host: Option<String>,
    pub who: String,
    pub reason: String,
    pub at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
}

fn halts_dir(store: &Path) -> PathBuf {
    store.join("coordination/host-halts")
}

/// `Ok(None)` only for a record genuinely absent from real directories. A
/// link, a FIFO or other special file, an oversized file, or a record that
/// parses but is not a valid halt for `target` is `Err` (never read through,
/// never blocked on).
fn read_record(store: &Path, target: &Target) -> Result<Option<HaltRecord>, String> {
    use std::io::ErrorKind::NotFound;
    for dir in [store.join("coordination"), halts_dir(store)] {
        match std::fs::symlink_metadata(&dir) {
            Err(e) if e.kind() == NotFound => return Ok(None),
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => return Err(format!("{} is not a directory", dir.display())),
            Err(e) => return Err(e.to_string()),
        }
    }
    let read = aida_core::seat_clone_detect::read_regular_file_result(&target.path(store));
    let text = match read {
        Err(e) if e.kind() == NotFound => return Ok(None),
        other => other.map_err(|e| format!("not a readable regular file: {e}"))?,
    };
    let rec: HaltRecord = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let named = match target {
        Target::Host(h) => Some(h.as_str()),
        Target::Fleet => None,
    };
    if rec.host.as_deref() != named {
        return Err(format!("it names {:?}, not {target}", rec.host));
    }
    if rec.who.trim().is_empty() || rec.reason.trim().is_empty() {
        return Err("it has an empty who or reason".into());
    }
    if rec.expires_at.is_some_and(|exp| exp <= rec.at) {
        return Err("it expires before it starts".into());
    }
    Ok(Some(rec))
}

/// May launches on `host` proceed? `Err` is the refusal; `Ok` carries
/// notices for expired halts, which no longer block.
pub(crate) fn check(
    store: &Path,
    host: &Target,
    now: DateTime<Utc>,
) -> Result<Vec<String>, String> {
    let mut notices = Vec::new();
    for target in [&Target::Fleet, host] {
        let resume = format!("`aida host resume {}`", target.arg());
        let rec = read_record(store, target).map_err(|e| {
            format!(
                "{host}: halt record {} is unreadable ({e}); launches stay blocked until it is fixed or {resume} removes it",
                target.path(store).display()
            )
        })?;
        match rec {
            None => {}
            Some(rec) => match rec.expires_at {
                Some(exp) if exp <= now => notices.push(format!(
                    "NOTICE: the halt on {target} by {} ({}) expired at {exp}; launches have resumed. Clear it with {resume}.",
                    rec.who, rec.reason
                )),
                _ => return Err(format!(
                    "{host} halted by {}: {} (lift it with {resume})",
                    rec.who, rec.reason
                )),
            },
        }
    }
    Ok(notices)
}

/// The store every writer and both launch checks use: `AIDA_STORE`, else the
/// project's configured `store_path`. `None` when the project has no store
/// (nothing can be halted); a configured store that is missing is an error.
fn store_root() -> Result<Option<PathBuf>> {
    use aida_core::store_locate::{locate_distributed_store_from as locate, StoreMiss};
    if let Some(store) = crate::store_sync::aida_store_override() {
        return Ok(Some(store));
    }
    let start = crate::store_sync::store_discovery_start().context("no working directory")?;
    match locate(&start) {
        Ok(store) => Ok(Some(store)),
        Err(StoreMiss::StoreMissing { config, .. }) => bail!(
            "the AIDA store named by {} is missing, so a host halt cannot be checked; launches stay blocked",
            config.display()
        ),
        Err(_) => Ok(None),
    }
}

#[cfg(test)]
type LateHook = Option<Box<dyn FnOnce()>>;
#[cfg(test)]
thread_local! {
    /// Fixture seam: the gate's store (the host is `testhost`) and a hook run
    /// once after the first gate passes, standing in for an operator halting
    /// during setup. Production has no override: `AIDA_HOST_OVERRIDE` is not read.
    pub(crate) static TEST_GATE: std::cell::RefCell<Option<(PathBuf, LateHook)>> =
        const { std::cell::RefCell::new(None) };
}

/// The store and this machine's own name, as the launch gate enforces them.
fn local() -> Result<Option<(PathBuf, Target)>> {
    #[cfg(test)]
    if let Some(store) = TEST_GATE.with(|g| g.borrow().as_ref().map(|g| g.0.clone())) {
        return Ok(Some((store, Target::Host("testhost".into()))));
    }
    let Some(store) = store_root()? else {
        return Ok(None);
    };
    let name = sysinfo::System::host_name().unwrap_or_default();
    let host = Target::host(&name).with_context(|| {
        "cannot determine this host's name, so a host halt cannot be checked; launches stay blocked"
    })?;
    Ok(Some((store, host)))
}

/// The launcher gate: refuse while this host is halted. `early` is the
/// pickup's first check and prints expiry notices (once); the recheck at the
/// spawn boundary is silent unless it refuses.
pub(crate) fn refuse_if_halted(early: bool) -> Result<()> {
    let Some((store, host)) = local()? else {
        return Ok(());
    };
    let notices = check(&store, &host, Utc::now()).map_err(anyhow::Error::msg)?;
    if early {
        notices.iter().for_each(|n| eprintln!("{n}"));
        #[cfg(test)]
        if let Some(hook) = TEST_GATE.with(|g| g.borrow_mut().as_mut().and_then(|g| g.1.take())) {
            hook();
        }
    }
    Ok(())
}

/// One record change through the store-write path: under the store write
/// lock, `authorize` names the actor, unmerged halt state is refused before
/// anything changes, and the change is staged and committed by the hardened
/// git helpers; the commit is then pushed. Every failure is an error, and a
/// retry publishes whatever an earlier failure left uncommitted or unpushed.
fn publish(
    store: &Path,
    target: &Target,
    verb: &str,
    authorize: impl FnOnce() -> Result<String>,
    apply: impl FnOnce(&Path, String) -> Result<bool>,
) -> Result<bool> {
    use aida_core::git_ops;
    let (changed, pushable) = aida_core::db::with_store_write_lock(store, || {
        let who = authorize()?;
        let (path, git) = (target.path(store), git_ops::is_git_repo(store));
        let rel = path.strip_prefix(store)?.to_string_lossy().into_owned();
        let query = |args: &[&str]| -> Result<bool> {
            let mut cmd = git_ops::host_git_command(store);
            let out = cmd.args(args).args(["--", &rel]).output()?;
            ensure!(out.status.success(), "git {args:?} failed in the store");
            Ok(!out.stdout.is_empty())
        };
        ensure!(
            !git || !query(&["ls-files", "--unmerged"])?,
            "the store holds unmerged halt state at {rel}; resolve it before changing the halt"
        );
        let mut changed = apply(&path, who)?;
        if !git {
            return Ok((changed, None));
        }
        if query(&["status", "--porcelain"])? {
            git_ops::add(store, &[&rel])?;
            let message = format!("aida host {verb} {}", target.arg());
            git_ops::commit_paths(store, &message, &[&rel])?;
            changed = true;
        }
        let head = (git_ops::head_sha(store)?, git_ops::current_branch(store)?);
        Ok((
            changed,
            git_ops::has_remote(store, "origin").then_some(head),
        ))
    })?;
    if let Some((sha, branch)) = pushable {
        let pushed = aida_core::git_ops::push_exact(store, "origin", &sha, &branch)
            .context("the change is committed locally but was not pushed; rerun to retry")?;
        ensure!(
            pushed,
            "the change is committed locally but the push was rejected; run `aida pull`, then rerun"
        );
    }
    Ok(changed)
}

pub(crate) fn halt(
    store: &Path,
    target: &Target,
    reason: &str,
    (at, expires_at): (DateTime<Utc>, Option<DateTime<Utc>>),
    authorize: impl FnOnce() -> Result<String>,
) -> Result<()> {
    ensure!(!reason.trim().is_empty(), "--reason must not be empty");
    publish(store, target, "halt", authorize, |path, who| {
        let host = match target {
            Target::Host(h) => Some(h.clone()),
            Target::Fleet => None,
        };
        let reason = reason.trim().into();
        let rec = serde_json::to_vec_pretty(&HaltRecord {
            host,
            who,
            reason,
            at,
            expires_at,
        })?;
        std::fs::create_dir_all(halts_dir(store))?;
        aida_core::write_atomic(path, rec)
            .with_context(|| format!("could not write {}", path.display()))?;
        Ok(true)
    })
    .map(drop)
}

/// Remove a halt record, corrupt or not. Returns whether one was lifted.
pub(crate) fn resume(
    store: &Path,
    target: &Target,
    authorize: impl FnOnce() -> Result<String>,
) -> Result<bool> {
    publish(
        store,
        target,
        "resume",
        authorize,
        |path, _| match std::fs::remove_file(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            other => other
                .map(|()| true)
                .with_context(|| format!("could not remove {}", path.display())),
        },
    )
}

/// `--for`: a positive whole number with unit `s`, `m` or `h` (bare = minutes).
fn expiry(raw: &str, now: DateTime<Utc>) -> Result<DateTime<Utc>> {
    let raw = raw.trim();
    let digits = raw.trim_end_matches(|c: char| !c.is_ascii_digit());
    let unit = match &raw[digits.len()..] {
        "s" => 1,
        "m" | "" => 60,
        "h" => 3600,
        _ => bail!("invalid --for duration {raw:?} (use e.g. 90s, 45m, 2h)"),
    };
    let secs = digits.parse::<i64>().ok().and_then(|n| n.checked_mul(unit));
    secs.filter(|s| *s > 0)
        .and_then(chrono::Duration::try_seconds)
        .and_then(|d| now.checked_add_signed(d))
        .with_context(|| {
            format!("invalid --for duration {raw:?} (a positive time, e.g. 90s, 45m, 2h)")
        })
}

fn run(matches: &clap::ArgMatches, _ctx: &crate::cmdkit::DispatchCtx) -> Result<()> {
    let args = <HostArgs as clap::FromArgMatches>::from_arg_matches(matches)?;
    let store = store_root()?;
    let writable = || {
        store
            .clone()
            .context("no AIDA store here; a halt needs one")
    };
    // Clap requires exactly one of HOST and --all.
    let pick = |host: Option<String>| host.map_or(Ok(Target::Fleet), |h| Target::host(&h));
    let actor = |control: &'static str| {
        move || crate::review_watch::control_actor(&crate::find_main_worktree_root()?, control)
    };
    let now = Utc::now();
    match args.action {
        HostAction::Halt {
            host, reason, for_, ..
        } => {
            let target = pick(host)?;
            let expires_at = for_.map(|raw| expiry(&raw, now)).transpose()?;
            let times = (now, expires_at);
            halt(
                &writable()?,
                &target,
                &reason,
                times,
                actor("aida host halt"),
            )?;
            println!(
                "Launches halted on {target}. `aida host status` lists halts; `aida host resume {}` lifts this one.",
                target.arg()
            );
        }
        HostAction::Resume { host, .. } => {
            let target = pick(host)?;
            let lifted = resume(&writable()?, &target, actor("aida host resume"))?;
            let outcome = if lifted {
                "Halt lifted"
            } else {
                "No halt recorded"
            };
            println!("{outcome} on {target}.");
        }
        HostAction::Status { check: Some(host) } => {
            let gate = match (host.is_empty(), store) {
                (true, _) => local()?,
                (false, Some(store)) => Some((store, Target::host(&host)?)),
                (false, None) => None,
            };
            if let Some(refusal) = gate.and_then(|(s, h)| check(&s, &h, now).err()) {
                eprintln!("{refusal}");
                std::process::exit(10);
            }
        }
        HostAction::Status { check: None } => {
            let mut names = Vec::new();
            let dir = store.as_deref().map(halts_dir);
            match dir.as_deref().map(std::fs::read_dir) {
                None => {}
                Some(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {}
                Some(entries) => {
                    for entry in entries.context("cannot list halt records")? {
                        names.push(entry?.file_name().to_string_lossy().into_owned());
                    }
                }
            }
            names.sort();
            let mut shown = 0;
            for name in names {
                // Only the names the launch gate reads are halt records.
                let target = name.strip_suffix(".json").and_then(|stem| match stem {
                    "_all" => Some(Target::Fleet),
                    _ => Target::host(stem).ok().filter(|t| t.arg() == stem),
                });
                let (Some(target), Some(store)) = (target, store.as_deref()) else {
                    println!("{name}: ignored (not a halt record name; launches unaffected)");
                    continue;
                };
                let resume = format!("`aida host resume {}`", target.arg());
                let line = match read_record(store, &target) {
                    Ok(None) => continue,
                    Err(e) => format!("UNREADABLE ({e}); blocks launches until {resume}"),
                    Ok(Some(r)) => match r.expires_at {
                        Some(t) if t <= now => format!(
                            "EXPIRED at {t}, launches resumed (was by {}: {}); clear with {resume}",
                            r.who, r.reason
                        ),
                        until => format!(
                            "HALTED by {} at {} until {}: {}",
                            r.who,
                            r.at,
                            until.map_or("resumed".into(), |t| t.to_string()),
                            r.reason
                        ),
                    },
                };
                println!("{target}: {line}");
                shown += 1;
            }
            if shown == 0 {
                println!("No host is halted.");
            }
        }
    }
    Ok(())
}

// trace:STORY-HOME-909 | ai:claude
pub(crate) static HOST: crate::cmdkit::CommandReg = crate::cmdkit::CommandReg {
    name: "host",
    help_after: "presence",
    command: <HostArgs as clap::CommandFactory>::command,
    policy: |m| crate::cmdkit::CmdPolicy {
        stakeholder: match m.subcommand_name() {
            Some("status") => crate::stakeholder_role::StakeholderAction::Read,
            _ => crate::stakeholder_role::StakeholderAction::Write,
        },
        per_write_auto_push: false,
        skip_role_restore_prompt: true,
        team_identity_write: m.subcommand_name() != Some("status"),
    },
    run: crate::cmdkit::Handler::Early(run),
};

#[cfg(test)]
mod tests {
    use super::*;

    fn joe() -> Result<String> {
        Ok("joe".into())
    }
    fn host(name: &str) -> Target {
        Target::host(name).unwrap()
    }
    fn halt_for(store: &Path, target: &Target, reason: &str, hours: Option<i64>) -> Result<()> {
        let at = Utc::now() - chrono::Duration::hours(2);
        let times = (at, hours.map(|h| at + chrono::Duration::hours(h)));
        halt(store, target, reason, times, joe)
    }

    #[test]
    fn host_halt_blocks_with_named_message_and_resume_unblocks() {
        let dir = tempfile::tempdir().unwrap();
        let (store, now, dell1) = (dir.path(), Utc::now(), host("Dell1"));
        halt_for(store, &dell1, "incident recovery", None).unwrap();
        assert_eq!(
            check(store, &dell1, now).unwrap_err(),
            "host dell1 halted by joe: incident recovery (lift it with `aida host resume dell1`)"
        );
        assert!(check(store, &host("other"), now).unwrap().is_empty());
        assert!(resume(store, &dell1, joe).unwrap() && !resume(store, &dell1, joe).unwrap());
        assert!(check(store, &dell1, now).unwrap().is_empty());
        // A machine named `all` is a host; only --all is the fleet.
        halt_for(store, &host("all"), "one box", None).unwrap();
        assert!(check(store, &dell1, now).unwrap().is_empty());
        assert!(check(store, &host("all"), now).is_err());
        halt_for(store, &Target::Fleet, "fleet stop", Some(4)).unwrap();
        let refusal = check(store, &dell1, now).unwrap_err();
        assert!(
            refusal.contains("fleet stop") && refusal.contains("resume --all"),
            "{refusal}"
        );
        assert!(resume(store, &Target::Fleet, joe).unwrap());
        assert!(check(store, &dell1, now).unwrap().is_empty());
    }

    #[test]
    fn host_halt_expired_resumes_with_notice() {
        let dir = tempfile::tempdir().unwrap();
        halt_for(dir.path(), &host("dell1"), "maint", Some(1)).unwrap();
        let notices = check(dir.path(), &host("dell1"), Utc::now()).unwrap();
        assert!(
            notices.len() == 1 && notices[0].contains("expired"),
            "{notices:?}"
        );
        assert!(notices[0].contains("aida host resume dell1"), "{notices:?}");
    }

    /// A dangling link, a FIFO (never blocked on), a directory, a linked
    /// records directory and parseable-but-invalid records all block.
    #[test]
    fn host_halt_unreadable_or_invalid_record_blocks() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let (store, now, dell1) = (dir.path().to_path_buf(), Utc::now(), host("dell1"));
        let path = dell1.path(&store);
        let blocked = |what: &str| {
            let (store, dell1) = (store.clone(), dell1.clone());
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || tx.send(check(&store, &dell1, now)));
            let outcome = rx.recv_timeout(std::time::Duration::from_secs(10));
            let err = outcome
                .unwrap_or_else(|_| panic!("{what}: the check hung"))
                .unwrap_err();
            assert!(
                err.contains("unreadable") && err.contains("blocked"),
                "{what}: {err}"
            );
        };
        std::fs::create_dir_all(halts_dir(&store)).unwrap();
        symlink(store.join("nowhere"), &path).unwrap();
        blocked("dangling link");
        assert!(
            resume(&store, &dell1, joe).unwrap(),
            "resume removes a bad record"
        );
        let fifo = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: a valid NUL-terminated path in this test's TempDir.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        blocked("fifo");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        blocked("directory");
        std::fs::remove_dir(&path).unwrap();
        let old = "2020-01-01T00:00:00Z";
        for (what, body) in [
            ("not json", "{not json".to_string()),
            (
                "other host, expired",
                format!(
                    r#"{{"host":"x","who":"j","reason":"r","at":"{old}","expires_at":"2021-01-01T00:00:00Z"}}"#
                ),
            ),
            (
                "unknown field",
                format!(
                    r#"{{"host":"dell1","who":"j","reason":"r","at":"{old}","expires_at":null,"x":1}}"#
                ),
            ),
            (
                "bad timestamp",
                r#"{"host":"dell1","who":"j","reason":"r","at":"soon","expires_at":null}"#
                    .to_string(),
            ),
            (
                "expiry before start",
                format!(
                    r#"{{"host":"dell1","who":"j","reason":"r","at":"{old}","expires_at":"2019-01-01T00:00:00Z"}}"#
                ),
            ),
            (
                "empty who",
                format!(
                    r#"{{"host":"dell1","who":" ","reason":"r","at":"{old}","expires_at":null}}"#
                ),
            ),
            (
                "empty reason",
                format!(
                    r#"{{"host":"dell1","who":"j","reason":"","at":"{old}","expires_at":null}}"#
                ),
            ),
        ] {
            std::fs::write(&path, body).unwrap();
            blocked(what);
        }
        std::fs::remove_file(&path).unwrap();
        assert!(
            check(&store, &dell1, now).unwrap().is_empty(),
            "a real absence is clear"
        );
        // A link where the records directory belongs is not an absence.
        std::fs::remove_dir(halts_dir(&store)).unwrap();
        symlink(store.join("nowhere"), halts_dir(&store)).unwrap();
        blocked("linked records directory");
    }

    /// The record goes through the store-write path: committed in a git
    /// store, and a failed commit or an unauthorized caller is an error that
    /// a retry recovers from.
    #[test]
    fn host_halt_publishes_through_the_store_or_fails() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        std::fs::create_dir_all(&store).unwrap();
        let git = |args: &[&str]| {
            let mut cmd = crate::test_git::git_command();
            let out = cmd.current_dir(&store).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        git(&["init", "-q", "-b", "aida-store"]);
        git(&["config", "user.name", "t"]);
        git(&["config", "user.email", "t@t.t"]);
        git(&["commit", "-q", "--allow-empty", "-m", "init"]);
        let (dell1, now) = (host("dell1"), Utc::now());
        let denied = || bail!("requires an advisor grant");
        assert!(halt(&store, &dell1, "r", (now, None), denied).is_err());
        assert!(
            check(&store, &dell1, now).unwrap().is_empty(),
            "a refused caller wrote nothing"
        );
        halt_for(&store, &dell1, "incident", None).unwrap();
        assert!(git(&["log", "-1", "--format=%s"]).contains("aida host halt dell1"));
        assert!(git(&["status", "--porcelain"]).is_empty());
        // A commit that cannot be made is an error, not a success message.
        git(&["checkout", "-q", "--detach"]);
        assert!(resume(&store, &dell1, joe).is_err());
        assert!(check(&store, &dell1, now).is_err(), "the halt still holds");
        git(&["checkout", "-q", "aida-store"]);
        // An uncommitted removal left by a failed resume is published by the retry.
        std::fs::remove_file(dell1.path(&store)).unwrap();
        assert!(resume(&store, &dell1, joe).unwrap());
        assert!(git(&["log", "-1", "--format=%s"]).contains("aida host resume dell1"));
    }

    #[test]
    fn host_halt_for_duration_is_positive_and_bounded() {
        let now = Utc::now();
        assert_eq!(
            expiry("90s", now).unwrap(),
            now + chrono::Duration::seconds(90)
        );
        assert_eq!(
            expiry("2", now).unwrap(),
            now + chrono::Duration::minutes(2)
        );
        assert_eq!(expiry("2h", now).unwrap(), now + chrono::Duration::hours(2));
        for bad in [
            "0",
            "0m",
            "5sec",
            "3 hours",
            "h",
            "",
            "-5m",
            "9999999999999999h",
            "99999999999999h",
        ] {
            assert!(expiry(bad, now).is_err(), "{bad:?}");
        }
        assert!(Target::host("../x").is_err() && Target::host("_all").is_err());
        let dir = tempfile::tempdir().unwrap();
        assert!(halt_for(dir.path(), &host("h"), " ", None).is_err());
    }
}
