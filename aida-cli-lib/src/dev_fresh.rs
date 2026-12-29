//! `aida dev check-fresh`: is this binary too far behind `origin/main` to
//! launch lanes? A lane host whose live binary stopped being promoted (no
//! autobuild, a failing fast-forward, CI that never settles) otherwise keeps
//! running lanes without the latest fixes and admission rules.
//!
//! Exit codes are the contract the lane wrapper (`scripts/lane-run.sh`) reads:
//! 0 fresh, 10 stale (refuse), 3 freshness unknown (warn and continue). Stale
//! has its own code so a generic failure (1) or a clap usage error (2) from a
//! binary that predates this command never reads as a refusal.
// trace:TASK-3812 | ai:claude

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

use crate::binary_freshness::{
    autobuild_log_path, autobuild_note, behind_line, check, fetch_origin_main, FreshLimits,
    Freshness,
};
use crate::cli::DevCommand;

/// Exit code for a binary that is too far behind `origin/main`.
pub(crate) const EXIT_STALE: i32 = 10;
/// Exit code when freshness cannot be judged.
pub(crate) const EXIT_UNKNOWN: i32 = 3;

fn resolve_repo(repo: Option<&str>) -> Result<PathBuf> {
    match repo {
        Some(p) => Ok(PathBuf::from(p)),
        None => crate::find_main_worktree_root()
            .or_else(|_| std::env::current_dir().context("cannot read the current directory")),
    }
}

/// `aida dev check-fresh`. Prints one line and exits with the code above.
pub(crate) fn handle_check_fresh(cmd: &DevCommand) -> Result<()> {
    let code = check_fresh_exit_code(
        cmd,
        crate::build_git_sha(),
        crate::build_git_dirty(),
        chrono::Utc::now().timestamp(),
    );
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

/// The parsed command's exit code for a binary built from `sha`: the whole
/// dispatch path except the process exit, so tests drive the real arm mapping.
fn check_fresh_exit_code(cmd: &DevCommand, sha: &str, dirty: bool, now: i64) -> i32 {
    let DevCommand::CheckFresh {
        repo,
        fetch,
        max_behind,
        max_hours,
    } = cmd
    else {
        eprintln!("unknown: not a check-fresh command");
        return EXIT_UNKNOWN;
    };
    let limits = FreshLimits {
        max_behind: *max_behind,
        max_hours: *max_hours,
    };
    match resolve_repo(repo.as_deref()) {
        Ok(repo) => run_check_fresh(&repo, *fetch, limits, sha, dirty, now),
        Err(e) => {
            eprintln!("unknown: cannot find the checkout to compare with: {e:#}");
            EXIT_UNKNOWN
        }
    }
}

/// The command body: print the verdict for `sha` against `repo` and return
/// the process exit code `handle_check_fresh` exits with.
fn run_check_fresh(
    repo: &Path,
    fetch: bool,
    limits: FreshLimits,
    sha: &str,
    dirty: bool,
    now: i64,
) -> i32 {
    if fetch && !fetch_origin_main(repo) {
        eprintln!("warning: could not fetch origin/main; comparing with the local ref");
    }
    let verdict = check(repo, sha, now, limits);
    let dirty = if dirty {
        " (built from a dirty tree)"
    } else {
        ""
    };
    match &verdict {
        Freshness::Fresh { behind: 0, .. } => {
            println!("fresh: aida {sha}{dirty} matches origin/main");
            0
        }
        Freshness::Fresh { behind, hours } => {
            println!(
                "fresh: aida {sha}{dirty} is {behind} change(s) and {hours}h behind origin/main \
                 (limits {} changes, {}h)",
                limits.max_behind, limits.max_hours
            );
            0
        }
        Freshness::Stale { behind, hours } => {
            eprintln!(
                "STALE: aida {sha}{dirty} is {behind} change(s) and {hours}h behind origin/main \
                 (limits {} changes, {}h). Rebuild the live binary with `aida dev build` from a \
                 clean main at origin/main in {}.",
                limits.max_behind,
                limits.max_hours,
                repo.display()
            );
            // trace:BUG-2787 | ai:claude
            if let Some((note, hint)) = autobuild_note(autobuild_log_path().as_deref(), repo) {
                eprintln!("  {}", behind_line(*behind, *hours, Some(&note)));
                eprintln!("  Clear it: {hint}");
            }
            EXIT_STALE
        }
        Freshness::Unknown(why) => {
            eprintln!("unknown: cannot judge whether aida {sha} is current: {why}");
            EXIT_UNKNOWN
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binary_freshness::tests::{commit_at, run};

    /// Parse `aida dev check-fresh <args>` through the real CLI.
    fn parse(args: &[&str]) -> DevCommand {
        let argv: Vec<&str> = ["aida", "dev", "check-fresh"]
            .into_iter()
            .chain(args.iter().copied())
            .collect();
        crate::TEST_CLI
            .try_parse_from(&argv)
            .unwrap()
            .command
            .registered::<crate::dev_cmd::DevArgs>()
            .inner
    }

    #[test]
    fn command_exit_codes_are_zero_stale_and_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let r = repo.to_str().unwrap();
        run(repo, &["init", "-q", "-b", "main"]);
        let t0 = 1_700_000_000;
        let built = commit_at(repo, t0);
        let now = t0 + 10 * 3600;
        let code = |args: &[&str], sha: &str| check_fresh_exit_code(&parse(args), sha, false, now);
        // No origin/main ref yet: unknown.
        assert_eq!(code(&["--repo", r], &built), EXIT_UNKNOWN);
        run(repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        // Binary at origin/main: fresh (a dirty build too).
        assert_eq!(code(&["--repo", r], &built), 0);
        assert_eq!(
            check_fresh_exit_code(&parse(&["--repo", r]), &built, true, now),
            0
        );
        // One change landed 8h ago: within the default 10 changes, past 6h.
        commit_at(repo, now - 8 * 3600);
        run(repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        assert_eq!(code(&["--repo", r], &built), EXIT_STALE);
        // The flags reach the limits: --max-hours 8 makes it fresh, and
        // --max-behind 0 makes it stale again.
        assert_eq!(code(&["--repo", r, "--max-hours", "8"], &built), 0);
        assert_eq!(
            code(
                &["--repo", r, "--max-hours", "8", "--max-behind", "0"],
                &built
            ),
            EXIT_STALE
        );
        // 6h00m01s past a 6h limit is stale at the command level as well.
        let edge = run(repo, &["rev-parse", "HEAD"]);
        commit_at(repo, now - 6 * 3600 - 1);
        run(repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        assert_eq!(code(&["--repo", r], &edge), EXIT_STALE);
        assert_eq!(code(&["--repo", r, "--max-hours", "7"], &edge), 0);
        // No recorded build commit, and a commit this repo lacks: unknown.
        assert_eq!(code(&["--repo", r], "unknown"), EXIT_UNKNOWN);
        assert_eq!(code(&["--repo", r], "deadbeef"), EXIT_UNKNOWN);
        // A failed fetch (no origin remote) warns and still judges the local ref.
        assert_eq!(code(&["--repo", r, "--fetch"], &built), EXIT_STALE);
        // The exact codes the lane wrapper keys on, distinct from a generic
        // failure (1) and a clap usage error (2).
        assert_eq!((EXIT_STALE, EXIT_UNKNOWN), (10, 3));
    }
}
