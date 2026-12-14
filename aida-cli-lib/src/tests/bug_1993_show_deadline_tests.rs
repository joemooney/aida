//! BUG-1993: only `aida show` puts a deadline on linkage git calls. The shared
//! resolvers (`main_worktree_root_from`, `resolve_default_branch_ref`) and the
//! non-show linkage collectors wait out a slow git and return the right
//! answer; the show-only `_until` variants return a distinct timeout, and the
//! whole show linkage phase runs under one deadline, not a sum of per-call
//! budgets. Every test shims `git` on PATH, so each runs in its own process.
// trace:BUG-1993 | ai:claude
use super::*;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn real_git() -> PathBuf {
    std::env::var_os("PATH")
        .and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|d| d.join("git"))
                .find(|p| p.is_file())
        })
        .expect("real git on PATH")
}

/// Runs `git -C repo ARGS` with detached auto-maintenance off, so a fixture
/// commit never leaves a background `git maintenance` behind (BUG-2191).
// trace:TASK-2000 | ai:claude
fn git(repo: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new(real_git())
        .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("git runs");
    assert!(out.status.success(), "git {args:?} failed");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A repo whose `main` (mirrored as `origin/main`, with `origin/HEAD`) carries
/// one commit naming TASK-7.
fn shipped_repo(tmp: &Path) -> PathBuf {
    let repo = tmp.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "--initial-branch=main", "--quiet"]);
    git(&repo, &["config", "user.email", "t@example.com"]);
    git(&repo, &["config", "user.name", "Test"]);
    git(
        &repo,
        &["commit", "-q", "--allow-empty", "-m", "fix: x (TASK-7)"],
    );
    git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    repo
}

/// Put a `git` on PATH that sleeps `secs` before running the real git for
/// any of the `slow` subcommands, and passes every other call straight
/// through. The returned guard restores PATH.
#[cfg(unix)]
fn slow_git_on_path(tmp: &Path, slow: &[&str], secs: f64) -> crate::test_env::EnvVarGuard {
    let real = real_git();
    let dir = tmp.join("shim");
    std::fs::create_dir_all(&dir).unwrap();
    let shim = dir.join("git");
    let cases = slow.join("|");
    crate::test_exec::write_executable(
        &shim,
        format!(
            "#!/bin/sh\nfor arg in \"$@\"; do\n  case \"$arg\" in\n    {cases}) sleep {secs}; break ;;\n  esac\ndone\nexec '{}' \"$@\"\n",
            real.display()
        ),
    );
    let mut paths = vec![dir];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    crate::test_env::EnvVarGuard::set("PATH", std::env::join_paths(paths).unwrap())
}

// trace:BUG-2402 | ai:codex
#[cfg(unix)]
fn shipped_repo_with_trace(tmp: &Path) -> PathBuf {
    let repo = shipped_repo(tmp);
    std::fs::write(
        repo.join("tracked.rs"),
        "// trace:TASK-7\n// trace:TASK-8\n",
    )
    .unwrap();
    git(&repo, &["add", "tracked.rs"]);
    git(&repo, &["commit", "-qm", "add trace"]);
    git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    repo
}

// trace:BUG-2402 | ai:codex
#[cfg(unix)]
#[test]
fn bug_2402_overlap_matrix() {
    use crate::bounded_process::test_hooks::FAIL_STDERR_SPAWN;
    use crate::shipped_linkage::{render_toon_linkage, scan_default_branch_linkage_until};
    use std::sync::atomic::Ordering::Relaxed;

    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let trace = "shipped=true commits=0 files=1 on=origin/main";
    let history =
        "shipped=true commit=<sha> commits=1 files=unknown reason=scan-timeout on=origin/main";
    let unknown = "shipped=unknown commits=0 files=unknown reason=scan-timeout checked=origin/main";
    let trace_floor = "shipped=true commits=unknown files=1 reason=scan-timeout on=origin/main";
    let both = "shipped=true commit=<sha> commits=1 files=1 on=origin/main";
    for (case, subcommand, expected, tokens) in [
        ("spawn", b'l', (true, 0, 1, false), trace),
        ("slow-retry", b'g', (true, 1, 0, true), history),
        ("slow-grep", 0, (true, 1, 0, true), history),
        ("slow-log", 0, (true, 0, 1, true), trace_floor),
        ("grep-once", 0, (true, 0, 1, false), trace),
        ("grep-persistent", 0, (false, 0, 0, true), unknown),
        ("advance", 0, (true, 1, 1, false), both),
        ("slow-both", 0, (false, 0, 0, true), unknown),
    ] {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = shipped_repo_with_trace(tmp.path());
        let commit = git(&repo, &["rev-parse", "--short", "HEAD~"]);
        let id = match case {
            "spawn" | "grep-once" | "grep-persistent" => "TASK-8",
            _ => "TASK-7",
        };
        git(&repo, &["checkout", "-qb", "advanced"]);
        git(&repo, &["rm", "-q", "tracked.rs"]);
        git(&repo, &["commit", "-qm", "remove trace (TASK-7)"]);
        assert!(std::process::Command::new("mkfifo")
            .arg(repo.join("ready"))
            .status()
            .unwrap()
            .success());
        let real = real_git();
        crate::test_exec::write_executable(
            &tmp.path().join("git"),
            format!(
                r#"#!/bin/sh
real='{}'
cd "$2" || exit 2
case "$3" in log|grep) echo call >> "$3.calls" ;; esac
case '{case}:'"$3" in
    slow-retry:log) [ "$(wc -l < log.calls)" = 1 ] || exec sleep 30 ;;
    slow-retry:grep|slow-grep:grep|slow-log:log|slow-both:log|slow-both:grep) exec sleep 30 ;;
    grep-once:grep) [ "$(wc -l < grep.calls)" != 1 ] || exit 128 ;;
    grep-persistent:grep) exit 128 ;;
    advance:log) read -r ready < ready || exit 2 ;;
    advance:grep) "$real" update-ref refs/remotes/origin/main refs/heads/advanced &&
                  echo ready > ready || exit 2 ;;
esac
exec "$real" "$@"
"#,
                real.display()
            ),
        );
        let _path = crate::test_env::EnvVarGuard::prepend_path(tmp.path());
        FAIL_STDERR_SPAWN.store(subcommand, Relaxed);
        let out = scan_default_branch_linkage_until(
            &repo,
            &[id.into()],
            Instant::now() + Duration::from_secs(3),
        );
        assert_eq!(FAIL_STDERR_SPAWN.load(Relaxed), 0, "injection did not fire");
        let calls = |name| {
            std::fs::read_to_string(repo.join(format!("{name}.calls")))
                .unwrap_or_default()
                .lines()
                .count()
        };
        match case {
            "slow-retry" => assert_eq!(calls("log"), 2),
            "grep-once" | "grep-persistent" => assert_eq!((calls("log"), calls("grep")), (2, 2)),
            "slow-both" => assert_eq!((calls("log"), calls("grep")), (1, 1)),
            _ => {}
        }
        let line = render_toon_linkage(&out);
        assert_eq!(
            (
                out.corroborated(),
                out.commits.len(),
                out.trace_files,
                out.scan_incomplete
            ),
            expected,
            "{case}: {line}"
        );
        assert_eq!(out.found_on.as_deref(), expected.0.then_some("origin/main"));
        assert!(
            line.starts_with(&tokens.replace("<sha>", &commit)),
            "{case}: {line}"
        );
    }
}

// trace:BUG-2402 | ai:codex
#[cfg(unix)]
#[test]
fn bug_2402_pinned_history_ignores_signature_output_and_body_separators() {
    let tmp = tempfile::TempDir::new().unwrap();
    let repo = shipped_repo(tmp.path());
    let signer = tmp.path().join("gpg");
    crate::test_exec::write_executable(
        &signer,
        r#"#!/bin/sh
case " $* " in *" --verify "*) echo 'fixture verification' >&2; exit 1 ;; esac
cat >/dev/null
printf '%s\n' '-----BEGIN PGP SIGNATURE-----' '-----END PGP SIGNATURE-----'
echo '[GNUPG:] SIG_CREATED D 1 10 00 1 TEST' >&2
"#,
    );
    git(&repo, &["config", "gpg.format", "openpgp"]);
    git(&repo, &["config", "gpg.program", signer.to_str().unwrap()]);
    git(&repo, &["config", "log.showSignature", "true"]);
    let message = "ship (TASK-8)\n\nbody\x1econtent";
    git(&repo, &["commit", "-Sq", "--allow-empty", "-m", message]);
    git(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let line = crate::shipped_linkage::toon_show_linkage_line(&repo, &["TASK-8".into()]);
    assert!(line.starts_with("linkage: shipped=true commit="), "{line}");
    assert!(line.ends_with("commits=1 files=0 on=origin/main"), "{line}");
}

// trace:BUG-2402 | ai:codex
#[cfg(unix)]
#[test]
fn bug_2402_pinned_remote_error_still_checks_diverged_local() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let repo = shipped_repo(tmp.path());
    git(&repo, &["checkout", "-qb", "remote"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "remote"]);
    let remote = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["update-ref", "refs/remotes/origin/main", &remote]);
    git(&repo, &["checkout", "-q", "main"]);
    git(
        &repo,
        &["commit", "-q", "--allow-empty", "-m", "ship (TASK-8)"],
    );
    crate::test_exec::write_executable(
        &tmp.path().join("git"),
        format!(
            "#!/bin/sh\ncase \"$3:$9\" in grep:{remote}) exit 128 ;; esac\nexec '{}' \"$@\"\n",
            real_git().display()
        ),
    );
    let _path = crate::test_env::EnvVarGuard::prepend_path(tmp.path());
    let line = crate::shipped_linkage::toon_show_linkage_line(&repo, &["TASK-8".into()]);
    assert!(line.starts_with("linkage: shipped=true commit="), "{line}");
    assert!(line.ends_with("commits=1 files=0 on=main"), "{line}");
}

/// The shared resolvers have no deadline: a slow `git worktree list` /
/// `git symbolic-ref` still yields the main root and `origin/main`. The
/// show-only resolver, whose deadline passes while the slow call is in
/// flight, returns the distinct timeout instead of a fallback value.
#[cfg(unix)]
#[test]
fn shared_resolvers_wait_out_a_slow_git_while_the_show_variant_times_out() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let repo = shipped_repo(tmp.path());
    let linked = tmp.path().join("linked");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feat",
            linked.to_str().unwrap(),
        ],
    );
    let _path = slow_git_on_path(tmp.path(), &["worktree", "symbolic-ref"], 1.5);

    let started = Instant::now();
    let root = crate::main_worktree_root_from(&linked);
    assert!(
        started.elapsed() >= Duration::from_millis(1500),
        "the shim ran"
    );
    assert_eq!(
        root.canonicalize().unwrap(),
        repo.canonicalize().unwrap(),
        "a slow worktree list must not fall back to the linked worktree"
    );

    assert_eq!(
        crate::resolve_default_branch_ref(&repo).as_deref(),
        Some("origin/main"),
        "a slow symbolic-ref must not read as a different default branch"
    );

    let started = Instant::now();
    let bounded =
        crate::resolve_default_branch_ref_until(&repo, Instant::now() + Duration::from_millis(300));
    assert_eq!(bounded, Err(crate::DefaultBranchResolveTimedOut));
    assert!(
        started.elapsed() < Duration::from_millis(1400),
        "the deadline cut the slow call short: {:?}",
        started.elapsed()
    );
}

/// With `symbolic-ref` slower than the shipped-check budget, the non-show
/// collectors (linkage for `aida human` / drain / MCP, and the completion
/// warning's scan) still find the spec shipped on `origin/main`; only the
/// show variants report the state unknown, never "not shipped" or "no
/// default branch".
#[cfg(unix)]
#[test]
fn only_show_linkage_bounds_default_branch_resolution() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let repo = shipped_repo(tmp.path());
    let ids = vec!["TASK-7".to_string()];
    let _path = slow_git_on_path(tmp.path(), &["symbolic-ref"], 1.5);

    let shared = collect_git_linkage_opts(&repo, &ids, false);
    assert!(shared.shipped && !shared.shipped_unknown, "{shared:?}");

    let show = collect_git_linkage_until(&repo, &ids, Instant::now() + SHOW_LINKAGE_DEADLINE);
    assert!(!show.shipped && show.shipped_unknown, "{show:?}");
    assert!(
        show.incomplete_notes()
            .iter()
            .any(|n| n == LINKAGE_SHIPPED_UNKNOWN_NOTE),
        "{show:?}"
    );

    let warning_scan = crate::shipped_linkage::scan_default_branch_linkage(&repo, &ids);
    assert!(warning_scan.corroborated(), "{warning_scan:?}");

    let toon_scan = crate::shipped_linkage::scan_default_branch_linkage_until(
        &repo,
        &ids,
        Instant::now() + Duration::from_millis(500),
    );
    let line = crate::shipped_linkage::render_toon_linkage(&toon_scan);
    assert!(line.starts_with("shipped=unknown "), "{line}");
    assert!(!line.contains("no default branch"), "{line}");
}

/// Every linkage call is slow but inside its own per-call budget, so the
/// per-call budgets alone let the phase run for their sum: the log (0.3 s),
/// the shipped check (0.6 s of its 1 s), four branch searches (1.2 s of
/// their 2 s), and the worktree probe (0.3 s), 2.4 s in all. The one show
/// deadline stops the phase at 1.2 s, and what it cut short is labelled
/// unknown.
#[cfg(unix)]
#[test]
fn show_linkage_phase_runs_under_one_deadline() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let repo = shipped_repo(tmp.path());
    git(&repo, &["checkout", "-q", "-b", "task-8"]);
    for n in 1..=4 {
        git(
            &repo,
            &[
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                &format!("wip {n} (TASK-8)"),
            ],
        );
    }
    let ids = vec!["TASK-8".to_string()];
    let _path = slow_git_on_path(
        tmp.path(),
        &["log", "symbolic-ref", "merge-base", "branch", "worktree"],
        0.3,
    );

    let started = Instant::now();
    // trace:BUG-2466 | ai:codex — exercise the production show budget.
    let show = collect_git_linkage_until(&repo, &ids, Instant::now() + SHOW_LINKAGE_DEADLINE);
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(2000),
        "the phase must stop near its 1.2 s deadline, not run the 2.4 s sum of its budgets: {elapsed:?}"
    );
    assert_eq!(show.commits.len(), 4, "{show:?}");
    assert!(
        !show.shipped_unknown,
        "the shipped check fit its budget: {show:?}"
    );
    assert!(
        show.branch_scan_truncated.is_some(),
        "the deadline cut the branch search short and says so: {show:?}"
    );
}

/// A `git worktree list` slower than its show cap leaves the worktree path
/// unknown, and says so, only under the show deadline; the non-show
/// collector waits for it and finds the checkout.
#[cfg(unix)]
#[test]
fn only_show_linkage_bounds_the_worktree_probe() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let repo = shipped_repo(tmp.path());
    git(&repo, &["checkout", "-q", "-b", "task-8"]);
    git(
        &repo,
        &["commit", "-q", "--allow-empty", "-m", "wip (TASK-8)"],
    );
    let ids = vec!["TASK-8".to_string()];
    let _path = slow_git_on_path(tmp.path(), &["worktree"], 1.5);

    let shared = collect_git_linkage_opts(&repo, &ids, false);
    assert_eq!(shared.branch.as_deref(), Some("task-8"), "{shared:?}");
    assert!(
        shared.worktree.is_some() && !shared.worktree_scan_incomplete,
        "{shared:?}"
    );

    let show = collect_git_linkage_until(&repo, &ids, Instant::now() + SHOW_LINKAGE_DEADLINE);
    assert_eq!(show.branch.as_deref(), Some("task-8"), "{show:?}");
    assert!(
        show.worktree.is_none() && show.worktree_scan_incomplete,
        "{show:?}"
    );
    assert!(
        show.incomplete_notes()
            .iter()
            .any(|n| n == LINKAGE_WORKTREE_SCAN_INCOMPLETE_NOTE),
        "{show:?}"
    );
}

/// TASK-2000: MCP `show_requirement` renders linkage under the show deadline
/// too. With `symbolic-ref` slower than the shipped-check budget the
/// unbounded collector still reports the spec shipped, but the MCP section
/// reports the state unknown (and says why) like the CLI show surfaces,
/// instead of waiting out the slow default-branch resolution.
// trace:TASK-2000 | ai:claude
#[cfg(unix)]
#[test]
fn mcp_show_linkage_runs_under_the_show_deadline() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let repo = shipped_repo(tmp.path());
    let _path = slow_git_on_path(tmp.path(), &["symbolic-ref"], 1.5);

    let md = crate::mcp::render_git_linkage_md(&repo, "TASK-7", false);
    assert!(md.contains("- **State:** unknown ("), "{md}");
    assert!(
        md.contains(&format!("- **Incomplete:** {LINKAGE_SHIPPED_UNKNOWN_NOTE}")),
        "{md}"
    );
    assert!(!md.contains("shipped (merged"), "{md}");
}

/// TASK-1999 (folded into TASK-2000): the bounded default-branch resolvers
/// share one candidate walk with their unbounded twins, so with time to spare
/// both agree on every repo shape: `origin/HEAD` set, `init.defaultBranch`
/// naming a local-only branch, a master-only repo, and no candidate at all.
// trace:TASK-2000 trace:TASK-1999 | ai:claude
#[test]
fn bounded_default_branch_resolvers_match_their_unbounded_twins() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let init = |name: &str, branch: &str| -> PathBuf {
        let repo = tmp.path().join(name);
        std::fs::create_dir_all(&repo).unwrap();
        git(
            &repo,
            &["init", &format!("--initial-branch={branch}"), "-q"],
        );
        git(&repo, &["config", "user.email", "t@example.com"]);
        git(&repo, &["config", "user.name", "Test"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
        repo
    };

    let with_origin_head = shipped_repo(tmp.path());
    let trunk = init("trunk", "trunk");
    git(&trunk, &["config", "init.defaultBranch", "trunk"]);
    let master_only = init("master-only", "master");
    git(&master_only, &["config", "init.defaultBranch", "master"]);
    let none = init("none", "devel");
    git(&none, &["config", "init.defaultBranch", "devel2"]);

    let cases = [
        (&with_origin_head, Some("origin/main")),
        (&trunk, Some("trunk")),
        (&master_only, Some("master")),
        (&none, None),
    ];
    for (repo, want) in cases {
        let far = Instant::now() + Duration::from_secs(30);
        let unbounded = crate::resolve_default_branch_ref(repo);
        assert_eq!(unbounded.as_deref(), want, "{}", repo.display());
        assert_eq!(
            crate::resolve_default_branch_ref_until(repo, far),
            Ok(unbounded),
            "{}",
            repo.display()
        );
        assert_eq!(
            crate::shipped_linkage::default_branch_refs_until(repo, far).ok(),
            Some(crate::shipped_linkage::default_branch_refs(repo)),
            "{}",
            repo.display()
        );
    }
}
