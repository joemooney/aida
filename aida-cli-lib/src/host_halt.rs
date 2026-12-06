//! Host/fleet HALT record (`coordination/host-halts/<host>.json` in the store)
//! and the check launchers run before each launch. An unreadable or corrupt
//! record blocks launches; an expired one lets them resume, with a notice.
// trace:STORY-HOME-909 | ai:claude

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use std::path::{Path, PathBuf};

#[path = "host_halt_args.rs"]
mod host_halt_args;
pub(crate) use host_halt_args::*;

/// `host` is a lowercased host name, or `all` for the all-hosts record.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct HaltRecord {
    pub host: String,
    pub who: String,
    pub reason: String,
    pub at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
}

fn halts_dir(store: &Path) -> PathBuf {
    store.join("coordination/host-halts")
}

/// Record path for a host (`all` = every host; stored as `_all.json`, so a
/// host name may not start with `_` or `.`).
fn record_path(store: &Path, host: &str) -> Result<PathBuf> {
    let h = host.trim().to_ascii_lowercase();
    let ok = h
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    if h.is_empty() || !ok || h.starts_with(['.', '_']) {
        bail!("invalid host name {host:?}");
    }
    let stem = if h == "all" { "_all" } else { &h };
    Ok(halts_dir(store).join(format!("{stem}.json")))
}

/// `Ok(None)` when absent; `Err` when unreadable or corrupt.
fn read_record(path: &Path) -> Result<Option<HaltRecord>, String> {
    match std::fs::read_to_string(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| e.to_string()),
    }
}

/// May launches on `host` proceed? `Err` is the refusal; `Ok` carries
/// notices for expired halts, which no longer block.
pub(crate) fn check(store: &Path, host: &str, now: DateTime<Utc>) -> Result<Vec<String>, String> {
    let host = host.trim().to_ascii_lowercase();
    // A hostname that is not a valid record name cannot carry its own halt.
    let paths = [
        record_path(store, "all").ok(),
        record_path(store, &host).ok(),
    ];
    let mut notices = Vec::new();
    for path in paths.into_iter().flatten() {
        let rec = match read_record(&path) {
            Ok(None) => continue,
            Ok(Some(rec)) => rec,
            Err(e) => return Err(format!(
                "host {host} halt record {} is unreadable ({e}); launches stay blocked until it is fixed or `aida host resume` removes it",
                path.display()
            )),
        };
        match rec.expires_at {
            Some(exp) if exp <= now => notices.push(format!(
                "NOTICE: the halt on {} by {} ({}) expired at {exp}; launches have resumed. Clear it with `aida host resume {}`.",
                rec.host, rec.who, rec.reason, if rec.host == "all" { "--all" } else { &rec.host }
            )),
            _ => return Err(format!("host {host} halted by {}: {}", rec.who, rec.reason)),
        }
    }
    Ok(notices)
}

fn store_root() -> Result<PathBuf> {
    Ok(crate::find_main_worktree_root()?.join(".aida-store"))
}

/// The launcher gate: refuse while this host is halted.
pub(crate) fn refuse_if_halted() -> Result<()> {
    let host = crate::coordination::hostname();
    let notices = check(&store_root()?, &host, Utc::now()).map_err(anyhow::Error::msg)?;
    notices.iter().for_each(|n| eprintln!("{n}"));
    Ok(())
}

/// Commit the change on the store branch so a store sync carries it to other
/// hosts; local launchers read the file immediately either way.
fn commit_store(store: &Path, path: &Path, message: &str) {
    if !store.join(".git").exists() {
        return; // not a store checkout of its own (e.g. a test fixture)
    }
    let rel = path.strip_prefix(store).unwrap_or(path).to_string_lossy();
    let git = std::process::Command::new("git")
        .current_dir(store)
        .args(["add", "-A", "--", &rel])
        .status();
    let result = match git {
        Ok(s) if s.success() => {
            aida_core::git_ops::commit_paths(store, message, &[&rel]).map_err(|e| e.to_string())
        }
        other => Err(format!("git add: {other:?}")),
    };
    if let Err(e) = result {
        eprintln!("warning: halt record not committed to the store ({e}); other hosts will not see it until it is");
    }
}

pub(crate) fn halt(store: &Path, rec: &HaltRecord) -> Result<()> {
    if !store.is_dir() {
        bail!("no AIDA store at {}; cannot record a halt", store.display());
    }
    if rec.reason.trim().is_empty() {
        bail!("--reason must not be empty");
    }
    let path = record_path(store, &rec.host)?;
    std::fs::create_dir_all(halts_dir(store))?;
    aida_core::write_atomic(&path, serde_json::to_vec_pretty(rec)?)
        .with_context(|| format!("could not write {}", path.display()))?;
    commit_store(store, &path, &format!("aida host halt {}", rec.host));
    Ok(())
}

/// Remove a halt record, corrupt or not. Returns whether one existed.
pub(crate) fn resume(store: &Path, host: &str) -> Result<bool> {
    let path = record_path(store, host)?;
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        other => other.with_context(|| format!("could not remove {}", path.display()))?,
    }
    commit_store(store, &path, &format!("aida host resume {host}"));
    Ok(true)
}

fn run(matches: &clap::ArgMatches, _ctx: &crate::cmdkit::DispatchCtx) -> Result<()> {
    let args = <HostArgs as clap::FromArgMatches>::from_arg_matches(matches)?;
    let store = store_root()?;
    match args.action {
        HostAction::Halt {
            host, reason, for_, ..
        } => {
            let now = Utc::now();
            let expires_at = match for_ {
                None => None,
                Some(raw) => {
                    let d = crate::drain_caps::parse_duration(&raw);
                    Some(now + chrono::Duration::from_std(d.context("invalid --for duration")?)?)
                }
            };
            let host = host.map_or("all".into(), |h| h.trim().to_ascii_lowercase());
            let who = crate::current_user_id(None);
            halt(
                &store,
                &HaltRecord {
                    host,
                    who,
                    reason: reason.trim().into(),
                    at: now,
                    expires_at,
                },
            )?;
            println!(
                "Launches halted. `aida host status` lists halts; `aida host resume` lifts one."
            );
        }
        HostAction::Resume { host, .. } => {
            let host = host.unwrap_or_else(|| "all".into());
            let existed = resume(&store, &host)?;
            println!(
                "{}",
                if existed {
                    "Launches resumed."
                } else {
                    "No such halt."
                }
            );
        }
        HostAction::Status { check: Some(host) } => {
            let host = if host.is_empty() {
                crate::coordination::hostname()
            } else {
                host
            };
            match check(&store, &host, Utc::now()) {
                Ok(notices) => notices.iter().for_each(|n| eprintln!("{n}")),
                Err(refusal) => {
                    eprintln!("{refusal}");
                    std::process::exit(10);
                }
            }
        }
        HostAction::Status { check: None } => {
            let mut paths: Vec<_> = std::fs::read_dir(halts_dir(&store))
                .map(|d| d.flatten().map(|e| e.path()).collect())
                .unwrap_or_default();
            paths.sort();
            if paths.is_empty() {
                println!("No host is halted.");
            }
            for path in paths {
                println!(
                    "{}",
                    match read_record(&path) {
                        Ok(Some(r)) => format!(
                            "{}: halted by {} at {} until {}: {}",
                            r.host,
                            r.who,
                            r.at,
                            r.expires_at.map_or("resumed".into(), |t| t.to_string()),
                            r.reason
                        ),
                        _ => format!("{}: UNREADABLE, blocks launches", path.display()),
                    }
                );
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
        team_identity_write: false,
    },
    run: crate::cmdkit::Handler::Early(run),
};

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(host: &str, reason: &str, expires_at: Option<DateTime<Utc>>) -> HaltRecord {
        let (who, at) = ("joe".into(), Utc::now());
        HaltRecord {
            host: host.into(),
            who,
            reason: reason.into(),
            at,
            expires_at,
        }
    }

    #[test]
    fn host_halt_blocks_with_named_message_and_resume_unblocks() {
        let dir = tempfile::tempdir().unwrap();
        let (store, now) = (dir.path(), Utc::now());
        halt(store, &rec("dell1", "incident recovery", None)).unwrap();
        assert_eq!(
            check(store, "Dell1", now).unwrap_err(),
            "host dell1 halted by joe: incident recovery"
        );
        assert!(check(store, "other", now).unwrap().is_empty());
        assert!(resume(store, "dell1").unwrap() && !resume(store, "dell1").unwrap());
        assert!(check(store, "dell1", now).unwrap().is_empty());
        let later = Some(now + chrono::Duration::hours(2));
        halt(store, &rec("all", "fleet stop", later)).unwrap();
        assert_eq!(
            check(store, "any", now).unwrap_err(),
            "host any halted by joe: fleet stop"
        );
        assert!(resume(store, "all").unwrap() && check(store, "any", now).unwrap().is_empty());
    }

    #[test]
    fn host_halt_expired_resumes_with_notice() {
        let dir = tempfile::tempdir().unwrap();
        let past = Some(Utc::now() - chrono::Duration::hours(1));
        halt(dir.path(), &rec("dell1", "maint", past)).unwrap();
        let notices = check(dir.path(), "dell1", Utc::now()).unwrap();
        assert!(
            notices.len() == 1 && notices[0].contains("expired"),
            "{notices:?}"
        );
        assert!(notices[0].contains("aida host resume dell1"), "{notices:?}");
    }

    #[test]
    fn host_halt_corrupt_or_unreadable_record_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let (store, now) = (dir.path(), Utc::now());
        std::fs::create_dir_all(halts_dir(store)).unwrap();
        std::fs::write(record_path(store, "dell1").unwrap(), "{not json").unwrap();
        let err = check(store, "dell1", now).unwrap_err();
        assert!(
            err.contains("unreadable") && err.contains("blocked"),
            "{err}"
        );
        // A directory where the all-hosts record belongs is unreadable too.
        std::fs::create_dir_all(record_path(store, "all").unwrap()).unwrap();
        assert!(check(store, "other", now).is_err());
        assert!(
            resume(store, "dell1").unwrap(),
            "resume removes a corrupt record"
        );
        for (host, reason) in [("../x", "r"), ("_all", "r"), ("h", " ")] {
            assert!(
                halt(store, &rec(host, reason, None)).is_err(),
                "{host:?} {reason:?}"
            );
        }
    }

    /// `aida queue work` checks before any lease or worktree write, and
    /// lane-run.sh checks before handing off to it.
    #[test]
    fn host_halt_checked_by_queue_work_and_lane_run_before_launch() {
        let src = include_str!("queue_cmd/work.rs");
        let body = &src[src.find("pub(crate) fn handle_queue_work(").unwrap()..];
        let gate = body.find("crate::host_halt::refuse_if_halted()").unwrap();
        assert!(
            gate < body
                .find("session_start::session_start_with_receipt(")
                .unwrap()
        );
        assert!(gate < body.find("session::build_claude_exec_command(").unwrap());
        let lane_run = include_str!("../../scripts/lane-run.sh");
        let lane_gate = lane_run.find("aida host status --check").unwrap();
        assert!(lane_gate < lane_run.find("exec aida queue work").unwrap());
    }
}
