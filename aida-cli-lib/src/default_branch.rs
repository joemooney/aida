// trace:TASK-3428 | ai:codex
use crate::{command_output_with_timeout_detail, BoundedCommandOutput};

// trace:TASK-4392 | ai:codex
const ORIGIN_MAIN: &str = "origin/main";

// ============================================================================
// `aida plan verify` — lint a docs/plans/ file against the structured
// template (TASK-92). Reports drifted line refs, missing files, and absent
// required sections; exits non-zero on any hard failure so it can run as a
// pre-commit hook. trace:TASK-93 | ai:claude
// ============================================================================

// `aida skill lint` — the forward-guard for skills that reference an
// implementation plan. A skill under `.claude/skills/` that points at a
// `docs/plans/*.md` file can rot when that plan drifts or is removed; this
// scans each skill for plan references, runs the same checks `aida plan
// verify` runs on each referenced plan (drifted refs / missing files / absent
// sections), and raw-glyph-checks the skill body. Read-only; never rewrites a
// plan or a skill. trace:TASK-927 | ai:claude

// ============================================================================
// TASK-94 — `aida plan helpers <spec>`. Derive a "Reusable helpers" section
// by walking the requirement graph (sibling / same-feature / same-tag specs)
// and harvesting those specs' `// trace:` comments from the codebase, so the
// implementer reuses existing helpers instead of re-inventing them.
// trace:TASK-94 | ai:claude
// ============================================================================

/// TASK-241: surface git linkage for a spec inside `aida show` — the
/// commits that reference it (AIDA commit format puts `(SPEC-ID)` in
/// the message), the files carrying its `trace:` comments, the branch +
/// worktree the work lives on, and PR state. Every sub-probe is
/// best-effort: a missing `gh`, an absent `origin/main`, or zero
/// matches degrades to a dim note rather than failing the show.
/// `--no-git` skips the whole section; `--verbose` un-caps the commit
/// list and adds per-commit diff stats. trace:TASK-241 | ai:claude
/// Resolve a refname for the default branch that is **known to exist**
/// in `project_root`, so callers can pass it to `git merge-base
/// --is-ancestor` without risking a `fatal: Not a valid object name <X>`
/// stderr splice when the repo's default branch is not `main`.
///
/// Resolution order:
///   1. `origin/HEAD` symbolic ref (the actual default branch on origin)
///   2. `init.defaultBranch` config — `origin/<name>` then bare `<name>`
///   3. The `"main"` / `"master"` literals — `origin/<name>` then bare
///
/// Returns `None` when no candidate ref exists; callers should then
/// skip the ancestor check rather than guess (the prior code passed
/// `"main"` as a literal, which leaked stderr on master-default repos).
/// trace:BUG-380 | ai:claude
pub(crate) fn resolve_default_branch_ref(project_root: &std::path::Path) -> Option<String> {
    resolve_with(false, || {
        let mut cmd = std::process::Command::new("git");
        cmd.arg("-C").arg(project_root);
        cmd
    })
}

// trace:TASK-4392 | ai:codex
pub(crate) fn resolve_status_default_ref(project_root: &std::path::Path) -> Option<String> {
    resolve_with(true, || aida_core::git_ops::host_git_command(project_root))
}

fn resolve_with(remote_first: bool, command: impl Fn() -> std::process::Command) -> Option<String> {
    let git = |args: &[&str]| -> std::result::Result<Option<String>, std::convert::Infallible> {
        Ok(command()
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim_end().to_string())
            .filter(|s| !s.is_empty()))
    };
    match walk_default_branch_candidates(git, remote_first, remote_first) {
        Ok(resolved) => resolved,
        Err(never) => match never {},
    }
}

/// The one default-branch candidate walk behind [`resolve_default_branch_ref`]
/// and [`resolve_default_branch_ref_until`]: `origin/HEAD`, then
/// `init.defaultBranch`, then `main` / `master`, each tried as `origin/<name>`
/// before `<name>`. `git` runs one git call and yields its trimmed, non-empty
/// stdout (`Ok(None)` on failure); an `Err` from it (the bounded twin's
/// deadline) stops the walk. Keeping the order here keeps show and the gates
/// agreeing on the default branch.
// trace:TASK-2000 trace:TASK-1999 | ai:claude
// trace:TASK-4392 | ai:codex
fn walk_default_branch_candidates<E>(
    mut git: impl FnMut(&[&str]) -> std::result::Result<Option<String>, E>,
    remote_first: bool,
    status_local_fallback: bool,
) -> std::result::Result<Option<String>, E> {
    if let Some(short) = git(&[
        "symbolic-ref",
        "--quiet",
        "--short",
        "refs/remotes/origin/HEAD",
    ])? {
        let head_commit = "refs/remotes/origin/HEAD^{commit}";
        if !remote_first || git(&["rev-parse", "--verify", "--quiet", head_commit])?.is_some() {
            return Ok(Some(short));
        }
    }

    if status_local_fallback && git(&["rev-parse", "--verify", "--quiet", ORIGIN_MAIN])?.is_some() {
        return Ok(Some(ORIGIN_MAIN.into()));
    }
    let mut candidates: Vec<String> = Vec::new();
    if let Some(cfg) = git(&["config", "--get", "init.defaultBranch"])? {
        candidates.push(cfg);
    }
    for lit in ["main", "master"] {
        if !candidates.iter().any(|c| c == lit) {
            candidates.push(lit.to_string());
        }
    }

    for name in &candidates {
        let origin = format!("origin/{}", name);
        if git(&["rev-parse", "--verify", "--quiet", &origin])?.is_some() {
            return Ok(Some(origin));
        }
        if !remote_first && git(&["rev-parse", "--verify", "--quiet", name])?.is_some() {
            return Ok(Some(name.clone()));
        }
    }
    for name in candidates.into_iter().filter(|_| status_local_fallback) {
        if git(&["rev-parse", "--verify", "--quiet", &name])?.is_some() {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

/// BUG-1993: resolving the default branch hit the caller's deadline before git
/// finished. Distinct from `Ok(None)` (no candidate ref exists in the repo),
/// so show/linkage callers render "unknown" instead of "not shipped" or "no
/// default branch".
// trace:BUG-1993 | ai:antigravity
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DefaultBranchResolveTimedOut;

/// [`resolve_default_branch_ref`] bounded by `deadline`, for `aida show`
/// linkage callers only (non-show gate callers use the unbounded
/// [`resolve_default_branch_ref`] so a slow git call never fails open as
/// "no default branch"). Returns `Err` when the deadline expires before or
/// during any git subprocess.
// trace:BUG-1993 | ai:antigravity
pub(crate) fn resolve_default_branch_ref_until(
    project_root: &std::path::Path,
    deadline: std::time::Instant,
) -> std::result::Result<Option<String>, DefaultBranchResolveTimedOut> {
    use std::process::Command as PCmd;
    let git = |args: &[&str]| -> std::result::Result<Option<String>, DefaultBranchResolveTimedOut> {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(DefaultBranchResolveTimedOut);
        }
        let mut cmd = PCmd::new("git");
        cmd.arg("-C").arg(project_root).args(args);
        match command_output_with_timeout_detail(cmd, remaining) {
            BoundedCommandOutput::Completed(o) if o.status.success() => Ok(Some(
                String::from_utf8_lossy(&o.stdout).trim_end().to_string(),
            )
            .filter(|s| !s.is_empty())),
            BoundedCommandOutput::TimedOut => Err(DefaultBranchResolveTimedOut),
            _ => Ok(None),
        }
    };

    walk_default_branch_candidates(git, false, false)
}

/// The project's default branch as it stands on origin, for reports that count
/// what has landed. In order:
///   1. the branch `origin/HEAD` names, if that ref still exists (a rename and
///      a prune leave `origin/HEAD` naming a branch that is gone)
///   2. `origin/main`, if it exists
///   3. the answer of [`resolve_default_branch_ref`], if it is on origin
///
/// A bare local branch is no answer here: it may hold work that never landed,
/// so it is refused like a missing ref.
// trace:STORY-3529 | ai:claude
pub(crate) fn origin_default_branch_ref(project_root: &std::path::Path) -> anyhow::Result<String> {
    let git = |args: &[&str]| {
        let mut cmd = std::process::Command::new("git");
        let Ok(out) = cmd.arg("-C").arg(project_root).args(args).output() else {
            return Ok(None);
        };
        let text = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
        Ok((out.status.success() && !text.is_empty()).then_some(text))
    };
    origin_default_branch_ref_with(git)
}

// trace:TASK-4391 | ai:codex
pub(crate) fn origin_default_branch_ref_with(
    mut git: impl FnMut(&[&str]) -> anyhow::Result<Option<String>>,
) -> anyhow::Result<String> {
    let head = "refs/remotes/origin/HEAD";
    for name in git(&["symbolic-ref", "--quiet", "--short", head])?
        .into_iter()
        .chain([ORIGIN_MAIN.to_string()])
        .filter(|name| name.starts_with("origin/"))
    {
        let commit = format!("{name}^{{commit}}");
        if git(&["rev-parse", "--verify", "--quiet", &commit])?.is_some() {
            return Ok(name);
        }
    }
    // trace:TASK-4392 | ai:codex
    walk_default_branch_candidates(git, true, false)?
        .filter(|name| name.starts_with("origin/"))
        .ok_or_else(|| anyhow::anyhow!("the project's default branch on origin could not be found"))
}

/// A repository with two commits on its local branch. Each `(branch, rev)` in
/// `origin` becomes `origin/<branch>`; the first one is origin's default.
// trace:STORY-3529 | ai:claude
#[cfg(test)]
pub(crate) fn landed_fixture(origin: &[(&str, &str)]) -> tempfile::TempDir {
    use crate::test_git::submodule::{commit, git, repo, stage};
    let temp = repo();
    let root = temp.path();
    stage(root, "landed", "HEAD");
    commit(root, "second");
    for (branch, rev) in origin {
        let name = format!("refs/remotes/origin/{branch}");
        git(root, &["update-ref", &name, rev]);
    }
    if let Some((branch, _)) = origin.first() {
        let name = format!("refs/remotes/origin/{branch}");
        git(root, &["symbolic-ref", "refs/remotes/origin/HEAD", &name]);
    }
    temp
}

/// Origins whose default branch holds both commits; the last has an old `main`.
#[cfg(test)]
pub(crate) const TWO_LANDED: [&[(&str, &str)]; 3] = [
    &[("trunk", "HEAD")],
    &[("main", "HEAD")],
    &[("trunk", "HEAD"), ("main", "HEAD~1")],
];

/// Both commits are on `origin/main`, but `origin/HEAD` does not say so:
/// dangling after a rename and a prune; unset beside a configured local
/// `master`; the same with an old `origin/master`.
// trace:STORY-3529 | ai:claude
#[cfg(test)]
pub(crate) fn stale_head_fixtures() -> [tempfile::TempDir; 3] {
    use crate::test_git::submodule::git;
    let [head, old] = ["refs/remotes/origin/HEAD", "refs/remotes/origin/master"];
    [0, 1, 2].map(|state| {
        let temp = landed_fixture(&[("main", "HEAD")]);
        let root = temp.path();
        if state == 0 {
            git(root, &["symbolic-ref", head, old]);
            return temp;
        }
        git(root, &["symbolic-ref", "--delete", head]);
        git(root, &["config", "init.defaultBranch", "master"]);
        git(root, &["update-ref", "refs/heads/master", "origin/main"]);
        if state == 2 {
            git(root, &["update-ref", old, "origin/main~1"]);
        }
        temp
    })
}

// trace:STORY-3529 | ai:claude
#[test]
fn a_stale_or_missing_origin_head_yields_origin_main() {
    let read = |temp: &tempfile::TempDir| origin_default_branch_ref(temp.path()).ok();
    let found = stale_head_fixtures().map(|temp| read(&temp));
    assert_eq!(found, [(); 3].map(|_| Some("origin/main".to_string())));
}

// trace:TASK-HOME-2183.AC1 | ai:codex
// trace:TASK-4392 | ai:codex
#[test]
fn task_home_2183_dangling_origin_head() {
    let repo = landed_fixture(&[]);
    crate::test_git::submodule::git(
        repo.path(),
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/pruned",
        ],
    );
    assert_eq!(
        resolve_status_default_ref(repo.path()).as_deref(),
        Some("main")
    );
    assert_eq!(
        resolve_default_branch_ref(repo.path()).as_deref(),
        Some("origin/pruned")
    );
}
