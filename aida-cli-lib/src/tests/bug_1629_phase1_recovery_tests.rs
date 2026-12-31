//! BUG-1629: auto-complete phase 1 when the child loses its session lease and
//! handoff receipt, plus the single-resolution workspace pin. Every fixture is
//! a tempdir with a stub `aida` binary; nothing touches `~/.aida` or a live
//! store.
// trace:BUG-1629 | ai:claude

// trace:BUG-2017 | ai:codex — explicit positive global-ID fixture.
use super::{list_leases, orchestrated_lease_receipt_path, RealPhaseDriver};
use crate::auto_complete::{FailureKind, ImplementerOutcome, PhaseDriver};
use std::path::PathBuf;

fn project(temp: &tempfile::TempDir) -> std::path::PathBuf {
    let root = temp.path().join("proj");
    std::fs::create_dir_all(root.join(".aida").join("sessions")).unwrap();
    root
}

fn git(root: &std::path::Path, args: &[&str]) {
    let status = crate::test_git::git_command()
        .arg("-C")
        .arg(root)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

pub(super) fn git_project(temp: &tempfile::TempDir) -> std::path::PathBuf {
    let root = project(temp);
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["commit", "-q", "--allow-empty", "-m", "init"]);
    root
}

/// Write a lease file with an explicit scope (the wiring-test fixture uses
/// the branch as scope, which cannot model a same-scope lease).
fn write_lease(root: &std::path::Path, id: &str, scope: &str, branch: &str, worktree: &str) {
    // A TOML-escaped path: a Windows path in a basic string (`"C:\Users..."`)
    // reads `\U` as an escape, so the lease failed to parse and was skipped.
    // trace:BUG-1648 | ai:claude
    let worktree = toml::Value::String(worktree.to_string()).to_string();
    std::fs::write(
        root.join(".aida")
            .join("sessions")
            .join(format!("{id}.toml")),
        format!(
            "id = \"{id}\"\n\
             scope = \"{scope}\"\n\
             slug = \"{branch}\"\n\
             owner = \"test\"\n\
             worktree_path = {worktree}\n\
             branch = \"{branch}\"\n\
             started_at = \"2026-09-24T00:00:00Z\"\n\
             hostname = \"test\"\n"
        ),
    )
    .unwrap();
}

pub(super) fn driver(root: &std::path::Path, spec: &str, stub: PathBuf) -> RealPhaseDriver {
    let mut d = RealPhaseDriver::new(
        root.to_path_buf(),
        spec.to_string(),
        "test-queue".to_string(),
        None,
        true,
        None,
        crate::AutonomyMode::Default,
        "run-token".to_string(),
        false,
        false,
        false,
        false,
        crate::auto_complete::LifecycleSkip::default(),
        crate::auto_complete::AutoCompleteVariant::Full,
    );
    d.aida_exe = stub;
    d.no_human = Some(crate::auto_complete::NoHumanMode::Both);
    d.drain_tuning.no_progress = std::time::Duration::ZERO;
    d.drain_tuning.ceiling = std::time::Duration::ZERO;
    d
}

// trace:BUG-3056 | ai:codex
#[test]
fn bug_3056_driver_reads_local_default_branch() {
    let temp = tempfile::TempDir::new().unwrap();
    let root = git_project(&temp);
    let driver = driver(&root, "BUG-3056", root.join("unused"));
    assert_eq!(driver.hint_context().default_branch, None);
    git(
        &root,
        &["update-ref", "refs/remotes/origin/develop", "HEAD"],
    );
    git(
        &root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/develop",
        ],
    );
    assert_eq!(
        driver.hint_context().default_branch.as_deref(),
        Some("develop")
    );
}

/// A stub `aida`. Every `queue work` invocation appends its argv to
/// `.aida/attempts`. `first` runs on the first invocation, `rest` on later
/// ones; both see `$sid` (the `--session-id`) and `$spec`.
#[cfg(unix)]
fn stub(root: &std::path::Path, first: &str, rest: &str) -> std::path::PathBuf {
    let path = root.join("aida-stub");
    crate::test_exec::write_executable(
        &path,
        format!(
            r#"#!/usr/bin/env bash
set -eu
if [ "${{1:-}}" = "session" ] && [ "${{2:-}}" = "end" ]; then
  rm -f ".aida/sessions/${{3:-}}.toml" ".aida/sessions/${{3:-}}.manifest.toml"
  exit 0
fi
spec=""; sid=""; prev=""
for arg in "$@"; do
  if [ "$prev" = "work" ]; then spec="$arg"; fi
  if [ "$prev" = "--session-id" ]; then sid="$arg"; fi
  prev="$arg"
done
first=1
[ -f .aida/attempts ] && first=0
printf '%s\n' "$*" >> .aida/attempts
if [ "$first" = 1 ]; then
{first}
else
{rest}
fi
"#
        ),
    );
    path
}

fn attempts(root: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(root.join(".aida").join("attempts"))
        .map(|body| body.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

fn session_id_of(argv: &str) -> String {
    let mut words = argv.split_whitespace();
    while let Some(word) = words.next() {
        if word == "--session-id" {
            return words.next().unwrap().to_string();
        }
    }
    panic!("no --session-id in {argv}");
}

/// The QCI NFR-56 shape: the child exits in milliseconds with neither its
/// lease nor its handoff receipt while an unrelated lease is live. Phase 1
/// reports the precise state (nothing to resume), launches exactly one clean
/// replacement on the same pinned workspace, and leaves no lease behind.
#[cfg(unix)]
#[test]
fn bug_1629_lost_lease_and_receipt_retries_once_and_leaves_no_orphan() {
    let temp = tempfile::tempdir().unwrap();
    let root = project(&temp);
    let unrelated = temp.path().join("story-52");
    write_lease(
        &root,
        "019e0000-unrelated",
        "STORY-52",
        "story-52",
        &unrelated.display().to_string(),
    );
    let stub = stub(&root, "exit 1", "exit 1");
    let mut d = driver(&root, "NFR-56", stub);

    let err = d.run_implementer().unwrap_err();
    assert_eq!(err.kind, FailureKind::LaunchRefused);
    assert!(
        !err.reason.contains("--resume"),
        "a child that never started has nothing to resume: {}",
        err.reason
    );
    assert!(err.reason.contains("nothing to resume"), "{}", err.reason);
    assert!(
        err.reason
            .contains("single clean replacement launch already ran"),
        "{}",
        err.reason
    );

    let runs = attempts(&root);
    assert_eq!(runs.len(), 2, "exactly one replacement launch: {runs:?}");
    assert_ne!(session_id_of(&runs[0]), session_id_of(&runs[1]));
    let expected_path = temp.path().join("proj-nfr-56");
    for run in &runs {
        assert!(run.contains("--branch nfr-56 "), "{run}");
        assert!(
            run.contains(&format!("--path {}", expected_path.display())),
            "{run}"
        );
        assert!(!run.contains("--force-claim"), "{run}");
    }

    let leases: Vec<String> = list_leases(&root).into_iter().map(|l| l.id).collect();
    assert_eq!(leases, vec!["019e0000-unrelated".to_string()]);
    for run in &runs {
        assert!(!orchestrated_lease_receipt_path(&root, &session_id_of(run)).exists());
    }
}

/// When the replacement launch starts properly, phase 1 continues with it —
/// here the replacement punts, which the orchestrator routes normally.
#[cfg(unix)]
#[test]
fn bug_1629_replacement_launch_that_keeps_its_lease_is_used() {
    let temp = tempfile::tempdir().unwrap();
    let root = project(&temp);
    let rest = r#"lease="lease-${sid//-/}"
cat > ".aida/sessions/${lease}.toml" <<EOF
id = "$lease"
scope = "$spec"
slug = "nfr-56"
owner = "test"
worktree_path = "$PWD/../proj-nfr-56"
branch = "nfr-56"
started_at = "2026-09-24T00:00:00Z"
hostname = "test"
EOF
cat > ".aida/sessions/${lease}.manifest.toml" <<EOF
session_id = "$lease"
planned_at = "2026-09-24T00:00:00Z"
plan_source = "queue work"
claude_session_id = "$sid"
items = []
EOF
printf '{"spec":"%s","category":"design-fork","detail":"pick one"}' "$spec" > "$AIDA_PUNT_SIGNAL_FILE"
exit 0"#;
    let stub = stub(&root, "exit 1", rest);
    let mut d = driver(&root, "NFR-56", stub);

    let outcome = d.run_implementer().expect("the replacement launch is used");
    assert!(
        matches!(outcome, ImplementerOutcome::Punted { .. }),
        "{outcome:?}"
    );
    assert_eq!(attempts(&root).len(), 2);
}

/// The launch uses the workspace the orchestrator checked and pinned, not a
/// second resolution.
#[cfg(unix)]
#[test]
fn bug_1629_launch_uses_the_pinned_workspace_without_re_resolving() {
    let temp = tempfile::tempdir().unwrap();
    let root = project(&temp);
    let stub = stub(&root, "exit 1", "exit 1");
    let mut d = driver(&root, "SPEC-016", stub);
    let pinned = temp.path().join("pinned-spec-016");
    d.pin_implementer_workspace(&pinned.display().to_string(), "spec-016-pinned");

    let _ = d.run_implementer();
    let runs = attempts(&root);
    assert_eq!(runs.len(), 2);
    for run in &runs {
        assert!(run.contains("--branch spec-016-pinned "), "{run}");
        assert!(
            run.contains(&format!("--path {}", pinned.display())),
            "{run}"
        );
    }
}

/// A resolver failure refuses the launch instead of launching an implementer
/// without a pinned worktree (the BUG-1244 hazard of `.ok().flatten()`).
#[cfg(unix)]
#[test]
fn bug_1629_resolver_failure_never_launches_an_unpinned_implementer() {
    let temp = tempfile::tempdir().unwrap();
    let root = project(&temp);
    let stub = stub(&root, "exit 0", "exit 0");
    // Slugifies to empty, so the pickup resolver fails.
    let mut d = driver(&root, "---", stub);

    let err = d.run_implementer().unwrap_err();
    assert_eq!(err.kind, FailureKind::LaunchRefused);
    assert!(err.reason.contains("resolver failed"), "{}", err.reason);
    assert!(attempts(&root).is_empty(), "no child may launch");
}

/// The explicit `--branch` reuse race: a branch that was free when phase 1
/// resolved it but exists at launch is refused, never adopted.
#[cfg(unix)]
#[test]
fn bug_1629_fresh_branch_created_after_resolution_is_refused_not_adopted() {
    let temp = tempfile::tempdir().unwrap();
    let root = git_project(&temp);
    let stub = stub(&root, "exit 0", "exit 0");
    let mut d = driver(&root, "SPEC-016", stub);
    let (worktree, branch) = d.implementer_workspace().unwrap().unwrap();
    assert_eq!(branch, "spec-016");
    d.pin_implementer_workspace(&worktree, &branch);
    git(&root, &["branch", "spec-016"]);

    let err = d.run_implementer().unwrap_err();
    assert_eq!(err.kind, FailureKind::LaunchRefused);
    assert!(err.reason.contains("workspace race"), "{}", err.reason);
    assert!(attempts(&root).is_empty(), "no child may launch");
}

/// A live lease on the spec's scope wins over the pickup resolver, and a
/// workspace taken from that lease is not treated as a fresh branch.
#[test]
fn bug_1629_live_lease_wins_over_the_resolver() {
    let temp = tempfile::tempdir().unwrap();
    let root = git_project(&temp);
    let live = temp.path().join("live-spec-016");
    write_lease(
        &root,
        "019e1629-live",
        "SPEC-016",
        "spec-016-live",
        &live.display().to_string(),
    );
    let mut d = driver(&root, "SPEC-016", root.join("unused-stub"));

    let (worktree, branch) = d.implementer_workspace().unwrap().unwrap();
    assert_eq!(worktree, live.display().to_string());
    assert_eq!(branch, "spec-016-live");
    let (_, resolver_branch) = super::resolve_pickup_workspace(&root, "SPEC-016", "auto").unwrap();
    assert_ne!(branch, resolver_branch, "the lease, not the resolver, wins");

    d.pin_implementer_workspace(&worktree, &branch);
    assert!(
        !d.phase1_workspace.as_ref().unwrap().fresh,
        "a lease-owned branch keeps the TASK-245 reuse"
    );
}

#[test]
fn bug_1629_retry_and_race_decisions() {
    assert!(super::phase1_lost_child_retry_allowed(0));
    assert!(!super::phase1_lost_child_retry_allowed(1));
    assert!(super::phase1_fresh_branch_raced(true, true));
    assert!(!super::phase1_fresh_branch_raced(true, false));
    assert!(!super::phase1_fresh_branch_raced(false, true));
}

/// Stub fragment for the first launch: create the pinned worktree on the
/// pinned branch (as a child that got that far would), then lose all
/// coordination state.
#[cfg(unix)]
const CREATE_WORKTREE_THEN_LOSE: &str = r#"branch=""; wt=""; prev=""
for arg in "$@"; do
  if [ "$prev" = "--branch" ]; then branch="$arg"; fi
  if [ "$prev" = "--path" ]; then wt="$arg"; fi
  prev="$arg"
done
git -c user.name=t -c user.email=t@example.invalid worktree add -q -b "$branch" "$wt" >/dev/null 2>&1
"#;

/// A lease held by ANOTHER session on the worktree the first launch created,
/// with its path canonicalized the way `session start` stores it.
#[cfg(unix)]
const OTHER_SESSION_LEASES_IT: &str = r#"canon="$(cd "$wt" && pwd -P)"
cat > ".aida/sessions/019e9999-other.toml" <<LEASE
id = "019e9999-other"
scope = "STORY-52"
slug = "story-52"
owner = "someone-else"
worktree_path = "$canon"
branch = "$branch"
started_at = "2026-09-24T00:00:00Z"
hostname = "test"
LEASE
"#;

/// Blocker 1(a): the pinned worktree exists on the pinned branch and no lease
/// holds it, so the replacement re-enters it with `--force-claim`.
#[cfg(unix)]
#[test]
fn bug_1629_replacement_force_claims_an_unleased_pinned_worktree() {
    let temp = tempfile::tempdir().unwrap();
    let root = git_project(&temp);
    let first = format!("{CREATE_WORKTREE_THEN_LOSE}exit 1");
    let stub = stub(&root, &first, "exit 1");
    let mut d = driver(&root, "NFR-56", stub);

    let _ = d.run_implementer().unwrap_err();
    let runs = attempts(&root);
    assert_eq!(runs.len(), 2, "{runs:?}");
    assert!(!runs[0].contains("--force-claim"), "{}", runs[0]);
    assert!(
        runs[1].contains("--force-claim"),
        "an unleased pinned worktree is re-entered: {}",
        runs[1]
    );
    assert!(runs[1].contains("--branch nfr-56 "), "{}", runs[1]);
}

/// Blocker 1(b): the same worktree is held by another session's lease, so the
/// replacement does not pass `--force-claim` and the lease survives.
#[cfg(unix)]
#[test]
fn bug_1629_replacement_never_force_claims_a_worktree_another_lease_holds() {
    let temp = tempfile::tempdir().unwrap();
    let root = git_project(&temp);
    let first = format!("{CREATE_WORKTREE_THEN_LOSE}{OTHER_SESSION_LEASES_IT}exit 1");
    let stub = stub(&root, &first, "exit 1");
    let mut d = driver(&root, "NFR-56", stub);

    let _ = d.run_implementer().unwrap_err();
    let runs = attempts(&root);
    assert_eq!(runs.len(), 2, "{runs:?}");
    assert!(
        !runs[1].contains("--force-claim"),
        "a leased worktree must not be taken over: {}",
        runs[1]
    );
    let leases: Vec<String> = list_leases(&root).into_iter().map(|l| l.id).collect();
    assert_eq!(leases, vec!["019e9999-other".to_string()]);
}

/// Blocker 2: the project root is reached through a symlink, so the pinned
/// path is not canonical while the lease path is. The lease still matches.
#[cfg(unix)]
#[test]
fn bug_1629_symlinked_project_root_still_matches_the_canonical_lease() {
    let temp = tempfile::tempdir().unwrap();
    let real = temp.path().join("real");
    let real_root = real.join("proj");
    std::fs::create_dir_all(real_root.join(".aida").join("sessions")).unwrap();
    git(&real_root, &["init", "-q", "-b", "main"]);
    git(&real_root, &["commit", "-q", "--allow-empty", "-m", "init"]);
    let link = temp.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let root = link.join("proj");

    let first = format!("{CREATE_WORKTREE_THEN_LOSE}{OTHER_SESSION_LEASES_IT}exit 1");
    let stub = stub(&root, &first, "exit 1");
    let mut d = driver(&root, "NFR-56", stub);

    let _ = d.run_implementer().unwrap_err();
    let runs = attempts(&root);
    assert_eq!(runs.len(), 2, "{runs:?}");
    let pinned = link.join("proj-nfr-56");
    assert!(
        runs[1].contains(&format!("--path {}", pinned.display())),
        "the pin is the non-canonical symlinked path: {}",
        runs[1]
    );
    let leases = list_leases(&root);
    assert_eq!(leases.len(), 1);
    assert_ne!(
        leases[0].worktree_path, pinned,
        "fixture: the lease path must differ textually from the pin"
    );
    assert!(
        !runs[1].contains("--force-claim"),
        "the canonical lease holds the symlinked pin: {}",
        runs[1]
    );
}

/// Blocker 2, fail safe: a path that cannot be canonicalized counts as leased.
#[test]
fn bug_1629_uncanonicalizable_paths_count_as_leased() {
    let temp = tempfile::tempdir().unwrap();
    let present = temp.path().join("present");
    std::fs::create_dir_all(&present).unwrap();
    let missing = temp.path().join("missing");
    assert!(super::worktree_is_unleased(&present, &[]));
    assert!(!super::worktree_is_unleased(&missing, &[]));
    assert!(!super::worktree_is_unleased(&present, &[missing]));
    assert!(!super::worktree_is_unleased(&present, &[present.clone()]));
}

/// Should-fix: the replacement leaves a durable trace, a `SpecRetried`
/// event with cause `lost-child-state`.
#[cfg(unix)]
#[test]
fn bug_1629_replacement_launch_emits_a_retry_event() {
    let _env = crate::test_env::EnvVarsGuard::apply(&[(crate::events::EVENTS_DISABLE_ENV, None)]);
    let temp = tempfile::tempdir().unwrap();
    let root = project(&temp);
    let stub = stub(&root, "exit 1", "exit 1");
    let mut d = driver(&root, "NFR-56", stub);

    let _ = d.run_implementer().unwrap_err();
    let retried: Vec<_> = crate::events::read_all(&root)
        .into_iter()
        .filter_map(|event| match event.kind {
            crate::events::EventKind::SpecRetried {
                phase,
                cause,
                attempt,
                max,
                detail,
                ..
            } => Some((phase, cause, attempt, max, detail)),
            _ => None,
        })
        .collect();
    assert_eq!(retried.len(), 1, "exactly one replacement: {retried:?}");
    let (phase, cause, attempt, max, detail) = &retried[0];
    assert_eq!(phase, "implementer");
    assert_eq!(cause, "lost-child-state");
    assert_eq!((*attempt, *max), (2, 2));
    assert!(
        detail
            .as_deref()
            .is_some_and(|d| d.contains("nothing to resume")),
        "{detail:?}"
    );
}

/// Should-fix: a child that refused at preflight has its real reason in the
/// final failure, not "lost its state the same way".
#[cfg(unix)]
#[test]
fn bug_1629_final_failure_names_the_childs_real_refusal() {
    let temp = tempfile::tempdir().unwrap();
    let root = project(&temp);
    let refuse = r#"printf 'spec NFR-56 is Draft; approve it first\n' > "${AIDA_ORCHESTRATED_LEASE_RECEIPT%.json}.refusal.txt"
exit 1"#;
    let stub = stub(&root, refuse, refuse);
    let mut d = driver(&root, "NFR-56", stub);

    let err = d.run_implementer().unwrap_err();
    assert_eq!(err.kind, FailureKind::LaunchRefused);
    assert!(
        err.reason
            .contains("the child refused: spec NFR-56 is Draft; approve it first"),
        "{}",
        err.reason
    );
    assert!(err.reason.contains("was refused"), "{}", err.reason);
    assert!(
        !err.reason.contains("lost its state the same way"),
        "{}",
        err.reason
    );
    let handoffs = root.join(".aida").join("orchestrator-handoffs");
    let leftovers: Vec<_> = std::fs::read_dir(&handoffs)
        .map(|rd| rd.flatten().map(|e| e.file_name()).collect())
        .unwrap_or_default();
    assert!(
        leftovers.is_empty(),
        "refusal files are consumed: {leftovers:?}"
    );
}

#[test]
fn bug_1629_refusal_summary_is_the_first_line_bounded() {
    assert_eq!(
        super::orchestrated_child_refusal_summary("\n  first line \nCaused by:\n  x"),
        "first line"
    );
    assert_eq!(
        super::orchestrated_child_refusal_summary(&"y".repeat(1000)).len(),
        400
    );
    assert_eq!(
        super::orchestrated_child_refusal_path(std::path::Path::new("h/abc.json")),
        std::path::PathBuf::from("h/abc.refusal.txt")
    );
}

/// The refusal-file write gates: env var present, a `queue work` argv, no
/// receipt yet, no earlier refusal, and a non-empty summary.
#[test]
fn bug_1629_refusal_record_gates() {
    let argv = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
    let work = argv(&["queue", "work", "NFR-56", "--session-id", "x"]);
    let nothing_exists = |_: &std::path::Path| false;
    let receipt = "h/abc.json";

    let (path, summary) = super::orchestrated_child_refusal_to_record(
        Some(receipt),
        &work,
        "Error: spec is Draft\nCaused by: x",
        nothing_exists,
    )
    .expect("an orchestrated queue-work refusal is recorded");
    assert_eq!(path, std::path::PathBuf::from("h/abc.refusal.txt"));
    assert_eq!(summary, "Error: spec is Draft");

    // No orchestrator env var: an ordinary invocation records nothing.
    assert!(
        super::orchestrated_child_refusal_to_record(None, &work, "e", nothing_exists).is_none()
    );
    assert!(
        super::orchestrated_child_refusal_to_record(Some(" "), &work, "e", nothing_exists)
            .is_none()
    );
    // Not `queue work`: a nested `aida show` failure inside the session.
    for other in [
        argv(&["show", "NFR-56"]),
        argv(&["queue"]),
        argv(&["queue", "done", "NFR-56"]),
        argv(&[]),
    ] {
        assert!(
            super::orchestrated_child_refusal_to_record(Some(receipt), &other, "e", nothing_exists)
                .is_none(),
            "{other:?}"
        );
    }
    // The receipt exists: the child got past lease minting.
    let receipt_exists = |p: &std::path::Path| p.extension().is_some_and(|e| e == "json");
    assert!(
        super::orchestrated_child_refusal_to_record(Some(receipt), &work, "e", receipt_exists)
            .is_none()
    );
    // A refusal already exists: never overwrite the first cause.
    let refusal_exists = |p: &std::path::Path| p.to_string_lossy().ends_with(".refusal.txt");
    assert!(
        super::orchestrated_child_refusal_to_record(Some(receipt), &work, "e", refusal_exists)
            .is_none()
    );
    // Empty or control-only message: nothing worth recording.
    assert!(super::orchestrated_child_refusal_to_record(
        Some(receipt),
        &work,
        "\n \u{1b}[31m\u{1b}[0m\r\n",
        nothing_exists
    )
    .is_none());
}

/// Control characters and ANSI escapes never reach the parent's message.
#[test]
fn bug_1629_refusal_summary_strips_control_text() {
    assert_eq!(
        super::orchestrated_child_refusal_summary(
            "\u{1b}[1;31mError:\u{1b}[0m spec is Draft\r\u{7}\u{0}"
        ),
        "Error: spec is Draft"
    );
    assert_eq!(
        super::strip_control_text("a\u{1b}]0;title\u{7}b\u{1b}]8;;x\u{1b}\\c\u{1b}Md\te"),
        "abcde"
    );
    assert_eq!(super::strip_control_text("plain ünïcode"), "plain ünïcode");
}

/// The parent's read is capped and re-bounded to the writer's limit, and
/// the file is consumed either way.
#[test]
fn bug_1629_parent_refusal_read_is_capped_and_sanitized() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let sid = "cccccccc-1629-7000-8000-000000000000";
    let path = super::orchestrated_child_refusal_path(&orchestrated_lease_receipt_path(root, sid));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, format!("\u{1b}[31m{}\u{1b}[0m", "z".repeat(100_000))).unwrap();

    let summary = super::take_orchestrated_child_refusal(root, sid).unwrap();
    assert_eq!(summary.chars().count(), 400);
    assert!(summary.chars().all(|c| c == 'z'), "{summary:.40}");
    assert!(!path.exists(), "the refusal file is consumed");
    assert!(super::take_orchestrated_child_refusal(root, sid).is_none());
}

/// A refusal file left by a child that did establish its lease is cleared
/// when phase 1 finds the lease, so the files never accumulate.
#[cfg(unix)]
#[test]
fn bug_1629_refusal_file_of_a_leased_child_is_discarded() {
    let temp = tempfile::tempdir().unwrap();
    let root = project(&temp);
    let leased_then_refused = r#"printf 'late failure\n' > "${AIDA_ORCHESTRATED_LEASE_RECEIPT%.json}.refusal.txt"
lease="lease-${sid//-/}"
cat > ".aida/sessions/${lease}.toml" <<LEASE
id = "$lease"
scope = "$spec"
slug = "nfr-56"
owner = "test"
worktree_path = "$PWD/../proj-nfr-56"
branch = "nfr-56"
started_at = "2026-09-24T00:00:00Z"
hostname = "test"
LEASE
cat > ".aida/sessions/${lease}.manifest.toml" <<MANIFEST
session_id = "$lease"
planned_at = "2026-09-24T00:00:00Z"
plan_source = "queue work"
claude_session_id = "$sid"
items = []
MANIFEST
printf '{"spec":"%s","category":"design-fork","detail":"pick one"}' "$spec" > "$AIDA_PUNT_SIGNAL_FILE"
exit 0"#;
    let stub = stub(&root, leased_then_refused, "exit 1");
    let mut d = driver(&root, "NFR-56", stub);

    let outcome = d.run_implementer().expect("the leased child is used");
    assert!(matches!(outcome, ImplementerOutcome::Punted { .. }));
    let handoffs = root.join(".aida").join("orchestrator-handoffs");
    let leftovers: Vec<_> = std::fs::read_dir(&handoffs)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|name| name.ends_with(".refusal.txt"))
                .collect()
        })
        .unwrap_or_default();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

// ---------------------------------------------------------------- BUG-1769
//
// The lost-child recovery above decided from lease-absent + receipt-absent +
// the retry budget and nothing else, so it could not see the case BUG-1140
// mandates verifying by substrate: a child that committed, pushed, advanced
// the spec to `Done` and *then* exited without its lease or receipt. For
// BUG-1817 that spent a replacement launch the child's own claim gate refused
// with "Status is Done (work finished on a branch)" — a success report — and
// typed the refusal `LaunchRefused`, which demoted a finished spec to
// NeedsAttention and auto-drafted a non-bug for a human to triage.
//
// Fixture note: `project()` above creates only `.aida/sessions`, so there is
// no store at all and `spec_status()` returns `None` — which means every
// fixture above exercises the no-advance path *by accident*. The BUG-1769
// fixtures below give the tempdir a real store with `store()`, and the AC8
// control deliberately keeps a storeless one.
// trace:BUG-1769 | ai:claude

/// A real git-canonical store under `root`, holding `spec` at `status`. The
/// store is what `spec_status` reads, and it reads the working tree, so a
/// child can advance the spec with a plain `sed` and no commit.
fn store(root: &std::path::Path, spec: &str, status: aida_core::RequirementStatus) {
    use aida_core::DatabaseBackend;
    let store_root = root.join(".aida-store");
    std::fs::create_dir_all(&store_root).unwrap();
    aida_core::git_ops::init(&store_root).unwrap();
    aida_core::git_ops::configure_user(&store_root, "Test", "test@example.invalid").unwrap();
    let backend = crate::test_env::home_fixture_backend(&store_root).unwrap();
    let mut req = aida_core::Requirement::new(format!("spec {spec}"), "body".into());
    req.spec_id = Some(spec.to_string());
    req.status = status.clone();
    backend.add_requirement(req).unwrap();
    assert_eq!(
        crate::spec_status(root, spec).as_ref(),
        Some(&status),
        "fixture: the store must be readable by the shipped `spec_status`"
    );
}

/// Shell that advances `spec` to `Done` in the store, the way a child that
/// finished its work does, then exits 1 without a lease or a receipt. Use awk
/// plus mv instead of `sed -i`: BSD sed (macOS) requires a backup suffix for
/// `-i`, while GNU sed accepts the form used by the old fixture.
// trace:BUG-1776 | ai:codex
fn finish_then_lose_state(spec: &str) -> String {
    format!(
        r#"obj=$(find .aida-store/objects -name '{spec}.yaml' | head -1)
awk '{{ if ($0 ~ /^status: /) print "status: Done"; else print }}' "$obj" > "$obj.tmp"
mv "$obj.tmp" "$obj"
exit 1"#
    )
}

/// AC1 + AC5: the spec advanced to `Done` inside this run, so phase 1 is
/// treated as having succeeded — no replacement child launches, and the result
/// is not `LaunchRefused`. The injected forge hands back the PR the child
/// opened, so the run continues into CI + review exactly as a lease-bearing
/// child's would.
#[cfg(unix)]
#[test]
fn bug_1769_advance_during_the_run_resolves_the_pr_instead_of_relaunching() {
    let temp = tempfile::tempdir().unwrap();
    let root = project(&temp);
    store(&root, "NFR-56", aida_core::RequirementStatus::Approved);
    let advance = finish_then_lose_state("NFR-56");
    let stub = stub(&root, &advance, &advance);
    let mut forge = crate::forge::fake::RecordingForge::new();
    forge.open_for_branch = crate::forge::ChangeLookup::Found(crate::forge::ChangeRef {
        id: 4242,
        url: "https://example.invalid/pull/4242".into(),
        branch: "nfr-56".into(),
        base: "main".into(),
        title: Some("feat: the work the lost child finished".into()),
    });
    let mut d = driver(&root, "NFR-56", stub);
    d.forge_factory = Some(forge.factory());

    let outcome = d
        .run_implementer()
        .expect("a run that finished the work is not a phase failure");
    assert_eq!(outcome, ImplementerOutcome::PrOpened, "{outcome:?}");
    assert_eq!(
        attempts(&root).len(),
        1,
        "no replacement launch is spent on work that is already done: {:?}",
        attempts(&root)
    );
    assert_eq!(
        d.pr_number,
        Some(4242),
        "the resolved PR is carried forward"
    );
}

/// AC1: when no PR can be found or opened the run is `Inconclusive` — the
/// drain pauses and the spec keeps its status. The one thing this path must
/// never do is demote a spec this run finished, so it is never `LaunchRefused`
/// and never a `PhaseFailure`.
#[cfg(unix)]
#[test]
fn bug_1769_advance_with_no_locatable_pr_pauses_rather_than_demoting() {
    let temp = tempfile::tempdir().unwrap();
    let root = git_project(&temp);
    store(&root, "NFR-56", aida_core::RequirementStatus::InProgress);
    let advance = finish_then_lose_state("NFR-56");
    let stub = stub(&root, &advance, &advance);
    let forge = crate::forge::fake::RecordingForge::new();
    let mut d = driver(&root, "NFR-56", stub);
    d.forge_factory = Some(forge.factory());

    let outcome = d.run_implementer().expect("not a failure");
    let ImplementerOutcome::Inconclusive { reason, .. } = &outcome else {
        panic!("expected Inconclusive, got {outcome:?}");
    };
    assert!(
        reason.contains("this run finished the work"),
        "the reason says what the substrate read: {reason}"
    );
    assert!(
        reason.contains("Done"),
        "the reason names the status it read: {reason}"
    );
    assert_eq!(attempts(&root).len(), 1, "{:?}", attempts(&root));
}

/// AC1: a child that finished the work and merged its own PR resolves
/// `AlreadyMerged` (BUG-709), not a relaunch. The fixture's store has no
/// `origin`, so the branch probe is inconclusive rather than `Absent`, which
/// is the arm that consults the merged-PR lookup.
#[cfg(unix)]
#[test]
fn bug_1769_advance_whose_pr_already_merged_completes_the_drive() {
    let temp = tempfile::tempdir().unwrap();
    let root = git_project(&temp);
    store(&root, "NFR-56", aida_core::RequirementStatus::Approved);
    let advance = finish_then_lose_state("NFR-56");
    let stub = stub(&root, &advance, &advance);
    let mut forge = crate::forge::fake::RecordingForge::new();
    forge.merged_for_branch = crate::forge::ChangeLookup::Found(crate::forge::ChangeRef {
        id: 77,
        url: "https://example.invalid/pull/77".into(),
        branch: "nfr-56".into(),
        base: "main".into(),
        title: Some("feat: shipped end to end".into()),
    });
    let mut d = driver(&root, "NFR-56", stub);
    d.forge_factory = Some(forge.factory());

    let outcome = d.run_implementer().expect("not a failure");
    assert_eq!(
        outcome,
        ImplementerOutcome::AlreadyMerged { pr_number: 77 },
        "{outcome:?}"
    );
    assert_eq!(attempts(&root).len(), 1, "{:?}", attempts(&root));
}

/// AC7, the stale-Done control: a spec that was ALREADY `Done` when phase 1
/// began must still be refused exactly as it is today. This is the BUG-1524
/// behaviour — a genuine no-launch refusal has to stop the drain — and the
/// before/after comparison is the only thing separating it from the case
/// above.
#[cfg(unix)]
#[test]
fn bug_1769_a_spec_already_done_before_phase_1_still_shelves() {
    let temp = tempfile::tempdir().unwrap();
    let root = project(&temp);
    store(&root, "NFR-56", aida_core::RequirementStatus::Done);
    let stub = stub(&root, "exit 1", "exit 1");
    let mut d = driver(&root, "NFR-56", stub);

    let err = d.run_implementer().unwrap_err();
    assert_eq!(err.kind, FailureKind::LaunchRefused);
    assert_eq!(
        attempts(&root).len(),
        2,
        "the stale-Done refusal still spends its one replacement: {:?}",
        attempts(&root)
    );
    assert_eq!(
        d.phase1_entry_spec_status,
        Some(Some(aida_core::RequirementStatus::Done)),
        "the entry status is captured from the store at phase-1 entry"
    );
}

/// AC8, the no-advance control: a child that genuinely never launched and left
/// the spec where it was still spends the single replacement launch and still
/// shelves on the second loss. BUG-1629's recovery is preserved.
#[cfg(unix)]
#[test]
fn bug_1769_a_child_that_never_advanced_the_spec_still_retries_once_then_shelves() {
    let temp = tempfile::tempdir().unwrap();
    let root = project(&temp);
    store(&root, "NFR-56", aida_core::RequirementStatus::Approved);
    let stub = stub(&root, "exit 1", "exit 1");
    let mut d = driver(&root, "NFR-56", stub);

    let err = d.run_implementer().unwrap_err();
    assert_eq!(err.kind, FailureKind::LaunchRefused);
    assert_eq!(attempts(&root).len(), 2, "{:?}", attempts(&root));
    // AC3: the no-advance claim is scoped to the replacement launch and is
    // backed by the status the substrate read.
    assert!(
        err.reason
            .contains("that replacement launch did not advance NFR-56"),
        "{}",
        err.reason
    );
    assert!(
        err.reason.contains("the store reports NFR-56 as Approved"),
        "the message reports what it read, not an unverified claim: {}",
        err.reason
    );
    assert!(
        !err.reason.contains("NFR-56 was not advanced"),
        "the unqualified claim BUG-1817 made is gone: {}",
        err.reason
    );
    // AC4: the elapsed time is attributed to the child it belongs to, so the
    // phase total can no longer be read as this child's lifetime.
    assert!(
        err.reason.contains("that replacement child's own lifetime")
            && err.reason.contains("covers every launch in the phase"),
        "{}",
        err.reason
    );
}

/// AC8, storeless control: with no store at all `spec_status` returns `None`
/// at both ends. That is UNKNOWN, not "was not finished", so it must never
/// license the success path — the fail-safe answer is the pre-fix behaviour.
#[cfg(unix)]
#[test]
fn bug_1769_an_unreadable_store_keeps_the_pre_fix_behaviour() {
    let temp = tempfile::tempdir().unwrap();
    let root = project(&temp);
    let stub = stub(&root, "exit 1", "exit 1");
    let mut d = driver(&root, "NFR-56", stub);

    let err = d.run_implementer().unwrap_err();
    assert_eq!(err.kind, FailureKind::LaunchRefused);
    assert_eq!(attempts(&root).len(), 2, "{:?}", attempts(&root));
    assert_eq!(d.phase1_entry_spec_status, Some(None));
    assert!(
        err.reason.contains("unreadable"),
        "the message says the read failed rather than claiming a status: {}",
        err.reason
    );
}

/// AC2: the entry status is captured ONCE. `run_implementer` is re-entered by
/// the replacement launch, and a second capture would overwrite the entry
/// reading with a mid-run one — destroying the only thing that separates
/// "finished by this run" from the stale-Done refusal.
#[test]
fn bug_1769_the_entry_status_capture_is_idempotent() {
    let temp = tempfile::tempdir().unwrap();
    let root = project(&temp);
    store(&root, "NFR-56", aida_core::RequirementStatus::Approved);
    let mut d = driver(&root, "NFR-56", root.join("aida-stub"));

    d.capture_phase1_entry_spec_status();
    assert_eq!(
        d.phase1_entry_spec_status,
        Some(Some(aida_core::RequirementStatus::Approved))
    );

    let obj = root
        .join(".aida-store")
        .join("objects")
        .join("NFR")
        .join("000")
        .join("NFR-56.yaml");
    let body = std::fs::read_to_string(&obj).unwrap();
    std::fs::write(
        &obj,
        body.replace("\nstatus: Approved\n", "\nstatus: Done\n"),
    )
    .unwrap();
    assert_eq!(
        crate::spec_status(&root, "NFR-56"),
        Some(aida_core::RequirementStatus::Done),
        "fixture: the store now reads Done"
    );

    d.capture_phase1_entry_spec_status();
    assert_eq!(
        d.phase1_entry_spec_status,
        Some(Some(aida_core::RequirementStatus::Approved)),
        "a later call must not replace the entry reading with a mid-run one"
    );
}

/// AC1 + AC2 as a pure decision, including the fail-safe arms a driver test
/// cannot reach cheaply.
#[test]
fn bug_1769_advance_decision() {
    use aida_core::RequirementStatus as S;
    let advanced = crate::phase1_advanced_to_finished_during_run;

    assert!(advanced(Some(&S::Approved), Some(&S::Done)));
    assert!(advanced(Some(&S::InProgress), Some(&S::Done)));
    assert!(advanced(Some(&S::InProgress), Some(&S::Completed)));

    // The stale-Done confound: finished before the run began.
    assert!(!advanced(Some(&S::Done), Some(&S::Done)));
    assert!(!advanced(Some(&S::Completed), Some(&S::Completed)));
    assert!(!advanced(Some(&S::Done), Some(&S::Completed)));

    // Terminal but NOT finished work — reading these as success would turn a
    // declined spec into a shipped one.
    assert!(!advanced(Some(&S::Approved), Some(&S::Rejected)));
    assert!(!advanced(Some(&S::Approved), Some(&S::Superseded)));
    assert!(!advanced(Some(&S::InProgress), Some(&S::NeedsAttention)));

    // No advance at all.
    assert!(!advanced(Some(&S::InProgress), Some(&S::InProgress)));

    // UNKNOWN is never success: an unreadable reading at either end keeps the
    // pre-fix behaviour.
    assert!(!advanced(None, Some(&S::Done)));
    assert!(!advanced(Some(&S::Approved), None));
    assert!(!advanced(None, None));
}

// Host receipt -> child lease discovery -> real orchestration terminal result.
// trace:TASK-3608 | ai:codex
#[test]
fn task_3608_host_no_change_survives_lease_discovery() {
    for mode in 0..10 {
        let temp = tempfile::tempdir().unwrap();
        let root = git_project(&temp);
        if mode == 1 {
            // The old retry path mistakes this already-merged remote branch
            // for a publication by the current seat.
            git(&root, &["remote", "add", "origin", root.to_str().unwrap()]);
        }
        if mode >= 4 {
            let origin = temp.path().join("empty-origin.git");
            git(&root, &["init", "-q", "--bare", origin.to_str().unwrap()]);
            git(
                &root,
                &["remote", "add", "origin", origin.to_str().unwrap()],
            );
            assert!(matches!(
                super::probe_branch_on_origin(&root, "main"),
                super::BranchOriginProbe::Absent
            ));
        }
        let lane = "native-lease";
        crate::ship_from_seat::record_queue_exit(&root, lane, true, true, || {
            Ok(crate::ship_from_seat::QueueExitOutcome::NoChange)
        })
        .unwrap();
        let script = r#"cat > .aida/sessions/native-lease.toml <<EOF
id = "native-lease"
scope = "$spec"
slug = "main"
owner = "test"
worktree_path = "$PWD"
branch = "main"
started_at = "2026-09-24T00:00:00Z"
hostname = "test"
EOF
cat > .aida/sessions/native-lease.manifest.toml <<EOF
session_id = "native-lease"
planned_at = "2026-09-24T00:00:00Z"
plan_source = "queue work"
claude_session_id = "$sid"
items = []
EOF
exit 0"#;
        // trace:TASK-3749 | ai:codex — receipts never supersede fresh vetoes/failure.
        let script = match mode {
            7 => script.replace("exit 0", r#"printf '%s' '{"spec":"NFR-56","category":"design-fork","detail":"fresh punt"}' > "$AIDA_PUNT_SIGNAL_FILE"
exit 0"#),
            8 => script.replace("exit 0", r#"printf '%s' '{"spec":"NFR-56","branch":"main","reason":"fresh hold"}' > "$AIDA_HOLD_SIGNAL_FILE"
exit 0"#),
            9 => script.replace("exit 0", "exit 1"),
            _ => script.to_string(),
        };
        let stub = stub(&root, &script, &script);
        if mode == 3 {
            let body = std::fs::read_to_string(&stub).unwrap();
            std::fs::write(&stub, body.replace("  rm -f", "  exit 1\n  rm -f")).unwrap();
        }
        let mut forge = crate::forge::fake::RecordingForge::new();
        forge.merged_for_branch = crate::forge::ChangeLookup::Found(crate::forge::ChangeRef {
            id: 4242,
            url: "https://example.invalid/4242".into(),
            branch: "main".into(),
            base: "main".into(),
            title: None,
        });
        let mut d = driver(&root, "NFR-56", stub);
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = calls.clone();
        d.forge_factory = Some(std::sync::Arc::new(move |_, _| {
            let call = observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut current = forge.clone();
            if mode == 1 && call == 1 {
                current.open_for_branch =
                    crate::forge::ChangeLookup::Unreachable("temporary".into());
            }
            if mode == 2 {
                current.open_for_spec =
                    crate::forge::ChangeLookup::Unreachable("search unavailable".into());
            }
            // Never-pushed seats must not be shelved merely because the
            // branch lookup failed; a recovered lookup can confirm no-change.
            // trace:TASK-3608 | ai:codex
            if mode == 4 || (mode == 6 && call == 1) {
                current.open_for_branch =
                    crate::forge::ChangeLookup::Unreachable("branch API unavailable".into());
            }
            if mode == 5 {
                current.open_for_branch =
                    crate::forge::ChangeLookup::CliFailed("branch request failed".into());
            }
            Box::new(current)
        }));
        // Exercise the real retry loop with a driver-local wait override;
        // unrelated tests and production retain the normal backoff schedule.
        // trace:TASK-3608 | ai:codex
        d.retry_wait = Some(std::time::Duration::from_millis(1));
        // Exhaust branch-error cases immediately; modes 1 and 6 recover.
        d.drain_tuning.gh_verify_retries = if matches!(mode, 4 | 5) { 0 } else { 1 };
        // A confirmed no-change must bypass even a failing preflight.

        if mode >= 7 {
            let outcome = d.run_implementer();
            match mode {
                7 => assert!(
                    matches!(outcome, Ok(ImplementerOutcome::Punted { .. })),
                    "{outcome:?}"
                ),
                8 => assert!(
                    matches!(outcome, Ok(ImplementerOutcome::Held { .. })),
                    "{outcome:?}"
                ),
                9 => assert!(outcome.is_err(), "{outcome:?}"),
                _ => unreachable!(),
            }
            // An early failed exit may retain its receipt; it still cannot
            // classify as NoChange. Signal paths consume successful receipts.
            if mode != 9 {
                assert!(!crate::ship_from_seat::take_no_change(&root, lane));
            }
            continue;
        }

        let result = crate::auto_complete::orchestrate(
            &mut d,
            "NFR-56",
            crate::auto_complete::AutoCompleteVariant::Full,
            true,
            crate::auto_complete::EscalateMode::Blocks,
        );
        assert_eq!(result.exit_code, 0, "{result:?}");
        if matches!(mode, 2 | 4 | 5) {
            assert!(!result.no_change, "{result:?}");
            assert!(result.shipped_spec_id.is_none());
            assert!(result.shelved_reason.is_none());
            assert!(result.inconclusive_reason.is_some(), "{result:?}");
            let minimum_calls = if mode == 2 { 4 } else { 2 };
            assert!(calls.load(std::sync::atomic::Ordering::SeqCst) >= minimum_calls);
            continue;
        }
        assert!(result.no_change, "{result:?}");
        // Follow the real fresh result through the drain's persistence boundary.
        // trace:TASK-3608 | ai:codex
        crate::drain_state::DrainState::new_single("NFR-56", "test", false)
            .write(&root)
            .unwrap();
        crate::drain_state::set_member_result(&root, "NFR-56", &result, None);
        let persisted = crate::drain_state::DrainState::read(&root).unwrap();
        assert_eq!(
            persisted.members[0].state,
            crate::drain_state::STATE_NO_CHANGE
        );
        assert!(persisted.members[0].finished_at.is_some());

        if matches!(mode, 1 | 6) {
            assert!(calls.load(std::sync::atomic::Ordering::SeqCst) >= 4);
        }
        assert!(result.failed_phase.is_none());
        assert!(result.shelved_reason.is_none());
        assert!(result.shipped_spec_id.is_none());
        assert!(
            !crate::ship_from_seat::take_no_change(&root, lane),
            "the lease-scoped evidence is consumed once"
        );
        if mode == 3 {
            assert!(!list_leases(&root).is_empty());
            assert_eq!(d.implementer_lease.as_deref(), Some(lane));
        } else {
            assert!(list_leases(&root).is_empty(), "no-change releases the seat");
        }
    }
}

// trace:BUG-3130 | ai:codex
pub(super) fn lease_stub(root: &std::path::Path) -> std::path::PathBuf {
    let script = r#"cat > .aida/sessions/native-lease.toml <<EOF
id = "native-lease"
scope = "$spec"
slug = "main"
owner = "test"
worktree_path = "$PWD"
branch = "main"
started_at = "2026-09-24T00:00:00Z"
hostname = "test"
EOF
cat > .aida/sessions/native-lease.manifest.toml <<EOF
session_id = "native-lease"
planned_at = "2026-09-24T00:00:00Z"
plan_source = "queue work"
claude_session_id = "$sid"
items = []
EOF
exit 0"#;
    stub(root, script, script)
}

// trace:TASK-3608 | ai:codex
#[test]
fn task_3608_fresh_receipt_keeps_existing_pr() {
    let temp = tempfile::tempdir().unwrap();
    let root = git_project(&temp);
    crate::ship_from_seat::record_queue_exit(&root, "native-lease", true, true, || {
        Ok(crate::ship_from_seat::QueueExitOutcome::NoChange)
    })
    .unwrap();
    let exe = lease_stub(&root);
    let mut forge = crate::forge::fake::RecordingForge::new();
    forge.open_for_branch = crate::forge::ChangeLookup::Found(crate::forge::ChangeRef {
        id: 4242,
        url: "https://example.invalid/4242".into(),
        branch: "main".into(),
        base: "main".into(),
        title: None,
    });
    let mut d = driver(&root, "NFR-56", exe);
    d.forge_factory = Some(forge.factory());
    d.lifecycle_skip.no_preflight = true;
    use crate::auto_complete as ac;
    struct ThroughCi<'a>(&'a mut RealPhaseDriver);
    impl PhaseDriver for ThroughCi<'_> {
        fn run_implementer(&mut self) -> Result<ImplementerOutcome, ac::PhaseFailure> {
            self.0.run_implementer()
        }
        fn finish_ci(&mut self) -> Result<(), ac::PhaseFailure> {
            Ok(())
        }
        fn run_reviewer(&mut self) -> Result<ac::ReviewerOutcome, ac::PhaseFailure> {
            panic!("through-CI only")
        }
        fn merge(&mut self) -> Result<(), ac::PhaseFailure> {
            panic!("through-CI only")
        }
        fn pull(&mut self) -> Result<(), ac::PhaseFailure> {
            panic!("through-CI only")
        }
        fn build(&mut self) -> Result<(), ac::PhaseFailure> {
            panic!("through-CI only")
        }
        fn hint_context(&self) -> ac::HintContext {
            self.0.hint_context()
        }
    }
    let result = ac::orchestrate(
        &mut ThroughCi(&mut d),
        "NFR-56",
        ac::AutoCompleteVariant::ThroughCi,
        true,
        ac::EscalateMode::Blocks,
    );
    assert_eq!(result.exit_code, 0, "{result:?}");
    assert!(
        !result.no_change,
        "the existing PR proceeds to CI: {result:?}"
    );
    assert!(result.failure.is_none(), "{result:?}");
    assert_eq!(d.pr_number, Some(4242));
}

// A real watchdog termination must not turn an older receipt into success.
// trace:TASK-3608 | ai:codex
#[cfg(unix)]
#[test]
fn task_3608_receipt_cannot_override_watchdog() {
    let temp = tempfile::tempdir().unwrap();
    let root = git_project(&temp);
    let origin = temp.path().join("empty-origin.git");
    git(&root, &["init", "--bare", "-q", origin.to_str().unwrap()]);
    git(
        &root,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    crate::ship_from_seat::record_queue_exit(&root, "native-lease", true, true, || {
        Ok(crate::ship_from_seat::QueueExitOutcome::NoChange)
    })
    .unwrap();
    let script = r#"cat > .aida/sessions/native-lease.toml <<EOF
id = "native-lease"
scope = "$spec"
slug = "main"
owner = "test"
worktree_path = "$PWD"
branch = "main"
started_at = "2026-09-24T00:00:00Z"
hostname = "test"
EOF
cat > .aida/sessions/native-lease.manifest.toml <<EOF
session_id = "native-lease"
planned_at = "2026-09-24T00:00:00Z"
plan_source = "queue work"
claude_session_id = "$sid"
items = []
EOF
exit 0"#;
    let script = script.replace("exit 0", "touch .aida/watchdog-ready\nsleep 90");
    let exe = stub(&root, &script, &script);
    let mut d = driver(&root, "NFR-56", exe);
    // Wait for explicit child readiness, then trip the real ceiling.
    // trace:TASK-3608 | ai:codex
    // trace:TASK-3749 | ai:codex
    d.watchdog_ready = Some(root.join(".aida/watchdog-ready"));
    d.watchdog_poll = Some(std::time::Duration::from_millis(1));
    d.drain_tuning.ceiling = std::time::Duration::from_millis(1);
    d.lifecycle_skip.no_preflight = true;
    d.forge_factory = Some(crate::forge::fake::RecordingForge::new().factory());
    let failure = d.run_implementer().unwrap_err();
    assert_eq!(failure.kind, FailureKind::Watchdog, "{failure:?}");
    assert!(!crate::ship_from_seat::take_no_change(
        &root,
        "native-lease"
    ));
    assert!(
        d.implementer_lease.is_some(),
        "failed seat is retained for recovery"
    );
}
