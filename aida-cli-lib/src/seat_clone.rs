//! BUG-2169: the private clone a contained seat works in.
//!
//! A contained seat in a linked worktree can only run git by writing the main
//! checkout's shared common gitdir (`objects/`, `refs/`, `logs/`). Read-only
//! file binds inside a writable directory do not hold under bwrap (rename the
//! parent aside; a host lock-then-rename detaches the bind), so the advisor's
//! ruling is that a contained seat gets a PRIVATE CLONE instead:
//! `git clone --reference <main> <origin>` into a seat-owned directory. Main's
//! `.git` stays wholly read-only to the seat, which pushes to origin. See
//! `docs/plans/2026-10-16-bug-2169-contained-clone.md`.
//!
//! This module is the ONLY code that may run git with a seat clone as the
//! repository or working directory (advisor signoff, condition 1). A clone's
//! `.git/config`, `hooks/` and `info/` are seat-writable, so host git there
//! would run seat-planted configuration outside the sandbox. Everything else
//! learns about a clone from plain files: the host-owned marker, the
//! alternates line and the lease.
//! trace:BUG-2169 | ai:claude

use std::path::{Path, PathBuf};

use crate::leases::SessionLease;
use aida_core::primary_checkout::{refuse_primary_checkout, remove_checkout};
use anyhow::{Context, Error, Result};

/// Where `create` writes the marker naming the clone's main checkout,
/// relative to the clone root. `.aida/*` is excluded from git in the clone.
// trace:BUG-2169 | ai:claude
pub(crate) use aida_core::seat_clone_detect::{CLONE_DIR_PREFIX, MARKER_RELATIVE};

/// Where [`crate::worktree_gc::main_worktree_root_from`] points a seat clone
/// that does not verify: a path under `/dev/null`, so every read, write or
/// `git -C` aimed at it fails instead of treating the clone as main.
// trace:BUG-2169 | ai:claude
pub(crate) const UNVERIFIED_MAIN_SENTINEL: &str = "/dev/null/aida-unverified-seat-clone";

/// The namespace of the base pins `create` writes in the MAIN checkout, so
/// main's `gc` never prunes objects a clone borrows through alternates.
// trace:BUG-2169 | ai:claude
pub(crate) const PIN_PREFIX: &str = "refs/aida/seats/";

/// Set on every git command this module spawns. It only tags the invocation
/// so the condition-1 test can tell the accessor's own git from anyone
/// else's; it grants nothing.
// trace:BUG-2169 | ai:claude
pub(crate) const ACCESSOR_ENV: &str = "AIDA_SEAT_CLONE_ACCESSOR";

/// What kind of tree a session lease's `worktree_path` is. Leases written
/// before BUG-2169 carry no key and read as `Worktree`.
// trace:BUG-2169 | ai:claude
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum TreeKind {
    /// A linked worktree of the main checkout (`git worktree add`, the pool).
    #[default]
    Worktree,
    /// A contained seat's private clone, made by [`create`].
    Clone,
}

impl TreeKind {
    /// For `skip_serializing_if`: a worktree lease is written exactly as it
    /// was before BUG-2169.
    pub(crate) fn is_worktree(&self) -> bool {
        *self == TreeKind::Worktree
    }
}

/// The `[contained] seat_tree` knob: which tree a CONTAINED seat gets. The
/// default is `clone` since slice S4c (TASK-2053); `worktree` opts out.
// trace:BUG-2169 | trace:TASK-2053 | ai:claude
pub(crate) fn seat_tree_knob(project_root: &Path) -> Result<TreeKind> {
    let cfg = crate::read_project_config_value(project_root);
    parse_seat_tree_knob(crate::config_lookup(cfg.as_ref(), "contained", "seat_tree"))
}

/// Whether `[contained] seat_tree` is set at all, rather than defaulted.
// trace:TASK-2053 | ai:claude
pub(crate) fn seat_tree_is_explicit(project_root: &Path) -> bool {
    let cfg = crate::read_project_config_value(project_root);
    crate::config_lookup(cfg.as_ref(), "contained", "seat_tree").is_some()
}

/// Parse a raw `[contained] seat_tree` value. Absent means `clone`; an
/// unknown value is an error, so a typo never silently picks a posture.
// trace:BUG-2169 | trace:TASK-2053 | ai:claude
pub(crate) fn parse_seat_tree_knob(raw: Option<&toml::Value>) -> Result<TreeKind> {
    let Some(raw) = raw else {
        return Ok(TreeKind::Clone);
    };
    match raw
        .as_str()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("worktree") => Ok(TreeKind::Worktree),
        Some("clone") => Ok(TreeKind::Clone),
        _ => anyhow::bail!(
            "[contained] seat_tree value `{raw}` is not recognised — expected `worktree` (a \
             linked worktree of the main checkout) or `clone` (a private clone per contained seat)"
        ),
    }
}

/// The tree a session gets: a clone only when the seat is contained AND the
/// knob says `clone`. Uncontained seats always keep worktrees, and their
/// launches never read the knob.
// trace:BUG-2169 | ai:claude
pub(crate) fn tree_kind_for_launch(project_root: &Path, contained_seat: bool) -> Result<TreeKind> {
    if !contained_seat {
        return Ok(TreeKind::Worktree);
    }
    seat_tree_knob(project_root)
}

/// What a contained launch asks of its tree, for [`default_clone_fallback`].
// trace:TASK-2053 | ai:claude
pub(crate) struct CloneLaunch {
    pub(crate) review: bool,
    pub(crate) reentry: bool,
    /// An explicit --path that is not an `aida-seat-*` directory directly in
    /// the worktree parent ([`is_seat_clone_location`]).
    pub(crate) path_not_seat_location: bool,
    pub(crate) has_origin: bool,
}

/// The tree a contained launch gets once the default is `clone`, plus a
/// one-line note when it falls back. With the knob unset, a launch a clone
/// cannot serve keeps a worktree and says why; never silently. With an
/// explicit `seat_tree = "clone"` a missing origin refuses here, and the
/// other cases refuse later in session start with their own reasons.
// trace:TASK-2053 | ai:claude
pub(crate) fn default_clone_fallback(
    kind: TreeKind,
    explicit: bool,
    launch: &CloneLaunch,
) -> Result<(TreeKind, Option<String>)> {
    if kind != TreeKind::Clone {
        return Ok((kind, None));
    }
    if explicit {
        if !launch.has_origin {
            anyhow::bail!(
                "[contained] seat_tree = \"clone\" needs an `origin` remote to clone from, and \
                 this checkout has none: add an origin remote or set seat_tree = \"worktree\""
            );
        }
        return Ok((kind, None));
    }
    let why = if !launch.has_origin {
        "this checkout has no `origin` remote to clone from"
    } else if launch.review {
        "a review session runs in a worktree"
    } else if launch.reentry {
        "it re-enters an existing worktree"
    } else if launch.path_not_seat_location {
        "its --path is not an `aida-seat-*` directory directly in the worktree parent"
    } else {
        return Ok((kind, None));
    };
    Ok((
        TreeKind::Worktree,
        Some(format!(
            "this contained seat gets a linked worktree, not a private clone: {why}"
        )),
    ))
}

/// A fresh directory for a seat clone of `project_root` working `slug`:
/// `aida-seat-<project>-<slug>[-N]` under `[worktree_pool] worktree_parent`
/// (or beside the project), the first name that does not exist yet.
// trace:BUG-2169 | ai:claude
pub(crate) fn clone_path(project_root: &Path, slug: &str) -> Result<PathBuf> {
    let project = project_root
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("project");
    let parent = crate::worktree_gc::worktree_pool_config_worktree_parent(project_root);
    for n in 1..=50 {
        let name = if n == 1 {
            format!("{CLONE_DIR_PREFIX}{project}-{slug}")
        } else {
            format!("{CLONE_DIR_PREFIX}{project}-{slug}-{n}")
        };
        let path = aida_core::worktree_pool::worktree_placement_path(
            project_root,
            &name,
            parent.as_deref(),
        );
        if !path.exists() {
            return Ok(path);
        }
    }
    anyhow::bail!(
        "no free seat-clone directory for `{slug}` next to {} (aida-seat-{project}-{slug} through \
         -50 all exist); remove stale seat clones first",
        project_root.display()
    )
}

/// The base-pin ref for the clone at `clone_root`: `refs/aida/seats/<dir>`.
// trace:BUG-2169 | ai:claude
pub(crate) fn pin_ref(clone_root: &Path) -> Option<String> {
    let name = clone_root.file_name()?.to_str()?;
    let valid = !name.is_empty()
        && !name.starts_with('.')
        && !name.ends_with(".lock")
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    valid.then(|| format!("{PIN_PREFIX}{name}"))
}

/// The host-owned record `create` writes at [`MARKER_RELATIVE`]. A seat can
/// rewrite it, so it is a HINT: [`main_for`] trusts it only when the
/// alternates line and a lease in that main agree.
// trace:BUG-2169 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct SeatCloneMarker {
    pub(crate) main: PathBuf,
    pub(crate) branch: String,
    pub(crate) base_sha: String,
    pub(crate) origin_url: String,
    pub(crate) pin: String,
}

/// What [`create`] made.
// trace:BUG-2169 | ai:claude
#[derive(Debug, Clone)]
pub(crate) struct CreatedClone {
    pub(crate) path: PathBuf,
    pub(crate) base_sha: String,
    pub(crate) pin: String,
}

/// The refusal for a path inside a seat clone that does not verify.
// trace:BUG-2169 | ai:claude
pub(crate) fn unverified_refusal(clone_root: &Path) -> anyhow::Error {
    anyhow::anyhow!(
        "{} is a contained seat's private clone, but its marker, alternates and lease do not \
         agree on a main checkout, so it is not used as one. Run this from the main checkout.",
        clone_root.display()
    )
}

/// A git command tagged as this module's own. `dir` is passed with `-C`.
fn git(dir: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new("git");
    cmd.env(ACCESSOR_ENV, "1").arg("-C").arg(dir);
    cmd
}

/// Run `cmd`; its trimmed stdout on success, otherwise an error carrying
/// git's stderr.
fn run(mut cmd: std::process::Command, what: &str) -> Result<String> {
    let out = cmd
        .output()
        .with_context(|| format!("could not run git to {what}"))?;
    if !out.status.success() {
        anyhow::bail!(
            "git could not {what}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Only failure of the origin-clone command permits the unset knob to
/// fall back. Destination preparation, pinning and checkout failures still refuse.
// trace:TASK-2300 | ai:codex
// trace:BUG-3115 | ai:codex
#[derive(Debug)]
struct OriginCloneFailure(String, Option<String>, String);

impl std::fmt::Display for OriginCloneFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for OriginCloneFailure {}

/// An explicit clone never downgrades; the default names the origin failure.
// trace:TASK-2300 | ai:codex
pub(crate) fn origin_failure_fallback(explicit: bool, err: &Error) -> Option<(String, &str)> {
    if explicit {
        return None;
    }
    let mut note = "this contained seat gets a linked worktree because cloning from `origin` failed or timed out; check origin reachability and credentials".to_string();
    let OriginCloneFailure(_, timeout, failure) = err.downcast_ref()?;
    if let Some(detail) = timeout {
        note.push('\n');
        note.push_str(detail);
    }
    Some((note, timeout.as_deref().unwrap_or(failure)))
}

/// The loud refusal when a contained seat cannot get its clone. Callers may
/// fall back only for a typed origin failure with the knob unset.
// trace:TASK-2300 | ai:codex
fn refusal(dest: &Path, error: anyhow::Error) -> anyhow::Error {
    anyhow::anyhow!(
        "cannot create the private clone this contained seat needs at {}: {error:#}\n\
         This clone refusal never falls back to a shared worktree. Fix the cause and retry, set \
         `[contained] seat_tree = \"worktree\"`, or launch from an uncontained shell.",
        dest.display()
    )
}

/// Fetch the explicit base before allocating a seat. Resolve our own ref so
/// concurrent fetches cannot replace the selected commit via a tracking ref
/// or FETCH_HEAD.
// trace:BUG-2673 | ai:codex
pub(crate) fn fetch_explicit_base(main: &Path, branch: &str) -> Result<String> {
    crate::git_arg_guard::reject_option_like("--base", branch)?;
    let source = format!("refs/heads/{branch}");
    let mut validate = git(main);
    validate.args(["check-ref-format", &source]);
    run(validate, &format!("validate --base branch `{branch}`"))?;

    let target = format!("refs/aida/seat-base-fetch/{}", uuid::Uuid::new_v4());
    let mut fetch = aida_core::git_ops::host_remote_git_command(main, "origin");
    fetch
        .env(ACCESSOR_ENV, "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env(
            "GIT_SSH_COMMAND",
            crate::forge::batch_mode_ssh_command(main),
        )
        .stdin(std::process::Stdio::null())
        .args([
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-recurse-submodules",
            "--no-write-fetch-head",
            "origin",
        ])
        .arg(format!("{source}:{target}"));
    const CAP: u64 = 1024 * 1024;
    let result = (|| {
        match crate::command_output_with_timeout_capped(
            fetch,
            std::time::Duration::from_secs(30),
            CAP,
        ) {
            crate::BoundedCommandOutput::Completed(out)
                if out.stdout.len() as u64 > CAP || out.stderr.len() as u64 > CAP =>
            {
                anyhow::bail!("output exceeded the capture limit")
            }
            crate::BoundedCommandOutput::Completed(out) if out.status.success() => {}
            crate::BoundedCommandOutput::Completed(out) => {
                anyhow::bail!("{}", String::from_utf8_lossy(&out.stderr).trim())
            }
            crate::BoundedCommandOutput::TimedOut => anyhow::bail!("git fetch timed out"),
            crate::BoundedCommandOutput::SpawnFailed => anyhow::bail!("could not start git fetch"),
        }
        let mut resolve = git(main);
        resolve.args(["rev-parse", "--verify", &format!("{target}^{{commit}}")]);
        run(resolve, "resolve the fetched commit")
    })();
    let mut cleanup = git(main);
    cleanup.args(["update-ref", "-d", &target]);
    let cleaned = run(cleanup, "remove the temporary seat base ref");
    let sha = result.map_err(|error| {
        anyhow::anyhow!("could not fetch --base `{branch}` from origin: {error:#}")
    })?;
    cleaned?;
    Ok(sha)
}

/// Create the private clone for a contained seat. Runs HOST side, before any
/// sandbox exists:
///
/// 1. resolve `base_ref` to a commit in `main` (the base is main's view);
/// 2. create the empty `dest`, then pin the base at `refs/aida/seats/<dir>`
///    in `main`;
/// 3. `git clone --reference <main> --no-checkout -- <origin> <dest>`;
/// 4. check out `branch` at that commit (present through alternates);
/// 5. exclude AIDA runtime files and write the marker.
///
/// Every failure refuses clone creation and attempts to remove its directory
/// and pin. Cleanup failure retains recovery evidence and prevents fallback.
/// This function never creates a worktree.
// trace:BUG-2169 | ai:claude
pub(crate) fn create(
    main: &Path,
    dest: &Path,
    branch: &str,
    base_ref: &str,
) -> Result<CreatedClone> {
    if !main.join(".git").is_dir() {
        return Err(refusal(
            dest,
            anyhow::anyhow!(
                "{} is not a main checkout with its own .git directory",
                main.display()
            ),
        ));
    }
    if dest.exists() {
        return Err(refusal(
            dest,
            anyhow::anyhow!("the directory already exists"),
        ));
    }
    // Host code recognises a clone by this name even after the seat deletes
    // its marker, so no clone is ever made under another name.
    let named = dest
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with(CLONE_DIR_PREFIX));
    if !named {
        return Err(refusal(
            dest,
            anyhow::anyhow!("a seat clone's directory name must start with `{CLONE_DIR_PREFIX}`"),
        ));
    }
    let Some(pin) = pin_ref(dest) else {
        return Err(refusal(
            dest,
            anyhow::anyhow!("the directory name cannot be used in a git ref"),
        ));
    };
    crate::git_arg_guard::reject_option_like("--branch", branch).map_err(|e| refusal(dest, e))?;
    crate::git_arg_guard::reject_option_like("--base", base_ref).map_err(|e| refusal(dest, e))?;

    let mut resolve = git(main);
    resolve.args([
        "rev-parse",
        "--verify",
        "--quiet",
        crate::git_arg_guard::END_OF_OPTIONS,
        &format!("{base_ref}^{{commit}}"),
    ]);
    let base_sha = run(
        resolve,
        &format!("resolve `{base_ref}` in the main checkout"),
    )
    .map_err(|e| refusal(dest, e))?;
    let mut origin = git(main);
    origin.args(["config", "--get", "remote.origin.url"]);
    let origin_url = run(origin, "read the main checkout's origin URL")
        .ok()
        .filter(|u| !u.is_empty())
        .ok_or_else(|| {
            refusal(
                dest,
                anyhow::anyhow!("the main checkout has no `origin` remote to clone from"),
            )
        })?;

    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create {}", parent.display()))
            .map_err(|e| refusal(dest, e))?;
    }
    release_stale_pin(main, dest, &pin).map_err(|e| refusal(dest, e))?;

    // Claim the (empty) directory BEFORE the pin, so a pin never exists
    // without its clone directory: reap releases a pin with no clone lease
    // only when the directory is gone, and the lease is written after
    // `create` returns. `create_dir` also fails when another launch claimed
    // the same path first. `git clone` accepts an empty directory.
    // trace:TASK-2053 | ai:claude
    std::fs::create_dir(dest)
        .with_context(|| format!("create {}", dest.display()))
        .map_err(|e| refusal(dest, e))?;
    let mut pin_cmd = git(main);
    // An empty old value makes `update-ref` refuse when the pin already exists.
    pin_cmd.args(["update-ref", &pin, &base_sha, ""]);
    if let Err(error) = run(pin_cmd, &format!("pin {pin} in the main checkout")) {
        let _ = std::fs::remove_dir(dest);
        return Err(refusal(dest, error));
    }

    let made = clone_and_checkout(main, dest, branch, &base_sha, &origin_url, &pin);
    if let Err(error) = made {
        return Err(cleanup_failed_clone(main, dest, &pin, error));
    }
    Ok(CreatedClone {
        path: dest.to_path_buf(),
        base_sha,
        pin,
    })
}

/// A pin left behind for `dest` whose clone is gone blocks every later launch
/// at that path ("reference already exists"). Release it when no clone
/// directory and no clone lease account for it; `release_orphan_pin`
/// re-checks both and deletes only while the pin still names the commit read
/// here. A pin a lease still names (or a clone that appeared meanwhile) is
/// never touched: the launch refuses instead.
// trace:BUG-2772 | ai:claude
fn release_stale_pin(main: &Path, dest: &Path, pin: &str) -> Result<()> {
    let mut read = git(main);
    read.args(["rev-parse", "--verify", "--quiet", pin]);
    let Some(oid) = run(read, &format!("read {pin}"))
        .ok()
        .filter(|o| !o.is_empty())
    else {
        return Ok(());
    };
    let orphan = OrphanPin {
        pin: pin.to_string(),
        oid: oid.clone(),
        clone: dest.to_path_buf(),
        clone_exists: false,
    };
    if !release_orphan_pin(main, &orphan)? {
        anyhow::bail!(
            "the base pin {pin} is still held: a session lease names this clone, or its \
             directory appeared meanwhile; end that session (`aida session end <id>`) first"
        );
    }
    eprintln!(
        "released the stale base pin {pin} (at {short}): its clone {} is gone and no lease \
         names it",
        dest.display(),
        short = &oid[..oid.len().min(12)]
    );
    Ok(())
}

/// Retire the mail of a clone this process is still creating, before it is
/// removed. No lease exists yet, so there is no host-recorded binding to
/// look up; the binding is this process's own: it cloned `dest` from `main`
/// moments ago, and no seat has run in it. The clone is fenced under main's
/// anchor like any bound clone, so a refusal (or a `main` that cannot be
/// resolved) keeps it; it is never removed unfenced because it looks empty
/// (C SKETCH section 5).
// trace:STORY-1843 | ai:claude
fn retire_unfinished_clone(
    main: &Path,
    dest: &Path,
    reason: &str,
) -> aida_core::mailbox_lifecycle::guard::Gate {
    let main = main.canonicalize().ok();
    aida_core::mailbox_lifecycle::guard::retire_clone_checkout(main.as_deref(), dest, reason)
}

/// Preserve origin-failure eligibility only after removing both allocations.
// trace:TASK-2300 | ai:codex
fn cleanup_failed_clone(
    main: &Path,
    dest: &Path,
    pin: &str,
    error: anyhow::Error,
) -> anyhow::Error {
    if dest.exists() {
        // Fenced under main's anchor through the creator's own binding (see
        // `retire_unfinished_clone`). trace:STORY-1843 | ai:claude
        let retirement = match retire_unfinished_clone(main, dest, "failed clone") {
            Ok(retirement) => retirement,
            Err(kept) => return refusal(dest, anyhow::anyhow!("{error:#}; {kept}")),
        };
        // The quiet re-check runs right before the removal. trace:STORY-1843 | ai:claude
        if let Err(cleanup) = aida_core::mailbox_lifecycle::guard::remove_retired(
            dest,
            retirement,
            || remove_checkout(dest, main),
            aida_core::mailbox_lifecycle::guard::Retirement::complete,
        ) {
            return refusal(
                dest,
                anyhow::anyhow!("{error:#}; clone cleanup failed: {cleanup}"),
            );
        }
    }
    if let Err(cleanup) = release_pin(main, pin) {
        return refusal(
            dest,
            anyhow::anyhow!("{error:#}; base-pin cleanup failed: {cleanup:#}"),
        );
    }
    // trace:BUG-3115 | ai:codex
    let mut failure = match error.downcast::<OriginCloneFailure>() {
        Ok(failure) => failure,
        Err(error) => return refusal(dest, error),
    };
    let mut message = failure.0;
    if failure.1.is_some() {
        message.push_str(" Nothing was started. It is safe to try again.");
    }
    failure.0 = refusal(dest, anyhow::anyhow!(message)).to_string();
    anyhow::Error::new(failure)
}

// trace:TASK-2300 BUG-3115 | ai:codex
const ORIGIN_CLONE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

fn run_origin_clone(main: &Path, cmd: std::process::Command) -> Result<()> {
    const CAP: u64 = 1024 * 1024;
    #[cfg(not(test))]
    let timeout = ORIGIN_CLONE_TIMEOUT;
    #[cfg(test)]
    let timeout = tests::CLONE_LIMIT.get();
    let start = std::time::Instant::now();
    match crate::command_output_with_timeout_capped(cmd, timeout, CAP) {
        crate::BoundedCommandOutput::Completed(out)
            if out.stdout.len() as u64 > CAP || out.stderr.len() as u64 > CAP =>
        {
            anyhow::bail!("origin clone output exceeded the capture limit")
        }
        crate::BoundedCommandOutput::Completed(out) if out.status.success() => Ok(()),
        crate::BoundedCommandOutput::Completed(out) => {
            let message = format!(
                "git could not clone origin: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
            let detail = crate::gitlab_project_create::redact_url_userinfo(
                message.lines().next().unwrap_or_default(),
            );
            Err(OriginCloneFailure(message, None, detail).into())
        }
        crate::BoundedCommandOutput::TimedOut => {
            let seconds = start.elapsed().as_secs_f64();
            let path = crate::cast_recording::shell_quote(&main.to_string_lossy());
            let detail = format!(
                "git clone from origin timed out after {seconds:.3} seconds (limit: {} seconds). \
                 A common cause is that this checkout fetches only some branches, so the clone \
                 loads the others from origin. Check with `git -C {path} config --get-all remote.origin.fetch`.",
                timeout.as_secs_f64()
            );
            Err(anyhow::Error::new(OriginCloneFailure(
                detail.clone(),
                Some(detail),
                String::new(),
            )))
        }
        crate::BoundedCommandOutput::SpawnFailed => {
            anyhow::bail!("could not start git to clone origin")
        }
    }
}

fn clone_and_checkout(
    main: &Path,
    dest: &Path,
    branch: &str,
    base_sha: &str,
    origin_url: &str,
    pin: &str,
) -> Result<()> {
    let mut clone = std::process::Command::new("git");
    clone
        .env(ACCESSOR_ENV, "1")
        // `--no-hardlinks`: a local-path origin is otherwise hardlinked into the
        // seat's objects, so the seat could rewrite origin's packs in place.
        .args([
            "clone",
            "--quiet",
            "--no-checkout",
            "--no-hardlinks",
            "--reference",
        ]);
    clone.arg(main).arg("--").arg(origin_url).arg(dest);
    // Bound unreachable transports and disable terminal credential prompts.
    // Clone stderr may contain credentials from the URL, so the fallback note
    // is generic; explicit clone refusals retain the existing diagnostics.
    // trace:TASK-2300 | ai:codex
    clone
        .env("GIT_TERMINAL_PROMPT", "0")
        // ssh ignores GIT_TERMINAL_PROMPT and the null stdin: it opens
        // /dev/tty for passphrase and host-key prompts, and in the timeout
        // runner's own process group it stops on SIGTTIN until the full 30s
        // timeout. Batch mode makes an ssh origin that needs interaction fail
        // at once, keeping any configured ssh command.
        // trace:TASK-2272 | ai:claude (TASK-2318)
        .env(
            "GIT_SSH_COMMAND",
            crate::forge::batch_mode_ssh_command(main),
        )
        .stdin(std::process::Stdio::null());
    run_origin_clone(main, clone)?;

    let mut checkout = git(dest);
    checkout.args(["checkout", "--quiet", "--no-track", "-b", branch, base_sha]);
    run(checkout, &format!("check out `{branch}` at {base_sha}"))?;

    let exclude = dest.join(".git").join("info").join("exclude");
    if let Some(dir) = exclude.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let existing = std::fs::read_to_string(&exclude).unwrap_or_default();
    // Read the exclude from git's resolved common dir rather than a literal
    // `.git/info/exclude`, so it stays correct if `create` ever accepts a
    // primary whose `.git` is a gitfile (today it refuses one).
    // trace:BUG-b6b1278890774ef993d2ebc327862470-003 | ai:claude
    let mut common = git(main);
    common.args(["rev-parse", "--path-format=absolute", "--git-common-dir"]);
    let common = PathBuf::from(run(common, "resolve the primary checkout's git dir")?);
    let primary = std::fs::read_to_string(common.join("info").join("exclude")).unwrap_or_default();
    std::fs::write(&exclude, seat_exclude_body(&existing, &primary))
        .with_context(|| format!("write {}", exclude.display()))?;

    let marker = SeatCloneMarker {
        main: main.canonicalize().unwrap_or_else(|_| main.to_path_buf()),
        branch: branch.to_string(),
        base_sha: base_sha.to_string(),
        origin_url: origin_url.to_string(),
        pin: pin.to_string(),
    };
    let marker_path = dest.join(MARKER_RELATIVE);
    if let Some(dir) = marker_path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&marker_path, toml::to_string(&marker)?)
        .with_context(|| format!("write {}", marker_path.display()))?;
    Ok(())
}

/// The seat clone's `info/exclude`: the clone's own body, the AIDA runtime
/// entries, then every entry of the primary's `info/exclude` the clone lacks.
/// A seat clone is a separate clone, so without this it sees what the primary
/// ignores (the Claude Code sandbox stand-ins among them) as untracked files a
/// lane commit picks up; a stand-in the primary does not ignore stays visible,
/// and ship's zero-byte read-only check is the backstop. Only primary entries
/// that would shadow the clone's `/.aida/*` are skipped, which leaves tracked
/// `.aida/` config re-includable.
// trace:BUG-b6b1278890774ef993d2ebc327862470-003 | ai:claude
pub(crate) fn seat_exclude_body(existing: &str, primary: &str) -> String {
    let mut body = existing.to_string();
    if !body.is_empty() && !body.ends_with('\n') {
        body.push('\n');
    }
    // trace:STORY-2630 | ai:codex
    body.push_str(
        "# AIDA runtime state (BUG-2169 seat clone)\n/.aida/*\n.aida-store\n.codegraph\n",
    );
    let mut present: std::collections::HashSet<String> =
        body.lines().map(|l| l.trim().to_string()).collect();
    let inherited: Vec<&str> = primary
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#') && !shadows_aida_dir(l))
        .filter(|l| present.insert(l.to_string()))
        .collect();
    if !inherited.is_empty() {
        body.push_str("# Inherited from the primary checkout's info/exclude\n");
        for line in inherited {
            body.push_str(line);
            body.push('\n');
        }
    }
    body
}

/// Whether an exclude pattern names the `.aida` directory itself (`.aida`,
/// `/.aida/`, `.aida/*`, ...), which would shadow the clone's `/.aida/*`
/// re-include of tracked config. `.aida-store` or `.aida-compete-*.log` do not.
fn shadows_aida_dir(pattern: &str) -> bool {
    let p = pattern.strip_prefix('/').unwrap_or(pattern);
    let p = p
        .strip_suffix("/**")
        .or_else(|| p.strip_suffix("/*"))
        .or_else(|| p.strip_suffix('/'))
        .unwrap_or(p);
    p == ".aida"
}

/// Removes a just-made clone and releases its pin when dropped armed, so a
/// `session_start` that fails after [`create`] (runtime links, env shim,
/// lease write) leaves neither behind. Disarm once the lease is written.
// trace:BUG-2169 | ai:claude
pub(crate) struct CloneCleanupGuard {
    main: PathBuf,
    clone: PathBuf,
    pin: String,
    armed: bool,
}

impl CloneCleanupGuard {
    pub(crate) fn new(main: &Path, made: &CreatedClone) -> Self {
        Self {
            main: main.to_path_buf(),
            clone: made.path.clone(),
            pin: made.pin.clone(),
            armed: true,
        }
    }

    /// The session now owns the clone; keep it.
    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CloneCleanupGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // trace:STORY-1843 | ai:claude
        let retirement = match retire_unfinished_clone(&self.main, &self.clone, "unfinished clone")
        {
            Ok(retirement) => retirement,
            Err(kept) => {
                eprintln!(
                    "kept the unfinished seat clone {}: {kept}",
                    self.clone.display()
                );
                return;
            }
        };
        if let Err(error) = aida_core::mailbox_lifecycle::guard::remove_retired(
            &self.clone,
            retirement,
            || match std::fs::symlink_metadata(&self.clone) {
                Ok(_) => remove_checkout(&self.clone, &self.main),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error.into()),
            },
            aida_core::mailbox_lifecycle::guard::Retirement::complete,
        ) {
            eprintln!(
                "could not remove the unfinished seat clone {}: {error}",
                self.clone.display()
            );
            return;
        }
        if let Err(error) = release_pin(&self.main, &self.pin) {
            eprintln!("{error:#}");
        }
    }
}

/// Test-only failure injection for the steps after [`create`].
// trace:BUG-2169 | ai:claude
#[cfg(test)]
pub(crate) mod failpoint {
    use std::cell::Cell;

    thread_local! {
        static FAIL_BEFORE_LEASE: Cell<bool> = const { Cell::new(false) };
    }

    /// Make the next `session_start` on this thread fail just before it
    /// writes the lease.
    pub(crate) fn fail_before_lease(on: bool) {
        FAIL_BEFORE_LEASE.with(|f| f.set(on));
    }

    pub(crate) fn check_before_lease() -> anyhow::Result<()> {
        if FAIL_BEFORE_LEASE.with(|f| f.replace(false)) {
            anyhow::bail!("injected failure before the lease write");
        }
        Ok(())
    }
}

/// Production no-op twin of [`failpoint::check_before_lease`].
#[cfg(not(test))]
pub(crate) mod failpoint {
    #[inline]
    pub(crate) fn check_before_lease() -> anyhow::Result<()> {
        Ok(())
    }
}

/// Delete a base pin in `main`. Only `refs/aida/seats/*` is ever touched.
// trace:BUG-2169 | ai:claude
pub(crate) fn release_pin(main: &Path, pin: &str) -> Result<()> {
    if !pin.starts_with(PIN_PREFIX) || pin.len() == PIN_PREFIX.len() {
        anyhow::bail!("`{pin}` is not a seat-clone pin");
    }
    let mut cmd = git(main);
    cmd.args(["update-ref", "-d", pin]);
    run(cmd, &format!("release {pin}")).map(|_| ())
}

/// The root of the seat clone `start` sits in, found from plain files: the
/// nearest ancestor whose `.git` is a DIRECTORY and that carries the marker.
/// Runs no git. `None` for a worktree, the main checkout or any other repo.
// trace:BUG-2169 | ai:claude
pub(crate) fn seat_clone_root(start: &Path) -> Option<PathBuf> {
    aida_core::seat_clone_detect::seat_clone_root(start)
}

/// How [`main_for`] resolved a path.
// trace:BUG-2169 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MainFor {
    /// Not inside a seat clone; ask git as usual.
    NotAClone,
    /// A seat clone whose marker, alternates and lease agree on this main.
    Verified(PathBuf),
    /// A seat clone that does not verify. Callers refuse: it is neither a
    /// main checkout nor safe to run git in.
    Unverified(PathBuf),
}

/// Resolve the main checkout for `start` without running git. A seat clone
/// counts as verified only when all three agree:
///
/// - the marker names a main checkout with a `.git` directory;
/// - the clone's first alternates line is that main's `.git/objects`;
/// - that main holds a `clone` lease for exactly this clone.
// trace:BUG-2169 | ai:claude
pub(crate) fn main_for(start: &Path) -> MainFor {
    let Some(clone_root) = seat_clone_root(start) else {
        return MainFor::NotAClone;
    };
    match verified_main(&clone_root) {
        Some(main) => MainFor::Verified(main),
        None => MainFor::Unverified(clone_root),
    }
}

fn verified_main(clone_root: &Path) -> Option<PathBuf> {
    // Seat-controlled files: read only regular files (a FIFO would hang).
    // A `.git` the seat turned into a symlink or `gitdir:` file never verifies.
    if !aida_core::seat_clone_detect::has_real_git_dir(clone_root) {
        return None;
    }
    let read = aida_core::seat_clone_detect::read_regular_file;
    let marker: SeatCloneMarker = toml::from_str(&read(&clone_root.join(MARKER_RELATIVE))?).ok()?;
    let main = marker.main.canonicalize().ok()?;
    if !main.join(".git").is_dir() || main == clone_root {
        return None;
    }
    let alternates = read(&clone_root.join(".git/objects/info/alternates"))?;
    let first = alternates.lines().map(str::trim).find(|l| !l.is_empty())?;
    let borrowed = Path::new(first).canonicalize().ok()?;
    if borrowed != main.join(".git").join("objects").canonicalize().ok()? {
        return None;
    }
    let leased = crate::list_leases(&main).into_iter().any(|lease| {
        lease.tree_kind == TreeKind::Clone
            && lease
                .worktree_path
                .canonicalize()
                .is_ok_and(|p| p == clone_root)
    });
    leased.then_some(main)
}

/// A seat clone the HOST recorded, as the S2 sandbox boundary sees it.
// trace:BUG-2169 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HostRecordedClone {
    /// The clone root, canonical.
    pub(crate) root: PathBuf,
    /// The main checkout whose `.aida/sessions` holds the clone's lease.
    pub(crate) main: PathBuf,
    /// The seat's own cargo target directory, `<main>/target/worktrees/<dir>`,
    /// from the lease; `None` when main has no `target/`.
    pub(crate) cargo_target_dir: Option<PathBuf>,
}

/// `root` as a seat clone the host itself created, or `None`. This is the
/// only thing that lets a contained boundary treat a write root's own `.git`
/// as the seat's (BUG-2012 otherwise denies a real `.git` under a write root
/// as a main checkout's).
///
/// The trust comes from the `clone` lease in `<main>/.aida/sessions`, which
/// the host writes and which sits outside every root a contained seat may
/// write. `main` is the launcher's main checkout, passed in by the caller
/// (resolved once at the launch entry point, see [`launcher_main`]); the
/// clone's marker must name exactly it.
/// [`main_for`] reads main from the seat-writable marker, so without that
/// anchor a seat could point its marker at a forged "main" in a directory it
/// can write and plant a lease there. TASK-2032: the anchor is the one main
/// this launch is for, not every main the process ever resolved, so a
/// long-lived process does not widen it. The trust rests on that caller
/// contract: `main` is host-resolved, never read from a seat-writable file.
/// As defense in depth `main` must also pass [`plausible_host_main`], which
/// refuses a clone or a repository under a `target/worktrees` directory. That
/// is a partial filter, not a forgery guarantee: a repository a seat
/// `git init`s in another root it writes (its sandbox TMPDIR, say) passes it,
/// so only the caller contract keeps such a path out. On top of that,
/// `root` must be the clone root itself (not a directory inside one), be
/// named `aida-seat-*`, and neither contain the main checkout nor sit inside
/// it. The cargo target directory is accepted only at exactly
/// `<main>/target/worktrees/<clone dir>`, as a real directory, never a
/// symlink.
// trace:BUG-2169 | ai:claude
// trace:TASK-2032 | ai:claude
pub(crate) fn host_recorded_clone(main: &Path, root: &Path) -> Option<HostRecordedClone> {
    let launcher_main = main.canonicalize().ok()?;
    if !plausible_host_main(&launcher_main) {
        return None;
    }
    let root = root.canonicalize().ok()?;
    if seat_clone_root(&root).as_deref() != Some(root.as_path()) {
        return None;
    }
    let named = root
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with(CLONE_DIR_PREFIX));
    if !named {
        return None;
    }
    let MainFor::Verified(main) = main_for(&root) else {
        return None;
    };
    if main != launcher_main {
        return None;
    }
    if main.starts_with(&root) || root.starts_with(&main) {
        return None;
    }
    let lease = crate::list_leases(&main).into_iter().find(|lease| {
        lease.tree_kind == TreeKind::Clone
            && lease.worktree_path.canonicalize().is_ok_and(|p| p == root)
    })?;
    // The target directory is the seat's alone, at the one place the host
    // puts it, and a real directory (a symlink there would grant its target).
    let expected = main
        .join("target")
        .join("worktrees")
        .join(root.file_name()?);
    let cargo_target_dir = lease.cargo_target_dir.filter(|dir| {
        *dir == expected && std::fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_dir())
    });
    Some(HostRecordedClone {
        root,
        main,
        cargo_target_dir,
    })
}

/// Whether `main` may anchor a seat clone at all: a checkout with a real
/// `.git` directory that is not itself, nor inside, a seat clone (by name or
/// marker; no lease or process-wide state is read, so the answer never
/// depends on what else the process resolved), and that does not sit under a
/// `target/worktrees` directory, where every seat's cargo target directory
/// lives and a seat could `git init` a forged main (TASK-2032 round 2).
// trace:TASK-2032 | ai:claude
pub(crate) fn plausible_host_main(main: &Path) -> bool {
    let under_seat_targets = main.ancestors().skip(1).any(|dir| {
        dir.file_name().is_some_and(|n| n == "worktrees")
            && dir
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|n| n == "target")
    });
    aida_core::seat_clone_detect::has_real_git_dir(main)
        && !aida_core::seat_clone_detect::is_named_or_marked_clone(main)
        && !under_seat_targets
}

/// The host main for a launch that starts in `start` (a host directory, never
/// a seat's): the main checkout host git resolves from it. `None` when
/// `start` is inside a seat clone, whose main comes only from its
/// seat-writable marker and so can anchor nothing.
// trace:TASK-2032 | ai:claude
pub(crate) fn host_main_from(start: &Path) -> Option<PathBuf> {
    if main_for(start) != MainFor::NotAClone {
        return None;
    }
    let main = crate::main_worktree_root_from(start).canonicalize().ok()?;
    plausible_host_main(&main).then_some(main)
}

/// The launcher's main checkout: [`host_main_from`] the project this process
/// runs in (its cwd, or a test's pinned project root). A launch entry point
/// calls this ONCE, before it changes directory into a seat, and threads the
/// result explicitly through every boundary builder: after a chdir into a
/// seat clone the cwd names the clone, and this returns `None`. Boundary
/// builders never call it: they take the host main as a parameter. The
/// functions allowed to call it are listed in
/// `tests/task_2032_launcher_main_ratchet_tests.rs`, which fails on any new
/// caller.
// trace:TASK-2032 | ai:claude
pub(crate) fn launcher_main() -> Option<PathBuf> {
    host_main_from(&crate::find_project_root().ok()?)
}

/// Test seam: pins this thread's project root (and so [`launcher_main`]) to
/// `main` for the guard's lifetime, without the env lock an
/// `AmbientGuard` holds, so a test may still take one beside it.
// trace:TASK-2032 | ai:claude
#[cfg(test)]
pub(crate) struct LauncherMainPin(Option<crate::test_ambient::Ambient>);

#[cfg(test)]
impl LauncherMainPin {
    pub(crate) fn new(main: &Path) -> Self {
        Self(crate::test_ambient::replace(Some(
            crate::test_ambient::Ambient {
                project_root: main.to_path_buf(),
                stdin_is_terminal: false,
                stdout_is_terminal: false,
                stderr_is_terminal: false,
            },
        )))
    }
}

#[cfg(test)]
impl Drop for LauncherMainPin {
    fn drop(&mut self) {
        crate::test_ambient::replace(self.0.take());
    }
}

/// [`host_recorded_clone`] for a launch whose entry point resolved
/// `host_main`; `None` (no host main) recognises no clone, so every boundary
/// fails closed.
// trace:TASK-2032 | ai:claude
pub(crate) fn recorded_clone_for(
    host_main: Option<&Path>,
    root: &Path,
) -> Option<HostRecordedClone> {
    host_recorded_clone(host_main?, root)
}

/// The extra paths a host-recorded clone seat writes beyond its own root: its
/// cargo target directory, as recorded and canonical. sccache's shared cache
/// is never one of them (advisor ruling O2: a compile cache a contained seat
/// can write poisons every other seat and the host).
// trace:BUG-2169 | ai:claude
pub(crate) fn seat_extra_write_paths(clone: &HostRecordedClone) -> Vec<PathBuf> {
    clone
        .cargo_target_dir
        .as_deref()
        .map(crate::contained_boundary::contained_write_roots)
        .unwrap_or_default()
}

/// The environment a clone seat's tools run with: cargo builds into the
/// seat's own target directory, and with no compiler wrapper, so a configured
/// `rustc-wrapper = sccache` never reaches the host's shared sccache server
/// (ruling O2). An empty `RUSTC_WRAPPER` overrides `build.rustc-wrapper`.
// trace:BUG-2169 | ai:claude
pub(crate) fn seat_build_env(clone: &HostRecordedClone) -> Vec<(&'static str, String)> {
    let mut env = vec![("RUSTC_WRAPPER", String::new())];
    if let Some(dir) = &clone.cargo_target_dir {
        env.push(("CARGO_TARGET_DIR", dir.display().to_string()));
    }
    env
}

/// How long one sandboxed git run in a seat clone may take. A seat-planted
/// filter or hook that never exits is killed and the probe reads "unknown".
// trace:TASK-2053 | ai:claude
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// What the host learned about a seat clone from [`probe`].
// trace:TASK-2053 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Probe {
    /// The sandboxed git runs succeeded.
    Known(ProbeFacts),
    /// No answer (no bwrap, a timeout, a git failure). Every caller treats
    /// the clone as holding unshipped work and keeps it: fail closed.
    Unknown(String),
    /// The clone has submodules: work in them is neither counted nor
    /// salvaged, so every caller keeps the clone for the operator. The text
    /// is the full reason.
    HasSubmodules(String),
}

/// A seat clone's state, parsed from the output of git run inside the probe
/// sandbox. The clone is seat-controlled, so this is untrusted data: it can
/// only make the host keep or salvage MORE, never reach outside the clone.
// trace:TASK-2053 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct ProbeFacts {
    /// HEAD's commit; `None` for an unborn HEAD.
    pub(crate) head: Option<String>,
    /// The checked-out branch; `None` when HEAD is detached.
    pub(crate) branch: Option<String>,
    /// `git status --porcelain=v2` entries: changed and untracked files.
    pub(crate) dirty: Vec<String>,
    /// Commits reachable from any ref or stash entry that are on no
    /// `origin/*` ref, not in the clone's base and not reachable from a ref of
    /// the main checkout.
    // Clean, published heads exempt slice checkpoint tags; teardown salvages them.
    // trace:BUG-2491 | ai:codex
    pub(crate) unpushed: u64,
    /// The refs those commits are on, as `<count> commit(s) on <ref>` lines
    /// (seat-written names, escaped for display), for the refusal message.
    // trace:BUG-2224 | ai:claude
    pub(crate) unpushed_refs: Vec<String>,
    // Keep the rest of the bounded probe output for session-end refusals.
    // trace:BUG-2966 | ai:codex
    pub(crate) additional_unpushed_refs: Vec<String>,
}

impl ProbeFacts {
    /// Whether removing the clone now would lose work origin does not have.
    pub(crate) fn unshipped(&self) -> bool {
        !self.dirty.is_empty() || self.unpushed > 0
    }
}

/// The most a probe run may print. `git status` of a clone with very many
/// changed files stays far below this; more means a seat-planted program is
/// streaming, and the probe reads "unknown".
// trace:TASK-2053 | ai:claude
const PROBE_OUTPUT_CAP: u64 = 16 * 1024 * 1024;

/// The most [`salvage`] writes. A larger patch is cut off, says so, and the
/// clone is kept.
// trace:TASK-2053 | ai:claude
const SALVAGE_OUTPUT_CAP: u64 = 64 * 1024 * 1024;

/// The repository config git reads inside the probe sandbox, bound read-only
/// over the clone's own `.git/config`. It defines no filter, diff, textconv
/// or fsmonitor driver and no include, so attributes a seat plants in its
/// clone name drivers that do not exist and run nothing in the clone itself.
/// It does not replace a submodule's own `.git/modules/<name>/config`: git
/// run in a submodule reads that seat-written config, and its drivers run,
/// inside the sandbox only (hooks and fsmonitor stay off). [`probe`] keeps
/// any clone with submodules before running anything that recurses into
/// one, so only a submodule that appears after the probe is reached. The
/// object format comes from MAIN (the clone borrows main's objects). The
/// one other repository extension a clone can be made with, `refStorage` (a
/// user's `init.defaultRefFormat`), is carried over from the clone's config
/// only as an allowlisted value, `reftable`; anything else is left out,
/// which can only make the probe fail and the host keep the clone.
// trace:TASK-2053 | ai:claude
fn probe_repo_config(main: &Path, clone: &Path) -> String {
    let mut cmd = git(main);
    cmd.args(["rev-parse", "--show-object-format"]);
    let mut extensions = Vec::new();
    if run(cmd, "read the object format").is_ok_and(|format| format == "sha256") {
        extensions.push("\tobjectformat = sha256\n");
    }
    if clone_ref_storage(main, clone).as_deref() == Some("reftable") {
        extensions.push("\trefstorage = reftable\n");
    }
    if extensions.is_empty() {
        return "[core]\n\trepositoryformatversion = 0\n\tbare = false\n".to_string();
    }
    format!(
        "[core]\n\trepositoryformatversion = 1\n\tbare = false\n[extensions]\n{}",
        extensions.concat()
    )
}

/// `extensions.refStorage` from the clone's own `.git/config`, lowercased.
/// The seat-written file is read only as a regular file (never a FIFO or
/// through a symlink) and parsed by `git config --file` on a host-side copy,
/// which follows no include.
// trace:TASK-2053 | ai:claude
fn clone_ref_storage(main: &Path, clone: &Path) -> Option<String> {
    let body = aida_core::seat_clone_detect::read_regular_file(&clone.join(".git").join("config"))?;
    let copy = tempfile::NamedTempFile::new().ok()?;
    std::fs::write(copy.path(), body).ok()?;
    let mut cmd = git(main);
    cmd.args(["config", "--file"])
        .arg(copy.path())
        .args(["--get", "extensions.refstorage"]);
    run(cmd, "read the clone's ref storage")
        .ok()
        .map(|value| value.to_ascii_lowercase())
}

/// The bwrap argv that runs a program against `clone` for the host: no
/// network, no other namespace, a fresh session, a private `/tmp`, torn down
/// with the host process, and never more of the file system than the seat
/// itself may read. With `[contained] read_allowlist` (read from MAIN's
/// config) only the essential system paths and the allowlist are visible, as
/// for the seat; without it the file system is read-only. The clone and
/// main's `.git` (which the clone borrows objects from) are bound read-only
/// after the `/tmp` mount, and `repo_config` (see [`probe_repo_config`]) over
/// the clone's own config. `GIT_DIR` and `GIT_COMMON_DIR` are set, so a
/// seat-planted `.git/commondir` cannot point git at another config. The
/// environment is cleared: no user or system git config, and command-scope
/// config that disables hooks and fsmonitor.
// trace:TASK-2053 | ai:claude
pub(crate) fn probe_sandbox_args(
    clone: &Path,
    main: &Path,
    read_allowlist: &[String],
    repo_config: &Path,
) -> Vec<std::ffi::OsString> {
    sandbox_args(clone, main, read_allowlist, repo_config, &[])
}

/// TASK-2712: [`probe_sandbox_args`] for the host's commit of a native
/// Codex seat's pending work. Identical, except the clone (its `.git`
/// included) is bound read-WRITE and the commit identity is set in the
/// cleared environment. Main's `.git` stays read-only and `repo_config`
/// stays bound read-only over the clone's own config, so no seat-written
/// config, hook, filter or fsmonitor runs, and there is still no network.
/// When the clone's read-only bind cannot be found (the probe sandbox's
/// shape changed), this is an error: a commit sandbox that silently kept the
/// clone read-only would fail later with a misleading git error.
// trace:TASK-2712 | ai:claude
pub(crate) fn commit_sandbox_args(
    clone: &Path,
    main: &Path,
    read_allowlist: &[String],
    repo_config: &Path,
    identity: &[(&'static str, std::ffi::OsString)],
) -> Result<Vec<std::ffi::OsString>> {
    let mut args = sandbox_args(clone, main, read_allowlist, repo_config, identity);
    // The union merge driver runs from MAIN's checkout, which a read
    // allowlist or the private /tmp would otherwise hide: bind just that
    // trusted script read-only, after every other mount (before `--`).
    // trace:BUG-2784 | ai:claude
    let script = json_union_merge_script(main);
    let at = args.len() - 1;
    args.splice(
        at..at,
        ["--ro-bind-try".into(), script.clone().into(), script.into()],
    );
    writable_clone_bind(args, clone)
}

/// `args` with the clone's `--ro-bind <clone> <clone>` turned into a
/// writable `--bind`: exactly one such bind must exist.
// trace:TASK-2712 | ai:claude
pub(crate) fn writable_clone_bind(
    mut args: Vec<std::ffi::OsString>,
    clone: &Path,
) -> Result<Vec<std::ffi::OsString>> {
    let clone_os = clone.as_os_str();
    let binds: Vec<usize> = args
        .windows(3)
        .enumerate()
        .filter(|(_, w)| w[0] == "--ro-bind" && w[1] == *clone_os && w[2] == *clone_os)
        .map(|(at, _)| at)
        .collect();
    anyhow::ensure!(
        binds.len() == 1,
        "refusing to commit the seat's pending work: the commit sandbox found {} read-only \
         binds of {} (expected exactly one), so it cannot make the clone writable. Nothing \
         was committed",
        binds.len(),
        clone.display()
    );
    args[binds[0]] = "--bind".into();
    Ok(args)
}

/// TASK-2712: `(device, inode)` of `dir`, which must be a real directory
/// (never a symbolic link).
// trace:TASK-2712 | ai:claude
pub(crate) fn dir_identity(dir: &Path) -> Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::symlink_metadata(dir)
        .with_context(|| format!("could not read the seat clone {}", dir.display()))?;
    anyhow::ensure!(
        meta.file_type().is_dir(),
        "refusing to commit the seat's pending work: {} is not a directory (a symbolic link \
         or a replaced path). Nothing was committed",
        dir.display()
    );
    Ok((meta.dev(), meta.ino()))
}

/// TASK-2712: refuse when `dir` is no longer the directory pinned as
/// `pinned` (it was replaced or swapped for a symbolic link since it was
/// checked).
// trace:TASK-2712 | ai:claude
pub(crate) fn ensure_dir_identity(dir: &Path, pinned: (u64, u64)) -> Result<()> {
    anyhow::ensure!(
        dir_identity(dir)? == pinned,
        "refusing to commit the seat's pending work: {} was replaced after it was checked. \
         Nothing was committed",
        dir.display()
    );
    Ok(())
}

/// Git config every sandboxed clone command forces: seat hooks and
/// fsmonitor never run with host authority.
// trace:TASK-2053 trace:BUG-2784 | ai:claude
const SANDBOX_GIT_CONFIG: [(&str, &str); 2] =
    [("core.hooksPath", "/dev/null"), ("core.fsmonitor", "false")];

/// `GIT_CONFIG_COUNT` environment for [`SANDBOX_GIT_CONFIG`] plus `extra`.
/// A later `GIT_CONFIG_COUNT` replaces an earlier one, so every caller that
/// adds keys must come through here to keep the forced keys.
// trace:BUG-2784 | ai:claude
fn sandbox_git_config_env(extra: &[(&str, String)]) -> Vec<(&'static str, std::ffi::OsString)> {
    const SLOTS: [(&str, &str); 4] = [
        ("GIT_CONFIG_KEY_0", "GIT_CONFIG_VALUE_0"),
        ("GIT_CONFIG_KEY_1", "GIT_CONFIG_VALUE_1"),
        ("GIT_CONFIG_KEY_2", "GIT_CONFIG_VALUE_2"),
        ("GIT_CONFIG_KEY_3", "GIT_CONFIG_VALUE_3"),
    ];
    let pairs: Vec<(&str, String)> = SANDBOX_GIT_CONFIG
        .iter()
        .map(|(key, value)| (*key, value.to_string()))
        .chain(extra.iter().cloned())
        .collect();
    assert!(
        pairs.len() <= SLOTS.len(),
        "sandbox git config slots exhausted"
    );
    let mut env = vec![("GIT_CONFIG_COUNT", pairs.len().to_string().into())];
    for ((key, value), (key_name, value_name)) in pairs.into_iter().zip(SLOTS) {
        env.push((key_name, key.into()));
        env.push((value_name, value.into()));
    }
    env
}

// trace:TASK-2053 trace:TASK-2712 | ai:claude
fn sandbox_args(
    clone: &Path,
    main: &Path,
    read_allowlist: &[String],
    repo_config: &Path,
    extra_env: &[(&'static str, std::ffi::OsString)],
) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = ["--unshare-all", "--die-with-parent", "--new-session"]
        .iter()
        .map(Into::into)
        .collect();
    if read_allowlist.is_empty() {
        args.extend(["--ro-bind".into(), "/".into(), "/".into()]);
    } else {
        let paths = crate::session::strict_read_essential_paths()
            .iter()
            .map(|p| p.to_string())
            .chain(read_allowlist.iter().cloned());
        for path in paths {
            args.extend(["--ro-bind-try".into(), path.clone().into(), path.into()]);
        }
    }
    args.extend(
        ["--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp"]
            .iter()
            .map(Into::into),
    );
    let git_dir = clone.join(".git");
    for path in [clone.to_path_buf(), main.join(".git")] {
        args.extend(["--ro-bind".into(), path.clone().into(), path.into()]);
    }
    args.extend([
        "--ro-bind".into(),
        repo_config.as_os_str().to_os_string(),
        git_dir.join("config").into(),
        "--chdir".into(),
        clone.as_os_str().to_os_string(),
        "--clearenv".into(),
    ]);
    let host_path = std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into());
    let env: [(&str, std::ffi::OsString); 11] = [
        ("PATH", host_path),
        ("HOME", "/nonexistent".into()),
        ("LC_ALL", "C".into()),
        ("GIT_DIR", git_dir.clone().into()),
        ("GIT_COMMON_DIR", git_dir.into()),
        ("GIT_WORK_TREE", clone.into()),
        ("GIT_CONFIG_NOSYSTEM", "1".into()),
        ("GIT_CONFIG_GLOBAL", "/dev/null".into()),
        ("GIT_TERMINAL_PROMPT", "0".into()),
        ("GIT_OPTIONAL_LOCKS", "0".into()),
        (ACCESSOR_ENV, "1".into()),
    ];
    // trace:BUG-2784 | ai:claude
    let forced = sandbox_git_config_env(&[]);
    for (name, value) in env
        .into_iter()
        .chain(forced)
        .chain(extra_env.iter().cloned())
    {
        args.extend(["--setenv".into(), name.into(), value]);
    }
    args.push("--".into());
    args
}

/// Why a sandboxed run gave no usable answer.
// trace:TASK-2053 | ai:claude
#[derive(Debug)]
enum SandboxFailure {
    /// No bwrap, a spawn failure or a non-zero exit.
    Failed(String),
    /// The sandboxed command did not finish within its time limit.
    // trace:TASK-4023 | ai:claude
    TimedOut(String),
    /// More than `cap` bytes on stdout: the first `cap` bytes.
    Truncated(Vec<u8>),
}

impl std::fmt::Display for SandboxFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SandboxFailure::Failed(why) | SandboxFailure::TimedOut(why) => f.write_str(why),
            SandboxFailure::Truncated(kept) => {
                write!(
                    f,
                    "the sandboxed output passed {} bytes and was cut off",
                    kept.len()
                )
            }
        }
    }
}

/// Operator diagnostics for a refused force-claim, through the same bounded
/// read-only sandbox as the state probe. Include staged and unstaged changes
/// against HEAD; untracked paths are named by the accompanying dirty listing.
// trace:BUG-2455 | ai:codex
pub(crate) fn pending_diff_stat(main: &Path, clone: &Path) -> Result<String> {
    anyhow::ensure!(
        host_recorded_clone(main, clone).is_some(),
        "the host does not recognise this seat clone"
    );
    let args: Vec<&std::ffi::OsStr> = [
        "diff",
        "--stat",
        "--no-ext-diff",
        "--no-textconv",
        "HEAD",
        "--",
    ]
    .iter()
    .map(std::ffi::OsStr::new)
    .collect();
    let out = run_sandboxed(clone, main, "git", &args, PROBE_OUTPUT_CAP)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let text = String::from_utf8_lossy(&out).trim().replace('\n', "; ");
    Ok(if text.is_empty() {
        "no tracked changes".into()
    } else {
        text
    })
}

/// Run `program args…` in the probe sandbox for `clone`, keeping at most
/// `cap` bytes of its stdout.
// trace:TASK-2053 | ai:claude
fn run_sandboxed(
    clone: &Path,
    main: &Path,
    program: &str,
    args: &[&std::ffi::OsStr],
    cap: u64,
) -> std::result::Result<Vec<u8>, SandboxFailure> {
    run_sandboxed_until(clone, main, program, args, cap, None)
}

// trace:TASK-2053 | ai:codex
fn run_sandboxed_until(
    clone: &Path,
    main: &Path,
    program: &str,
    args: &[&std::ffi::OsStr],
    cap: u64,
    deadline: Option<std::time::Instant>,
) -> std::result::Result<Vec<u8>, SandboxFailure> {
    run_sandboxed_as(clone, main, program, args, cap, deadline, None)
}

/// TASK-2712: [`run_sandboxed`] in the commit sandbox
/// ([`commit_sandbox_args`]): the clone writable, `identity` set, hooks off.
// trace:TASK-2712 | ai:claude
fn run_commit_sandboxed(
    clone: &Path,
    main: &Path,
    args: &[&std::ffi::OsStr],
    identity: &[(&'static str, std::ffi::OsString)],
) -> std::result::Result<Vec<u8>, SandboxFailure> {
    run_sandboxed_as(
        clone,
        main,
        "git",
        args,
        PROBE_OUTPUT_CAP,
        None,
        Some(identity),
    )
}

/// The one sandbox runner: the probe sandbox when `commit_identity` is
/// `None`, the commit sandbox with that identity otherwise.
// trace:TASK-2053 trace:TASK-2712 | ai:claude
fn run_sandboxed_as(
    clone: &Path,
    main: &Path,
    program: &str,
    args: &[&std::ffi::OsStr],
    cap: u64,
    deadline: Option<std::time::Instant>,
    commit_identity: Option<&[(&'static str, std::ffi::OsString)]>,
) -> std::result::Result<Vec<u8>, SandboxFailure> {
    let failed = |why: String| SandboxFailure::Failed(why);
    let repo_config = tempfile::NamedTempFile::new()
        .and_then(|mut file| {
            use std::io::Write;
            file.write_all(probe_repo_config(main, clone).as_bytes())?;
            Ok(file)
        })
        .map_err(|error| failed(format!("could not write the probe's git config: {error}")))?;
    let read_allowlist = crate::session::contained_read_allowlist(main);
    let sandbox = match commit_identity {
        None => probe_sandbox_args(clone, main, &read_allowlist, repo_config.path()),
        Some(identity) => {
            commit_sandbox_args(clone, main, &read_allowlist, repo_config.path(), identity)
                .map_err(|e| failed(format!("{e:#}")))?
        }
    };
    let timeout = deadline
        .map(|end| {
            end.saturating_duration_since(std::time::Instant::now())
                .min(PROBE_TIMEOUT)
        })
        .unwrap_or(PROBE_TIMEOUT);
    if timeout.is_zero() {
        return Err(failed("the clone scan deadline elapsed".into()));
    }
    let output = retry_readonly_mount_race(commit_identity.is_none(), timeout, |remaining| {
        let mut cmd = std::process::Command::new("bwrap");
        cmd.args(&sandbox)
            .arg(program)
            .args(args)
            .stdin(std::process::Stdio::null());
        crate::command_output_with_timeout_capped(cmd, remaining, cap)
    });
    match output {
        crate::BoundedCommandOutput::Completed(mut out) if out.stdout.len() as u64 > cap => {
            out.stdout.truncate(cap as usize);
            Err(SandboxFailure::Truncated(out.stdout))
        }
        crate::BoundedCommandOutput::Completed(out) if out.status.success() => Ok(out.stdout),
        crate::BoundedCommandOutput::Completed(out)
            if program == "git"
                && repair_merge_tree_conflict(
                    &args
                        .iter()
                        .map(|arg| arg.to_str().unwrap_or(""))
                        .collect::<Vec<_>>(),
                    out.status.code(),
                    &out.stdout,
                ) =>
        {
            Ok(out.stdout)
        }
        crate::BoundedCommandOutput::Completed(out) => Err(failed(format!(
            "the sandboxed {program} exited with {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ))),
        crate::BoundedCommandOutput::SpawnFailed => Err(failed(
            "bwrap is not available to sandbox the probe".to_string(),
        )),
        crate::BoundedCommandOutput::TimedOut => Err(SandboxFailure::TimedOut(format!(
            "the sandboxed {program} in seat {} did not finish within {timeout:?}",
            clone.display()
        ))),
    }
}

// Bubblewrap can race a disappearing systemd credentials mount while making
// the root bind read-only. Retry setup only, with the original time budget;
// commit runs and arbitrary command failures must never be replayed.
// The kernel reports either error depending on when the mount disappears.
// trace:STORY-2493 | ai:codex
// trace:BUG-3131 | ai:codex
fn retry_readonly_mount_race(
    readonly: bool,
    timeout: std::time::Duration,
    mut run: impl FnMut(std::time::Duration) -> crate::BoundedCommandOutput,
) -> crate::BoundedCommandOutput {
    let start = std::time::Instant::now();
    for attempt in 0..3 {
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return crate::BoundedCommandOutput::TimedOut;
        }
        let output = run(remaining);
        let retry = match &output {
            crate::BoundedCommandOutput::Completed(out) if readonly && out.stdout.is_empty() => {
                // Bubblewrap exposes this pre-exec mount failure only through stderr.
                // external-prose-classifier: seat_clone::retry_readonly_mount_race
                let stderr = String::from_utf8_lossy(&out.stderr);
                out.status.code() == Some(1)
                    && stderr.starts_with("bwrap: Can't bind mount /oldroot/ on /newroot/:")
                    && stderr.contains(
                        "Unable to apply mount flags: remount \"/newroot/run/credentials/",
                    )
                    && (stderr.trim_end().ends_with("No such file or directory")
                        || stderr.trim_end().ends_with("Invalid argument"))
            }
            _ => false,
        };
        if !retry || attempt == 2 {
            return output;
        }
    }
    unreachable!()
}

/// [`run_sandboxed`] for a probe: text, at most [`PROBE_OUTPUT_CAP`].
// trace:TASK-2053 | ai:claude
fn probe_run(
    clone: &Path,
    main: &Path,
    args: &[&std::ffi::OsStr],
    program: &str,
) -> std::result::Result<String, String> {
    run_probe_retrying(clone, main, program, args, PROBE_TIMEOUT, None)
        .map(|out| String::from_utf8_lossy(&out).into_owned())
        .map_err(|failure| failure.to_string())
}

// Tests inject a small per-try limit here; production never sets it.
// trace:TASK-4023 | ai:claude
#[cfg(test)]
thread_local! {
    static PROBE_TRY_LIMIT: std::cell::Cell<Option<std::time::Duration>> =
        const { std::cell::Cell::new(None) };
}

/// The one runner for read-only seat probes: a try that times out gets ONE
/// extra try, and both stay inside the caller's `deadline`. When less than a
/// full `per_try` remains, the extra try is skipped and the timeout stands, so
/// the caller reads the seat as unknown, never as clean.
// trace:TASK-4023 | ai:claude
fn run_probe_retrying(
    clone: &Path,
    main: &Path,
    program: &str,
    args: &[&std::ffi::OsStr],
    per_try: std::time::Duration,
    deadline: Option<std::time::Instant>,
) -> std::result::Result<Vec<u8>, SandboxFailure> {
    #[cfg(test)]
    let per_try = PROBE_TRY_LIMIT.get().unwrap_or(per_try);
    let try_end = || {
        let end = std::time::Instant::now() + per_try;
        Some(deadline.map_or(end, |deadline| deadline.min(end)))
    };
    let first = run_sandboxed_until(clone, main, program, args, PROBE_OUTPUT_CAP, try_end());
    let room = || {
        deadline
            .is_none_or(|end| end.saturating_duration_since(std::time::Instant::now()) >= per_try)
    };
    match first {
        Err(SandboxFailure::TimedOut(_)) if room() => {
            run_sandboxed_until(clone, main, program, args, PROBE_OUTPUT_CAP, try_end()).map_err(
                |failure| match failure {
                    SandboxFailure::TimedOut(why) => {
                        SandboxFailure::TimedOut(format!("{why} (second try)"))
                    }
                    other => other,
                },
            )
        }
        other => other,
    }
}

// trace:BUG-3019 | ai:codex
pub(crate) fn require_ignored(main: &Path, seat: &Path, path: &str) -> Result<()> {
    let args = ["check-ignore", "-q", "--", path].map(std::ffi::OsStr::new);
    match run_probe_retrying(seat, main, "git", &args, PROBE_TIMEOUT, None) {
        Ok(_) => Ok(()),
        Err(SandboxFailure::Failed(reason))
            if reason.starts_with("the sandboxed git exited with exit status: 1:") =>
        {
            anyhow::bail!("{path} is not ignored by Git")
        }
        Err(error) => anyhow::bail!("cannot check whether Git ignores {path}: {error}"),
    }
}

// Status, HEAD, refs, tree and coverage by origin's freshly read heads, in one
// process. trace:BUG-2868 | ai:claude
const MERGE_ONLY_PROOF: &str = r#"set -eu
branch=$(git symbolic-ref --no-recurse HEAD); test "$branch" = "$1"
status=$(git status -z --untracked-files=all --ignore-submodules=none -- . ":(exclude)$2")
test -z "$status"; shift 2
for path in info/grafts shallow logs/refs/stash; do
    test ! -e "$GIT_DIR/$path" && test ! -L "$GIT_DIR/$path" || exit 1
done
refs=$(git for-each-ref refs/stash refs/replace); test -z "$refs"
present=$(printf '%s\n' "$@" | git cat-file --batch-check='%(objectname) %(objecttype)' | sed -n 's/ commit$//p')
tips=$(git for-each-ref --format='%(refname) %(objectname)' | sed '/^refs\/remotes\//d; s/.* //')
missing=$(git rev-list HEAD $tips --not $present --)
commit=$(git log -1 --format='%H %T %P' HEAD --)
set -- $commit; test "$#" -eq 4 && test "$3" != "$4" || exit 1
extra=$(git rev-list --exclude='refs/remotes/*' --all --not "$3" "$4"); test "$extra" = "$1"
contains=$(git for-each-ref --contains "$1" --format='%(refname)')
test "$(printf '%s\n' "$contains" | sed '/^refs\/remotes\//d')" = "$branch"
refs=$(git for-each-ref --format='%(refname) %(objectname) %(symref)' | sed '/^refs\/remotes\//d')
snapshot=$(printf '%s\n' "$branch" "$1" "$status" "$refs" | git hash-object --stdin)
format=$(git rev-parse --show-object-format); ln -s "$GIT_DIR/objects" /tmp/merge-proof-input
unset GIT_DIR GIT_COMMON_DIR GIT_WORK_TREE; git init -q --bare --template= --object-format="$format" /tmp/merge-proof
GIT_ATTR_SOURCE=$(git -C /tmp/merge-proof hash-object -w -t tree /dev/null)
export GIT_ATTR_SOURCE GIT_ALTERNATE_OBJECT_DIRECTORIES=/tmp/merge-proof-input GIT_ATTR_NOSYSTEM=1
if ! merged=$(git -C /tmp/merge-proof -c core.attributesFile=/dev/null merge-tree --write-tree "$3" "$4"); then exit 1; fi
test "$(printf '%s\n' "$merged" | sed -n '1p')" = "$2"
printf '%s %s\n%s\n' "$commit" "$snapshot" "$missing"
"#;
/// The proof's ids (merge, tree, parents, snapshot) and the commits that
/// `heads` (a fresh read of origin) do not cover. trace:BUG-2868 | ai:claude
pub(crate) fn merge_only_proof(
    main: &Path,
    clone: &Path,
    branch: &str,
    heads: &[String],
) -> Option<([String; 5], Vec<String>)> {
    let branch = format!("refs/heads/{branch}");
    let fixed = [
        "-c",
        MERGE_ONLY_PROOF,
        "aida-merge-proof",
        &branch,
        MARKER_RELATIVE,
    ];
    let args: Vec<_> = fixed
        .into_iter()
        .chain(heads.iter().map(String::as_str))
        .map(std::ffi::OsStr::new)
        .collect();
    let bytes = run_sandboxed_until(clone, main, "sh", &args, 512, ship_cleanup_cap(None)).ok()?;
    let mut ids: Vec<String> = String::from_utf8(bytes)
        .ok()?
        .split_whitespace()
        .map(String::from)
        .collect();
    let missing = ids.split_off(ids.len().min(5));
    ids.iter()
        .chain(&missing)
        .all(|id| is_full_oid(id))
        .then_some(())?;
    Some((ids.try_into().ok()?, missing))
}

/// Origin's branch tips from a fresh `ls-remote`, never tracking refs; empty,
/// failed or capped output is an error. trace:BUG-2868 | ai:claude
pub(crate) fn fresh_origin_heads(main: &Path) -> Result<Vec<String>> {
    let heads = origin_head_oids(main, std::time::Duration::from_secs(15));
    anyhow::ensure!(!heads.is_empty(), "origin's branches could not be read");
    Ok(heads)
}
// trace:BUG-2821 | ai:codex
pub(crate) fn pending_commit_parent(main: &Path, seat: &Path) -> Result<String> {
    let args = ["rev-parse".as_ref(), "--verify".as_ref(), "HEAD".as_ref()];
    let parent = probe_run(seat, main, &args, "git").map_err(anyhow::Error::msg)?;
    let parent = parent.trim();
    anyhow::ensure!(is_full_oid(parent), "invalid pending commit parent");
    Ok(parent.to_owned())
}

/// Dispatch inspection uses the same read-only sandbox even for old MCP
/// claims that did not record tree_kind or a branch. This grants no teardown
/// authority and never runs seat-written Git configuration on the host.
// trace:BUG-2473 | ai:codex
pub(crate) fn dispatch_snapshot(main: &Path, clone: &Path) -> Result<Vec<u8>> {
    anyhow::ensure!(
        aida_core::seat_clone_detect::has_real_git_dir(clone),
        "seat clone .git is not a real directory"
    );
    let script = r#"set -eu
branch=$(git symbolic-ref --quiet --short HEAD || true)
printf '%s\0' "$branch"
if git rev-parse --verify --quiet HEAD >/dev/null; then
  git log -1 --format='%at%x09%s'
else
  # Only an unborn symbolic HEAD is allowed to have no last commit.
  [ -n "$branch" ]
  if git show-ref --verify --quiet "refs/heads/$branch"; then exit 1; else
    [ "$?" -eq 1 ]
  fi
fi
printf '\0'
ahead=$(git rev-list --count origin/main..HEAD 2>/dev/null || git rev-list --count main..HEAD 2>/dev/null || printf '0')
printf '%s\0' "$ahead"
git status --porcelain=v1 -z --ignored=no --untracked-files=all --ignore-submodules=all
"#;
    run_sandboxed_until(
        clone,
        main,
        "sh",
        &["-c".as_ref(), script.as_ref()],
        PROBE_OUTPUT_CAP,
        Some(std::time::Instant::now() + std::time::Duration::from_secs(5)),
    )
    .map_err(|error| anyhow::anyhow!("{error}"))
}

const PENDING_MERGE_PATH: &str = r#"set -eu
merge=$(git rev-parse --git-path MERGE_HEAD)
test -x "$(dirname -- "$merge")"
if [ -e "$merge" ] || [ -L "$merge" ]; then
    if [ "${1:-}" = parent ]; then
        test ! -L "$merge" && test -f "$merge" || exit 2
        printf "present:"
        cat -- "$merge"
    else
        printf pending
    fi
fi"#;

/// Read the merge pseudoref by path. Porcelain can be empty when the
/// staged resolution matches HEAD, and normal refs can also be named MERGE_HEAD.
// trace:BUG-2679 | ai:codex
pub(crate) fn has_pending_merge(main: &Path, tree: &Path) -> Result<bool> {
    let timeout = std::time::Duration::from_secs(5);
    if let Some(seat) = host_recorded_clone(main, tree) {
        // trace:TASK-4023 | ai:claude
        let out = run_probe_retrying(
            &seat.root,
            &seat.main,
            "sh",
            &["-c".as_ref(), PENDING_MERGE_PATH.as_ref()],
            timeout,
            None,
        )
        .map_err(|why| anyhow::anyhow!("could not inspect seat merge state: {why}"))?;
        return Ok(!out.is_empty());
    }
    let mut cmd = aida_core::git_ops::host_git_command(tree);
    cmd.args([
        "rev-parse",
        "--path-format=absolute",
        "--git-path",
        "MERGE_HEAD",
    ]);
    let path = match crate::command_output_with_timeout_detail(cmd, timeout) {
        crate::BoundedCommandOutput::Completed(out) if out.status.success() => out.stdout,
        crate::BoundedCommandOutput::Completed(out) => anyhow::bail!(
            "could not inspect merge state: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
        _ => anyhow::bail!("could not inspect merge state within the Git probe budget"),
    };
    use std::os::unix::ffi::OsStrExt;
    let path = path.strip_suffix(b"\n").context("missing merge path")?;
    let path = Path::new(std::ffi::OsStr::from_bytes(path));
    anyhow::ensure!(path.is_absolute(), "invalid merge path");
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).context("could not inspect merge state"),
    }
}

/// Read only HEAD reachability for final lane reporting, inside the clone sandbox.
// trace:BUG-2464 | ai:codex
pub(crate) fn head_has_unpushed_commits(main: &Path, clone: &Path) -> Option<bool> {
    // trace:TASK-4023 | ai:claude
    let out = run_probe_retrying(
        clone,
        main,
        "git",
        &[
            "rev-list".as_ref(),
            "--max-count=1".as_ref(),
            "HEAD".as_ref(),
            "--not".as_ref(),
            "--remotes".as_ref(),
        ],
        std::time::Duration::from_secs(5),
        None,
    )
    .ok()?;
    Some(!out.is_empty())
}

/// Whether the leased branch contains work beyond the host-pinned seat base.
// trace:BUG-2488 | ai:codex
pub(crate) fn has_commits_beyond_base(main: &Path, clone: &Path) -> Result<bool> {
    let root = clone.canonicalize()?;
    let lease = crate::list_leases(main)
        .into_iter()
        .find(|lease| {
            lease.tree_kind == TreeKind::Clone
                && lease
                    .worktree_path
                    .canonicalize()
                    .is_ok_and(|path| path == root)
        })
        .context("could not read seat branch lease")?;
    let seat = host_recorded_clone(main, clone).context("could not validate seat clone")?;
    branch_has_commits_beyond_base(&seat, &lease.branch)
}

// trace:BUG-2488 | ai:codex
pub(crate) fn branch_has_commits_beyond_base(
    seat: &HostRecordedClone,
    branch: &str,
) -> Result<bool> {
    let main = &seat.main;
    let clone = &seat.root;
    let base = pinned_base(main, clone).context("could not read seat base pin")?;
    let branch = format!("refs/heads/{branch}");
    // trace:TASK-4023 | ai:claude
    let out = run_probe_retrying(
        clone,
        main,
        "git",
        &[
            "rev-list".as_ref(),
            "--max-count=1".as_ref(),
            branch.as_ref(),
            "--not".as_ref(),
            base.as_ref(),
        ],
        std::time::Duration::from_secs(5),
        None,
    )
    .map_err(|why| anyhow::anyhow!("could not inspect seat commits: {why}"))?;
    Ok(!out.is_empty())
}

/// Count commits held by the seat but by no remote: HEAD and the lease branch
/// for worktrees, all local branches for private clones. Unlike salvage
/// accounting, a local host ref or base pin never excuses a commit.
/// Clone Git stays inside the existing read-only probe sandbox.
// trace:BUG-2450 | ai:codex
#[cfg(test)]
pub(crate) fn remote_missing_commits(
    main: &Path,
    seat: &Path,
    is_clone: bool,
    lease_branch: &str,
) -> Result<u64> {
    remote_missing_commits_with_review_head(main, seat, is_clone, lease_branch, None)
}

/// A freshly fetched forge head can cover a linked reviewer checkout too.
/// Private clones retain their ordinary remote-only accounting.
// trace:BUG-2469 | ai:codex
pub(crate) fn remote_missing_commits_with_review_head(
    main: &Path,
    seat: &Path,
    is_clone: bool,
    lease_branch: &str,
    review_head: Option<&str>,
) -> Result<u64> {
    remote_missing_commits_evidence(main, seat, is_clone, lease_branch, review_head, None)
}

// trace:BUG-2966 | ai:codex
pub(crate) fn remote_missing_commits_evidence(
    main: &Path,
    seat: &Path,
    is_clone: bool,
    lease_branch: &str,
    review_head: Option<&str>,
    sample: Option<&mut String>,
) -> Result<u64> {
    anyhow::ensure!(
        !is_clone || review_head.is_none(),
        "review coverage requires a linked worktree"
    );
    let roots = (lease_branch, review_head, "--remotes");
    remote_missing_commits_via(main, seat, is_clone, roots, sample)
}

/// GC requires origin coverage, rather than a secondary backup remote.
// trace:TASK-1222 | ai:codex
pub(crate) fn origin_missing_commits(main: &Path, seat: &Path, branch: &str) -> Result<u64> {
    remote_missing_commits_via(main, seat, true, (branch, None, "--remotes=origin"), None)
}

fn remote_missing_commits_via(
    main: &Path,
    seat: &Path,
    is_clone: bool,
    (lease_branch, review_head, remotes): (&str, Option<&str>, &str),
    sample: Option<&mut String>,
) -> Result<u64> {
    let output_arg = sample.as_ref().map_or("--count", |_| "--max-count=10");
    let validate = |out: &str| {
        anyhow::ensure!(
            out.lines().count() <= 10
                && out.lines().all(is_full_oid)
                && (out.is_empty() || out.ends_with('\n')),
            "invalid remote-missing commit identities"
        );
        Ok(())
    };
    let deadline = Some(std::time::Instant::now() + std::time::Duration::from_secs(30));
    // A remote tip absent from the clone cannot excuse anything there. Git
    // failures (including a broken HEAD) refuse rather than guessing zero.
    let script = r#"set -eu
output_arg=$1
shift
head=''
if git rev-parse --verify HEAD >/dev/null 2>&1; then
  head=HEAD
else
  branch=$(git symbolic-ref -q HEAD) || exit 1
  if git show-ref --verify --quiet "$branch"; then exit 1; else
    code=$?
    [ "$code" -eq 1 ] || exit 1
  fi
fi
negative=''
if [ "$#" -gt 0 ]; then
  objects=$(printf '%s\n' "$@" | git cat-file --batch-check='%(objectname) %(objecttype)')
  negative=$(printf '%s\n' "$objects" | awk '$2 == "commit" {print "^" $1}')
fi
printf '%s\n' "$negative" | git rev-list --stdin "$output_arg" $head --branches --not --remotes
"#;
    let script = if remotes == "--remotes=origin" {
        // Inherited host tags are not seat work. Exclude only an exact
        // name/object match from positive roots, never from negative coverage:
        // a seat branch at the same unpublished commit must still retain it.
        // trace:TASK-1222 | ai:codex
        let mut tags = aida_core::git_ops::host_git_command(main);
        tags.args([
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            "refs/tags/",
        ]);
        let host_tags = run_bounded(tags, "", deadline).context("cannot read host tags")?;
        let host_tags = host_tags.replace('\'', "'\"'\"'");
        let positives = format!(
            r#"host_tags='{host_tags}'
positives=''
refs=$(git for-each-ref --format='%(objectname) %(refname)')
while read -r oid name; do
  [ -n "$oid" ] || continue
  case "$name" in
    refs/tags/*)
      if printf '%s\n' "$host_tags" | grep -Fqx -- "$oid $name"; then continue; fi ;;
  esac
  positives="$positives $oid"
done <<EOF
$refs
EOF
"#
        );
        // Preserve seat-created/moved tags, other refs and every stash entry.
        // Secondary remotes never grant origin coverage to GC.
        format!(
            "set -eu\n{}\n{}\n{}",
            GC_STASH_ENTRIES,
            positives,
            script
                .replace("--branches", "$positives $s")
                // Clone tracking refs are seat-writable. Only the negative
                // OIDs corroborated through host origin refs/advertisement
                // above may excuse a commit in the GC path.
                .replace("--not --remotes", "")
        )
    } else {
        script.to_string()
    };
    let output = if is_clone {
        let out = run_sandboxed_until(
            seat,
            main,
            "sh",
            &["-c".as_ref(), REF_TIPS_SCRIPT.as_ref()],
            PROBE_OUTPUT_CAP,
            deadline,
        )
        .map_err(|error| anyhow::anyhow!("{error}"))?;
        let out = String::from_utf8_lossy(&out);
        let (tips, candidates) = split_tips(&out);
        let remote_tips =
            main_reachable_commits_via(main, tips.into_iter().chain(candidates), deadline, remotes);
        let count_with = |tips: &[String]| -> Result<String> {
            let mut args: Vec<&std::ffi::OsStr> = vec![
                "-c".as_ref(),
                script.as_ref(),
                "aida-remote-missing".as_ref(),
                output_arg.as_ref(),
            ];
            args.extend(tips.iter().map(|s| std::ffi::OsStr::new(s)));
            let out = run_sandboxed_until(seat, main, "sh", &args, PROBE_OUTPUT_CAP, deadline)
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            Ok(String::from_utf8(out)?)
        };
        let first = count_with(&remote_tips)?;
        if sample.is_some() {
            validate(&first)?;
        }
        if first.trim() == "0" || sample.is_some() && first.is_empty() {
            first
        } else {
            // Explicit-refspec pushes need not leave tracking refs in either
            // checkout. Use the same bounded origin-tip evidence as the
            // existing clone probe; host-only refs still excuse nothing.
            // trace:BUG-2450 | ai:codex
            let remaining = deadline
                .unwrap()
                .saturating_duration_since(std::time::Instant::now());
            let timeout = (remaining / 2).min(ORIGIN_REFRESH_CAP);
            let heads = if remotes == "--remotes=origin" {
                origin_gc_oids(main, timeout)
            } else {
                origin_head_oids(main, timeout)
            };
            if heads.is_empty() {
                first
            } else {
                let tips: Vec<String> = remote_tips.into_iter().chain(heads).collect();
                count_with(&tips)?
            }
        }
    } else {
        let mut cmd = aida_core::git_ops::host_git_command(seat);
        // Use Git directly for ordinary worktrees; the negative tips are
        // already in their shared object database and remote namespace.
        let mut head = aida_core::git_ops::host_git_command(seat);
        head.args(["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]);
        let has_head = run_bounded(head, "", deadline).is_some();
        if !has_head {
            let mut symbolic = aida_core::git_ops::host_git_command(seat);
            symbolic.args(["symbolic-ref", "--quiet", "HEAD"]);
            let branch = run_bounded(symbolic, "", deadline).context("cannot read HEAD")?;
            let mut exists = aida_core::git_ops::host_git_command(seat);
            exists.args(["show-ref", "--verify", "--quiet", branch.trim()]);
            let out = crate::command_output_with_timeout(exists, std::time::Duration::from_secs(5))
                .context("cannot validate unborn HEAD")?;
            anyhow::ensure!(out.status.code() == Some(1), "HEAD is unreadable");
        }
        // Worktrees share refs/heads with every other seat. Only this
        // seat's current HEAD and its recorded branch belong to this lease.
        // HEAD also covers a different branch currently checked out here.
        // trace:BUG-2450 | ai:codex
        let lease_ref = format!("refs/heads/{lease_branch}");
        let mut exists = aida_core::git_ops::host_git_command(seat);
        exists.args(["show-ref", "--verify", "--quiet", &lease_ref]);
        let status = crate::command_output_with_timeout(exists, std::time::Duration::from_secs(5))
            .context("cannot validate lease branch")?
            .status;
        anyhow::ensure!(
            matches!(status.code(), Some(0 | 1)),
            "cannot read lease branch"
        );
        let has_branch = status.success();
        if !has_head && !has_branch {
            return Ok(0);
        }
        cmd.args(["rev-list", output_arg]);
        if has_branch {
            cmd.arg(&lease_ref);
        }
        if has_head {
            cmd.arg("HEAD");
        }
        cmd.args(["--not", remotes]);
        if let Some(head) = review_head {
            cmd.arg(head);
        }
        run_bounded(cmd, "", deadline).context("cannot count commits absent from remotes")?
    };
    if let Some(sample) = sample {
        let ids: Vec<_> = output.lines().collect();
        validate(&output)?;
        *sample = ids.join(", ");
        return Ok(ids.len() as u64);
    }
    output
        .trim()
        .parse::<u64>()
        .context("invalid remote-missing commit count")
}

/// The commit `refs/aida/seats/<dir>` pins in `main`: the clone's base, read
/// from main (host-owned), never from the clone.
// trace:TASK-2053 | ai:claude
pub(crate) fn pinned_base(main: &Path, clone: &Path) -> Option<String> {
    pinned_base_until(main, clone, None)
}

// trace:BUG-2384 | ai:codex
fn pinned_base_until(
    main: &Path,
    clone: &Path,
    deadline: Option<std::time::Instant>,
) -> Option<String> {
    let pin = pin_ref(clone)?;
    let mut cmd = git(main);
    cmd.args([
        "rev-parse",
        "--verify",
        "--quiet",
        crate::git_arg_guard::END_OF_OPTIONS,
        &format!("{pin}^{{commit}}"),
    ]);
    run_bounded(cmd, "", deadline)
        .map(|s| s.trim().to_string())
        .filter(|sha| !sha.is_empty())
}

/// Read a seat clone's state for the host. Git runs only inside the probe
/// sandbox ([`probe_sandbox_args`]); a seat-planted filter or driver that
/// runs there (see [`probe_repo_config`]) can read but not write, and has no
/// network. A clone with any submodule evidence ([`SUBMODULE_EVIDENCE_SCRIPT`])
/// reads as [`Probe::HasSubmodules`] before any other git runs.
/// `main` is the main checkout from the LEASE, never from the clone's marker.
// trace:TASK-2053 | ai:claude
pub(crate) fn probe(main: &Path, clone: &Path) -> Probe {
    probe_with_shipped(main, clone, &[])
}

/// [`probe`], with `shipped` commits (the heads of the clone branch's merged
/// PRs, from the forge) counted as on origin. A squash merge puts none of the
/// branch's commits on origin, and once the seat prunes `origin/<branch>`
/// every one of them would otherwise read as unpushed. Only full hex ids the
/// clone has as commits are used; work on other refs, or past a merged head,
/// still counts.
// trace:TASK-2053 trace:TASK-2110 | ai:claude
pub(crate) fn probe_with_shipped(main: &Path, clone: &Path, shipped: &[String]) -> Probe {
    probe_until(main, clone, shipped, None)
}

/// Environment variable through which `aida pr ship`'s cleanup worker hands
/// its per-clone scan budget (whole seconds) to the `aida session end` it runs.
// trace:BUG-2384 | ai:claude
pub(crate) const SHIP_CLEANUP_PROBE_ENV: &str = "AIDA_SHIP_CLEANUP_PROBE_SECS";

/// Per-clone scan budget during `aida pr ship` post-merge cleanup.
// trace:BUG-2384 | ai:claude
pub(crate) const SHIP_CLEANUP_PROBE_BUDGET: std::time::Duration =
    std::time::Duration::from_secs(10);

static SHIP_CLEANUP_SCOPE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Called by the ship cleanup worker: its in-process reap and prune scans get
/// the ship cleanup budget. Every other probe caller (doctor, seat destroy and
/// list, salvage) keeps its own deadline and stays silent.
// trace:BUG-2384 | ai:claude
pub(crate) fn scope_probe_budget_to_ship_cleanup() {
    SHIP_CLEANUP_SCOPE.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// The ship cleanup scan budget, when this process runs inside ship cleanup
/// (the worker itself, or a `session end` it launched); `None` otherwise.
// trace:BUG-2384 | ai:claude
fn ship_cleanup_probe_budget() -> Option<std::time::Duration> {
    if SHIP_CLEANUP_SCOPE.load(std::sync::atomic::Ordering::Relaxed) {
        return Some(SHIP_CLEANUP_PROBE_BUDGET);
    }
    let secs = std::env::var(SHIP_CLEANUP_PROBE_ENV).ok()?;
    secs.trim()
        .parse::<u64>()
        .ok()
        .map(std::time::Duration::from_secs)
}

/// `deadline`, tightened to the ship cleanup budget when inside ship cleanup.
// trace:BUG-2384 | ai:claude
fn ship_cleanup_cap(deadline: Option<std::time::Instant>) -> Option<std::time::Instant> {
    let Some(budget) = ship_cleanup_probe_budget() else {
        return deadline;
    };
    let scan_end = std::time::Instant::now() + budget;
    Some(deadline.map_or(scan_end, |end| end.min(scan_end)))
}

/// [`ship_cleanup_cap`], plus the progress line ship cleanup prints per clone.
// trace:BUG-2384 | ai:claude
fn ship_cleanup_deadline(
    deadline: Option<std::time::Instant>,
    clone: &Path,
) -> Option<std::time::Instant> {
    if ship_cleanup_probe_budget().is_none() {
        return deadline;
    }
    eprintln!("  inspecting seat clone {} (bounded scan)", clone.display());
    ship_cleanup_cap(deadline)
}

// One deadline covers all four sandbox calls and the host git that checks the
// clone's ref tips against main, rather than a fresh budget per call.
// trace:TASK-2053 | ai:codex
// trace:BUG-2224 | ai:claude
// trace:BUG-2454 | ai:codex
pub(crate) fn probe_until(
    main: &Path,
    clone: &Path,
    shipped: &[String],
    deadline: Option<std::time::Instant>,
) -> Probe {
    // trace:BUG-2384 | ai:claude
    let deadline = ship_cleanup_deadline(deadline, clone);
    // trace:TASK-4023 | ai:claude
    let probe_run = |clone: &Path, main: &Path, args: &[&std::ffi::OsStr], program: &str| {
        run_probe_retrying(clone, main, program, args, PROBE_TIMEOUT, deadline)
            .map(|out| String::from_utf8_lossy(&out).into_owned())
            .map_err(|failure| failure.to_string())
    };
    if !aida_core::seat_clone_detect::has_real_git_dir(clone) {
        return Probe::Unknown(format!(
            "{} has no .git directory of its own",
            clone.display()
        ));
    }
    match probe_run(
        clone,
        main,
        &["-c".as_ref(), SUBMODULE_EVIDENCE_SCRIPT.as_ref()],
        "sh",
    ) {
        Ok(found) if found.trim().is_empty() => {}
        Ok(found) => {
            return Probe::HasSubmodules(format!(
                "the clone has submodules ({}); automatic salvage does not cover them, so it is \
                 kept: inspect {} and remove it by hand",
                found.trim(),
                clone.display()
            ))
        }
        Err(why) => return Probe::Unknown(format!("submodule evidence: {why}")),
    }
    // `--ignore-submodules=none`: a seat's `.gitmodules` `ignore = dirty`
    // must not hide anything, should a submodule appear after the check.
    // trace:TASK-2053 | ai:claude
    // TASK-3882: raw NUL-separated records, so each path is quoted exactly
    // once from its bytes (never by Git, never through lossy text).
    // trace:TASK-3882 | ai:claude
    let status = match run_probe_retrying(
        clone,
        main,
        "git",
        &[
            "status".as_ref(),
            "--porcelain=v2".as_ref(),
            "-z".as_ref(),
            "--branch".as_ref(),
            "--ignored=no".as_ref(), // trace:BUG-2742 | ai:codex
            "--untracked-files=all".as_ref(),
            "--ignore-submodules=none".as_ref(),
            // Match commit_pending: the host marker is never seat work.
            // trace:TASK-3749 | ai:codex
            "--".as_ref(),
            ".".as_ref(),
            format!(":(exclude){MARKER_RELATIVE}").as_ref(),
        ],
        PROBE_TIMEOUT,
        deadline,
    ) {
        Ok(out) => out,
        Err(why) => return Probe::Unknown(format!("working tree status: {why}")),
    };
    // The sandbox's empty `.gitmodules` placeholder holds no work, so it
    // does not make a clean clone read as dirty.
    // trace:BUG-B6B1278890774EF993D2EBC327862470-047 | ai:claude
    let placeholder = is_empty_gitmodules_placeholder(clone);
    // The session's runtime links and build/cache output are not work; they
    // are judged on the raw path, before it is quoted for display.
    // trace:BUG-B6B1278890774EF993D2EBC327862470-051 | ai:claude
    let lines = aida_core::git_ops::porcelain_v2_z_lines(&status, false, |line| {
        (placeholder && line == "? .gitmodules")
            || is_runtime_noise_entry(clone, line)
            || is_mirrored_handshake_entry(main, clone, line)
    });
    let mut facts = parse_status_v2(&lines.join("\n"));
    let base = pinned_base_until(main, clone, deadline).unwrap_or_default();
    // BUG-2224: a seat clone inherits refs (tags, `wip/*` branches) whose
    // commits the main checkout already holds; removing the clone loses none
    // of them. The clone's ref tips main reaches from its own refs (host git,
    // in main only) are passed on like shipped heads; a seat-only commit on
    // top of one still counts. trace:BUG-2224 | ai:claude
    let tips = match probe_run(
        clone,
        main,
        &["-c".as_ref(), REF_TIPS_SCRIPT.as_ref()],
        "sh",
    ) {
        Ok(out) => out,
        Err(why) => return Probe::Unknown(format!("local ref tips: {why}")),
    };
    // trace:BUG-B6B1278890774EF993D2EBC327862470-051 | ai:claude
    let (ref_tips, candidates) = split_tips(&tips);
    let mut in_main = main_reachable_commits(main, ref_tips.into_iter(), deadline);
    in_main.extend(main_reachable_commits(
        main,
        candidates.into_iter(),
        deadline,
    ));
    let count = probe_run(
        clone,
        main,
        &[
            "-c".as_ref(),
            UNPUSHED_COUNT_SCRIPT.as_ref(),
            "aida-seat-unpushed".as_ref(),
            if facts.dirty.is_empty() {
                "ignore-slice"
            } else {
                "keep-slice"
            }
            .as_ref(),
            base.as_ref(),
        ]
        .into_iter()
        .chain(
            shipped
                .iter()
                .chain(in_main.iter())
                .filter(|oid| is_full_oid(oid))
                .map(|oid| oid.as_ref()),
        )
        .collect::<Vec<&std::ffi::OsStr>>(),
        "sh",
    );
    match count {
        Ok(out) => match parse_unpushed_refs(&out, Some(&mut facts.additional_unpushed_refs)) {
            Some((n, refs)) => {
                facts.unpushed = n;
                facts.unpushed_refs = refs;
            }
            None => return Probe::Unknown(format!("unreadable commit count `{}`", out.trim())),
        },
        Err(why) => return Probe::Unknown(format!("unpushed commit count: {why}")),
    }
    Probe::Known(facts)
}

/// [`REF_TIPS_SCRIPT`]'s output as (ref tips, candidate commits), split at
/// the [`TIPS_SEPARATOR`] line; output without one is all ref tips.
// trace:BUG-B6B1278890774EF993D2EBC327862470-051 | ai:claude
pub(crate) fn split_tips(out: &str) -> (Vec<&str>, Vec<&str>) {
    let mut lines = out.lines().map(str::trim);
    let tips = lines
        .by_ref()
        .take_while(|line| *line != TIPS_SEPARATOR)
        .collect();
    (tips, lines.collect())
}

/// Why a clone with `facts` is kept: the work origin does not have, by ref.
// trace:BUG-2224 | ai:claude
pub(crate) fn unshipped_reason(facts: &ProbeFacts) -> String {
    // BUG-051: name every item, never an empty list.
    // trace:BUG-B6B1278890774EF993D2EBC327862470-051 | ai:claude
    let mut parts: Vec<String> = facts
        .dirty
        .iter()
        .map(|line| describe_status_entry(line))
        .collect();
    if facts.unpushed > 0 && facts.unpushed_refs.is_empty() {
        parts.push(format!("{} commit(s) on no listed ref", facts.unpushed));
    }
    parts.extend(facts.unpushed_refs.iter().cloned());
    if parts.is_empty() {
        "it holds work origin does not have".to_string()
    } else {
        format!("it holds work origin does not have: {}", parts.join("; "))
    }
}

/// Every item that makes a clone with `facts` unshipped, one per entry: each
/// changed or untracked path ([`describe_status_entry`]), then the commits
/// origin lacks with the refs holding them. Empty exactly when
/// [`ProbeFacts::unshipped`] is false.
// trace:BUG-B6B1278890774EF993D2EBC327862470-051 | ai:claude
pub(crate) fn unshipped_items(facts: &ProbeFacts) -> Vec<String> {
    let mut items: Vec<String> = facts
        .dirty
        .iter()
        .map(|line| describe_status_entry(line))
        .collect();
    if facts.unpushed > 0 {
        // trace:BUG-2966 | ai:codex
        if facts.unpushed_refs.is_empty() {
            items.push(format!(
                "{} commit(s) that origin does not have",
                facts.unpushed
            ));
            items.push("could not list the commits: the probe returned no refs".into());
        } else {
            items.extend(facts.unpushed_refs.iter().cloned());
            if !facts.additional_unpushed_refs.is_empty() {
                // Replace "and N more" with the actual refs.
                items.pop();
                items.extend(facts.additional_unpushed_refs.iter().cloned());
            }
        }
    }
    items
}

/// A `git status --porcelain=v2` entry as `<kind>: <path>`, so a refusal
/// names the file rather than printing modes and object ids. A line that does
/// not parse is shown escaped. Paths arrive already quoted once by
/// [`aida_core::git_ops::porcelain_v2_z_lines`], so they are shown as given.
// trace:BUG-B6B1278890774EF993D2EBC327862470-051 | ai:claude
// trace:TASK-3882 | ai:claude
pub(crate) fn describe_status_entry(line: &str) -> String {
    let field = |n: usize| line.splitn(n + 1, ' ').nth(n);
    let xy = line.split(' ').nth(1).unwrap_or("");
    let described = match line.as_bytes().first() {
        Some(b'?') => field(1).map(|p| format!("untracked: {p}")),
        Some(b'!') => field(1).map(|p| format!("ignored: {p}")),
        Some(b'1') => field(8).map(|p| describe_tracked_status(xy, p)),
        Some(b'2') => field(9).map(|p| match p.split_once('\t') {
            Some((to, from)) => format!("renamed ({xy}): {from} -> {to}"),
            None => format!("renamed ({xy}): {p}"),
        }),
        Some(b'u') => field(10).map(|p| format!("unmerged ({xy}): {p}")),
        _ => None,
    };
    described.unwrap_or_else(|| line.escape_debug().to_string())
}

// trace:BUG-2966 | ai:codex
fn describe_tracked_status(xy: &str, path: &str) -> String {
    match xy.as_bytes() {
        [b'D', b'.' | b' '] => format!("staged deleted: {path}"),
        [b'.' | b' ', b'D'] => format!("deleted: {path}"),
        [b'.' | b' ', b'M'] => format!("modified: {path}"),
        [_, b'.' | b' '] => format!("staged: {path}"),
        [_, b'M'] => format!("staged and modified: {path}"),
        [_, b'D'] => format!("staged and deleted: {path}"),
        _ => format!("changed ({xy}): {path}"),
    }
}

/// Whether an untracked probe entry is disposable runtime state: shared
/// store/codegraph links, agent/cache/build output, Python bytecode, notice
/// markers, empty sandbox placeholders, Claude runtime links, session-env.sh,
/// and the sessions symlink or direct regular `*.toml` lease files. Other
/// session files remain work; tracked entries never qualify.
// trace:BUG-B6B1278890774EF993D2EBC327862470-051 | ai:claude
pub(crate) fn is_runtime_noise_entry(clone: &Path, line: &str) -> bool {
    let Some(path) = line.strip_prefix("? ") else {
        return false;
    };
    let path = path.trim_end_matches('/');
    // Only known runtime links/caches and empty sandbox placeholders qualify.
    // Genuine ignored state (holds, verdicts, credentials, notes) stays work.
    // trace:TASK-1222 | ai:codex
    // Python bytecode is regenerated by the gates. Keep arbitrary files even
    // inside __pycache__, and never excuse tracked status entries (above).
    if path.split('/').any(|part| part == "__pycache__") && path.ends_with(".pyc") {
        return true;
    }
    // Presentation/onboarding receipts are disposable; brief.md and events.jsonl
    // carry work context/audit evidence and intentionally remain protected.
    if matches!(
        path,
        ".aida/team-onboarded"
            | ".aida/upstream-report-notice-version"
            | ".aida/.format-hint-shown"
    ) {
        return true;
    }
    if matches!(path, ".bashrc" | ".gitconfig" | ".gitmodules") {
        return std::fs::symlink_metadata(clone.join(path))
            .is_ok_and(|m| m.is_file() && m.len() == 0);
    }
    if path.starts_with(".claude/") {
        let mut component = clone.join(path);
        while component != clone.join(".claude") {
            if std::fs::symlink_metadata(&component).is_ok_and(|m| m.is_symlink()) {
                return true;
            }
            if !component.pop() {
                break;
            }
        }
    }
    if path == ".aida/session-env.sh" {
        return true;
    }
    // A real sessions directory can contain operator notes. Only the shared
    // link or direct regular lease files are disposable; unknown state stays.
    // trace:TASK-1222 | ai:codex
    if path == ".aida/sessions" {
        return std::fs::symlink_metadata(clone.join(path)).is_ok_and(|meta| meta.is_symlink());
    }
    if let Some(lease) = path.strip_prefix(".aida/sessions/") {
        return !lease.contains('/')
            && lease.ends_with(".toml")
            && std::fs::symlink_metadata(clone.join(path)).is_ok_and(|meta| meta.is_file());
    }
    // trace:STORY-2630 | ai:codex
    if matches!(path, ".aida-store" | ".codegraph") {
        return std::fs::symlink_metadata(clone.join(path))
            .is_ok_and(|meta| meta.file_type().is_symlink());
    }
    // trace:TASK-2707 | ai:claude
    path.starts_with(".aida/cache.db")
        || path == ".aida/cache-db"
        || path.starts_with(".aida/cache-db/")
        || path == ".aida/agents"
        || path.starts_with(".aida/agents/")
        || path == "target"
        || path.starts_with("target/")
}

/// Handshakes are disposable only when the host already retains their evidence.
// trace:BUG-2488 | ai:codex
pub(crate) fn is_mirrored_handshake_entry(main: &Path, clone: &Path, line: &str) -> bool {
    let Some(path) = line.strip_prefix("? ") else {
        return false;
    };
    if path != ".aida/punts.jsonl"
        && !path.starts_with(".aida/punt-signals/")
        && !path.starts_with(".aida/pr-holds/")
    {
        return false;
    }
    // Keep cleanup probes bounded even if a seat swaps a FIFO or symlink.
    let read = aida_core::seat_clone_detect::read_regular_file;
    let Ok(Some(text)) = crate::punt::seat_handshake_text(clone, &clone.join(path)) else {
        return false;
    };
    if path.starts_with(".aida/punt-signals/") || path.starts_with(".aida/pr-holds/") {
        let Some(spec) = Path::new(path).file_stem().and_then(|s| s.to_str()) else {
            return false;
        };
        let host = if path.starts_with(".aida/punt-signals/") {
            crate::punt::signal_path(main, spec)
        } else {
            crate::punt::hold_signal_path(main, spec)
        };
        return read(&host).is_some_and(|host| host == text);
    }
    let Ok(host) = std::fs::read_to_string(crate::punt::ledger_path(main)) else {
        return text.is_empty();
    };
    let existing: Vec<crate::punt::PuntRecord> = host
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    text.lines().all(|line| {
        serde_json::from_str::<crate::punt::PuntRecord>(line).is_ok_and(|record| {
            existing.iter().any(|r| {
                r.spec.eq_ignore_ascii_case(&record.spec)
                    && r.timestamp == record.timestamp
                    && r.category == record.category
            })
        })
    })
}

/// Bring origin's copy of `branch` into `main`'s `refs/remotes/origin/<branch>`
/// (host git in main only, bounded, no prompts), so a clone whose branch head
/// is an ancestor of it reads as pushed: [`main_reachable_commits`] excuses
/// tips main reaches. A seat publishes through main ([`crate::ship_from_seat`])
/// without a tracking ref in the clone, and origin's branch may since have
/// gained commits (an update-branch merge). Best effort: a failure, an absent
/// branch or a timeout changes nothing and the count stays conservative.
/// Returns whether main's tracking ref moved (only then can a re-read differ).
// trace:BUG-B6B1278890774EF993D2EBC327862470-051 | ai:claude
pub(crate) fn refresh_origin_branch(
    main: &Path,
    branch: &str,
    timeout: std::time::Duration,
) -> bool {
    let valid = !timeout.is_zero()
        && !branch.is_empty()
        && !branch.starts_with('-')
        && git(main)
            .args(["check-ref-format", "--branch", branch])
            .output()
            .is_ok_and(|out| out.status.success());
    if !valid {
        return false;
    }
    let tracking = format!("refs/remotes/origin/{branch}");
    let tip = || {
        let mut cmd = git(main);
        cmd.args(["rev-parse", "--verify", "--quiet", &tracking]);
        run(cmd, "read origin's branch in the main checkout").ok()
    };
    let before = tip();
    let mut fetch = aida_core::git_ops::host_remote_git_command(main, "origin");
    fetch
        .env(ACCESSOR_ENV, "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env(
            "GIT_SSH_COMMAND",
            crate::forge::batch_mode_ssh_command(main),
        )
        .stdin(std::process::Stdio::null())
        .args([
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "origin",
        ])
        .arg(format!("+refs/heads/{branch}:{tracking}"));
    let fetched =
        crate::command_output_with_timeout(fetch, timeout).is_some_and(|out| out.status.success());
    fetched && tip() != before
}

/// The most one [`probe_counting_origin`] refresh fetch may take; it never
/// takes more than half the check's remaining budget either.
const ORIGIN_REFRESH_CAP: std::time::Duration = std::time::Duration::from_secs(20);

/// BUG-051: [`probe_until`] under the ancestor-of-origin rule: a branch head
/// that is an ancestor of origin's copy of the branch counts as pushed. Every
/// host reading that needs a tracking refresh to check for unpublished commits
/// goes through here. The read-only status and awaiting surfaces call
/// [`probe_until`] directly: they apply the same rule against main's
/// last-fetched origin refs but never fetch or move them. A clone whose first reading
/// counts no such commits costs no network. Otherwise origin's copy of
/// `branch` (the host-recorded lease branch; the clone's checked-out branch
/// when there is none) is fetched into main, bounded by half the remaining
/// budget (`deadline`, else one [`PROBE_TIMEOUT`]) and [`ORIGIN_REFRESH_CAP`],
/// and the clone is read again under the same deadline. A fetch that moves
/// nothing, or a re-read with no answer, leaves the first (conservative)
/// reading standing.
// trace:BUG-B6B1278890774EF993D2EBC327862470-051 | ai:claude
pub(crate) fn probe_counting_origin(
    main: &Path,
    clone: &Path,
    branch: Option<&str>,
    shipped: &[String],
    deadline: Option<std::time::Instant>,
) -> Probe {
    probe_origin(main, clone, shipped, deadline, |facts, timeout| {
        let branch = branch.filter(|b| !b.is_empty()).or(facts.branch.as_deref());
        branch.is_some_and(|branch| refresh_origin_branch(main, branch, timeout))
    })
}

/// Reap scans can consult origin's advertised heads without fetching.
/// trace:TASK-3902 | ai:codex
pub(crate) fn probe_observing_origin(main: &Path, clone: &Path, shipped: &[String]) -> Probe {
    probe_origin(main, clone, shipped, None, |_, _| false)
}

fn probe_origin(
    main: &Path,
    clone: &Path,
    shipped: &[String],
    deadline: Option<std::time::Instant>,
    refresh: impl FnOnce(&ProbeFacts, std::time::Duration) -> bool,
) -> Probe {
    // Inside ship cleanup, share the clone budget with an optional origin
    // refresh and second probe; other callers keep their own deadline.
    // trace:BUG-2384 | ai:claude
    let deadline = ship_cleanup_cap(deadline);
    let first = probe_until(main, clone, shipped, deadline);
    let Probe::Known(facts) = &first else {
        return first;
    };
    if facts.unpushed == 0 {
        return first;
    }
    let budget = || {
        let remaining = deadline.map_or(PROBE_TIMEOUT, |end| {
            end.saturating_duration_since(std::time::Instant::now())
        });
        (remaining / 2).min(ORIGIN_REFRESH_CAP)
    };
    let refreshed = refresh(facts, budget());
    let mut best = first;
    if refreshed {
        if let again @ Probe::Known(_) = probe_until(main, clone, shipped, deadline) {
            best = again;
        }
    }
    // BUG-2415: a seat that pushed with an explicit refspec
    // (`HEAD:refs/heads/<name>`) may have published under a name other than
    // the lease branch, and neither the clone nor main tracks it. Ask origin
    // for its real branch tips: a clone ref tip equal to one is on origin, and
    // so is everything it reaches. Any failure keeps the reading standing.
    // trace:BUG-2415 | ai:claude
    if matches!(&best, Probe::Known(facts) if facts.unpushed > 0) {
        let heads = origin_head_oids(main, budget());
        if !heads.is_empty() {
            let excused: Vec<String> = shipped.iter().cloned().chain(heads).collect();
            if let again @ Probe::Known(_) = probe_until(main, clone, &excused, deadline) {
                best = again;
            }
        }
    }
    best
}

/// The most origin branch tips [`origin_head_oids`] hands the probe; past it
/// none are used, and the count stays conservative.
const ORIGIN_HEADS_CAP: usize = 5_000;

/// Byte limit per stream, sized for the larger GC advertisement as well.
const ORIGIN_ADVERTISEMENT_CAP: u64 = 8 * 1024 * 1024;
const ORIGIN_HEADS_ARGS: &[&str] = &["ls-remote", "--heads", "origin"];

/// The commit ids origin's branches point at right now (`git ls-remote
/// --heads origin`, host git in main only, bounded, no prompts), for
/// [`probe_counting_origin`] to excuse. Empty on failure, timeout, output
/// overflow, or more than [`ORIGIN_HEADS_CAP`] distinct tips.
// trace:BUG-2415 | ai:claude
pub(crate) fn origin_head_oids(main: &Path, timeout: std::time::Duration) -> Vec<String> {
    origin_oids(main, timeout, ORIGIN_HEADS_ARGS, ORIGIN_HEADS_CAP)
}

/// GC may corroborate a published source head through origin's PR/MR refs
/// after squash-merge branch deletion. These are host-observed advertisements,
/// never clone-written tracking refs; the separate lifecycle gate still applies.
// trace:TASK-1222 | ai:codex
fn origin_gc_oids(main: &Path, timeout: std::time::Duration) -> Vec<String> {
    origin_oids(
        main,
        timeout,
        &[
            "ls-remote",
            "--refs",
            "origin",
            "refs/heads/*",
            "refs/pull/*/head",
            "refs/merge-requests/*/head",
        ],
        50_000,
    )
}

// trace:STORY-3059 | ai:codex
pub(crate) fn origin_branch_at(main: &Path, branch: &str, tip: &str) -> bool {
    let reference = format!("refs/heads/{branch}");
    let cmd = origin_read_command(main, &["ls-remote", "--refs", "origin", &reference]);
    crate::command_output_with_timeout(cmd, std::time::Duration::from_secs(15)).is_some_and(|out| {
        out.status.success() && out.stdout == format!("{tip}\t{reference}\n").as_bytes()
    })
}

fn origin_read_command(main: &Path, args: &[&str]) -> std::process::Command {
    let mut cmd = aida_core::git_ops::host_remote_git_command(main, "origin");
    cmd.env(ACCESSOR_ENV, "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env(
            "GIT_SSH_COMMAND",
            crate::forge::batch_mode_ssh_command(main),
        )
        .stdin(std::process::Stdio::null())
        .args(args);
    cmd
}

fn origin_oids(
    main: &Path,
    timeout: std::time::Duration,
    args: &[&str],
    cap: usize,
) -> Vec<String> {
    if timeout.is_zero() {
        return Vec::new();
    }
    let crate::BoundedCommandOutput::Completed(out) =
        capture_origin_advertisement(origin_read_command(main, args), timeout)
    else {
        return Vec::new();
    };
    parse_origin_oids(&out, cap)
}

// trace:TASK-4193 | ai:codex
fn capture_origin_advertisement(
    cmd: std::process::Command,
    timeout: std::time::Duration,
) -> crate::BoundedCommandOutput {
    crate::command_output_with_timeout_capped(cmd, timeout, ORIGIN_ADVERTISEMENT_CAP)
}

// A child can exit successfully before the reader detects truncation.
// trace:TASK-4193 | ai:codex
fn parse_origin_oids(out: &std::process::Output, cap: usize) -> Vec<String> {
    if !out.status.success()
        || out.stdout.len() as u64 > ORIGIN_ADVERTISEMENT_CAP
        || out.stderr.len() as u64 > ORIGIN_ADVERTISEMENT_CAP
    {
        return Vec::new();
    }
    let mut oids: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|oid| is_full_oid(oid))
        .map(str::to_string)
        .collect();
    oids.sort_unstable();
    oids.dedup();
    if oids.len() > cap {
        return Vec::new();
    }
    oids
}

/// Parse [`UNPUSHED_COUNT_SCRIPT`]'s output: the total on the first line,
/// then `<count> <ref>` per ref holding any of those commits. The ref names
/// are seat-written, so they are escaped and the list is capped.
// trace:BUG-2224 | ai:claude
pub(crate) fn parse_unpushed_count(out: &str) -> Option<(u64, Vec<String>)> {
    parse_unpushed_refs(out, None)
}

// trace:BUG-2966 | ai:codex
fn parse_unpushed_refs(
    out: &str,
    mut additional_refs: Option<&mut Vec<String>>,
) -> Option<(u64, Vec<String>)> {
    const SHOWN: usize = 50;
    let mut lines = out.lines().map(str::trim).filter(|line| !line.is_empty());
    let total = lines.next()?.parse().ok()?;
    let mut refs = Vec::new();
    let mut more = 0usize;
    for line in lines {
        let (count, name) = line.split_once(' ')?;
        let count: u64 = count.parse().ok()?;
        if refs.len() < SHOWN {
            refs.push(format!("{count} commit(s) on {}", name.escape_debug()));
        } else {
            more += 1;
            if let Some(extra) = additional_refs.as_deref_mut() {
                extra.push(format!("{count} commit(s) on {}", name.escape_debug()));
            }
        }
    }
    if more > 0 {
        refs.push(format!("... and {more} more ref(s)"));
    }
    Some((total, refs))
}

/// The most clone ref tips [`main_reachable_commits`] checks; past it none
/// are excused, and the count stays conservative.
const MAIN_TIP_CAP: usize = 20_000;

/// Of the `tips` (commit ids a clone's refs point at, as the probe read them:
/// untrusted), those that are commits reachable from a ref of `main`. Git runs
/// in main only, bounded by `deadline` (and [`PROBE_TIMEOUT`]). Anything that
/// cannot be checked in time is left out, so it counts.
// trace:BUG-2224 | ai:claude
pub(crate) fn main_reachable_commits<'a>(
    main: &Path,
    tips: impl Iterator<Item = &'a str>,
    deadline: Option<std::time::Instant>,
) -> Vec<String> {
    main_reachable_commits_via(main, tips, deadline, "--all")
}

// Only remote refs grant teardown coverage; ordinary salvage accounting
// continues to use all host refs through the wrapper above.
// trace:BUG-2450 | ai:codex
fn main_reachable_commits_via<'a>(
    main: &Path,
    tips: impl Iterator<Item = &'a str>,
    deadline: Option<std::time::Instant>,
    refs: &str,
) -> Vec<String> {
    let mut tips: Vec<&str> = tips.filter(|oid| is_full_oid(oid)).collect();
    tips.sort_unstable();
    tips.dedup();
    if tips.is_empty() || tips.len() > MAIN_TIP_CAP {
        return Vec::new();
    }
    let input: String = tips.iter().map(|oid| format!("{oid}\n")).collect();
    let mut check = git(main);
    check.args(["cat-file", "--batch-check=%(objectname) %(objecttype)"]);
    let Some(present) = run_bounded(check, &input, deadline) else {
        return Vec::new();
    };
    let commits: Vec<&str> = present
        .lines()
        .filter_map(|line| line.strip_suffix(" commit"))
        .filter(|oid| tips.binary_search(oid).is_ok())
        .collect();
    if commits.is_empty() {
        return Vec::new();
    }
    // `rev-list <tips> --not --all` lists what main's refs do not reach; a
    // tip missing from it is reachable.
    let mut unreached = git(main);
    unreached.args(["rev-list", "--stdin", "--not", refs]);
    let input: String = commits.iter().map(|oid| format!("{oid}\n")).collect();
    let Some(out) = run_bounded(unreached, &input, deadline) else {
        return Vec::new();
    };
    let unreached: std::collections::HashSet<&str> = out.lines().map(str::trim).collect();
    commits
        .into_iter()
        .filter(|oid| !unreached.contains(oid))
        .map(str::to_string)
        .collect()
}

/// Run host git `cmd` with `input` on stdin (from a temp file, so a large
/// reply cannot deadlock it), killed once `deadline` or [`PROBE_TIMEOUT`]
/// passes; its stdout on success.
// trace:BUG-2224 | ai:claude
fn run_bounded(
    mut cmd: std::process::Command,
    input: &str,
    deadline: Option<std::time::Instant>,
) -> Option<String> {
    use std::io::{Seek, Write};
    let timeout = deadline
        .map(|end| {
            end.saturating_duration_since(std::time::Instant::now())
                .min(PROBE_TIMEOUT)
        })
        .unwrap_or(PROBE_TIMEOUT);
    if timeout.is_zero() {
        return None;
    }
    let mut file = tempfile::tempfile().ok()?;
    file.write_all(input.as_bytes()).ok()?;
    file.rewind().ok()?;
    cmd.stdin(file);
    let out = crate::command_output_with_timeout(cmd, timeout)?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Parse `git status --porcelain=v2 --branch`. Only a full 40/64-hex
/// `branch.oid` counts as a HEAD.
// trace:TASK-2053 | ai:claude
pub(crate) fn parse_status_v2(out: &str) -> ProbeFacts {
    let mut facts = ProbeFacts::default();
    for line in out.lines() {
        if let Some(oid) = line.strip_prefix("# branch.oid ") {
            let oid = oid.trim();
            let hex =
                (oid.len() == 40 || oid.len() == 64) && oid.chars().all(|c| c.is_ascii_hexdigit());
            facts.head = hex.then(|| oid.to_string());
        } else if let Some(head) = line.strip_prefix("# branch.head ") {
            let head = head.trim();
            facts.branch = (head != "(detached)" && !head.is_empty()).then(|| head.to_string());
        } else if !line.starts_with('#') && !line.trim().is_empty() {
            facts.dirty.push(line.to_string());
        }
    }
    facts
}

/// Whether `clone/.gitmodules` is a 0-byte regular file (not a symlink): the
/// placeholder the Claude Code sandbox creates for a protected path. Only
/// file metadata is read; nothing in the clone is opened or run.
// trace:BUG-B6B1278890774EF993D2EBC327862470-047 | ai:claude
pub(crate) fn is_empty_gitmodules_placeholder(clone: &Path) -> bool {
    std::fs::symlink_metadata(clone.join(".gitmodules"))
        .is_ok_and(|meta| meta.file_type().is_file() && meta.len() == 0)
}

/// Inside the probe sandbox: set `s` to every stash entry's commit (the
/// reflog of `refs/stash`, not only its tip). Shared by the scripts below.
// trace:TASK-2053 | ai:claude
macro_rules! stash_entries_sh {
    () => {
        "s=''\nif git rev-parse -q --verify refs/stash >/dev/null; then\n  \
         s=$(git log -g --format=%H refs/stash) || exit 1\nfi\n"
    };
}

/// Inside the probe sandbox: what shows the clone has, or had, a submodule,
/// on stdout (nothing when there is none): a `.gitmodules` in the worktree
/// that defines a submodule (or is tracked, not a regular file, or cannot be
/// parsed), one at HEAD, a gitlink in the index or in HEAD's tree, or
/// anything under `.git/modules` (a deinit'd or removed submodule keeps its
/// commits there). An empty, untracked `.gitmodules` is not evidence: the
/// Claude Code sandbox creates one as a placeholder for a protected path
/// (see [`is_empty_gitmodules_placeholder`]). Submodule work is outside what
/// the salvage captures, so the clone is kept whatever the submodules hold;
/// nothing here enters a submodule.
// trace:TASK-2053 trace:BUG-B6B1278890774EF993D2EBC327862470-047 | ai:claude
const SUBMODULE_EVIDENCE_SCRIPT: &str = r##"set -u
if [ -L .gitmodules ] || { [ -e .gitmodules ] && [ ! -f .gitmodules ]; }; then echo '.gitmodules in the worktree is not a regular file'; exit 0; fi
g=$(git ls-files -s -- .gitmodules) || exit 1
if [ -n "$g" ]; then echo '.gitmodules in the index'; exit 0; fi
if [ -s .gitmodules ]; then
  if [ ! -r .gitmodules ]; then echo '.gitmodules in the worktree cannot be read'; exit 0; fi
  rc=0
  git config --file .gitmodules --name-only --get-regexp '^submodule\.' >/dev/null 2>&1 || rc=$?
  if [ "$rc" -eq 0 ]; then echo '.gitmodules in the worktree defines a submodule'; exit 0; fi
  if [ "$rc" -ne 1 ]; then echo '.gitmodules in the worktree cannot be read'; exit 0; fi
fi
if git rev-parse -q --verify HEAD^{commit} >/dev/null; then
  if git cat-file -e HEAD:.gitmodules 2>/dev/null; then echo '.gitmodules at HEAD'; exit 0; fi
  t=$(git ls-tree -r --full-tree HEAD) || exit 1
  if printf '%s\n' "$t" | grep -q '^160000 '; then echo 'a gitlink in HEAD'; exit 0; fi
fi
i=$(git ls-files -s) || exit 1
if printf '%s\n' "$i" | grep -q '^160000 '; then echo 'a gitlink in the index'; exit 0; fi
d="$GIT_DIR/modules"
if [ -L "$d" ] || { [ -e "$d" ] && [ ! -d "$d" ]; }; then echo '.git/modules is not a directory'; exit 0; fi
if [ -d "$d" ]; then
  l=$(ls -A "$d") || exit 1
  if [ -n "$l" ]; then echo 'repositories in .git/modules'; exit 0; fi
fi
exit 0
"##;

/// Inside the probe sandbox: the commit every ref of the clone points at
/// (tags peeled), one per line, for [`main_reachable_commits`]; then a
/// [`TIPS_SEPARATOR`] line and the newest 5000 commits the clone's refs
/// reach that no `origin/*` ref does (older ones are not excused, so count). BUG-051: a seat commit on
/// top of one that main now reaches (origin's branch gained a merge after
/// the seat pushed) leaves no tip main reaches, so the candidates are checked
/// too: each one main reaches is excused, and with it its ancestors.
// trace:BUG-2224 | ai:claude
// trace:BUG-B6B1278890774EF993D2EBC327862470-051 | ai:claude
// Clean, published branch heads may retire lane checkpoint tags even when
// pre-squash checkpoints are unreachable from origin. Salvage still counts
// every ref so those checkpoints are bundled before teardown.
// trace:BUG-2491 | ai:codex
const REF_TIPS_SCRIPT: &str = concat!(
    "set -u\n",
    "git for-each-ref --format='%(if)%(*objectname)%(then)%(*objectname)%(else)%(objectname)%(end)' || exit 1\n",
    "echo --\n",
    "exec git rev-list --max-count=5000 --all --not --remotes=origin\n"
);

/// The line [`REF_TIPS_SCRIPT`] prints between the ref tips and the
/// candidate commits.
const TIPS_SEPARATOR: &str = "--";

// trace:TASK-1222 | ai:codex
const GC_STASH_ENTRIES: &str = stash_entries_sh!();

/// Inside the probe sandbox: how many commits the clone holds that origin
/// does not: reachable from ANY ref (every branch, tag, HEAD) or stash entry,
/// and not from `origin/*`, the pinned base (first positional argument, or empty) or an excused
/// head (remaining full hex ids: a shipped head, or a tip main reaches; one the
/// clone lacks is skipped). Submodules are not counted: [`probe`] keeps any
/// clone that has one. The total is the first line; then, when it is not 0,
/// `<count> <ref>` for each ref (a detached HEAD, every ref outside
/// `origin/*`, the stash) holding any.
// trace:TASK-2053 trace:BUG-2224 | ai:claude
const UNPUSHED_COUNT_SCRIPT: &str = concat!(
    "set -u\n",
    stash_entries_sh!(),
    // One batch checks all excused heads. Only commit objects become negative
    // revisions; absent objects and tags never excuse work. Keep the large set
    // on stdin to rev-list rather than expanding it into each process's argv.
    // trace:BUG-2384 | ai:codex
    // Only the clean-tree probe requests this exemption; salvage keeps all refs.
    // trace:BUG-2491 | ai:codex
    "ignore_slice=0\nslice_only=0\ncase $1 in ignore-slice) ignore_slice=1; shift;; keep-slice) shift;; slice-only) slice_only=1; shift;; esac\n",
    "base=$1\nshift\nshipped=''\n",
    "if [ \"$#\" -gt 0 ]; then\n",
    "  objects=$(printf '%s\\n' \"$@\" | git cat-file --batch-check='%(objectname) %(objecttype)') || exit 1\n",
    "  shipped=$(printf '%s\\n' \"$objects\" | awk '$2 == \"commit\" {print \"^\" $1}') || exit 1\n",
    "fi\n",
    "refs=$(git for-each-ref --format='%(refname)') || exit 1\n",
    "head=\"\"\nif git rev-parse -q --verify HEAD^{commit} >/dev/null; then head=HEAD; fi\n",
    "if [ \"$ignore_slice\" -eq 1 ] && [ -n \"$head\" ]; then\n",
    "  n=$(printf '%s\\n' \"$shipped\" | git rev-list --stdin --count HEAD --not --remotes=origin ${base:+\"$base\"}) || exit 1\n",
    "  if [ \"$n\" -eq 0 ]; then refs=$(printf '%s\\n' \"$refs\" | awk 'index($0, \"refs/tags/slice-\") != 1') || exit 1; fi\n",
    "fi\n",
    // Teardown only needs salvage for checkpoint history not already published.
    // trace:BUG-2491 | ai:codex
    "if [ \"$slice_only\" -eq 1 ]; then\n",
    "  refs=$(printf '%s\\n' \"$refs\" | awk 'index($0, \"refs/tags/slice-\") == 1') || exit 1\n",
    "  head=''; s=''\nfi\n",
    // Blank lines terminate rev-list stdin, including an unborn HEAD.
    // trace:BUG-2491 | ai:codex
    "revisions=$(printf '%s\\n' \"$head\" \"$refs\" \"$shipped\" | sed '/^$/d') || exit 1\n",
    "total=$(printf '%s\\n' \"$revisions\" | git rev-list --stdin --count $s --not --remotes=origin ${base:+\"$base\"}) || exit 1\n",
    "printf '%s\\n' \"$total\"\n",
    "if [ \"$total\" -eq 0 ]; then exit 0; fi\n",
    "if ! git symbolic-ref -q HEAD >/dev/null && git rev-parse -q --verify HEAD >/dev/null; then\n",
    "  refs=\"HEAD\n$refs\"\n",
    "fi\n",
    "printf '%s\\n' \"$refs\" | while IFS= read -r r; do\n",
    "  case $r in ''|refs/remotes/origin/*|refs/stash) continue;; esac\n",
    "  n=$(printf '%s\\n' \"$shipped\" | git rev-list --stdin --count \"$r\" --not --remotes=origin ${base:+\"$base\"}) || exit 1\n",
    "  if [ \"$n\" -gt 0 ]; then printf '%s %s\\n' \"$n\" \"$r\"; fi\n",
    "done || exit 1\n",
    "if [ -n \"$s\" ]; then\n",
    "  n=$(printf '%s\\n' \"$shipped\" | git rev-list --stdin --count $s --not --remotes=origin ${base:+\"$base\"}) || exit 1\n",
    "  if [ \"$n\" -gt 0 ]; then printf '%s refs/stash\\n' \"$n\"; fi\n",
    "fi\n"
);

/// A full 40- or 64-hex object id.
pub(crate) fn is_full_oid(oid: &str) -> bool {
    (oid.len() == 40 || oid.len() == 64) && oid.chars().all(|c| c.is_ascii_hexdigit())
}

/// The head commits of `branch`'s merged PRs on GitHub (`gh pr list --head
/// <branch> --state merged`), for [`probe_with_shipped`]. Empty when gh is
/// missing, fails, or the forge is not GitHub: the count then stays
/// conservative.
// trace:TASK-2110 | ai:claude
pub(crate) fn merged_pr_heads(main: &Path, branch: &str) -> Vec<String> {
    merged_pr_heads_with_timeout(main, branch, std::time::Duration::from_secs(20))
}

// trace:TASK-2053 | ai:codex
pub(crate) fn merged_pr_heads_with_timeout(
    main: &Path,
    branch: &str,
    timeout: std::time::Duration,
) -> Vec<String> {
    if branch.is_empty() {
        return Vec::new();
    }
    let mut cmd = std::process::Command::new("gh");
    cmd.current_dir(main)
        .args(["pr", "list", "--state", "merged", "--head", branch])
        .args(["--json", "headRefOid", "--jq", ".[].headRefOid"])
        .stdin(std::process::Stdio::null());
    let Some(out) = crate::command_output_with_timeout(cmd, timeout) else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|oid| is_full_oid(oid))
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
// trace:STORY-2493 | ai:codex
mod mount_race_tests {
    use super::*;
    use crate::BoundedCommandOutput::{Completed, TimedOut};
    use std::os::unix::process::ExitStatusExt;
    use std::time::Duration;

    const RACE: &str = "bwrap: Can't bind mount /oldroot/ on /newroot/: Unable to apply mount flags: remount \"/newroot/run/credentials/systemd-tmpfiles-clean.service\": No such file or directory\n";
    // trace:BUG-3131 | ai:codex
    const INVALID_ARGUMENT: &str = "bwrap: Can't bind mount /oldroot/ on /newroot/: Unable to apply mount flags: remount \"/newroot/run/credentials/systemd-tmpfiles-clean.service\": Invalid argument\n";

    fn output(code: i32, stdout: &[u8], stderr: &str) -> crate::BoundedCommandOutput {
        Completed(std::process::Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: stdout.to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        })
    }

    #[test]
    fn readonly_mount_race_retries_setup_with_shared_budget() {
        for stderr in [RACE, INVALID_ARGUMENT] {
            check_retry(stderr);
        }
    }

    fn check_retry(stderr: &str) {
        let mut calls = 0;
        let mut previous = Duration::from_secs(1);
        let result = retry_readonly_mount_race(true, previous, |remaining| {
            assert!(remaining <= previous);
            previous = remaining;
            calls += 1;
            if calls == 1 {
                output(1, b"", stderr)
            } else {
                output(0, b"probe facts", "")
            }
        });
        assert_eq!(calls, 2);
        assert!(
            matches!(result, Completed(out) if out.status.success() && out.stdout == b"probe facts")
        );
    }

    #[test]
    fn readonly_mount_race_is_bounded_and_retains_failure() {
        for stderr in [RACE, INVALID_ARGUMENT] {
            check_limit(stderr);
        }
    }

    fn check_limit(stderr: &str) {
        let mut calls = 0;
        let result = retry_readonly_mount_race(true, Duration::from_secs(1), |_| {
            calls += 1;
            output(1, b"", stderr)
        });
        assert_eq!(calls, 3);
        assert!(matches!(result, Completed(out) if out.stderr == stderr.as_bytes()));
        let result = retry_readonly_mount_race(true, Duration::ZERO, |_| {
            panic!("expired budget must not spawn")
        });
        assert!(matches!(result, TimedOut));
    }

    #[test]
    fn mount_race_retries_seat_read() {
        if aida_testkit::test_env::run_path_isolated_bwrap_fixture_test() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let seat = dir.path();
        let starts = seat.join("bwrap.starts");
        crate::test_exec::write_executable(
            &seat.join("bwrap"),
            format!(
                r#"#!/bin/sh
log="$0.starts"
if [ ! -e "$log" ]; then
    echo start > "$log"
    cat >&2 <<'ERROR'
{INVALID_ARGUMENT}ERROR
    exit 1
fi
echo start >> "$log"
while [ "$1" != -- ]; do shift || exit 1; done
shift
exec "$@"
"#
            ),
        );
        let _path = crate::test_env::EnvVarGuard::prepend_path(seat);
        let args = ["seat facts".as_ref()];
        let result = run_sandboxed_until(seat, seat, "/usr/bin/printf", &args, 512, None);
        assert_eq!(result.unwrap(), b"seat facts");
        assert_eq!(std::fs::read_to_string(starts).unwrap(), "start\nstart\n");
    }

    #[test]
    fn mount_race_never_replays_commits_or_other_failures() {
        let denied = INVALID_ARGUMENT.replace("Invalid argument", "Permission denied");
        let other_path = INVALID_ARGUMENT.replace(
            "/newroot/run/credentials/systemd-tmpfiles-clean.service",
            "/newroot/home/x",
        );
        for (readonly, code, stdout, stderr) in [
            (false, 1, b"".as_slice(), RACE),
            (true, 1, b"command ran".as_slice(), RACE),
            (false, 1, b"".as_slice(), INVALID_ARGUMENT),
            (true, 1, b"command ran".as_slice(), INVALID_ARGUMENT),
            (true, 1, b"".as_slice(), &denied),
            (true, 1, b"".as_slice(), &other_path),
            (true, 2, b"".as_slice(), RACE),
            (true, 1, b"".as_slice(), "bwrap: permission denied"),
            (true, 1, b"".as_slice(), "git: command failed"),
        ] {
            let mut calls = 0;
            let _ = retry_readonly_mount_race(readonly, Duration::from_secs(1), |_| {
                calls += 1;
                output(code, stdout, stderr)
            });
            assert_eq!(calls, 1, "{readonly}: {stderr}");
        }
    }
}

/// Inside the probe sandbox: a git bundle of every commit
/// [`UNPUSHED_COUNT_SCRIPT`] counts, with all of the clone's refs, on stdout.
// trace:TASK-2053 | ai:claude
const SALVAGE_BUNDLE_SCRIPT: &str = concat!(
    "set -u\n",
    stash_entries_sh!(),
    "exec git bundle create - --all $s --not --remotes=origin ${1:+\"$1\"}\n"
);

/// Inside the probe sandbox: the HEAD commits origin does not have (as
/// `format-patch`, for reading; the bundle beside the patch holds every
/// ref), the stash entries' commits, the uncommitted changes and every
/// untracked file's content (as new-file diffs), all on stdout. Untracked
/// names travel NUL-separated, so no name is quoted or dropped, and a file
/// that cannot be diffed fails the whole salvage. So does an untracked
/// nested git repository (listed as `dir/`) or anything else that is not a
/// regular file or symlink: `diff --no-index` exits 1 for "Could not access"
/// just as for "files differ", so such an entry would otherwise vanish with
/// the clone. So does an untracked symlink to a directory (diff follows it)
/// and any file whose diff comes back empty. A submodule with changes or
/// with commits its remote lacks fails the salvage up front: the patch and
/// the bundle hold the superproject only, so the clone must be kept. (The
/// probe already keeps a clone with submodules; this catches one that
/// appeared since.)
/// `$1` is the pinned base, or empty. `$2` is `complete` for a salvage a
/// lease is released on: the patch holds one HEAD-to-worktree diff, so a
/// path whose staged content differs from both HEAD and the working tree
/// (staged and changed again, or staged then restored) fails it up front.
// trace:TASK-2053 trace:TASK-3796 | ai:claude
const SALVAGE_SCRIPT: &str = concat!(
    "set -u\n",
    stash_entries_sh!(),
    r##"st=$(git status --porcelain=v2 --ignore-submodules=none) || exit 1
if printf '%s\n' "$st" | grep -q '^[12] .. S'; then
  printf 'aida: a submodule has changes or commits, which this salvage does not capture\n' >&2
  exit 1
fi
git submodule --quiet foreach --recursive 'n=$(git rev-list --count --all --not --remotes) || exit 1
if [ "$n" -gt 0 ]; then
  printf "aida: submodule %s has %s commit(s) its remote lacks, which this salvage does not capture\n" "$displaypath" "$n" >&2
  exit 1
fi' || exit 1
if [ "${2:-}" = complete ]; then
  git diff --cached --name-only -z --no-renames HEAD > /tmp/aida-staged || exit 1
  xargs -0 -r -n 1 sh -c 'git --literal-pathspecs diff --quiet --no-ext-diff --no-textconv -- "$1"
rc=$?
if [ $rc -eq 1 ]; then
  printf "aida: %s has staged content that differs from both HEAD and the working tree, which one salvage patch cannot hold\n" "$1" >&2; exit 255
fi
if [ $rc -ne 0 ]; then
  printf "aida: could not compare staged %s with the working tree\n" "$1" >&2; exit 255
fi' aida-staged < /tmp/aida-staged || exit 1
fi
printf '# AIDA salvage patch (contained seat clone)\n# clone: %s\n' "$PWD"
printf '# head: %s\n' "$(git rev-parse --verify -q HEAD || echo none)"
printf '# Every commit origin lacks, on every ref and stash entry, is in the .bundle beside this patch.\n'
for c in $s; do printf '# stash entry: %s\n' "$c"; done
printf '\n# Commits on HEAD not on origin:\n'
git format-patch --stdout --binary HEAD --not --remotes=origin ${1:+"$1"} || exit 1
printf '\n# Uncommitted changes:\n'
git diff --binary --no-ext-diff --no-textconv HEAD || exit 1
printf '\n# Untracked files:\n'
git ls-files -z --others --exclude-standard > /tmp/aida-untracked || exit 1
xargs -0 -r -n 1 sh -c 'case "$1" in */)
  printf "aida: %s is a nested git repository, which a patch cannot hold\n" "$1" >&2; exit 255;;
esac
if [ -L "$1" ] && [ -d "$1" ]; then
  printf "aida: %s is a symlink to a directory, which a patch cannot hold\n" "$1" >&2; exit 255
fi
if [ ! -L "$1" ] && [ ! -f "$1" ]; then
  printf "aida: %s is not a regular file or symlink\n" "$1" >&2; exit 255
fi
printf "#   %s\n" "$1"
git diff --no-index --binary --no-ext-diff --no-textconv -- /dev/null "$1" > /tmp/aida-file-diff
rc=$?
if [ $rc -gt 1 ] || [ ! -s /tmp/aida-file-diff ]; then
  printf "aida: could not record untracked %s\n" "$1" >&2; exit 255
fi
cat /tmp/aida-file-diff' aida-untracked < /tmp/aida-untracked || exit 1
exit 0
"##
);

/// Write what [`SALVAGE_SCRIPT`] captures to
/// `<main>/.aida/salvage/<clone dir>/<UTC stamp>.patch`. The host never fetches
/// from the clone: that would run upload-pack in a repository the seat
/// controls.
// trace:TASK-2053 | ai:claude
pub(crate) fn salvage(main: &Path, clone: &Path) -> Result<PathBuf> {
    salvage_capped(main, clone, SALVAGE_OUTPUT_CAP, false)
}

/// Informational only. Keep Git from the seat inside the salvage read sandbox.
// trace:BUG-2722 | ai:codex
pub(crate) fn repair_unpushed_count(main: &Path, tree: &Path) -> Option<u64> {
    let output = run_sandboxed(
        tree,
        main,
        "git",
        &[
            "rev-list".as_ref(),
            "--count".as_ref(),
            "HEAD".as_ref(),
            "--not".as_ref(),
            "--remotes".as_ref(),
        ],
        128,
    )
    .ok()?;
    std::str::from_utf8(&output).ok()?.trim().parse().ok()
}

/// [`salvage`] for a caller that gives up the lane's lease once the patch
/// exists: a staged version that neither HEAD nor the working tree holds
/// fails it, checked inside the sandbox, so no patch claims to be the whole
/// work.
// trace:TASK-3796 | ai:claude
pub(crate) fn salvage_complete(main: &Path, clone: &Path) -> Result<PathBuf> {
    salvage_capped(main, clone, SALVAGE_OUTPUT_CAP, true)
}

/// [`salvage`] keeping at most `cap` bytes: a longer patch is written cut
/// off, with a closing `# TRUNCATED` line, and returned as an error so the
/// caller keeps the clone.
// trace:TASK-2053 | ai:claude
fn salvage_capped(main: &Path, clone: &Path, cap: u64, complete: bool) -> Result<PathBuf> {
    let base = pinned_base(main, clone).unwrap_or_default();
    let mode = if complete { "complete" } else { "" };
    let ran = run_sandboxed(
        clone,
        main,
        "sh",
        &[
            "-c".as_ref(),
            SALVAGE_SCRIPT.as_ref(),
            "aida-seat-salvage".as_ref(),
            base.as_ref(),
            mode.as_ref(),
        ],
        cap,
    );
    let (mut body, truncated) = match ran {
        Ok(body) => (body, false),
        Err(SandboxFailure::Truncated(kept)) => (kept, true),
        Err(failure) => anyhow::bail!("could not salvage {}: {failure}", clone.display()),
    };
    let name = clone
        .file_name()
        .and_then(|n| n.to_str())
        .context("a seat clone path has a directory name")?;
    let dir = main.join(".aida").join("salvage").join(name);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let stamp = chrono::Utc::now()
        .format("%Y-%m-%dT%H%M%S%.3fZ")
        .to_string();
    let path = dir.join(format!("{stamp}.patch"));
    // Every commit origin lacks, on any ref or stash entry, goes into a
    // bundle beside the patch (`git fetch <bundle>` restores the refs). A
    // bundle that cannot be made whole keeps the clone.
    // trace:TASK-2053 | ai:claude
    let script_args = |script: &'static str| -> [std::ffi::OsString; 4] {
        [
            "-c".into(),
            script.into(),
            "aida-seat-salvage".into(),
            base.clone().into(),
        ]
    };
    let count_args = script_args(UNPUSHED_COUNT_SCRIPT);
    let count_args: Vec<&std::ffi::OsStr> = count_args.iter().map(|a| a.as_os_str()).collect();
    let unpushed: u64 = probe_run(clone, main, &count_args, "sh")
        .ok()
        .and_then(|out| parse_unpushed_count(&out))
        .map(|(total, _)| total)
        .with_context(|| {
            format!(
                "could not count the unpushed commits of {}",
                clone.display()
            )
        })?;
    let bundle = if unpushed > 0 {
        let bundle_args = script_args(SALVAGE_BUNDLE_SCRIPT);
        let bundle_args: Vec<&std::ffi::OsStr> =
            bundle_args.iter().map(|a| a.as_os_str()).collect();
        Some(
            run_sandboxed(clone, main, "sh", &bundle_args, cap).map_err(|failure| {
                anyhow::anyhow!(
                    "could not bundle the {unpushed} unpushed commit(s) of {}: {failure}",
                    clone.display()
                )
            })?,
        )
    } else {
        None
    };
    // A retried teardown of an unchanged clone reuses its last salvage.
    // trace:TASK-3922 | ai:claude
    if !truncated {
        if let Some(existing) = identical_salvage(&dir, &body, bundle.as_deref()) {
            return Ok(existing);
        }
    }
    if let Some(bundle) = bundle {
        let bundle_path = dir.join(format!("{stamp}.bundle"));
        std::fs::write(&bundle_path, bundle)
            .with_context(|| format!("write {}", bundle_path.display()))?;
    }
    if truncated {
        body.extend_from_slice(
            format!("\n# TRUNCATED: the salvage passed {cap} bytes; the clone was kept\n")
                .as_bytes(),
        );
    }
    std::fs::write(&path, body).with_context(|| format!("write {}", path.display()))?;
    if truncated {
        anyhow::bail!(
            "the salvage of {} passed {cap} bytes and was cut off (partial patch at {}), so the \
             clone is kept",
            clone.display(),
            path.display()
        );
    }
    Ok(path)
}

/// The newest salvage in `dir` when it holds exactly `body` and `bundle`
/// (or, like `bundle`, no bundle). The patch records the clone, its HEAD and
/// every change; the bundle every unpushed ref, checkpoints included. Teardown
/// retries thus never write a duplicate copy of the same clone state, and
/// any byte of difference writes a new one.
// trace:TASK-3922 | ai:claude
pub(crate) fn identical_salvage(dir: &Path, body: &[u8], bundle: Option<&[u8]>) -> Option<PathBuf> {
    let newest = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "patch"))
        .max()?;
    if std::fs::read(&newest).ok()? != body {
        return None;
    }
    match (bundle, std::fs::read(newest.with_extension("bundle"))) {
        (None, Err(error)) if error.kind() == std::io::ErrorKind::NotFound => Some(newest),
        (Some(new), Ok(old)) if new == old.as_slice() => Some(newest),
        _ => None,
    }
}

/// Resolve the actual PR base before any fetch or merge. Unknown forge
/// evidence refuses preparation rather than guessing the default branch.
// trace:BUG-2603 | ai:codex
pub(crate) fn rework_base_branch(main: &Path, pr: u64, branch: &str) -> Result<String> {
    rework_base_from_metadata(
        main,
        branch,
        crate::forge::forge_for(main)
            .observe_change_metadata(pr, &mut crate::network_retry::StderrSink),
    )
}

// trace:BUG-2603 | ai:codex
fn rework_base_from_metadata(
    main: &Path,
    branch: &str,
    observation: crate::forge_observed::Observed<
        std::result::Result<crate::forge::ChangeMetadata, String>,
    >,
) -> Result<String> {
    use crate::forge_observed::Observed;
    let metadata = match observation {
        Observed::Known(Ok(metadata)) => metadata,
        Observed::Known(Err(why)) | Observed::Pending(why) | Observed::Transient(why) => {
            anyhow::bail!("could not determine the rework PR base: {why}")
        }
    };
    anyhow::ensure!(
        metadata.head_ref == branch,
        "rework PR head changed; retry pickup"
    );
    validate_rework_base(main, &metadata.base_ref)?;
    Ok(metadata.base_ref)
}

// Local origins have no forge service. Supply deterministic metadata while
// retaining the production validation and preparation path.
// trace:BUG-2603 | ai:codex
#[cfg(test)]
pub(crate) fn prepare_rework_merge_fixture(
    main: &Path,
    tree: &Path,
    branch: &str,
    resume: bool,
    pr: u64,
    lane_id: &str,
) -> Result<Vec<String>> {
    prepare_rework_merge_with_base(main, tree, branch, resume, pr, lane_id, None, || {
        rework_base_from_metadata(main, branch, fixture_rework_metadata(branch, "main"))
    })
}

// trace:BUG-2603 | ai:codex
#[cfg(test)]
fn fixture_rework_metadata(
    branch: &str,
    base: &str,
) -> crate::forge_observed::Observed<std::result::Result<crate::forge::ChangeMetadata, String>> {
    use crate::forge::{ChangeMetadata, ChangeState};
    crate::forge_observed::Observed::Known(Ok(ChangeMetadata {
        state: ChangeState::Open,
        title: String::new(),
        author: None,
        merged_at: None,
        base_ref: base.into(),
        head_ref: branch.into(),
        head_sha: String::new(),
        is_draft: false,
        is_cross_repository: false,
        head_repo: None,
    }))
}

// trace:BUG-2603 | ai:codex
// trace:BUG-2865 | ai:codex
fn validate_rework_base(main: &Path, base: &str) -> Result<()> {
    crate::git_arg_guard::reject_option_like("rework base", base)?;
    let mut cmd = aida_core::git_ops::host_git_command(main);
    cmd.args(["check-ref-format", &format!("refs/heads/{base}")]);
    anyhow::ensure!(
        !base.is_empty() && cmd.status()?.success(),
        "invalid rework PR base"
    );
    Ok(())
}

// Fetch only the actual base and PR head through the trusted host origin.
// trace:BUG-2603 | ai:codex
fn fetch_rework_heads(main: &Path, base: &str, branch: &str) -> Result<(String, String)> {
    validate_rework_base(main, base)?;
    let mut fetch = aida_core::git_ops::host_remote_git_command(main, "origin");
    fetch
        .args([
            "fetch",
            "--no-write-fetch-head",
            "origin",
            &format!("+refs/heads/{base}:refs/remotes/origin/{base}"),
            &format!("+refs/heads/{branch}:refs/remotes/origin/{branch}"),
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null());
    anyhow::ensure!(
        crate::command_output_with_timeout(fetch, std::time::Duration::from_secs(20))
            .is_some_and(|out| out.status.success()),
        "could not fetch origin/{base} for rework"
    );
    let resolve = |name: &str| -> Result<String> {
        let mut cmd = git(main);
        cmd.args([
            "rev-parse",
            "--verify",
            &format!("refs/remotes/origin/{name}^{{commit}}"),
        ]);
        run(cmd, "pin rework remote commit")
    };
    Ok((resolve(base)?, resolve(branch)?))
}

/// Environment config registering the `aida-json-union` merge driver (see
/// `.gitattributes`) from MAIN's trusted checkout, keeping the sandbox's
/// forced hook and fsmonitor keys. The driver writes conflict markers itself
/// and exits 3; on any other failure (a missing or unreadable script, no
/// python) the wrapper falls back to git's own text merge, which leaves
/// markers on a conflict, so a failed driver never leaves a clean OURS file.
// trace:BUG-2784 | ai:claude
fn json_union_merge_config(main: &Path) -> Vec<(&'static str, std::ffi::OsString)> {
    const TEXT_MERGE: &str = "git merge-file -L ours -L base -L theirs %A %O %B";
    let script = json_union_merge_script(main);
    let script = script.to_string_lossy();
    // A quote in the path would need shell escaping; text-merge instead.
    let driver = if script.contains('\'') {
        TEXT_MERGE.to_string()
    } else {
        format!(
            "python3 -I '{script}' %O %A %B; rc=$?; \
             case $rc in 0) exit 0;; 3) exit 1;; esac; {TEXT_MERGE}"
        )
    };
    sandbox_git_config_env(&[("merge.aida-json-union.driver", driver)])
}

/// MAIN's trusted copy of the `aida-json-union` driver, never the seat's.
// trace:BUG-2784 | ai:claude
fn json_union_merge_script(main: &Path) -> std::path::PathBuf {
    main.join("scripts/json-union-merge.py")
}

/// Host identity plus the union driver: the environment of every clone merge
/// the host runs for a lane (rework preparation and publication).
// trace:BUG-2784 | ai:claude
fn lane_merge_env(
    main: &Path,
    identity: &[(&'static str, std::ffi::OsString)],
) -> Vec<(&'static str, std::ffi::OsString)> {
    identity
        .iter()
        .cloned()
        .chain(json_union_merge_config(main))
        .collect()
}

/// Host preparation of a rework. Clone Git runs only in AIDA's writable
/// sandbox with the host identity; ordinary linked worktrees use host Git.
/// Conflicts retain MERGE_HEAD and journaled paths; the lane edits files only.
// trace:STORY-2475 | ai:codex
pub(crate) fn prepare_rework_merge(
    main: &Path,
    tree: &Path,
    branch: &str,
    resume: bool,
    pr: u64,
    lane_id: &str,
    attempt: &RepairAttempt<'_>,
) -> Result<Vec<String>> {
    prepare_rework_merge_with_base(
        main,
        tree,
        branch,
        resume,
        pr,
        lane_id,
        Some(attempt),
        || rework_base_branch(main, pr, branch),
    )
}

// Inject the forge observation at the boundary; all Git and repair preparation
// below this point is shared by production and local-origin fixtures.
// trace:BUG-2603 | ai:codex
fn prepare_rework_merge_with_base(
    main: &Path,
    tree: &Path,
    branch: &str,
    resume: bool,
    pr: u64,
    lane_id: &str,
    attempt: Option<&RepairAttempt<'_>>,
    discover_base: impl FnOnce() -> Result<String>,
) -> Result<Vec<String>> {
    use std::ffi::{OsStr, OsString};
    let execution_environment = aida_core::exec_context::Environment::capture();
    let clone = host_recorded_clone(main, tree);
    let pinned = dir_identity(tree)?;
    let host_value = |key: &str| -> Result<String> {
        let mut cmd = git(main);
        cmd.args(["config", "--get", key]);
        let value = run(cmd, "read host merge identity")?;
        anyhow::ensure!(!value.is_empty(), "missing host {key}");
        Ok(value)
    };
    let name = host_value("user.name")?;
    let email = host_value("user.email")?;
    let identity: [(&'static str, OsString); 4] = [
        ("GIT_AUTHOR_NAME", name.clone().into()),
        ("GIT_AUTHOR_EMAIL", email.clone().into()),
        ("GIT_COMMITTER_NAME", name.into()),
        ("GIT_COMMITTER_EMAIL", email.into()),
    ];
    // Rework Git merges append-only JSON lists with the primary checkout's
    // driver, never the seat's copy; a missing driver falls back to a text merge.
    // trace:BUG-2784 | ai:claude
    let merge_env = lane_merge_env(main, &identity);
    let decode = |args: &[&str], bytes: Vec<u8>| -> Result<String> {
        let text = String::from_utf8(bytes).context("rework Git returned non-UTF-8 evidence")?;
        Ok(if args.contains(&"-z") {
            text
        } else {
            text.trim().to_owned()
        })
    };
    let execute = |args: &[&str]| -> Result<String> {
        ensure_dir_identity(tree, pinned)?;
        if clone.is_some() {
            let os_args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
            run_commit_sandboxed(tree, main, &os_args, &merge_env)
                .map_err(|why| anyhow::anyhow!("rework Git failed: {why}"))
                .and_then(|out| decode(args, out))
        } else {
            let mut cmd = aida_core::git_ops::host_git_command(tree);
            cmd.args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
            ])
            .args(args)
            .envs(merge_env.iter().map(|(key, value)| (*key, value)))
            .stdin(std::process::Stdio::null());
            match crate::command_output_with_timeout_detail(cmd, std::time::Duration::from_secs(30))
            {
                crate::BoundedCommandOutput::Completed(out)
                    if out.status.success()
                        || repair_merge_tree_conflict(args, out.status.code(), &out.stdout) =>
                {
                    decode(args, out.stdout)
                }
                crate::BoundedCommandOutput::Completed(out) => anyhow::bail!(
                    "rework Git failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                ),
                _ => anyhow::bail!("rework Git timed out"),
            }
        }
    };
    // Preflight refusals must never recommend staging unresolved files or
    // committing pending work onto a branch other than the recorded PR branch.
    // trace:BUG-2504 | ai:codex
    anyhow::ensure!(
        execute(&["symbolic-ref", "--short", "HEAD"])? == branch,
        "rework seat {} is not on the PR head branch {branch}; inspect `aida session leases --all` and restore the recorded branch through the appropriate seat recovery path before retrying",
        tree.display()
    );
    if let Ok(base) = execute(&["rev-parse", "-q", "--verify", "MERGE_HEAD"]) {
        let head = execute(&["rev-parse", "HEAD"])?;
        let journal = crate::repair_journal::RepairGuard::lock(main)?;
        journal
            .for_tree(tree, branch, &head, &base)
            .context("unfinished merge lacks host repair evidence; preserve it for recovery")?;
    }
    // Recovery depends on the host's recorded tree kind, never seat configuration.
    // trace:BUG-2504 | ai:codex
    let repair_key = std::cell::RefCell::new(None);
    let pending_resume = resume
        && execute(&["status", "--porcelain", "--untracked-files=all"])
            .is_ok_and(|status| !status.is_empty());
    prepare_host_repair_routed(
        main, tree, pr, lane_id,
        &execute,
        branch,
        resume,
        |base, restore_only| {
            let head = execute(&["rev-parse", "HEAD"])?;
            *repair_key.borrow_mut() = Some(crate::repair_journal::RepairKey {
                repository: main.into(),
                pr,
                original_head: head,
            });
            regenerate_repair_outputs(tree, main, base, &identity, &execution_environment, restore_only, None).map(|_| ())
        },
        || {
            // trace:BUG-2603 | ai:codex
            let base = discover_base()?;
            fetch_rework_heads(main, &base, branch)
        },
        attempt,
    )
    .map_err(|error| {
        if let Some(key) = repair_key.into_inner() {
            report_repair_refusal(main, &key, &error);
        }
        let recovery = if pending_resume {
            if clone.is_some() {
                format!(
                    "After the lane exits, preserve pending work through AIDA's sandboxed \
                     `aida ship --from-seat {} --commit-pending 'fix: preserve rework (Refs SPEC-ID)'`. \
                     Do not run host Git in the seat clone. After successful publication, retry \
                     a fresh pickup from branch {branch}",
                    tree.display()
                )
            } else {
                format!(
                    "After the lane exits, preserve pending work in the linked worktree with \
                     `git -C {0} add -A` and \
                     `git -C {0} commit -m 'fix: preserve rework (Refs SPEC-ID)'`; then run \
                     `git -C {0} fetch origin` and `git -C {0} merge origin/{branch}`, then \
                     merge the PR's actual base branch. Resolve any reported conflicts, commit \
                     the resolution, and retry pickup with --resume",
                    tree.display()
                )
            }
        } else {
            String::new()
        };
        let recovery = if recovery.is_empty() {
            String::new()
        } else {
            format!(" {recovery}.")
        };
        error.context(format!(
            "rework preparation for seat {} on branch {branch}; inspect its scope with \
             `aida session leases --all` before recovery.{recovery} \
             If a probe failed without reporting conflicts, diagnose that failure before retrying; \
             retained conflicts require their host journal evidence before a resume",
            tree.display()
        ))
    })
}

/// Publish the prepared tip using only the trusted host origin. Clone objects
/// cross the existing sandboxed bundle boundary; seat hooks never run.
// trace:BUG-2456 | ai:codex
#[cfg(test)]
fn publish_rework_merge(main: &Path, tree: &Path, branch: &str, tip: &str) -> Result<()> {
    crate::ship_from_seat::require_publication_branch(main, tree, branch)?;
    let imported = host_recorded_clone(main, tree)
        .map(|seat| crate::ship_from_seat::import_seat_branch(&seat, branch))
        .transpose()?;
    // Keep the result until cleanup has run, including tip mismatch, rejection
    // and timeout. Compare-delete only the exact object imported by this call.
    let result = (|| {
        if let Some((_, imported_tip)) = &imported {
            anyhow::ensure!(
                imported_tip == tip,
                "rework branch changed before publication"
            );
        }
        crate::ship_from_seat::require_publication_branch(main, tree, branch)?;
        // trace:BUG-2618 | ai:codex — queue rework is a head publication too.
        crate::pr_head_guard::check_branch(main, branch)?;
        let mut push = crate::test_git::git_command();
        push.current_dir(main);
        push.args([
            "-c",
            "core.hooksPath=/dev/null",
            "push",
            "origin",
            &format!("{tip}:refs/heads/{branch}"),
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null());
        match crate::command_output_with_timeout_detail(push, std::time::Duration::from_secs(30)) {
            crate::BoundedCommandOutput::Completed(out) if out.status.success() => Ok(()),
            crate::BoundedCommandOutput::Completed(out) => anyhow::bail!(
                "could not publish prepared rework merge: {}",
                String::from_utf8_lossy(&out.stderr)
            ),
            _ => anyhow::bail!("rework merge publication timed out; no vendor launched"),
        }
    })();
    if let Some((reference, imported_tip)) = imported {
        let mut cleanup = git(main);
        cleanup.args(["update-ref", "-d", &reference, &imported_tip]);
        let cleanup = run(cleanup, "remove rework import");
        if let Err(why) = cleanup {
            anyhow::bail!("rework import cleanup failed: {why:#}; publication result: {result:?}");
        }
    }
    result
}

/// Merge a host-fetched remote PR head after committing the child's edits.
/// Objects are available through the clone's host-object alternates. Every
/// clone command stays inside the existing writable Git sandbox, with the
/// host identity and hooks disabled. Conflicts abort and refuse publication.
// trace:TASK-2879 | ai:codex
pub(crate) fn merge_publication_head(
    main: &Path,
    tree: &Path,
    branch: &str,
    remote: &str,
    message: &str,
    pinned: (u64, u64),
) -> Result<()> {
    use std::ffi::{OsStr, OsString};
    let value = |key: &str| -> Result<OsString> {
        let mut cmd = git(main);
        cmd.args(["config", "--get", key]);
        let value = run(cmd, "read host publication identity")?;
        anyhow::ensure!(!value.is_empty(), "missing host {key}");
        Ok(value.into())
    };
    let name = value("user.name")?;
    let email = value("user.email")?;
    let identity = [
        ("GIT_AUTHOR_NAME", name.clone()),
        ("GIT_AUTHOR_EMAIL", email.clone()),
        ("GIT_COMMITTER_NAME", name),
        ("GIT_COMMITTER_EMAIL", email),
    ];
    // Publication merges union append-only JSON lists like rework does.
    // trace:BUG-2784 | ai:claude
    let merge_env = lane_merge_env(main, &identity);
    merge_publication_head_with(
        &|args| {
            ensure_dir_identity(tree, pinned)?;
            let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
            run_commit_sandboxed(tree, main, &args, &merge_env)
                .map(|out| String::from_utf8_lossy(&out).trim().to_string())
                .map_err(|e| anyhow::anyhow!("publication Git failed: {e}"))
        },
        branch,
        remote,
        message,
    )
}

// trace:TASK-2879 | ai:codex
fn merge_publication_head_with(
    execute: &dyn Fn(&[&str]) -> Result<String>,
    branch: &str,
    remote: &str,
    message: &str,
) -> Result<()> {
    anyhow::ensure!(
        execute(&["symbolic-ref", "--short", "HEAD"])? == branch,
        "publication seat is not on its recorded branch {branch}"
    );
    anyhow::ensure!(
        execute(&["rev-parse", "-q", "--verify", "MERGE_HEAD"]).is_err(),
        "publication seat already has an unfinished merge"
    );
    anyhow::ensure!(
        execute(&["status", "--porcelain", "--untracked-files=all"])?.is_empty(),
        "publication seat has pending changes; commit them before merging the remote PR head"
    );
    if let Err(why) = execute(&["merge", "--no-edit", "--no-verify", "-m", message, remote]) {
        if execute(&["rev-parse", "-q", "--verify", "MERGE_HEAD"]).is_ok() {
            execute(&["merge", "--abort"]).context("could not abort publication merge")?;
        }
        anyhow::bail!("could not merge the remote PR head; nothing pushed: {why:#}");
    }
    Ok(())
}

/// Restore with host Git, then run pinned generators with Git metadata read-only.
/// The generator driver is embedded in the host image; command implementations
/// come from the pinned base, not lane edits. No host process executes seat code.
// trace:STORY-2710 | ai:codex
fn regenerate_repair_outputs(
    tree: &Path,
    main: &Path,
    base: &str,
    identity: &[(&'static str, std::ffi::OsString)],
    parent: &aida_core::exec_context::Environment,
    restore_only: bool,
    publication: Option<(&str, &str)>,
) -> Result<Option<String>> {
    use std::ffi::OsStr;
    // Repositories without registered outputs need no generator (including
    // minimal worktree fixtures). Inspect the pinned host object, not the seat.
    let mut inventory = git(main);
    inventory.args([
        "ls-tree",
        "-r",
        "--name-only",
        base,
        "--",
        "scripts/exec-context-legacy.json",
        "aida-cli-lib/src/tests/golden/cli_help_snapshot.txt", // trace:TASK-3803 | ai:codex
        "scripts/store-writers.toml",                          // trace:TASK-3963 | ai:claude
        "docs/showcase/search-data.js",                        // trace:TASK-3963 | ai:claude
        ".claude/skills",
        ".claude/commands",
        ".claude/hooks",
        ".agents/skills",
        ".aida/discipline",
        "aida-core/templates/skills",
    ]);
    if run(inventory, "inspect pinned regeneration outputs")?.is_empty() {
        return Ok(None);
    }
    let pack_outputs = serde_json::to_string(
        &aida_core::scaffolding::agent_pack::rendered_portable_pack(
            aida_core::scaffolding::inventory::PORTABLE_PACK,
            &aida_core::scaffolding::ScaffoldConfig::default(),
        )
        .keys()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>(),
    )?;
    let driver = include_str!("../../scripts/repair-generated.py");
    let restore = [
        OsStr::new("-c"),
        OsStr::new(driver),
        OsStr::new(base),
        OsStr::new("restore"),
        OsStr::new(&pack_outputs),
    ];
    let config = tempfile::NamedTempFile::new()?;
    std::fs::write(config.path(), probe_repo_config(main, tree))?;
    let mut sandbox = commit_sandbox_args(
        tree,
        main,
        &crate::session::contained_read_allowlist(main),
        config.path(),
        identity,
    )?;
    sandbox.pop(); // append mounts before the command separator
    let clone_git = tree.join(".git");
    let git_dir = if host_recorded_clone(main, tree).is_some() {
        clone_git.clone()
    } else {
        // Only this accessor may run host Git in a linked worktree. Its index
        // lives outside the worktree, under main's otherwise read-only .git.
        let mut cmd = aida_core::git_ops::host_git_command(tree);
        cmd.args(["rev-parse", "--absolute-git-dir"]);
        PathBuf::from(run(cmd, "locate linked repair index")?)
    };
    let linked_git = git_dir != clone_git;
    if linked_git {
        let common = main.join(".git");
        let clone_config = clone_git.join("config");
        for arg in &mut sandbox {
            if *arg == clone_git.as_os_str() {
                *arg = git_dir.clone().into();
            } else if *arg == clone_config.as_os_str() {
                *arg = common.join("config").into();
            }
        }
        // GIT_DIR selects the private linked index; GIT_COMMON_DIR selects
        // the trusted common objects/config. Neither may be inferred by Git.
        for i in 0..sandbox.len().saturating_sub(2) {
            if sandbox[i] == "--setenv" && sandbox[i + 1] == "GIT_COMMON_DIR" {
                sandbox[i + 2] = common.clone().into();
            }
        }
        sandbox.extend([
            "--bind".into(),
            git_dir.clone().into(),
            git_dir.clone().into(),
        ]);
    }
    let execute_driver = |sandbox: &[std::ffi::OsString],
                          args: &[&OsStr],
                          timeout: std::time::Duration|
     -> Result<Option<String>> {
        let mut cmd = std::process::Command::new("bwrap");
        cmd.args(sandbox)
            .arg("--")
            .arg("python3")
            .args(args)
            .stdin(std::process::Stdio::null());
        match crate::command_output_with_timeout_capped(cmd, timeout, PROBE_OUTPUT_CAP) {
            crate::BoundedCommandOutput::Completed(out) if out.status.success() => {
                report_absent_generator(&out.stderr);
                Ok(None)
            }
            // The embedded publication driver returns 75 only after a bounded
            // deferral and restoration. trace:BUG-2756 BUG-2869 | ai:codex
            crate::BoundedCommandOutput::Completed(out)
                if publication.is_some() && out.status.code() == Some(75) =>
            {
                let (lane, branch) = publication.unwrap();
                report_absent_generator(&out.stderr);
                let stderr = String::from_utf8_lossy(&out.stderr);
                if let Some(warning) = stderr.lines().last().filter(|line| {
                    line.starts_with(EXEC_CONTEXT_DEFERRED) && line.ends_with("; CI will verify")
                }) {
                    let warning = format!(
                        "{warning}; seat {}, branch {branch}, merge parent {base}",
                        tree.display()
                    );
                    eprintln!("{warning}");
                    Ok(Some(warning))
                } else {
                    record_snapshot_warning(main, lane, &out.stderr).map(Some)
                }
            }
            crate::BoundedCommandOutput::Completed(out) => anyhow::bail!(
                "repair regeneration refused: {}",
                String::from_utf8_lossy(&out.stderr)
            ),
            _ => {
                anyhow::bail!("repair regeneration failed or timed out; merge and journal retained")
            }
        }
    };
    // The embedded restore driver runs no checkout-authored programs.
    if restore_only {
        return execute_driver(&sandbox, &restore, PROBE_TIMEOUT);
    }
    sandbox.extend(["--ro-bind".into(), git_dir.clone().into(), git_dir.into()]);
    if linked_git {
        sandbox.extend([
            "--ro-bind".into(),
            clone_git.clone().into(),
            clone_git.into(),
        ]);
    }
    // Parent metadata mounts hide earlier child mounts. Restore the trusted
    // config last, including the common config used by linked worktrees.
    // trace:STORY-2710 | ai:codex
    sandbox.extend([
        "--ro-bind".into(),
        config.path().into(),
        if linked_git {
            main.join(".git/config").into()
        } else {
            tree.join(".git/config").into()
        },
    ]);
    let trusted = tempfile::tempdir()?;
    for (i, path) in [
        "Makefile",
        "scripts/check-exec-context.py",
        "scripts/check-template-hooks.py",
        "scripts/check-store-writers.py", // trace:TASK-3963 | ai:claude
        "docs/showcase/build.py",
    ]
    .iter()
    .enumerate()
    {
        let mut cmd = git(main);
        cmd.args(["show", &format!("{base}:{path}")]);
        let out = crate::command_output_with_timeout(cmd, std::time::Duration::from_secs(10))
            .context("cannot read pinned generator")?;
        // Small fixture repositories may have no registered outputs or generators.
        if !out.status.success() {
            continue;
        }
        let file = trusted.path().join(i.to_string());
        std::fs::write(&file, out.stdout)?;
        sandbox.extend(["--ro-bind".into(), file.into(), tree.join(path).into()]);
    }
    // Locate installed toolchains explicitly while HOME remains private and
    // all host caches remain read-only. Downloads are forbidden in this phase.
    use aida_core::launch_policy::{EnvPolicy, EnvRecipient, LaunchKind};
    let mut tools = parent.clone();
    for (key, leaf) in [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")] {
        if tools.get(key).is_none() {
            if let Some(home) = parent.get("HOME") {
                tools = tools.with_value(key, Some(Path::new(home).join(leaf).into()));
            }
        }
    }
    tools = tools
        .with_value("CARGO_NET_OFFLINE", Some("true".into()))
        .with_value("PYTHONDONTWRITEBYTECODE", Some("1".into()));
    let policy = EnvPolicy::new(
        crate::session::resolve_headless_vendor(main).launch_vendor(),
        LaunchKind::Fresh,
        EnvRecipient::ToolShell,
        [
            "CARGO_HOME",
            "RUSTUP_HOME",
            "CARGO_NET_OFFLINE",
            "PYTHONDONTWRITEBYTECODE",
        ]
        .map(Into::into),
    )?;
    // Fixed build decisions, as in `seat_build_env`: an empty RUSTC_WRAPPER
    // overrides a CARGO_HOME or repository `build.rustc-wrapper` (sccache),
    // whose shared cache is never writable here. The renderer builds into the
    // seat's own validated target (writable, outside host caches) so a
    // fresh-seat regeneration reuses the seeded artifacts; without one, cargo
    // falls back to a checkout-local target within the same bounded budget.
    // trace:STORY-2710 | ai:claude
    let seat_target = repair_seat_target(main, tree);
    if let Some(dir) = &seat_target {
        sandbox.extend(["--bind".into(), dir.clone().into(), dir.clone().into()]);
    }
    let decisions = [
        ("RUSTC_WRAPPER".into(), Some(std::ffi::OsString::new())),
        (
            "CARGO_TARGET_DIR".into(),
            seat_target.map(std::ffi::OsString::from),
        ),
    ];
    for (key, value) in policy.project(&tools, decisions)?.pairs() {
        sandbox.extend(["--setenv".into(), key.to_owned(), value.to_owned()]);
    }
    // The driver bounds every generation phase (ledger, template renderer
    // build and run, final ledger validation) inside one budget below the
    // host's kill bound, so a slow or refused run rolls its own writes back.
    // trace:STORY-2710 | ai:claude
    let budget = REPAIR_GENERATION_TIMEOUT
        .saturating_sub(std::time::Duration::from_secs(20))
        .as_secs()
        .to_string();
    #[cfg(test)]
    let budget =
        TEST_REPAIR_GENERATION_SECS.with(|secs| secs.get().map_or(budget, |secs| secs.to_string()));
    execute_driver(
        &sandbox,
        &[
            OsStr::new("-c"),
            OsStr::new(driver),
            OsStr::new(base),
            OsStr::new(if publication.is_some() {
                "publish"
            } else {
                "generate"
            }),
            OsStr::new(&pack_outputs),
            OsStr::new(&budget),
        ],
        REPAIR_GENERATION_TIMEOUT,
    )
}

// trace:BUG-2869 | ai:codex
const EXEC_CONTEXT_DEFERRED: &str = "exec-context validation deferred: ";

#[cfg(test)]
thread_local! {
    static TEST_REPAIR_GENERATION_SECS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
thread_local! {
    static ABSENT_GENERATOR_NOTICES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The repair driver's fixed line for a project without a templates generator.
// trace:BUG-3013 | ai:claude
fn report_absent_generator(stderr: &[u8]) {
    let line = "no generator for templates in this project; its files are kept as merged";
    if String::from_utf8_lossy(stderr).lines().any(|l| l == line) {
        eprintln!("{line}");
        #[cfg(test)]
        ABSENT_GENERATOR_NOTICES.with(|n| n.set(n.get() + 1));
    }
}

// trace:BUG-2756 | ai:codex
fn record_snapshot_warning(main: &Path, lane: &str, stderr: &[u8]) -> Result<String> {
    let stderr = String::from_utf8_lossy(stderr);
    let warning = stderr
        .lines()
        .last()
        .context("missing snapshot diagnostic")?;
    anyhow::ensure!(
        warning.starts_with("snapshot regeneration failed: ")
            && warning.ends_with("; CI will verify"),
        "invalid snapshot diagnostic"
    );
    eprintln!("{warning}");
    let deliver = || -> Result<()> {
        let lease = crate::list_leases(main)
            .into_iter()
            .find(|lease| lease.id == lane)
            .context("missing publication lease for snapshot comment")?;
        let mut appended = false;
        crate::lane_recovery::storage_for(main)?.update_atomically(|store| {
            if let Some(req) = store.get_requirement_by_spec_id_mut(&lease.scope) {
                req.comments.push(aida_core::Comment::new(
                    "host repair".into(),
                    warning.into(),
                ));
                appended = true;
            }
        })?;
        anyhow::ensure!(appended, "missing leased spec {}", lease.scope);
        Ok(())
    };
    if let Err(error) = deliver() {
        eprintln!("could not append snapshot warning for lane {lane}: {error:#}");
    }
    Ok(warning.into())
}

/// The host kill bound for publication-time regeneration. Unlike a Git probe,
/// it may build the pinned template renderer from a cold or partly seeded
/// target, so it is sized like a warm lane build rather than [`PROBE_TIMEOUT`].
/// One budget covers every generation phase.
// trace:STORY-2710 | ai:claude
pub(crate) const REPAIR_GENERATION_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(900);

/// The seat's own cargo target for repair regeneration: the host-recorded
/// clone's validated target, else the linked worktree lease's target. Either
/// is accepted only at `<main>/target/worktrees/<seat dir>` as a real
/// directory (never a symlink), so the writable bind cannot reach host caches.
// trace:STORY-2710 | ai:claude
pub(crate) fn repair_seat_target(main: &Path, tree: &Path) -> Option<PathBuf> {
    if let Some(clone) = host_recorded_clone(main, tree) {
        return clone.cargo_target_dir;
    }
    let main = main.canonicalize().ok()?;
    let tree = tree.canonicalize().ok()?;
    let expected = main
        .join("target")
        .join("worktrees")
        .join(tree.file_name()?);
    crate::list_leases(&main)
        .into_iter()
        .find(|lease| {
            lease.tree_kind != TreeKind::Clone
                && lease.worktree_path.canonicalize().is_ok_and(|p| p == tree)
        })?
        .cargo_target_dir
        .filter(|dir| {
            std::fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_dir())
                && dir.canonicalize().is_ok_and(|real| real == expected)
        })
        .map(|_| expected)
}

// merge-tree -z emits a tree OID, then conflicted paths up to the empty
// separator. Exit 1 is usable evidence only with this structured conflict list.
// Other failures (including timeouts and unsupported options) never reserve.
// trace:STORY-2710 | ai:codex
fn repair_merge_tree_paths(output: &str) -> Option<Vec<String>> {
    let (oid, rest) = output.split_once('\0')?;
    // Require the path-list terminator as well as the OID. Truncated probe
    // output must not become positive conflict evidence.
    let paths = if rest.is_empty() {
        ""
    } else {
        rest.split_once("\0\0")?.0
    };
    if ![40, 64].contains(&oid.len()) || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(
        paths
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect(),
    )
}

fn repair_merge_tree_conflict(args: &[&str], code: Option<i32>, stdout: &[u8]) -> bool {
    args.starts_with(&["merge-tree", "--write-tree", "--name-only", "-z"])
        && code == Some(1)
        && std::str::from_utf8(stdout)
            .ok()
            .and_then(repair_merge_tree_paths)
            .is_some_and(|paths| !paths.is_empty())
}

/// A dispatch attempt's hooks into host repair preparation: `admit` decides
/// the launch route before any reservation, and `reserved` receives the
/// reservation this attempt wrote so its pre-agent rollback can retire it.
// trace:BUG-2761 | ai:claude
pub(crate) struct RepairAttempt<'a> {
    pub admit: &'a dyn Fn() -> Result<()>,
    pub reserved: &'a std::cell::RefCell<Option<crate::repair_journal::AttemptReservation>>,
}

#[cfg(test)]
fn prepare_host_repair_with(
    main: &Path,
    tree: &Path,
    pr: u64,
    lane_id: &str,
    execute: &dyn Fn(&[&str]) -> Result<String>,
    branch: &str,
    resume: bool,
    regenerate: impl FnOnce(&str, bool) -> Result<()>,
    fetch_heads: impl FnOnce() -> Result<(String, String)>,
) -> Result<Vec<String>> {
    prepare_host_repair_routed(
        main,
        tree,
        pr,
        lane_id,
        execute,
        branch,
        resume,
        regenerate,
        fetch_heads,
        None,
    )
}

// Host-staged conflict preparation. The shared reservation precedes the merge;
// any ambiguous failure keeps it. Only proof of lane death, or the reserving
// attempt's own pre-agent rollback, may release it.
// trace:STORY-2710 | ai:codex
fn prepare_host_repair_routed(
    main: &Path,
    tree: &Path,
    pr: u64,
    lane_id: &str,
    execute: &dyn Fn(&[&str]) -> Result<String>,
    branch: &str,
    resume: bool,
    regenerate: impl FnOnce(&str, bool) -> Result<()>,
    fetch_heads: impl FnOnce() -> Result<(String, String)>,
    attempt: Option<&RepairAttempt<'_>>,
) -> Result<Vec<String>> {
    use crate::repair_journal::{RepairEntry, RepairGuard, RepairKey, SpawnOutcome};
    anyhow::ensure!(
        execute(&["symbolic-ref", "--short", "HEAD"])? == branch,
        "rework branch changed"
    );
    let (base, pr_head) = fetch_heads()?;
    if execute(&["rev-parse", "-q", "--verify", "MERGE_HEAD"]).is_ok() {
        let head = execute(&["rev-parse", "HEAD"])?;
        let merge = execute(&["rev-parse", "MERGE_HEAD"])?;
        let guard = RepairGuard::lock(main)?;
        let entry = guard.for_tree(tree, branch, &head, &merge)?;
        anyhow::ensure!(
            resume
                && entry.lane_id == lane_id
                && entry.key.pr == pr
                && pr_head == head
                && merge == base,
            "pending repair belongs to a different lane, PR, head or base"
        );
        let paths = entry.original_conflict_paths.clone();
        let key = entry.key.clone();
        let prepared = entry.preparation_success == Some(true);
        let failed_generation = entry.regeneration_success == Some(false);
        drop(guard);
        if !prepared || failed_generation {
            RepairGuard::lock(main)?.record_preparation(&key, false)?;
            regenerate(&merge, !failed_generation)?;
            RepairGuard::lock(main)?.record_preparation(&key, true)?;
            if failed_generation {
                RepairGuard::lock(main)?.record_regeneration(&key, true)?;
            }
        }
        RepairGuard::lock(main)?
            .for_tree(tree, branch, &head, &merge)?
            .require_prepared()?;
        return Ok(paths);
    }
    let dirty = !execute(&["status", "--porcelain", "--untracked-files=all"])?.is_empty();
    anyhow::ensure!(
        resume || !dirty,
        "rework seat has pending changes; merge refused"
    );
    execute(&["merge-base", "--is-ancestor", &pr_head, "HEAD"]).context(if resume && dirty {
        "seated rework branch is behind the PR head; edits preserved"
    } else {
        "seated rework branch is behind the PR head; retry pickup with its current head"
    })?;
    if dirty {
        execute(&["merge-tree", "--write-tree", "HEAD", &base])
            .context("could not prove clean merge for dirty resume; edits preserved")?;
        return Ok(vec![]);
    }
    let before = execute(&["rev-parse", "HEAD"])?;
    let key = RepairKey {
        repository: main.into(),
        pr,
        original_head: before.clone(),
    };
    // Reserve only a positively observed conflict; merge-tree changes no index.
    let observation = execute(&[
        "merge-tree",
        "--write-tree",
        "--name-only",
        "-z",
        "HEAD",
        &base,
    ])
    .context("could not observe repair merge; no reservation created")?;
    let observed_paths = repair_merge_tree_paths(&observation)
        .context("invalid repair merge observation; no reservation created")?;
    if !observed_paths.is_empty() {
        anyhow::ensure!(
            before == pr_head,
            "repair requires the exact original PR head; local commits preserved"
        );
        // Choose the launch route before reserving: a refused route leaves
        // the journal and index untouched. trace:BUG-2761 | ai:claude
        if let Some(attempt) = attempt {
            (attempt.admit)()?;
        }
        let mut journal = RepairGuard::lock(main)?;
        let reserved = journal.reserve(RepairEntry {
            key: key.clone(),
            dispatched_by: "direct-rework".into(),
            reserved_at: chrono::Utc::now().to_rfc3339(),
            lane_id: lane_id.into(),
            tree_path: tree.into(),
            branch: branch.into(),
            base: base.clone(),
            spawn: SpawnOutcome::Unknown,
            original_conflict_paths: observed_paths,
            regeneration_success: None,
            snapshot_deferred: None,
            regenerated_tree: None,
            preparation_success: None,
            validation: None,
            refusal_notice: None,
            ended: None,
        })?;
        drop(journal);
        if let Some(attempt) = attempt {
            *attempt.reserved.borrow_mut() = Some(reserved);
        }
        match execute(&["merge", "--no-edit", "--no-verify", &base]) {
            Ok(_) => {
                // State the journal as it is: the entry stands with an unknown
                // spawn; only a pickup attempt's pre-agent rollback (which
                // removes the tree) retires it. trace:BUG-2761 | ai:claude
                let state = if attempt.is_some() {
                    "until this pickup's rollback removes the tree and retires it"
                } else {
                    "for recovery"
                };
                anyhow::bail!(
                    "conflict observation changed: the merge applied without conflicts; \
                     the repair reservation for PR #{pr} stays recorded with an unknown \
                     spawn {state}"
                )
            }
            Err(why) => {
                execute(&["rev-parse", "--verify", "MERGE_HEAD"])
                    .context("merge failed without retained MERGE_HEAD")?;
                let paths = execute(&["diff", "--name-only", "--diff-filter=U", "-z"])?;
                let paths: Vec<String> = paths
                    .split('\0')
                    .filter(|p| !p.is_empty())
                    .map(str::to_owned)
                    .collect();
                anyhow::ensure!(!paths.is_empty(), "merge failed without conflicts: {why:#}");
                RepairGuard::lock(main)?.record_paths(&key, &paths)?;
                RepairGuard::lock(main)?.record_preparation(&key, false)?;
                regenerate(&base, true)?;
                RepairGuard::lock(main)?.record_preparation(&key, true)?;
                // Return the persisted list, including generated files already staged.
                let journal = RepairGuard::lock(main)?;
                Ok(journal
                    .for_tree(tree, branch, &before, &base)?
                    .original_conflict_paths
                    .clone())
            }
        }
    } else {
        // Keep the prepared merge local until ship publishes the fix.
        // trace:BUG-2726 | ai:codex
        execute(&["merge", "--no-edit", "--no-verify", &base])?;
        Ok(vec![])
    }
}

// Keep launch admission and the Git operations together: any failed fetch,
// ancestry check, merge or abort propagates before the vendor can start.
// trace:STORY-2475 | ai:codex
#[cfg(test)]
fn prepare_rework_merge_with(
    execute: &dyn Fn(&[&str]) -> Result<String>,
    branch: &str,
    resume: bool,
    merge: impl FnOnce(&str) -> Result<Vec<String>>,
    fetch_heads: impl FnOnce() -> Result<(String, String)>,
) -> Result<Vec<String>> {
    anyhow::ensure!(
        execute(&["symbolic-ref", "--short", "HEAD"])? == branch,
        "rework seat is not on the PR head branch {branch}"
    );
    anyhow::ensure!(
        execute(&["rev-parse", "-q", "--verify", "MERGE_HEAD"]).is_err(),
        "rework seat already has an unfinished merge"
    );
    let dirty = !execute(&["status", "--porcelain", "--untracked-files=all"])?.is_empty();
    anyhow::ensure!(
        resume || !dirty,
        "rework seat has pending changes; merge refused"
    );
    let (base, pr_head) = fetch_heads()?;
    // Dirty seats need preservation; clean/fresh pickups need only a current head.
    // trace:BUG-2504 | ai:codex
    execute(&["merge-base", "--is-ancestor", &pr_head, "HEAD"]).context(if resume && dirty {
        "seated rework branch is behind the PR head; edits preserved"
    } else {
        "seated rework branch is behind the PR head; retry pickup with its current head"
    })?;
    // Probe committed trees without touching pending edits, the index or HEAD.
    // A clean merge needs no host preparation before continuing pending work.
    // trace:BUG-2504 | ai:codex
    if resume && dirty {
        execute(&["merge-tree", "--write-tree", "HEAD", &base]).context(
            "could not prove a clean main merge for the dirty rework resume; edits preserved",
        )?;
        return Ok(Vec::new());
    }
    merge(&base)
}

// trace:STORY-2475 | ai:codex
#[cfg(test)]
fn finish_rework_merge(
    execute: &dyn Fn(&[&str]) -> Result<String>,
    base: &str,
) -> Result<Vec<String>> {
    match execute(&["merge", "--no-edit", "--no-verify", base]) {
        Ok(_) => Ok(Vec::new()),
        Err(why) => {
            let files = execute(&["diff", "--name-only", "--diff-filter=U", "-z"]);
            // Conflict paths always require a successful abort. Even a
            // timed-out merge with no paths may have a MERGE_HEAD to clear.
            if files.as_ref().is_ok_and(|paths| !paths.is_empty())
                || execute(&["rev-parse", "-q", "--verify", "MERGE_HEAD"]).is_ok()
            {
                execute(&["merge", "--abort"])
                    .context("could not abort rework merge; no vendor launched")?;
            }
            let files: Vec<String> = files?
                .split('\0')
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            anyhow::ensure!(
                !files.is_empty(),
                "rework merge failed without conflict paths: {why:#}"
            );
            Ok(files)
        }
    }
}

#[cfg(test)]
mod rework_merge_tests {
    use super::*;

    // trace:BUG-3013 | ai:claude
    #[test]
    fn bug_3013_resolved_merge_without_makefile_is_published() {
        use super::seat_publish_tests::{
            bwrap_live_or_skip, opts, seat_with_publication_pending, test_bundle,
        };
        if !bwrap_live_or_skip() {
            return;
        }
        let fx = tests::fixture();
        let main = |args: &[&str]| tests::git_ok(&fx.main, args);
        let lane = "c0ffee003013";
        let clone = seat_with_publication_pending(&fx, "templates", lane, "feat");
        std::fs::write(clone.join("README.md"), "lane\n").unwrap();
        let head = commit_pending(&fx.main, &clone, "feat", "fix: seat (BUG-1)")
            .unwrap()
            .unwrap();
        publish_rework_merge(&fx.main, &clone, "feat", &head).unwrap();
        let skill = "aida-core/templates/skills/run.md";
        std::fs::create_dir_all(fx.main.join(skill).parent().unwrap()).unwrap();
        std::fs::write(fx.main.join(skill), "skill\n").unwrap();
        std::fs::write(fx.main.join("README.md"), "main\n").unwrap();
        main(&["add", skill]);
        main(&["commit", "-qam", "main"]);
        main(&["push", "-q", "origin", "main"]);
        prepare_rework_merge_fixture(&fx.main, &clone, "feat", false, 3013, lane).unwrap();
        std::fs::write(clone.join("README.md"), "resolved\n").unwrap();
        let forge = crate::forge::fake::RecordingForge {
            opens_as: Some(3013),
            ..crate::forge::fake::RecordingForge::new()
        };
        let deps = crate::ship_from_seat::Deps {
            bundle: &test_bundle,
            commit: &|main, tree, branch, message| {
                commit_pending_with(main, tree, branch, message, &|_, _, _, _| (vec![], Ok(())))
            },
            forge: &|_| Box::new(forge.clone()) as Box<dyn crate::forge::Forge>,
            after_open: &|_, _| {},
        };
        let mut options = opts(&clone, false, false);
        options.commit_pending = Some("fix: repair (BUG-1)".into());
        ABSENT_GENERATOR_NOTICES.with(|n| n.set(0));
        crate::ship_from_seat::run_from(&fx.main, options, &deps).unwrap();
        assert!(ABSENT_GENERATOR_NOTICES.with(std::cell::Cell::get) > 0);
        let origin = |args: &[&str]| tests::git_ok(&fx.origin, args);
        assert_eq!(
            origin(&["rev-parse", "feat^2"]),
            origin(&["rev-parse", "main"])
        );
        assert_eq!(origin(&["show", "feat:README.md"]), "resolved");
        assert_eq!(origin(&["show", &format!("feat:{skill}")]), "skill");
    }

    // trace:BUG-2603 | ai:codex
    #[test]
    fn bug_2603_integration_rework_fetches_and_merges_only_actual_base() {
        let fx = tests::fixture();
        let g = |args: &[&str]| tests::git_ok(&fx.main, args);
        g(&["branch", "integration"]);
        g(&["checkout", "-b", "rework"]);
        std::fs::write(fx.main.join("lane"), "lane").unwrap();
        g(&["add", "lane"]);
        g(&["commit", "-qm", "lane"]);
        g(&["push", "origin", "rework"]);
        g(&["checkout", "integration"]);
        std::fs::write(fx.main.join("integration-only"), "integration").unwrap();
        g(&["add", "integration-only"]);
        g(&["commit", "-qm", "integration"]);
        let integration = g(&["rev-parse", "HEAD"]);
        g(&["push", "origin", "integration"]);
        g(&["checkout", "main"]);
        std::fs::write(fx.main.join("main-only"), "main").unwrap();
        g(&["add", "main-only"]);
        g(&["commit", "-qm", "main"]);
        let main = g(&["rev-parse", "HEAD"]);
        g(&["push", "origin", "main"]);
        g(&["checkout", "rework"]);
        let execute = |args: &[&str]| {
            let mut cmd = git(&fx.main);
            cmd.args(args);
            run(cmd, "test rework Git")
        };
        let before = execute(&["rev-parse", "HEAD"]).unwrap();
        let status = execute(&["status", "--porcelain"]).unwrap();
        let unknown = prepare_rework_merge_with_base(
            &fx.main,
            &fx.main,
            "rework",
            false,
            2603,
            "integration-lane",
            None,
            || {
                rework_base_from_metadata(
                    &fx.main,
                    "rework",
                    crate::forge_observed::Observed::Transient("metadata unavailable".into()),
                )
            },
        )
        .unwrap_err();
        assert!(format!("{unknown:#}").contains("could not determine the rework PR base"));
        assert_eq!(execute(&["rev-parse", "HEAD"]).unwrap(), before);
        assert_eq!(execute(&["status", "--porcelain"]).unwrap(), status);
        assert!(execute(&["rev-parse", "--verify", "MERGE_HEAD"]).is_err());
        assert!(!fx.main.join(".aida/repair-journal.json").exists());
        // Publication requires host ownership evidence; main is the seat here,
        // so keep the lease file from reading as pending work.
        // trace:BUG-2633 | ai:claude
        record_test_publication_lease(&fx.main, &fx.main, "rework");
        std::fs::write(fx.main.join(".git/info/exclude"), ".aida/sessions/\n").unwrap();
        prepare_rework_merge_with_base(
            &fx.main,
            &fx.main,
            "rework",
            false,
            2603,
            "integration-lane",
            None,
            || {
                rework_base_from_metadata(
                    &fx.main,
                    "rework",
                    fixture_rework_metadata("rework", "integration"),
                )
            },
        )
        .unwrap();
        assert!(execute(&["merge-base", "--is-ancestor", &integration, "HEAD"]).is_ok());
        assert!(execute(&["merge-base", "--is-ancestor", &main, "HEAD"]).is_err());
        // Pickup prepares the local merge while the PR retains its fetched head.
        // trace:TASK-3904 | ai:codex
        assert_ne!(execute(&["rev-parse", "HEAD"]).unwrap(), before);
        assert_eq!(
            tests::git_ok(&fx.origin, &["rev-parse", "refs/heads/rework"]),
            before
        );
        assert!(fx.main.join("integration-only").exists());
        assert!(!fx.main.join("main-only").exists());
        assert!(fetch_rework_heads(&fx.main, "missing-base", "rework").is_err());
    }

    // Run the actual registered library renderer in a child selected by the
    // fixture Makefile. No Cargo, fake symlinks, or handwritten pack layout.
    // trace:STORY-2710 | ai:codex
    #[test]
    #[ignore = "child generator entry point; invoked by the real portable renderer regression"]
    fn portable_renderer_child() {
        assert!(Path::new("repair-generator-fixture").is_file());
        aida_core::scaffolding::agent_pack::sync_portable_pack(
            Path::new("."),
            aida_core::scaffolding::inventory::PORTABLE_PACK,
            &aida_core::scaffolding::ScaffoldConfig::default(),
        )
        .unwrap();
    }

    #[test]
    fn story_2710_real_portable_renderer_outputs_are_registered() {
        let fx = tests::fixture();
        let config = aida_core::scaffolding::ScaffoldConfig::default();
        let expected = aida_core::scaffolding::agent_pack::rendered_portable_pack(
            aida_core::scaffolding::inventory::PORTABLE_PACK,
            &config,
        );
        assert!(expected.len() > 10);
        let inventory = serde_json::to_string(
            &expected
                .keys()
                .map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
        )
        .unwrap();
        std::fs::create_dir_all(fx.main.join("aida-core/templates/skills")).unwrap();
        std::fs::write(
            fx.main.join("aida-core/templates/skills/aida-fixture.md"),
            "fixture",
        )
        .unwrap();
        // Stage the actual renderer's template masters as well. An empty host
        // inventory then models a host older than the resolved template pack.
        for skill in aida_core::scaffolding::inventory::portable_skill_inventory(&config).values() {
            // Portable overrides replace the body, but the renderer still
            // requires the ordinary master to define the skill itself.
            let templates = Path::new(env!("CARGO_MANIFEST_DIR")).join("../aida-core/templates");
            let flat = format!("skills/{}.md", skill.name);
            let folder = format!("skills/{}/SKILL.md", skill.name);
            let master = if templates.join(&flat).is_file() {
                flat
            } else {
                folder
            };
            let target = fx.main.join("aida-core/templates").join(&master);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::copy(templates.join(master), target).unwrap();
            for file in &skill.files {
                let source = Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../aida-core/templates")
                    .join(&file.source_key);
                let target = fx.main.join("aida-core/templates").join(&file.source_key);
                std::fs::create_dir_all(target.parent().unwrap()).unwrap();
                std::fs::copy(source, target).unwrap();
            }
        }
        std::fs::write(fx.main.join("repair-generator-fixture"), "fixture").unwrap();
        std::fs::write(fx.main.join(".gitignore"), "/.agents/\n").unwrap();
        let executable = crate::aida_bin::current_executable_path().unwrap();
        let quoted = format!(
            "'{}'",
            executable.display().to_string().replace('\'', "'\"'\"'")
        );
        let makefile = format!("sync-templates:\n\t{quoted} --exact seat_clone::rework_merge_tests::portable_renderer_child --ignored\n");
        std::fs::write(fx.main.join("Makefile"), &makefile).unwrap();
        tests::git_ok(&fx.main, &["add", "."]);
        tests::git_ok(
            &fx.main,
            &[
                "-c",
                "maintenance.auto=false",
                "-c",
                "gc.auto=0",
                "commit",
                "-qm",
                "registered real renderer fixture",
            ],
        );
        let base = tests::git_ok(&fx.main, &["rev-parse", "HEAD"]);
        assert!(tests::git_ok(
            &fx.main,
            &["ls-tree", "-r", "--name-only", &base, "--", ".agents"]
        )
        .is_empty());
        let generate = |inventory: &str| {
            std::process::Command::new("python3")
                .current_dir(&fx.main)
                .args([
                    "-c",
                    include_str!("../../scripts/repair-generated.py"),
                    &base,
                    "generate",
                    inventory,
                ])
                .output()
                .unwrap()
        };
        // Fresh and stale ignored packs also work with no host-known paths:
        // their staged real masters form the closed expected inventory.
        for (changed, inventory) in [(false, "[]"), (true, "[]"), (true, inventory.as_str())] {
            if changed {
                std::fs::write(fx.main.join(expected.keys().next().unwrap()), "stale pack")
                    .unwrap();
            }
            let out = generate(inventory);
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            for (path, body) in &expected {
                assert_eq!(std::fs::read_to_string(fx.main.join(path)).unwrap(), *body);
            }
        }
        // The real renderer removes a retired skill's orphaned pack files.
        // trace:STORY-2710 | ai:claude
        let retired = fx.main.join(".agents/skills/aida-retired/SKILL.md");
        std::fs::create_dir_all(retired.parent().unwrap()).unwrap();
        std::fs::write(&retired, "retired").unwrap();
        let out = generate(&inventory);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!retired.exists());
        // A renderer compiled from merged sources may ship a skill this host
        // binary does not know; its staged master authorizes the pack file.
        let merged_skill = ".agents/skills/aida-fixture/SKILL.md";
        std::fs::write(
            fx.main.join("Makefile"),
            format!("{makefile}\tmkdir -p .agents/skills/aida-fixture\n\techo merged > {merged_skill}\n"),
        )
        .unwrap();
        let out = generate(&inventory);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(fx.main.join(merged_skill).is_file());
        // The closed inventory still catches an extra write under the pack,
        // including one whose would-be master is not a staged source, and the
        // refused run leaves none of its writes behind.
        std::fs::write(
            fx.main.join("aida-core/templates/skills/aida-unstaged.md"),
            "unstaged",
        )
        .unwrap();
        std::fs::write(
            fx.main.join("Makefile"),
            format!(
                "{makefile}\techo unexpected > .agents/skills/aida-invented.md\n\
                 \tmkdir -p .agents/skills/aida-unstaged\n\
                 \techo unexpected > .agents/skills/aida-unstaged/SKILL.md\n"
            ),
        )
        .unwrap();
        let out = generate(&inventory);
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("unregistered outputs"), "{stderr}");
        assert!(stderr.contains("aida-unstaged/SKILL.md"), "{stderr}");
        assert!(stderr.contains("rolled back"), "{stderr}");
        assert!(!fx.main.join(".agents/skills/aida-invented.md").exists());
        assert!(!fx
            .main
            .join(".agents/skills/aida-unstaged/SKILL.md")
            .exists());
    }

    // trace:STORY-2710 | ai:codex
    #[test]
    fn story_2710_merge_tree_requires_structured_conflict_exit() {
        let args = [
            "merge-tree",
            "--write-tree",
            "--name-only",
            "-z",
            "HEAD",
            "base",
        ];
        let output = format!("{}\0path with\nnewline\0\0details\0", "a".repeat(40));
        assert!(repair_merge_tree_conflict(
            &args,
            Some(1),
            output.as_bytes()
        ));
        assert_eq!(
            repair_merge_tree_paths(&output).unwrap(),
            ["path with\nnewline"]
        );
        for code in [None, Some(0), Some(128), Some(129)] {
            assert!(!repair_merge_tree_conflict(&args, code, output.as_bytes()));
        }
        for output in [
            "",
            "unknown option",
            "a tree without paths",
            &format!("{}\0unterminated-path", "a".repeat(40)),
            &format!("{}\0unterminated-list\0", "a".repeat(40)),
            &format!("{}\0", "a".repeat(40)),
        ] {
            assert!(!repair_merge_tree_conflict(
                &args,
                Some(1),
                output.as_bytes()
            ));
        }
        assert_eq!(
            repair_merge_tree_paths(&format!("{}\0", "a".repeat(40))).unwrap(),
            Vec::<String>::new()
        );
    }

    // trace:STORY-2710 | ai:codex
    #[test]
    fn story_2710_clean_merge_probe_does_not_reserve() {
        let fx = tests::fixture();
        tests::git_ok(&fx.main, &["checkout", "-qb", "repair"]);
        let head = tests::git_ok(&fx.main, &["rev-parse", "HEAD"]);
        let execute = |args: &[&str]| -> Result<String> {
            let out = crate::test_git::git_command()
                .current_dir(&fx.main)
                .args(args)
                .output()?;
            anyhow::ensure!(out.status.success(), "Git refused");
            let text = String::from_utf8(out.stdout)?;
            Ok(if args.contains(&"-z") {
                text
            } else {
                text.trim().to_owned()
            })
        };
        // Failed observations never reserve this head, and a later successful
        // probe can retry without requiring a dead-lane recovery operation.
        // trace:STORY-2710 | ai:codex
        for reason in ["probe timed out", "I/O failure", "unsupported option"] {
            let failed_probe = |args: &[&str]| -> Result<String> {
                if args.first() == Some(&"merge-tree") {
                    anyhow::bail!("{reason}");
                }
                execute(args)
            };
            let error = prepare_host_repair_with(
                &fx.main,
                &fx.main,
                3813,
                "lease-1",
                &failed_probe,
                "repair",
                false,
                |_, _| panic!("failed probe must not regenerate"),
                || Ok((head.clone(), head.clone())),
            )
            .unwrap_err();
            assert!(format!("{error:#}").contains(reason));
            assert!(!fx.main.join(".aida/repair-journal.json").exists());
        }
        let paths = prepare_host_repair_with(
            &fx.main,
            &fx.main,
            3813,
            "lease-1",
            &execute,
            "repair",
            false,
            |_, _| panic!("clean merge must not regenerate"),
            || Ok((head.clone(), head.clone())),
        )
        .unwrap();
        assert!(paths.is_empty());
        assert!(!fx.main.join(".aida/repair-journal.json").exists());
    }

    // T2: an interactive conflict pickup is refused by its route before any
    // reservation or merge; a headless retry at the same head then reserves
    // and hands the reservation to its attempt. trace:BUG-2761 | ai:claude
    #[test]
    fn bug_2761_refused_route_reserves_nothing_and_headless_retry_reserves() {
        use crate::session::HeadlessVendor;
        let fx = tests::fixture();
        let g = |args: &[&str]| tests::git_ok(&fx.main, args);
        std::fs::write(fx.main.join("shared"), "base\n").unwrap();
        g(&["add", "shared"]);
        g(&["commit", "-qm", "base"]);
        g(&["checkout", "-qb", "repair"]);
        std::fs::write(fx.main.join("shared"), "lane\n").unwrap();
        g(&["commit", "-qam", "lane"]);
        let head = g(&["rev-parse", "HEAD"]);
        g(&["checkout", "-q", "main"]);
        std::fs::write(fx.main.join("shared"), "main\n").unwrap();
        g(&["commit", "-qam", "main"]);
        let base = g(&["rev-parse", "HEAD"]);
        g(&["checkout", "-q", "repair"]);
        let execute = |args: &[&str]| -> Result<String> {
            let out = crate::test_git::git_command()
                .current_dir(&fx.main)
                .args(args)
                .output()?;
            anyhow::ensure!(
                out.status.success()
                    || repair_merge_tree_conflict(args, out.status.code(), &out.stdout),
                "Git refused"
            );
            let text = String::from_utf8(out.stdout)?;
            Ok(if args.contains(&"-z") {
                text
            } else {
                text.trim().to_owned()
            })
        };
        // Nothing is reserved yet; a refused route must not create the journal.
        std::fs::write(fx.main.join(".git/info/exclude"), ".aida/\n").unwrap();
        let journal_path = fx.main.join(".aida/repair-journal.json");
        let index = g(&["ls-files", "--stage"]);
        let run = |interactive: bool, slot: &std::cell::RefCell<_>| {
            let admit = || -> Result<()> {
                if interactive {
                    crate::queue_cmd::conflict_route_admission(
                        &crate::queue_cmd::ReworkConflictLaunch {
                            vendor: HeadlessVendor::Codex,
                            resume: false,
                            interactive: true,
                            contained: true,
                            scope: "BUG-2761",
                            pr: 2761,
                            branch: "repair",
                        },
                    )?;
                }
                Ok(())
            };
            prepare_host_repair_routed(
                &fx.main,
                &fx.main,
                2761,
                "lease-new",
                &execute,
                "repair",
                false,
                |_, _| Ok(()),
                || Ok((base.clone(), head.clone())),
                Some(&RepairAttempt {
                    admit: &admit,
                    reserved: slot,
                }),
            )
        };
        let slot = std::cell::RefCell::new(None);
        let refused = run(true, &slot).unwrap_err();
        assert!(
            format!("{refused:#}").contains("supervised headless launch"),
            "{refused:#}"
        );
        assert!(!journal_path.exists());
        assert!(slot.borrow().is_none());
        assert!(execute(&["rev-parse", "--verify", "MERGE_HEAD"]).is_err());
        assert_eq!(g(&["ls-files", "--stage"]), index);
        assert_eq!(g(&["rev-parse", "HEAD"]), head);
        // The headless retry is not blocked by a stranded reservation.
        let paths = run(false, &slot).unwrap();
        assert_eq!(paths, ["shared"]);
        assert!(slot.borrow().is_some());
        let journal = crate::repair_journal::RepairGuard::lock(&fx.main).unwrap();
        assert_eq!(
            journal
                .for_tree(&fx.main, "repair", &head, &base)
                .unwrap()
                .lane_id,
            "lease-new"
        );
    }

    // A real staged merge, with the index left untouched while the lane edits
    // files. This exercises the marker gate without requiring bubblewrap.
    // trace:STORY-2710 | ai:codex
    #[test]
    fn story_2710_marker_gate_refuses_unmerged_and_staged_resolutions() {
        let fx = tests::fixture();
        let g = |args: &[&str]| tests::git_ok(&fx.main, args);
        let path = "conflict [literal]\n$(touch sentinel).rs";
        // Existing documentation examples remain legitimate ordinary edits.
        let guide = fx.main.join("conflict-guide.md");
        std::fs::write(&guide, "<<<<<<< example\n>>>>>>> example\n").unwrap();
        g(&["add", "conflict-guide.md"]);
        g(&["commit", "-qm", "marker examples"]);
        std::fs::write(&guide, "<<<<<<< example\n>>>>>>> example\nexplanation\n").unwrap();
        let ordinary_probe = |program: &str, args: &[&std::ffi::OsStr]| -> Result<Vec<u8>> {
            let out = std::process::Command::new(program)
                .current_dir(&fx.main)
                .args(args)
                .output()?;
            anyhow::ensure!(out.status.success(), "probe failed: {:?}", out);
            Ok(out.stdout)
        };
        g(&["branch", "MERGE_HEAD"]);
        refuse_pending_conflict_markers(&ordinary_probe, None).unwrap();
        g(&["add", "conflict-guide.md"]);
        refuse_pending_conflict_markers(&ordinary_probe, None).unwrap();
        g(&["branch", "-D", "MERGE_HEAD"]);
        g(&["commit", "-qm", "explain markers"]);
        // Even absent a merge, an unreadable probe must fail closed.
        assert!(
            refuse_pending_conflict_markers(&|_, _| anyhow::bail!("probe failed"), None).is_err()
        );
        std::fs::write(fx.main.join(path), "base\n").unwrap();
        g(&["add", "--", path]);
        g(&["commit", "-qm", "base"]);
        g(&["checkout", "-qb", "repair"]);
        std::fs::write(fx.main.join(path), "lane\n").unwrap();
        g(&["commit", "-qam", "lane"]);
        let head = g(&["rev-parse", "HEAD"]);
        g(&["checkout", "main"]);
        std::fs::write(fx.main.join(path), "main\n").unwrap();
        g(&["commit", "-qam", "main"]);
        g(&["checkout", "repair"]);
        let base = g(&["rev-parse", "main"]);
        let git_execute = |args: &[&str]| -> Result<String> {
            let out = crate::test_git::git_command()
                .current_dir(&fx.main)
                .args(args)
                .output()?;
            anyhow::ensure!(
                out.status.success()
                    || repair_merge_tree_conflict(args, out.status.code(), &out.stdout),
                "Git refused"
            );
            let text = String::from_utf8(out.stdout)?;
            Ok(if args.contains(&"-z") {
                text
            } else {
                text.trim().to_owned()
            })
        };
        // Failed observations happen before reservation or mutation. Recovery
        // on the same head must still reach the real conflict below.
        // trace:STORY-2710 | ai:codex
        let index_before = g(&["ls-files", "--stage"]);
        for failure in [
            "probe timed out",
            "probe I/O failure",
            "unknown option: write-tree",
            "fatal: unable to read tree",
            "could not spawn git",
        ] {
            let failed_probe = |args: &[&str]| -> Result<String> {
                if args.first() == Some(&"merge-tree") {
                    anyhow::bail!("{failure}");
                }
                git_execute(args)
            };
            let why = prepare_host_repair_with(
                &fx.main,
                &fx.main,
                3813,
                "lease-1",
                &failed_probe,
                "repair",
                false,
                |_, _| panic!("failed probe cannot regenerate"),
                || Ok((base.clone(), head.clone())),
            )
            .unwrap_err();
            assert!(format!("{why:#}").contains(failure));
            assert!(!fx.main.join(".aida/repair-journal.json").exists());
            assert_eq!(g(&["rev-parse", "HEAD"]), head);
            assert_eq!(g(&["ls-files", "--stage"]), index_before);
            assert!(git_execute(&["rev-parse", "--verify", "MERGE_HEAD"]).is_err());
        }
        let files = prepare_host_repair_with(
            &fx.main,
            &fx.main,
            3813,
            "lease-1",
            &git_execute,
            "repair",
            false,
            |_, _| anyhow::bail!("generator timeout after partial write"),
            || Ok((base.clone(), head.clone())),
        );
        assert!(files.is_err());
        // Preparation failure retains the merge, but neither resume nor direct
        // publication may infer success from the retained original path list.
        let journal = crate::repair_journal::RepairGuard::lock(&fx.main).unwrap();
        assert_eq!(
            journal
                .for_tree(&fx.main, "repair", &head, &base)
                .unwrap()
                .preparation_success,
            Some(false)
        );
        drop(journal);
        let resumed = prepare_host_repair_with(
            &fx.main,
            &fx.main,
            3813,
            "lease-1",
            &git_execute,
            "repair",
            true,
            |_, _| anyhow::bail!("generator still fails"),
            || Ok((base.clone(), head.clone())),
        );
        assert!(resumed.is_err());
        // This is the same transfer the verified session-start orphan adoption
        // performs after writing its freshly minted successor lease.
        crate::repair_journal::RepairGuard::lock(&fx.main)
            .unwrap()
            .transfer_adopted_lane(&fx.main, "repair", "lease-1", "successor-lease")
            .unwrap();
        assert!(prepare_host_repair_with(
            &fx.main,
            &fx.main,
            3813,
            "unrelated-lease",
            &git_execute,
            "repair",
            true,
            |_, _| panic!("unrelated lane cannot regenerate"),
            || Ok((base.clone(), head.clone())),
        )
        .is_err());
        let files = prepare_host_repair_with(
            &fx.main,
            &fx.main,
            3813,
            "successor-lease",
            &git_execute,
            "repair",
            true,
            |_, restore_only| {
                assert!(restore_only);
                Ok(())
            },
            || Ok((base.clone(), head.clone())),
        )
        .unwrap();
        assert_eq!(files, [path]);
        let execute = |program: &str, args: &[&std::ffi::OsStr]| -> Result<Vec<u8>> {
            let mut command = if program == "git" {
                crate::test_git::git_command()
            } else {
                std::process::Command::new(program)
            };
            let out = command.current_dir(&fx.main).args(args).output()?;
            anyhow::ensure!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            Ok(out.stdout)
        };
        let journal = crate::repair_journal::RepairGuard::lock(&fx.main).unwrap();
        let original_paths: Vec<std::ffi::OsString> = journal
            .for_tree(&fx.main, "repair", &head, &base)
            .unwrap()
            .original_conflict_paths
            .iter()
            .map(Into::into)
            .collect();
        drop(journal);
        let index = g(&["ls-files", "--stage"]);
        let merge_head = g(&["rev-parse", "MERGE_HEAD"]);
        for contents in [
            "<<<<<<< HEAD\nlane\n=======\nmain\n>>>>>>> main\n",
            "resolved except opening\n<<<<<<< HEAD\n",
            "resolved except closing\n>>>>>>> main\n",
        ] {
            std::fs::write(fx.main.join(path), contents).unwrap();
            let why = refuse_pending_conflict_markers(&execute, Some(&original_paths))
                .unwrap_err()
                .to_string();
            assert!(why.contains("refusing to publish"), "{why}");
            assert!(why.contains("conflict [literal]"), "{why}");
            assert_eq!(g(&["ls-files", "--stage"]), index);
            assert_eq!(g(&["rev-parse", "HEAD"]), head);
            assert_eq!(g(&["rev-parse", "MERGE_HEAD"]), merge_head);
        }
        // Marker-free bytes do not resolve unmerged index entries. trace:BUG-2756 | ai:codex
        std::fs::write(fx.main.join(path), "resolved bytes\n").unwrap();
        assert!(require_merged_index(&execute)
            .unwrap_err()
            .to_string()
            .contains("unresolved index entries"));
        std::fs::write(fx.main.join(path), ">>>>>>> main\n").unwrap();
        // A failed prior host commit may have staged the resolution: scan it
        // on retry as well, rather than trusting absence of unmerged entries.
        g(&["add", "--", path]);
        assert!(g(&["ls-files", "--unmerged"]).is_empty());
        let resumed = prepare_host_repair_with(
            &fx.main,
            &fx.main,
            3813,
            "successor-lease",
            &git_execute,
            "repair",
            true,
            |_, _| panic!("retry must not overwrite evidence"),
            || Ok((base.clone(), head.clone())),
        )
        .unwrap();
        assert_eq!(resumed, [path]);
        assert!(refuse_pending_conflict_markers(&execute, Some(&original_paths)).is_err());
        // A failed staging attempt may have removed the path from the index.
        // Recreated/untracked working-tree bytes still belong to the original
        // host conflict list and must not bypass the gate.
        g(&["rm", "--cached", "-f", "--", path]);
        assert!(refuse_pending_conflict_markers(&execute, Some(&original_paths)).is_err());
        g(&["add", "--", path]);
        // Unrelated changed files may contain marker examples even during a
        // repair. They were never in the host's original conflict list.
        std::fs::write(
            &guide,
            "<<<<<<< example\n>>>>>>> example\nmore explanation\n",
        )
        .unwrap();
        std::fs::write(fx.main.join(path), "lane and main\n").unwrap();
        refuse_pending_conflict_markers(&execute, Some(&original_paths)).unwrap();
        g(&["add", "--", path, "conflict-guide.md"]);
        refuse_pending_conflict_markers(&execute, Some(&original_paths)).unwrap();
        // Missing evidence must not fall back to a changed-path/index scan.
        let why = refuse_pending_conflict_markers(&execute, None)
            .unwrap_err()
            .to_string();
        assert!(
            why.contains("host-recorded original conflict paths"),
            "{why}"
        );
        assert!(refuse_pending_conflict_markers(&execute, Some(&[])).is_err());
        for invalid in ["", "../outside", "/absolute", "a/../../outside"] {
            assert!(refuse_pending_conflict_markers(&execute, Some(&[invalid.into()])).is_err());
        }
        assert!(!fx.main.join("sentinel").exists());
        // A deletion is also a valid resolution; no file must be opened.
        std::fs::remove_file(fx.main.join(path)).unwrap();
        refuse_pending_conflict_markers(&execute, Some(&original_paths)).unwrap();
        assert!(refuse_pending_conflict_markers(
            &|_, _| anyhow::bail!("read failed"),
            Some(&original_paths)
        )
        .is_err());
    }

    // trace:BUG-2456 | ai:codex
    #[test]
    fn bug_2456_resume_preserves_local_commits() {
        for base_ahead in [false, true] {
            let fx = tests::fixture();
            let g = |args: &[&str]| tests::git_ok(&fx.main, args);
            let pr_head = g(&["rev-parse", "HEAD"]);
            g(&["checkout", "-qb", "rework"]);
            g(&["commit", "--allow-empty", "-qm", "unpublished lane work"]);
            let local = g(&["rev-parse", "HEAD"]);
            let base = if base_ahead {
                g(&["checkout", "main"]);
                g(&["commit", "--allow-empty", "-qm", "base advances"]);
                let base = g(&["rev-parse", "HEAD"]);
                g(&["checkout", "rework"]);
                base
            } else {
                pr_head.clone()
            };
            let execute = |args: &[&str]| -> Result<String> {
                if args == ["rev-parse", "-q", "--verify", "MERGE_HEAD"] {
                    anyhow::bail!("absent");
                }
                Ok(g(args))
            };
            assert!(prepare_rework_merge_with(
                &execute,
                "rework",
                true,
                |base| finish_rework_merge(&execute, base),
                || Ok((base.clone(), pr_head.clone())),
            )
            .unwrap()
            .is_empty());
            if base_ahead {
                assert_eq!(g(&["rev-parse", "HEAD^1"]), local);
            } else {
                assert_eq!(g(&["rev-parse", "HEAD"]), local);
            }
        }
    }

    // trace:BUG-2618 | ai:codex
    #[test]
    fn bug2618_rework_publication_refuses_unreadable_policy_before_push() {
        let fx = tests::fixture();
        let tip = tests::git_ok(&fx.main, &["rev-parse", "HEAD"]);
        let config = crate::config_path_for_project(&fx.main);
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, "[pr-head]\nprotect = 'invalid'\n").unwrap();
        // Own the branch so the BUG-2633 ownership check passes and the
        // refusal under test is the policy read, not a missing lease.
        record_test_publication_lease(&fx.main, &fx.main, "protected");
        let err = publish_rework_merge(&fx.main, &fx.main, "protected", &tip).unwrap_err();
        assert!(
            format!("{err:#}").contains("pr-head.protect must be a boolean"),
            "{err:#}"
        );
        let remote = tests::git_ok(&fx.main, &["ls-remote", "origin", "refs/heads/protected"]);
        assert!(remote.is_empty(), "guard refusal published {remote}");
    }

    // A concurrent update to the PR must survive pickup.
    // trace:TASK-3904 | ai:codex
    // trace:BUG-2456 | ai:codex
    #[test]
    fn rework_pickup_refuses_a_concurrent_remote_advance() {
        let fx = tests::fixture();
        let g = |args: &[&str]| tests::git_ok(&fx.main, args);
        g(&["checkout", "-qb", "rework"]);
        g(&["commit", "--allow-empty", "-qm", "PR head"]);
        let pr_head = g(&["rev-parse", "HEAD"]);
        g(&["push", "-q", "origin", "rework"]);
        g(&["checkout", "main"]);
        g(&["commit", "--allow-empty", "-qm", "main advances"]);
        g(&["push", "-q", "origin", "main"]);
        g(&["checkout", "-qb", "racer", &pr_head]);
        g(&["commit", "--allow-empty", "-qm", "concurrent PR work"]);
        let raced = g(&["rev-parse", "HEAD"]);
        g(&["checkout", "rework"]);
        let why = prepare_rework_merge_with_base(
            &fx.main,
            &fx.main,
            "rework",
            false,
            3904,
            "integration-lane",
            None,
            || {
                g(&["push", "-q", "origin", "racer:refs/heads/rework"]);
                Ok("main".into())
            },
        )
        .unwrap_err();
        assert!(format!("{why:#}").contains("behind the PR head"), "{why:#}");
        assert_eq!(g(&["rev-parse", "HEAD"]), pr_head);
        assert_eq!(
            tests::git_ok(&fx.origin, &["rev-parse", "refs/heads/rework"]),
            raced
        );
    }

    // Exercise admission against real Git state; the fetch seam pins heads
    // without a network dependency and must never run for local refusals.
    // trace:STORY-2475 | ai:codex
    #[test]
    fn story_2475_prepare_refuses_wrong_dirty_merging_and_behind_seats() {
        let fx = tests::fixture();
        let execute = |args: &[&str]| -> Result<String> {
            let out = crate::test_git::git_command()
                .current_dir(&fx.main)
                .args(args)
                .output()?;
            anyhow::ensure!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        };
        let no_fetch =
            || -> Result<(String, String)> { panic!("local refusal must precede fetch") };
        let why = prepare_rework_merge_with(
            &execute,
            "wrong",
            false,
            |_| panic!("must not merge"),
            no_fetch,
        )
        .unwrap_err();
        assert!(why.to_string().contains("PR head branch"));
        std::fs::write(fx.main.join("pending"), "edits").unwrap();
        let why = prepare_rework_merge_with(
            &execute,
            "main",
            false,
            |_| panic!("must not merge"),
            no_fetch,
        )
        .unwrap_err();
        assert!(why.to_string().contains("pending changes"));
        // A dirty resume still checks fresh remote heads before admission.
        // trace:BUG-2504 | ai:codex
        let current = execute(&["rev-parse", "HEAD"]).unwrap();
        assert!(prepare_rework_merge_with(
            &execute,
            "main",
            true,
            |_| panic!("must not merge"),
            || Ok((current.clone(), current.clone())),
        )
        .unwrap()
        .is_empty());
        assert_eq!(
            std::fs::read_to_string(fx.main.join("pending")).unwrap(),
            "edits"
        );
        let before = execute(&["rev-parse", "HEAD"]).unwrap();
        std::fs::write(fx.main.join(".git/MERGE_HEAD"), format!("{before}\n")).unwrap();
        for resume in [false, true] {
            let why = prepare_rework_merge_with(
                &execute,
                "main",
                resume,
                |_| panic!("must not merge"),
                no_fetch,
            )
            .unwrap_err();
            assert!(why.to_string().contains("unfinished merge"));
        }
        std::fs::remove_file(fx.main.join(".git/MERGE_HEAD")).unwrap();
        std::fs::remove_file(fx.main.join("pending")).unwrap();
        execute(&["checkout", "-b", "pr"]).unwrap();
        execute(&["commit", "--allow-empty", "-m", "new PR head"]).unwrap();
        let ahead = execute(&["rev-parse", "HEAD"]).unwrap();
        execute(&["checkout", "main"]).unwrap();
        let why = prepare_rework_merge_with(
            &execute,
            "main",
            false,
            |_| panic!("must not merge"),
            || Ok((before.clone(), ahead)),
        )
        .unwrap_err();
        assert!(why.to_string().contains("behind the PR head"));
        assert!(!why.to_string().contains("commit-pending"));
        assert!(!why.to_string().contains("--resume"));
        assert_eq!(execute(&["rev-parse", "HEAD"]).unwrap(), before);
        let why = prepare_rework_merge_with(
            &execute,
            "main",
            false,
            |_| panic!("must not merge"),
            || anyhow::bail!("fetch refused"),
        )
        .unwrap_err();
        assert_eq!(why.to_string(), "fetch refused");
        assert!(!fx.main.join(".git/MERGE_HEAD").exists());
    }

    // trace:BUG-2504 | ai:codex
    #[test]
    fn bug_2504_dirty_resume_checks_fetched_heads_without_touching_edits() {
        let fx = tests::fixture();
        let execute = |args: &[&str]| -> Result<String> {
            let out = crate::test_git::git_command()
                .current_dir(&fx.main)
                .args(args)
                .output()?;
            anyhow::ensure!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        };
        let head = execute(&["rev-parse", "HEAD"]).unwrap();
        execute(&["checkout", "-b", "new-main"]).unwrap();
        std::fs::write(fx.main.join("main-update"), "main\n").unwrap();
        execute(&["add", "."]).unwrap();
        execute(&["commit", "-m", "main moved"]).unwrap();
        let base = execute(&["rev-parse", "HEAD"]).unwrap();
        execute(&["checkout", "main"]).unwrap();
        std::fs::write(fx.main.join("pending"), "keep these edits\n").unwrap();
        let status = execute(&["status", "--porcelain"]).unwrap();
        prepare_rework_merge_with(
            &execute,
            "main",
            true,
            |_| panic!("must not merge"),
            || Ok((base.clone(), head.clone())),
        )
        .expect("non-conflicting main advance admits pending work");
        {
            let why = prepare_rework_merge_with(
                &execute,
                "main",
                true,
                |_| panic!("must not merge"),
                || Ok((head.clone(), base.clone())),
            )
            .unwrap_err();
            assert!(format!("{why:#}").contains("behind the PR head"), "{why:#}");
            assert_eq!(execute(&["rev-parse", "HEAD"]).unwrap(), head);
            assert_eq!(execute(&["status", "--porcelain"]).unwrap(), status);
            assert_eq!(
                std::fs::read_to_string(fx.main.join("pending")).unwrap(),
                "keep these edits\n"
            );
            assert!(execute(&["rev-parse", "-q", "--verify", "MERGE_HEAD"]).is_err());
        }
        let why = prepare_rework_merge_with(
            &execute,
            "main",
            true,
            |_| panic!("must not merge"),
            || anyhow::bail!("fetch unavailable"),
        )
        .unwrap_err();
        assert!(why.to_string().contains("fetch unavailable"));
        std::fs::write(fx.main.join("main-update"), "PR change\n").unwrap();
        execute(&["add", "main-update"]).unwrap();
        execute(&["commit", "-m", "conflicting PR change"]).unwrap();
        let pr_head = execute(&["rev-parse", "HEAD"]).unwrap();
        let status = execute(&["status", "--porcelain"]).unwrap();
        let why = prepare_rework_merge_with(
            &execute,
            "main",
            true,
            |_| panic!("must not merge"),
            || Ok((base, pr_head.clone())),
        )
        .unwrap_err();
        let guidance = format!("{why:#}");
        assert!(guidance.contains("edits preserved"));
        assert_eq!(execute(&["rev-parse", "HEAD"]).unwrap(), pr_head);
        assert_eq!(execute(&["status", "--porcelain"]).unwrap(), status);
        assert_eq!(
            std::fs::read_to_string(fx.main.join("pending")).unwrap(),
            "keep these edits\n"
        );
        assert!(execute(&["rev-parse", "-q", "--verify", "MERGE_HEAD"]).is_err());
    }

    // trace:STORY-2475 | ai:codex
    #[test]
    fn story_2475_merge_and_abort_failures_refuse() {
        for conflicts in [false, true] {
            let execute = |args: &[&str]| -> Result<String> {
                match args[0] {
                    "merge" if args[1] == "--abort" => anyhow::bail!("abort failed"),
                    "merge" => anyhow::bail!("merge failed"),
                    "diff" => Ok(if conflicts {
                        "conflict\0".into()
                    } else {
                        String::new()
                    }),
                    "rev-parse" => anyhow::bail!("no merge in progress"),
                    _ => panic!("unexpected command {args:?}"),
                }
            };
            let why = finish_rework_merge(&execute, "base")
                .unwrap_err()
                .to_string();
            assert!(
                why.contains(if conflicts {
                    "could not abort"
                } else {
                    "without conflict paths"
                }),
                "{why}"
            );
        }
    }

    #[test]
    fn story_2475_real_merge_commits_clean_or_restores_conflicting_branch() {
        for conflicting in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let execute = |args: &[&str]| -> Result<String> {
                let out = crate::test_git::git_command()
                    .arg("-C")
                    .arg(root.path())
                    .args([
                        "-c",
                        "user.name=Test",
                        "-c",
                        "user.email=test@example.test",
                        "-c",
                        "core.hooksPath=/dev/null",
                        "-c",
                        "commit.gpgsign=false",
                    ])
                    .args(args)
                    .output()?;
                anyhow::ensure!(
                    out.status.success(),
                    "{}",
                    String::from_utf8_lossy(&out.stderr)
                );
                Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
            };
            execute(&["init", "-b", "main"]).unwrap();
            std::fs::write(root.path().join("shared"), "base\n").unwrap();
            execute(&["add", "."]).unwrap();
            execute(&["commit", "-m", "base"]).unwrap();
            execute(&["checkout", "-b", "rework"]).unwrap();
            std::fs::write(root.path().join("shared"), "rework\n").unwrap();
            execute(&["commit", "-am", "rework"]).unwrap();
            let before = execute(&["rev-parse", "HEAD"]).unwrap();
            execute(&["checkout", "main"]).unwrap();
            std::fs::write(
                root.path()
                    .join(if conflicting { "shared" } else { "other" }),
                "main\n",
            )
            .unwrap();
            execute(&["add", "."]).unwrap();
            execute(&["commit", "-m", "main update"]).unwrap();
            let base = execute(&["rev-parse", "HEAD"]).unwrap();
            execute(&["checkout", "rework"]).unwrap();
            let files = finish_rework_merge(&execute, &base).unwrap();
            assert_eq!(execute(&["status", "--porcelain"]).unwrap(), "");
            assert!(execute(&["rev-parse", "--verify", "MERGE_HEAD"]).is_err());
            if conflicting {
                assert_eq!(files, ["shared"]);
                assert_eq!(execute(&["rev-parse", "HEAD"]).unwrap(), before);
                assert_eq!(
                    std::fs::read_to_string(root.path().join("shared")).unwrap(),
                    "rework\n"
                );
            } else {
                assert!(files.is_empty());
                assert_eq!(execute(&["rev-parse", "HEAD^1"]).unwrap(), before);
                assert_eq!(execute(&["rev-parse", "HEAD^2"]).unwrap(), base);
            }
        }
    }

    // trace:TASK-2879 | ai:codex
    #[test]
    fn task_2879_publication_merges_remote_and_aborts_conflicts() {
        for conflicting in [false, true] {
            let fx = tests::fixture();
            let execute = |args: &[&str]| {
                let mut cmd = crate::test_git::git_command();
                cmd.current_dir(&fx.main).args(args);
                run(cmd, "publication merge test")
            };
            execute(&["checkout", "-b", "pr"]).unwrap();
            std::fs::write(fx.main.join("README.md"), "lane edit\n").unwrap();
            execute(&["commit", "-am", "lane edits (Refs TASK-2879)"]).unwrap();
            let lane_head = execute(&["rev-parse", "HEAD"]).unwrap();
            execute(&["checkout", "main"]).unwrap();
            std::fs::write(
                fx.main.join(if conflicting {
                    "README.md"
                } else {
                    "remote.txt"
                }),
                "remote edit\n",
            )
            .unwrap();
            execute(&["add", "."]).unwrap();
            execute(&["commit", "-m", "remote update"]).unwrap();
            let remote = execute(&["rev-parse", "HEAD"]).unwrap();
            execute(&["checkout", "pr"]).unwrap();
            let message = "merge remote PR head (Refs TASK-2879)";
            let result = merge_publication_head_with(&execute, "pr", &remote, message);
            assert_eq!(execute(&["status", "--porcelain"]).unwrap(), "");
            assert!(!fx.main.join(".git/MERGE_HEAD").exists());
            if conflicting {
                assert!(result.unwrap_err().to_string().contains("nothing pushed"));
                assert_eq!(execute(&["rev-parse", "HEAD"]).unwrap(), lane_head);
                assert_eq!(
                    std::fs::read_to_string(fx.main.join("README.md")).unwrap(),
                    "lane edit\n"
                );
            } else {
                result.unwrap();
                assert_eq!(execute(&["rev-parse", "HEAD^1"]).unwrap(), lane_head);
                assert_eq!(execute(&["rev-parse", "HEAD^2"]).unwrap(), remote);
                assert_eq!(execute(&["log", "-1", "--format=%s"]).unwrap(), message);
                // An already integrated remote head is a harmless no-op.
                merge_publication_head_with(&execute, "pr", &remote, message).unwrap();
            }
            assert!(merge_publication_head_with(&execute, "wrong", &remote, message).is_err());
            std::fs::write(fx.main.join("pending"), "keep me").unwrap();
            assert!(
                merge_publication_head_with(&execute, "pr", &remote, message)
                    .unwrap_err()
                    .to_string()
                    .contains("pending changes")
            );
        }
    }

    #[test]
    fn story_2475_conflicts_abort_before_return_and_failures_refuse() {
        use std::cell::RefCell;
        let calls = RefCell::new(Vec::new());
        let files = finish_rework_merge(
            &|args| {
                calls.borrow_mut().push(args.join(" "));
                match args[0] {
                    "merge" if args[1] != "--abort" => anyhow::bail!("conflict"),
                    "diff" => Ok("a.rs\0b.rs\0".into()),
                    _ => Ok("head".into()),
                }
            },
            "base",
        )
        .unwrap();
        assert_eq!(files, ["a.rs", "b.rs"]);
        assert_eq!(calls.borrow().last().unwrap(), "merge --abort");
        assert!(finish_rework_merge(&|_| anyhow::bail!("unavailable"), "base").is_err());
        assert!(finish_rework_merge(
            &|args| if args == ["merge", "--abort"] {
                anyhow::bail!("abort failed")
            } else if args[0] == "merge" {
                anyhow::bail!("conflict")
            } else {
                Ok("path\0".into())
            },
            "base"
        )
        .is_err());
    }

    // Rework observation merges disjoint ratchet additions with MAIN's driver;
    // without that trusted script the same merge stays a conflict.
    // trace:BUG-2784 | ai:claude
    #[test]
    fn bug_2784_rework_git_unions_disjoint_json_list_additions() {
        let fx = tests::fixture();
        let g = |args: &[&str]| tests::git_ok(&fx.main, args);
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        std::fs::create_dir_all(fx.main.join("scripts")).unwrap();
        for file in [".gitattributes", "scripts/json-union-merge.py"] {
            std::fs::copy(repo.join(file), fx.main.join(file)).unwrap();
        }
        let manifest = |tests: &str| {
            let body = format!("{{\n  \"groups\": [\n    {{\n      \"filter\": \"f\",\n      \"tests\": [\n        \"a\"{tests}\n      ]\n    }}\n  ]\n}}\n");
            std::fs::write(fx.main.join("scripts/ratchet-set.json"), body).unwrap();
            g(&["add", "-A"]);
            g(&["commit", "-qm", "manifest"]);
        };
        manifest("");
        g(&["checkout", "-qb", "left"]);
        manifest(",\n        \"left\"");
        g(&["checkout", "-qb", "right", "main"]);
        manifest(",\n        \"right\"");
        let observe = |main: &Path| {
            crate::test_git::git_command()
                .arg("-C")
                .arg(&fx.main)
                .envs(json_union_merge_config(main))
                .args(["merge-tree", "--write-tree", "left", "right"])
                .output()
                .unwrap()
        };
        let merged = observe(&fx.main);
        assert!(
            merged.status.success(),
            "{}",
            String::from_utf8_lossy(&merged.stdout)
        );
        let tree = String::from_utf8(merged.stdout).unwrap();
        let blob = g(&["show", &format!("{}:scripts/ratchet-set.json", tree.trim())]);
        assert!(
            blob.contains("\"left\"") && blob.contains("\"right\""),
            "{blob}"
        );
        // A missing script, or a quoted path the wrapper cannot run, falls back
        // to git's text merge: still a conflict, and markers keep both sides.
        for main in [fx.main.join("missing"), fx.main.join("it's")] {
            let failed = observe(&main);
            assert_eq!(failed.status.code(), Some(1), "{}", main.display());
            let out = String::from_utf8(failed.stdout).unwrap();
            let tree = out.lines().next().unwrap();
            let blob = g(&["show", &format!("{tree}:scripts/ratchet-set.json")]);
            for needle in [
                "<<<<<<< ours",
                "=======",
                ">>>>>>> theirs",
                "\"left\"",
                "\"right\"",
            ] {
                assert!(blob.contains(needle), "{needle} missing from {blob}");
            }
        }
    }

    // The commit sandbox's final environment (bwrap's last --setenv wins)
    // keeps every forced key alongside the driver and the host identity.
    // trace:BUG-2784 | ai:claude
    #[test]
    fn bug_2784_lane_merge_env_keeps_sandbox_forced_git_config() {
        let main = Path::new("/srv/main");
        let clone = Path::new("/srv/seat");
        let identity = [("GIT_AUTHOR_NAME", std::ffi::OsString::from("Host"))];
        let args = commit_sandbox_args(
            clone,
            main,
            &[],
            Path::new("/srv/config"),
            &lane_merge_env(main, &identity),
        )
        .unwrap();
        let mut env = std::collections::BTreeMap::new();
        for w in args.windows(3).filter(|w| w[0] == "--setenv") {
            env.insert(
                w[1].to_string_lossy().into_owned(),
                w[2].to_string_lossy().into_owned(),
            );
        }
        let expected = [
            ("GIT_CONFIG_COUNT", "3"),
            ("GIT_CONFIG_KEY_0", "core.hooksPath"),
            ("GIT_CONFIG_VALUE_0", "/dev/null"),
            ("GIT_CONFIG_KEY_1", "core.fsmonitor"),
            ("GIT_CONFIG_VALUE_1", "false"),
            ("GIT_CONFIG_KEY_2", "merge.aida-json-union.driver"),
            ("GIT_AUTHOR_NAME", "Host"),
        ];
        for (key, value) in expected {
            assert_eq!(env.get(key).map(String::as_str), Some(value), "{key}");
        }
        assert!(env["GIT_CONFIG_VALUE_2"]
            .starts_with("python3 -I '/srv/main/scripts/json-union-merge.py' %O %A %B;"));
        assert!(!env.contains_key("GIT_CONFIG_KEY_3"));
        // Any key the sandbox forces later stays forced under the merge env.
        for (at, (key, value)) in SANDBOX_GIT_CONFIG.iter().enumerate() {
            assert_eq!(env[&format!("GIT_CONFIG_KEY_{at}")], *key);
            assert_eq!(env[&format!("GIT_CONFIG_VALUE_{at}")], *value);
        }
        // MAIN's driver stays visible read-only, even under a read allowlist.
        let script = "/srv/main/scripts/json-union-merge.py";
        for allowlist in [vec![], vec!["/data".to_string()]] {
            let args = commit_sandbox_args(clone, main, &allowlist, Path::new("/c"), &[]).unwrap();
            let bound = args
                .windows(3)
                .any(|w| w[0] == "--ro-bind-try" && w[1] == script && w[2] == script);
            assert!(bound, "{args:?}");
            assert_eq!(args.last().map(|a| a.to_str()), Some(Some("--")));
        }
    }
}

/// TASK-2712 (the advisor's N3 fallback): commit the seat's pending work for
/// a native Codex seat, which cannot commit inside its own sandbox (Codex
/// re-protects `<clone>/.git`). Every git run is AIDA's own bwrap job: the
/// checks in the read-only probe sandbox, `git add -A` and `git commit` in
/// the commit sandbox ([`commit_sandbox_args`]: the clone writable, main's
/// `.git` read-only, the clone's config replaced, hooks and fsmonitor off, no
/// network). The clone's HEAD must be the lease's `branch`. The identity is
/// the host's own `user.name`/`user.email` from MAIN's config, never the
/// seat's, read before any sandbox runs. `Ok(None)` when there is nothing to
/// commit; `Ok(Some(tip))` with the new commit otherwise. The clone root is
/// pinned (device and inode) at the start and re-checked before staging and
/// before committing, so a path replaced mid-run is refused. On a failure
/// the working tree is untouched, and a failure after staging restores the
/// index to the exact tree it held before (`git write-tree` snapshot, then
/// `git read-tree`), so nothing is left staged, but only while HEAD has not
/// moved ([`index_restore_allowed`]).
// trace:TASK-2712 | ai:claude
pub(crate) fn commit_pending(
    main: &Path,
    clone: &Path,
    branch: &str,
    message: &str,
) -> Result<Option<String>> {
    commit_pending_with(
        main,
        clone,
        branch,
        message,
        &crate::lane_job::check_repair_tree,
    )
}

/// Compile a snapshot of the staged repair tree: `(main, seat, lease,
/// snapshot)` -> the policy command that ran and its outcome.
// trace:TASK-3804 | ai:claude
pub(crate) type RepairCompile<'a> =
    &'a dyn Fn(&Path, &Path, &str, &Path) -> (Vec<String>, Result<()>);

// trace:TASK-3804 | ai:codex
fn commit_pending_with(
    main: &Path,
    clone: &Path,
    branch: &str,
    message: &str,
    compile: RepairCompile<'_>,
) -> Result<Option<String>> {
    anyhow::ensure!(
        !message.trim().is_empty(),
        "refusing to commit the seat's pending work with an empty message"
    );
    let pinned = dir_identity(clone)?;
    let read_identity = |key: &str| -> Result<String> {
        let mut cmd = git(main);
        cmd.args(["config", "--get", key]);
        run(cmd, &format!("read the host's {key}"))
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .with_context(|| {
                format!(
                    "refusing to commit the seat's pending work: the main checkout has no \
                     `{key}`. Set it with `git config {key} …` in {}; nothing was committed",
                    main.display()
                )
            })
    };
    let (name, email) = (read_identity("user.name")?, read_identity("user.email")?);
    let os = |s: &'static str| -> &'static std::ffi::OsStr { s.as_ref() };
    // trace:TASK-4023 | ai:claude
    let probe_text = |args: &[&std::ffi::OsStr]| {
        run_probe_retrying(clone, main, "git", args, PROBE_TIMEOUT, None)
            .map(|out| String::from_utf8_lossy(&out).trim().to_string())
            .map_err(|failure| {
                anyhow::anyhow!(
                    "could not read the seat {} inside the seat sandbox: {failure}",
                    clone.display()
                )
            })
    };
    let head = probe_text(&[os("symbolic-ref"), os("-q"), os("HEAD")])?;
    let want = format!("refs/heads/{branch}");
    anyhow::ensure!(
        head == want,
        "refusing to commit the seat's pending work: {} is on `{}`, not its lease's branch \
         `{branch}`. Nothing was committed; the working tree is untouched",
        clone.display(),
        head.escape_debug()
    );
    // The host's own seat marker is never seat work, ignored or not.
    let exclude_marker = format!(
        ":(exclude){}",
        aida_core::seat_clone_detect::MARKER_RELATIVE
    );
    let pathspec: [&std::ffi::OsStr; 3] = [os("--"), os("."), exclude_marker.as_ref()];
    let mut status_args = vec![
        os("status"),
        os("--porcelain=v1"),
        os("--untracked-files=all"),
    ];
    status_args.extend(pathspec);
    let status = probe_text(&status_args)?;
    // Resolve the pseudoref only after proving the file exists. A corrupt
    // pseudoref or a failed Git/sandbox probe must stop even a clean seat.
    // trace:BUG-2558 TASK-3804 | ai:codex
    let inspect_merge = || {
        pending_merge_parent(&|program, args| {
            // trace:TASK-4023 | ai:claude
            run_probe_retrying(
                clone,
                main,
                program,
                args,
                std::time::Duration::from_secs(5),
                None,
            )
            .map_err(|why| anyhow::anyhow!("{why}"))
        })
        .context("could not inspect seat merge state")
    };
    let merge_base = inspect_merge()?;
    if status.is_empty() && merge_base.is_none() {
        return Ok(None);
    }
    // trace:BUG-2869 | ai:codex
    use crate::repair_journal::RepairKey;
    let report_merge_refusal = |key: Option<&RepairKey>, base: &str, error: anyhow::Error| {
        let state = if ensure_dir_identity(clone, pinned).is_ok()
            && inspect_merge().is_ok_and(|parent| parent.as_deref() == Some(base))
        {
            "pending repair merge retained"
        } else {
            "pending merge could not be confirmed; the commit may have succeeded"
        };
        let message = format!(
            "{error}; {state} at seat {}, branch {branch}, merge parent {base}",
            clone.display()
        );
        if let Some(key) = key {
            report_repair_refusal(main, key, &error);
        }
        error.context(message)
    };
    let repair = if let Some(base) = merge_base.as_deref() {
        let entry = (|| {
            let original_head = probe_text(&[os("rev-parse"), os("HEAD")])?;
            crate::repair_journal::RepairGuard::lock(main)?
                .for_tree(clone, branch, &original_head, base)
                .cloned()
        })()
        .map_err(|error| report_merge_refusal(None, base, error))?;
        entry
            .require_prepared()
            .map_err(|error| report_merge_refusal(Some(&entry.key), base, error))?;
        Some((
            entry.key.clone(),
            entry.lane_id.clone(),
            entry
                .original_conflict_paths
                .iter()
                .map(std::ffi::OsString::from)
                .collect::<Vec<_>>(),
        ))
    } else {
        None
    };
    // Both gates use the same host-recorded paths, including after generators
    // replace outputs whose template masters were never conflicted.
    // trace:STORY-2710 | ai:codex
    let check_repair_markers = || {
        refuse_pending_conflict_markers(
            &|program, args| {
                run_sandboxed(clone, main, program, args, PROBE_OUTPUT_CAP)
                    .map_err(|why| anyhow::anyhow!("could not inspect conflict markers: {why}"))
            },
            repair.as_ref().map(|(_, _, paths)| paths.as_slice()),
        )
    };
    let report_refusal = |error: anyhow::Error| match (&repair, merge_base.as_deref()) {
        (Some((key, _, _)), Some(base)) => report_merge_refusal(Some(key), base, error),
        _ => error,
    };
    check_repair_markers().map_err(report_refusal)?;
    let identity: [(&'static str, std::ffi::OsString); 4] = [
        ("GIT_AUTHOR_NAME", name.clone().into()),
        ("GIT_AUTHOR_EMAIL", email.clone().into()),
        ("GIT_COMMITTER_NAME", name.into()),
        ("GIT_COMMITTER_EMAIL", email.into()),
    ];
    let recovery = |step: &str, failure: SandboxFailure| {
        anyhow::anyhow!(
            "could not {step} the seat's pending work in {} inside AIDA's sandbox: {failure}. \
             The working tree is untouched; fix the cause and rerun `aida ship --from-seat {} \
             --commit-pending …`",
            clone.display(),
            clone.display()
        )
    };
    // HEAD before anything is staged: the index is restored only while HEAD
    // still points here (F5), never behind a commit that did land.
    // trace:TASK-2712 | ai:claude
    let head_before = probe_text(&[os("rev-parse"), os("--verify"), os("HEAD")]).ok();
    // The index as it is now, so a failure after staging can put it back.
    // trace:BUG-2869 | ai:codex
    ensure_dir_identity(clone, pinned).map_err(report_refusal)?;
    let index_tree = if merge_base.is_some() {
        None
    } else {
        Some(
            run_commit_sandboxed(clone, main, &[os("write-tree")], &identity)
                .map(|out| String::from_utf8_lossy(&out).trim().to_string())
                .map_err(|failure| recovery("snapshot the index before staging", failure))?,
        )
    };
    anyhow::ensure!(
        index_tree
            .as_ref()
            .is_none_or(|tree| tree.len() >= 40 && tree.bytes().all(|b| b.is_ascii_hexdigit())),
        "refusing to commit the seat's pending work: `git write-tree` in {} printed `{}`, not \
         a tree id. Nothing was committed",
        clone.display(),
        format!("{index_tree:?}")
    );
    let unstage_marker = || -> Result<()> {
        // Should the seat's exclude no longer ignore the marker, unstage it.
        let staged_marker = probe_text(&[
            os("diff"),
            os("--cached"),
            os("--name-only"),
            os("--"),
            os(aida_core::seat_clone_detect::MARKER_RELATIVE),
        ])?;
        if !staged_marker.is_empty() {
            run_commit_sandboxed(
                clone,
                main,
                &[
                    os("reset"),
                    os("-q"),
                    os("--"),
                    os(aida_core::seat_clone_detect::MARKER_RELATIVE),
                ],
                &identity,
            )
            .map_err(|failure| recovery("unstage the seat marker from", failure))?;
        }
        Ok(())
    };
    let staged = (|| -> Result<String> {
        // Stage everything `.gitignore`/`info/exclude` allow. No explicit
        // marker exclude here: git refuses an add whose pathspec names an
        // ignored path ("paths are ignored"), and the marker normally IS
        // ignored. Never `-f`.
        // trace:TASK-2712 | ai:claude
        run_commit_sandboxed(
            clone,
            main,
            &[os("add"), os("-A"), os("--"), os(".")],
            &identity,
        )
        .map_err(|failure| recovery("stage", failure))?;
        if let Some(base) = merge_base.as_deref() {
            require_merged_index(&|program, args| {
                run_sandboxed(clone, main, program, args, PROBE_OUTPUT_CAP)
                    .map_err(|why| anyhow::anyhow!("could not inspect staged index: {why}"))
            })?;
            let head = head_before.as_deref().context("missing repair head")?;
            let key = crate::repair_journal::RepairGuard::lock(main)?
                .for_tree(clone, branch, head, base)?
                .key
                .clone();
            // Invalidate prior success before any generator can write. Every
            // publication attempt regenerates; stale success never grants credit.
            crate::repair_journal::RepairGuard::lock(main)?.record_regeneration(&key, false)?;
            let warning = regenerate_repair_outputs(
                clone,
                main,
                base,
                &identity,
                &aida_core::exec_context::Environment::capture(),
                false,
                repair.as_ref().map(|(_, lane, _)| (lane.as_str(), branch)),
            )?;
            // Registered generators can reintroduce markers into a resolved
            // original conflict. Refuse before staging or recording success.
            // trace:STORY-2710 | ai:codex
            check_repair_markers()?;
            run_commit_sandboxed(
                clone,
                main,
                &[os("add"), os("-A"), os("--"), os(".")],
                &identity,
            )
            .map_err(|failure| recovery("stage regenerated outputs", failure))?;
            unstage_marker()?;
            // Record exactly what successful generation produced, after staging.
            let generated_tree = String::from_utf8(
                run_commit_sandboxed(clone, main, &[os("write-tree")], &identity)
                    .map_err(|failure| recovery("record regenerated tree", failure))?,
            )?
            .trim()
            .to_owned();
            crate::repair_journal::RepairGuard::lock(main)?.record_regenerated_tree(
                &key,
                &generated_tree,
                warning,
            )?;
        }
        if merge_base.is_none() {
            unstage_marker()?;
        }
        // trace:BUG-2835 | ai:claude
        refuse_missing_scaffold(clone, &probe_text)?;
        if let Some((key, lane, _)) = &repair {
            let write_tree = || -> Result<String> {
                Ok(String::from_utf8(
                    run_commit_sandboxed(clone, main, &[os("write-tree")], &identity)
                        .map_err(|failure| recovery("verify staged repair tree", failure))?,
                )?
                .trim()
                .to_owned())
            };
            let staged_tree = write_tree()?;
            let deferred = {
                let journal = crate::repair_journal::RepairGuard::lock(main)?;
                let entry = journal.for_tree(
                    clone,
                    branch,
                    &key.original_head,
                    merge_base.as_deref().unwrap(),
                )?;
                entry.require_regenerated_tree(&staged_tree)?;
                // Exec-context deferral still requires a successful compile.
                // trace:BUG-2869 | ai:codex
                entry
                    .snapshot_deferred
                    .as_deref()
                    .is_some_and(|warning| !warning.starts_with(EXEC_CONTEXT_DEFERRED))
            };
            let snapshot = tempfile::tempdir()?;
            let mut command = Vec::new();
            let mut compile_ok = false;
            let checked = snapshot_repair_tree(main, clone, &staged_tree, snapshot.path())
                .and_then(|()| {
                    let (ran, result) = compile(main, clone, lane, snapshot.path());
                    command = ran;
                    compile_ok = result.is_ok();
                    match result {
                        Err(error) if deferred && error.is::<crate::lane_job::RepairCompileFailure>() => {
                            eprintln!("advisory repair compile failed: {error:#}");
                            Ok(())
                        }
                        result => result,
                    }
                })
                .and_then(|()| {
                    anyhow::ensure!(
                        write_tree()? == staged_tree
                            && inspect_merge()? == merge_base
                            && probe_text(&[os("rev-parse"), os("HEAD")])? == key.original_head
                            && probe_text(&[os("symbolic-ref"), os("-q"), os("HEAD")])? == want,
                        "staged repair tree, branch or parent changed during compile validation; retry publication"
                    );
                    Ok(())
                });
            let recorded =
                crate::repair_journal::RepairGuard::lock(main).and_then(|mut journal| {
                    journal.record_validation(
                        key,
                        &staged_tree,
                        &command,
                        compile_ok && checked.is_ok(),
                        deferred && checked.is_ok(),
                    )
                });
            match (checked, recorded) {
                (Err(error), Err(record_error)) => {
                    return Err(error.context(format!(
                        "could not record repair validation: {record_error:#}"
                    )));
                }
                (Err(error), _) | (_, Err(error)) => return Err(error),
                (Ok(()), Ok(())) => {}
            }
        }
        ensure_dir_identity(clone, pinned)?;
        run_commit_sandboxed(
            clone,
            main,
            &[
                os("commit"),
                os("--no-verify"),
                // trace:BUG-2493 | ai:codex
                os("--cleanup=verbatim"),
                os("-q"),
                os("-m"),
                message.as_ref(),
            ],
            &identity,
        )
        .map_err(|failure| recovery("commit", failure))?;
        probe_text(&[os("rev-parse"), os("--verify"), os("HEAD")])
    })();
    match staged {
        Ok(tip) => Ok(Some(tip)),
        Err(error) => {
            let Some(index_tree) = index_tree else {
                return Err(report_refusal(error));
            };
            // Put the index back exactly, but only while HEAD has not moved:
            // after a commit that landed, the index matches the new HEAD and
            // rolling it back would stage a reversal. Never touch the tree.
            let head_now = probe_text(&[os("rev-parse"), os("--verify"), os("HEAD")]).ok();
            if !index_restore_allowed(head_before.as_deref(), head_now.as_deref()) {
                return Err(error.context(format!(
                    "HEAD of {} moved or could not be read after the commit step, so its index \
                     was left as is (not rolled back to tree {index_tree}); check `git log -1` \
                     in the seat",
                    clone.display()
                )));
            }
            let restored = ensure_dir_identity(clone, pinned).is_ok()
                && run_commit_sandboxed(
                    clone,
                    main,
                    &[os("read-tree"), index_tree.as_ref()],
                    &identity,
                )
                .is_ok();
            if restored {
                Err(error)
            } else {
                Err(error.context(format!(
                    "the index of {} could not be restored to tree {index_tree}; restore it \
                     with `git read-tree {index_tree}` in the seat",
                    clone.display()
                )))
            }
        }
    }
}

/// BUG-2835: the staged index must not drop every path HEAD tracks under
/// `.claude`, `.codex` or `.aida` (a seat clone missing a whole scaffold
/// directory). Single deletions there stay ordinary work. `read` runs git in
/// the read-only probe sandbox; a failed read refuses too.
// trace:BUG-2835 | ai:claude
fn refuse_missing_scaffold(
    clone: &Path,
    read: &dyn Fn(&[&std::ffi::OsStr]) -> Result<String>,
) -> Result<()> {
    let mut missing = Vec::new();
    for dir in [".claude", ".codex", ".aida"] {
        let count = |args: &[&str]| -> Result<usize> {
            let tail = ["--", dir];
            let argv: Vec<&std::ffi::OsStr> =
                args.iter().chain(&tail).map(|arg| arg.as_ref()).collect();
            Ok(read(&argv)?
                .split('\0')
                .filter(|path| !path.is_empty())
                .count())
        };
        let tracked = count(&["ls-tree", "-r", "--name-only", "-z", "HEAD"])?;
        if tracked > 0 && count(&["ls-files", "-z", "--cached"])? == 0 {
            missing.push((dir, tracked));
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    let named: Vec<String> = missing
        .iter()
        .map(|(dir, n)| format!("{dir} ({n} tracked file{})", if *n == 1 { "" } else { "s" }))
        .collect();
    let dirs: Vec<&str> = missing.iter().map(|(dir, _)| *dir).collect();
    anyhow::bail!(
        "refusing to commit the seat's pending work: it would delete every tracked file under \
         {}. Nothing was committed. If the directory is missing by mistake, restore it with \
         `git -C {} checkout HEAD -- {}` and run again; if the removal is meant, commit it in \
         the seat by hand",
        named.join(", "),
        clone.display(),
        dirs.join(" ")
    )
}

// trace:TASK-3804 | ai:codex
fn report_repair_refusal(
    main: &Path,
    key: &crate::repair_journal::RepairKey,
    error: &anyhow::Error,
) {
    if let Err(mail) = crate::repair_journal::notify_refusal(main, key, &format!("{error:#}")) {
        eprintln!("could not record or deliver repair refusal: {mail:#}");
    }
}

// trace:TASK-3804 | ai:codex
fn pending_merge_parent(
    execute: &dyn Fn(&str, &[&std::ffi::OsStr]) -> Result<Vec<u8>>,
) -> Result<Option<String>> {
    let pending = execute(
        "sh",
        &[
            "-c".as_ref(),
            PENDING_MERGE_PATH.as_ref(),
            "merge-state".as_ref(),
            "parent".as_ref(),
        ],
    )?;
    if pending.is_empty() {
        return Ok(None);
    }
    let parent = std::str::from_utf8(&pending)?
        .strip_prefix("present:")
        .context("unexpected merge state response")?
        .trim();
    anyhow::ensure!(
        matches!(parent.len(), 40 | 64) && parent.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid MERGE_HEAD commit id"
    );
    let revision = format!("{parent}^{{commit}}");
    let resolved = execute(
        "git",
        &["rev-parse".as_ref(), "--verify".as_ref(), revision.as_ref()],
    )?;
    anyhow::ensure!(
        std::str::from_utf8(&resolved)?.trim() == parent,
        "MERGE_HEAD does not name a commit"
    );
    Ok(Some(parent.to_owned()))
}

// Materialize the pinned tree with a private index and the host Git config.
// The checkout cannot observe unstaged files or export-ignore attributes.
// trace:TASK-3804 | ai:codex
fn snapshot_repair_tree(main: &Path, clone: &Path, tree: &str, dest: &Path) -> Result<()> {
    use std::io::Write;
    let mut config = tempfile::NamedTempFile::new()?;
    config.write_all(probe_repo_config(main, clone).as_bytes())?;
    let mut args = probe_sandbox_args(
        clone,
        main,
        &crate::session::contained_read_allowlist(main),
        config.path(),
    );
    let scratch = tempfile::tempdir()?;
    args.pop(); // Move the command delimiter after the snapshot mounts.
    args.extend(
        [
            "--bind".as_ref(),
            scratch.path().as_os_str(),
            "/tmp/aida-index".as_ref(),
            "--bind".as_ref(),
            dest.as_os_str(),
            "/tmp/aida-tree".as_ref(),
            "--".as_ref(),
            "sh".as_ref(),
            "-ec".as_ref(),
            r#"export GIT_INDEX_FILE=/tmp/aida-index/index GIT_WORK_TREE=/tmp/aida-tree
git read-tree "$1"
git checkout-index --all --prefix=/tmp/aida-tree/"#
                .as_ref(),
            "snapshot-repair".as_ref(),
            tree.as_ref(),
        ]
        .into_iter()
        .map(std::ffi::OsStr::to_os_string),
    );
    let mut cmd = std::process::Command::new("bwrap");
    cmd.args(args).stdin(std::process::Stdio::null());
    match crate::command_output_with_timeout_detail(cmd, PROBE_TIMEOUT) {
        crate::BoundedCommandOutput::Completed(out) if out.status.success() => Ok(()),
        crate::BoundedCommandOutput::Completed(out) => anyhow::bail!(
            "could not materialize staged repair tree: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
        _ => anyhow::bail!("could not materialize staged repair tree within the sandbox budget"),
    }
}

/// Scan only the host-recorded original conflicts, including on staged retries.
/// The caller must obtain these from the shared repair journal, never reconstruct
/// them from changed paths or the current index. Missing evidence refuses pending
/// merge publication; ordinary publication needs no journal entry.
/// Literal pathspecs preserve unusual names without selecting additional files.
/// Deleted resolutions have no bytes to scan. Git grep does not follow worktree
/// symlinks or run textconv filters. Probe errors refuse publication.
// trace:STORY-2710 | ai:codex
fn refuse_pending_conflict_markers(
    execute: &dyn Fn(&str, &[&std::ffi::OsStr]) -> Result<Vec<u8>>,
    original_conflict_paths: Option<&[std::ffi::OsString]>,
) -> Result<()> {
    use std::ffi::{OsStr, OsString};
    use std::os::unix::ffi::OsStringExt;
    if pending_merge_parent(execute)?.is_none() {
        return Ok(());
    }
    let original = original_conflict_paths.context(
        "refusing to publish a pending merge: host-recorded original conflict paths are unavailable; shared repair journal integration is required; nothing was staged or committed",
    )?;
    anyhow::ensure!(
        !original.is_empty(),
        "refusing to publish a pending merge: host-recorded conflict path list is empty"
    );
    let paths: Vec<OsString> = original
        .iter()
        .map(|p| {
            use std::os::unix::ffi::OsStrExt;
            anyhow::ensure!(
                !p.is_empty()
                    && !p.as_bytes().contains(&0)
                    && std::path::Path::new(p)
                        .components()
                        .all(|c| matches!(c, std::path::Component::Normal(_))),
                "refusing to publish: invalid host-recorded conflict path {p:?}"
            );
            let mut literal = b":(literal)".to_vec();
            literal.extend_from_slice(p.as_bytes());
            Ok(OsString::from_vec(literal))
        })
        .collect::<Result<_>>()?;
    // grep's 1 means no matches; every other failure remains a failure. The
    // shell program is fixed, with filenames passed only as argv, never code.
    let mut args: Vec<&OsStr> = [
        "-c",
        "git grep --no-index --no-textconv -a -l -z -e '^<<<<<<<' -e '^>>>>>>>' -- \"$@\"; result=$?; if [ \"$result\" -eq 1 ]; then exit 0; else exit \"$result\"; fi",
        "aida-conflict-marker-scan",
    ].iter().map(OsStr::new).collect();
    args.extend(paths.iter().map(OsString::as_os_str));
    let matches = execute("sh", &args)?;
    anyhow::ensure!(
        matches.is_empty(),
        "refusing to publish: unresolved conflict markers in {}; resolve <<<<<<< / >>>>>>> markers before retrying; nothing was staged or committed",
        matches.split(|b| *b == 0).filter(|p| !p.is_empty())
            .map(|p| format!("{:?}", String::from_utf8_lossy(p)))
            .collect::<Vec<_>>().join(", ")
    );
    Ok(())
}

fn require_merged_index(
    execute: &dyn Fn(&str, &[&std::ffi::OsStr]) -> Result<Vec<u8>>,
) -> Result<()> {
    // trace:BUG-2756 | ai:codex
    anyhow::ensure!(
        execute("git", &["ls-files".as_ref(), "--unmerged".as_ref()])?.is_empty(),
        "refusing to publish: unresolved index entries in repair merge"
    );
    Ok(())
}

/// [`commit_pending`]'s failure path may roll the index back only when HEAD
/// was read before staging and still reads the same now. A HEAD that moved
/// (the commit landed) or could not be read leaves the index alone.
// trace:TASK-2712 | ai:claude
pub(crate) fn index_restore_allowed(head_before: Option<&str>, head_now: Option<&str>) -> bool {
    matches!((head_before, head_now), (Some(before), Some(now)) if before == now)
}

/// A bundle of `refs/heads/<branch>` alone, made by git inside the probe
/// sandbox ([`probe_sandbox_args`]: hooks and fsmonitor off, no system or
/// global config, the clone's own config replaced) and returned as bytes.
/// Its prerequisites are the clone's pinned base (host-owned) or, without a
/// pin, the clone's `origin/*` refs. The caller verifies what comes back: it
/// is seat-made data.
// trace:BUG-HOME-038 | ai:claude
pub(crate) fn bundle_branch(main: &Path, clone: &Path, branch: &str) -> Result<Vec<u8>> {
    let head = format!("refs/heads/{branch}");
    let base = pinned_base(main, clone);
    let mut args: Vec<&std::ffi::OsStr> = vec![
        "bundle".as_ref(),
        "create".as_ref(),
        "-".as_ref(),
        head.as_ref(),
        "--not".as_ref(),
    ];
    match &base {
        Some(base) => args.push(base.as_ref()),
        None => args.push("--remotes=origin".as_ref()),
    }
    run_sandboxed(clone, main, "git", &args, SALVAGE_OUTPUT_CAP).map_err(|failure| {
        anyhow::anyhow!(
            "could not bundle {head} of {} inside the seat sandbox: {failure}",
            clone.display()
        )
    })
}

/// The clone's git config and hooks as report lines for the operator: every
/// config key (read from a host-side copy by `git config --file`, which
/// follows no include) and every hook file that is not a `.sample`. Seat
/// files are read FIFO-safe; nothing here runs in the clone.
// trace:BUG-HOME-038 | ai:claude
pub(crate) fn config_hooks_report(main: &Path, clone: &Path) -> Vec<String> {
    let mut lines = Vec::new();
    let read = aida_core::seat_clone_detect::read_regular_file;
    match read(&clone.join(".git").join("config")) {
        None => lines.push("config: unreadable (not a regular file under 64 KiB)".to_string()),
        Some(body) => {
            let keys = tempfile::NamedTempFile::new()
                .ok()
                .and_then(|copy| {
                    std::fs::write(copy.path(), body).ok()?;
                    let mut cmd = git(main);
                    cmd.args(["config", "--file"])
                        .arg(copy.path())
                        .args(["--name-only", "--list"]);
                    run(cmd, "list the clone's config keys").ok()
                })
                .unwrap_or_default();
            if keys.is_empty() {
                lines.push("config: no keys could be listed".to_string());
            } else {
                // Seat-written names: escaped for display.
                let keys: Vec<String> =
                    keys.lines().map(|k| k.escape_debug().to_string()).collect();
                lines.push(format!("config: {}", keys.join(", ")));
            }
        }
    }
    let hooks: Vec<String> = std::fs::read_dir(clone.join(".git").join("hooks"))
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|name| !name.ends_with(".sample"))
                .map(|name| name.escape_debug().to_string())
                .collect()
        })
        .unwrap_or_default();
    if hooks.is_empty() {
        lines.push("hooks: none (and none run: the bundle is made with hooks off)".to_string());
    } else {
        let mut hooks = hooks;
        hooks.sort();
        lines.push(format!(
            "hooks: {} (not run: the bundle is made with hooks off)",
            hooks.join(", ")
        ));
    }
    lines
}

/// Whether `clone` is where [`clone_path`] puts a seat clone of `main`: an
/// `aida-seat-*` directory that can be pinned, directly under main's
/// `[worktree_pool] worktree_parent`, and neither inside main nor holding it.
/// The lease is seat-writable through the store, so [`destroy`] refuses any
/// other path rather than delete what a forged lease names.
// trace:TASK-2053 | ai:claude
pub(crate) fn is_seat_clone_location(main: &Path, clone: &Path) -> bool {
    let Some(name) = clone.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if !name.starts_with(CLONE_DIR_PREFIX) || pin_ref(clone).is_none() {
        return false;
    }
    let parent = crate::worktree_gc::worktree_pool_config_worktree_parent(main);
    let expected = aida_core::worktree_pool::worktree_placement_path(main, name, parent.as_deref());
    let canon_dir = |p: &Path| p.parent().and_then(|d| d.canonicalize().ok());
    let Some(dir) = canon_dir(clone) else {
        return false;
    };
    if canon_dir(&expected).as_ref() != Some(&dir) {
        return false;
    }
    let clone = dir.join(name);
    let main = main.canonicalize().unwrap_or_else(|_| main.to_path_buf());
    !clone.starts_with(&main) && !main.starts_with(&clone)
}

/// The branch a seat clone has checked out, read from its `.git/HEAD` as a
/// plain file: host git never runs in a clone. `None` for a detached HEAD, a
/// rewired `.git` or anything that is not a regular `ref: refs/heads/` line.
// trace:BUG-2223 | ai:claude
pub(crate) fn checked_out_branch(clone_root: &Path) -> Option<String> {
    if !aida_core::seat_clone_detect::has_real_git_dir(clone_root) {
        return None;
    }
    let head = aida_core::seat_clone_detect::read_regular_file(&clone_root.join(".git/HEAD"))?;
    head.trim()
        .strip_prefix("ref: refs/heads/")
        .filter(|b| !b.is_empty())
        .map(str::to_string)
}

// trace:BUG-3122 | ai:codex
pub(crate) fn has_tracking_ref(tree: &Path, branch: &str) -> bool {
    use aida_core::seat_clone_detect::{read_regular_file, read_regular_file_result_with_limit};
    let valid = branch
        .split('/')
        .all(|part| !part.is_empty() && !part.starts_with('.'));
    if !valid || checked_out_branch(tree).as_deref() != Some(branch) {
        return false;
    }
    let git = tree.join(".git");
    // A clone with many refs has a list far above the usual 64 KiB.
    let packed = read_regular_file_result_with_limit(&git.join("packed-refs"), 16 << 20);
    let packed = packed.is_ok_and(|refs| {
        refs.lines()
            .filter_map(|line| line.split_once(" refs/remotes/"))
            .any(|(oid, name)| {
                is_full_oid(oid) && name.split_once('/').is_some_and(|(_, b)| b == branch)
            })
    });
    packed
        || std::fs::read_dir(git.join("refs/remotes")).is_ok_and(|remotes| {
            remotes.flatten().any(|remote| {
                let path = remote.path().join(branch);
                read_regular_file(&path).is_some_and(|oid| is_full_oid(oid.trim()))
            })
        })
}

/// How [`destroy`] treats a clone holding work origin does not have.
// trace:TASK-2053 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DestroyMode {
    /// Reap: salvage a patch and KEEP the clone; also keep a clone a live
    /// process is using.
    KeepUnshipped,
    /// Session end or automatic lease cleanup: retain unpublished work;
    /// the caller already checked holders.
    // trace:BUG-2606 | ai:codex
    RetainUnshipped,
    /// Explicit discard and dismiss, after their own confirmation: salvage a
    /// patch, then remove the clone.
    SalvageUnshipped,
}

/// What [`destroy`] did.
// trace:TASK-2053 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Destroyed {
    /// The clone, its cargo target directory and its base pin are gone.
    Removed { salvage: Option<PathBuf> },
    /// Nothing was removed; `reason` says why.
    Kept {
        reason: String,
        salvage: Option<PathBuf>,
        /// The mail-retention refusal that kept it, if that was the reason:
        /// the caller then keeps the lease for recovery ownership (R3-F1).
        retention: Option<aida_core::mailbox_lifecycle::guard::RetentionRefusal>,
    },
}

/// Tear down the seat clone at `clone` of the main checkout `main`:
///
/// 1. refuse unless `clone` is at a seat-clone location of `main`;
/// 2. [`probe`] it: unknown, or any submodule, keeps it (fail closed), and
///    so does a HEAD other than `expect_head` when the caller pinned one;
/// 3. salvage unpushed or uncommitted work, then keep or go on per `mode`;
/// 4. `remove_dir_all` the clone (it does not follow symlinks);
/// 5. remove `<main>/target/worktrees/<clone dir>`;
/// 6. release `refs/aida/seats/<clone dir>` in main.
///
/// A clone directory that is already gone skips straight to steps 5 and 6.
/// The caller releases the lease.
// trace:TASK-2053 | ai:claude
pub(crate) fn destroy(
    main: &Path,
    clone: &Path,
    mode: DestroyMode,
    expect_head: Option<&str>,
) -> Result<Destroyed> {
    destroy_with_shipped(main, clone, mode, expect_head, &[])
}

/// [`destroy`], reading the clone with [`probe_counting_origin`]: commits that
/// only a merged PR's head reaches also count as on origin.
// trace:TASK-2110 | ai:claude
pub(crate) fn destroy_with_shipped(
    main: &Path,
    clone: &Path,
    mode: DestroyMode,
    expect_head: Option<&str>,
    shipped: &[String],
) -> Result<Destroyed> {
    destroy_retained(main, clone, mode, expect_head, shipped, None)
}

/// [`destroy_with_shipped`] for a caller that already retired the clone's
/// mail (`session end` retires before it deletes the lease the binding
/// needs). With `retired == None` the clone is retired here, through the
/// verified host binding, right before the removal; a refusal keeps it.
/// Every path that keeps the clone reopens the retirement.
// trace:STORY-1843 | ai:claude
pub(crate) fn destroy_retained(
    main: &Path,
    clone: &Path,
    mode: DestroyMode,
    expect_head: Option<&str>,
    shipped: &[String],
    retired: Option<aida_core::mailbox_lifecycle::guard::Retirement>,
) -> Result<Destroyed> {
    destroy_retained_policy(main, clone, mode, expect_head, shipped, retired, true)
}

// Lifecycle GC reports build outputs without deleting them.
// trace:BUG-2587 | ai:codex
pub(crate) fn destroy_retained_preserving_target(
    main: &Path,
    clone: &Path,
    mode: DestroyMode,
    expect_head: Option<&str>,
    shipped: &[String],
    retired: Option<aida_core::mailbox_lifecycle::guard::Retirement>,
) -> Result<Destroyed> {
    destroy_retained_policy(main, clone, mode, expect_head, shipped, retired, false)
}

fn destroy_retained_policy(
    main: &Path,
    clone: &Path,
    mode: DestroyMode,
    expect_head: Option<&str>,
    shipped: &[String],
    retired: Option<aida_core::mailbox_lifecycle::guard::Retirement>,
    remove_target: bool,
) -> Result<Destroyed> {
    let mut retired = retired;
    let outcome = destroy_inner(
        main,
        clone,
        mode,
        expect_head,
        shipped,
        &mut retired,
        remove_target,
    );
    // Anything not consumed by the removal was kept: reopen it.
    crate::mail_retention::reopen_quietly(retired);
    outcome
}

fn destroy_inner(
    main: &Path,
    clone: &Path,
    mode: DestroyMode,
    expect_head: Option<&str>,
    shipped: &[String],
    retired: &mut Option<aida_core::mailbox_lifecycle::guard::Retirement>,
    remove_target: bool,
) -> Result<Destroyed> {
    refuse_primary_checkout(clone, main)?;
    if !is_seat_clone_location(main, clone) {
        anyhow::bail!(
            "{} is not a seat clone of {} (it must be an `{CLONE_DIR_PREFIX}*` directory in the \
             worktree parent); it was not removed",
            clone.display(),
            main.display()
        );
    }
    let mut salvaged = None;
    // A pinned retain keeps the clone even if publication moves. trace:BUG-2868 | ai:codex
    let retain_expected = mode == DestroyMode::RetainUnshipped && expect_head.is_some();
    if retain_expected || std::fs::symlink_metadata(clone).is_ok() {
        // Recheck publication against origin, including explicit refspec pushes
        // that left no tracking ref. Keep fresh dirty/unpublished work protected.
        // trace:BUG-2630 | ai:codex
        let facts = match probe_counting_origin(main, clone, None, shipped, None) {
            Probe::Known(facts) => facts,
            Probe::Unknown(why) => {
                return Ok(Destroyed::Kept {
                    reason: format!("its state could not be read ({why}), so it is kept"),
                    salvage: None,
                    retention: None,
                })
            }
            Probe::HasSubmodules(reason) => {
                return Ok(Destroyed::Kept {
                    reason,
                    salvage: None,
                    retention: None,
                })
            }
        };
        if let Some(expected) = expect_head {
            if facts.head.as_deref() != Some(expected) {
                return Ok(Destroyed::Kept {
                    reason: "its HEAD moved since the scan".to_string(),
                    salvage: None,
                    retention: None,
                });
            }
        }
        // Unpublished checkpoint history needs a recoverable bundle before removal.
        // Probe inside the same sandbox; unreadable evidence retains the clone.
        // trace:BUG-2491 | ai:codex
        let base = pinned_base(main, clone).unwrap_or_default();
        let checkpoint_args: Vec<&std::ffi::OsStr> = [
            "-c".as_ref(),
            UNPUSHED_COUNT_SCRIPT.as_ref(),
            "aida-seat-checkpoints".as_ref(),
            "slice-only".as_ref(),
            base.as_ref(),
        ]
        .into_iter()
        .chain(
            shipped
                .iter()
                .filter(|oid| is_full_oid(oid))
                .map(|oid| oid.as_ref()),
        )
        .collect();
        let checkpoints = match probe_run(clone, main, &checkpoint_args, "sh").and_then(|out| {
            parse_unpushed_count(&out)
                .map(|(n, _)| n > 0)
                .ok_or_else(|| "invalid checkpoint count".to_string())
        }) {
            Ok(unpublished) => unpublished,
            Err(why) => {
                return Ok(Destroyed::Kept {
                    reason: format!("checkpoint refs could not be read ({why})"),
                    salvage: None,
                    retention: None,
                })
            }
        };
        if retain_expected || facts.unshipped() || checkpoints {
            // A salvage that failed or was cut off keeps the clone: removing
            // it would lose what the patch does not hold.
            // trace:TASK-2053 | ai:claude
            match salvage(main, clone) {
                Ok(path) => salvaged = Some(path),
                Err(error) => {
                    return Ok(Destroyed::Kept {
                        reason: format!("{error:#}"),
                        salvage: None,
                        retention: None,
                    })
                }
            }
            if retain_expected || mode != DestroyMode::SalvageUnshipped && facts.unshipped() {
                return Ok(Destroyed::Kept {
                    reason: unshipped_reason(&facts),
                    salvage: salvaged,
                    retention: None,
                });
            }
        }
        // Reap acts on a scan that may be stale (`aida session resume` into
        // the clone), so it re-checks for live processes right before the
        // removal and keeps the clone in use or unverified, as
        // `teardown_worktree_path` does for worktrees (BUG-1947). Session end
        // and dismiss ran their own holder checks, with their own overrides.
        // trace:TASK-2053 | ai:claude
        if mode == DestroyMode::KeepUnshipped {
            if let Err(in_use) = aida_core::worktree_holders::check_worktree_removal(clone) {
                return Ok(Destroyed::Kept {
                    reason: format!("it is in use: {in_use}"),
                    salvage: salvaged,
                    retention: None,
                });
            }
        }
        // Retire the clone's mail into main's anchor before the removal.
        // trace:STORY-1843 | ai:claude
        let retirement = match retired.take() {
            Some(retirement) => Some(retirement),
            None => {
                match crate::mail_retention::retire_tree(main, clone, true, "seat clone teardown") {
                    Ok(retirement) => retirement,
                    Err(refusal) => {
                        return Ok(Destroyed::Kept {
                            reason: crate::mail_retention::refusal_lines(&refusal).join("; "),
                            salvage: salvaged,
                            retention: Some(refusal),
                        })
                    }
                }
            }
        };
        // Re-verified right before the removal: mail that landed since the
        // commit keeps the clone. trace:STORY-1843 | ai:claude
        let removed = aida_core::mailbox_lifecycle::guard::remove_retired(
            clone,
            retirement,
            || remove_checkout(clone, main),
            aida_core::mailbox_lifecycle::guard::Retirement::complete,
        );
        if let Err(error) = removed {
            if let Some(refusal) = crate::mail_retention::retention_refusal(&error) {
                return Ok(Destroyed::Kept {
                    reason: crate::mail_retention::refusal_lines(refusal).join("; "),
                    salvage: salvaged,
                    retention: Some(refusal.clone()),
                });
            }
            return Err(error);
        }
    }
    let name = clone.file_name().context("a seat clone has a name")?;
    let target = main.join("target").join("worktrees").join(name);
    if remove_target {
        match std::fs::symlink_metadata(&target) {
            Ok(meta) if meta.file_type().is_dir() => {
                if let Err(error) = remove_checkout(&target, main) {
                    eprintln!(
                        "could not remove the seat's cargo target {}: {error}",
                        target.display()
                    );
                }
            }
            Ok(_) => {
                let _ = std::fs::remove_file(&target);
            }
            Err(_) => {}
        }
    }
    if let Some(pin) = pin_ref(clone) {
        if let Err(error) = release_pin(main, &pin) {
            eprintln!("{error:#}");
        }
    }
    // BUG-049: drop the seat's Claude Code trust entry with the seat, so
    // ~/.claude.json does not grow without bound. Teardown never fails on it.
    // trace:BUG-B6B1278890774EF993D2EBC327862470-049 | ai:claude
    if let Err(error) = crate::claude_trust::remove_seat_trust(main, clone) {
        eprintln!("could not remove the seat's Claude Code trust entry: {error:#}");
    }
    Ok(Destroyed::Removed { salvage: salvaged })
}

/// A base pin in main that no `clone` lease accounts for.
// trace:TASK-2053 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct OrphanPin {
    /// `refs/aida/seats/<clone dir>`.
    pub(crate) pin: String,
    /// The commit the pin named when it was listed; release deletes the pin
    /// only while it still names this commit.
    pub(crate) oid: String,
    /// Where that clone would be.
    pub(crate) clone: PathBuf,
    /// The directory still exists: an unleased clone, kept for the operator
    /// (`aida worktree dismiss <path>`). A pin whose clone is gone is safe to
    /// release.
    pub(crate) clone_exists: bool,
}

/// The directory names of every clone a `clone` lease in `main` names.
// trace:TASK-2053 | ai:claude
fn leased_clone_names(main: &Path) -> Vec<std::ffi::OsString> {
    crate::list_leases(main)
        .into_iter()
        .filter(|lease| lease.tree_kind == TreeKind::Clone)
        .filter_map(|lease| lease.worktree_path.file_name().map(|n| n.to_os_string()))
        .collect()
}

/// Release an orphan pin whose clone is gone. Re-checks right before the
/// delete that the directory is still absent and that no clone lease names
/// it, then deletes the pin only while it still names the listed commit
/// (`update-ref -d <pin> <oid>`), so a pass racing a launch or a re-lease
/// never drops a live clone's pin. `Ok(false)`: the state changed; kept.
// trace:TASK-2053 | ai:claude
pub(crate) fn release_orphan_pin(main: &Path, orphan: &OrphanPin) -> Result<bool> {
    let name = orphan.pin.strip_prefix(PIN_PREFIX).unwrap_or_default();
    if name.is_empty()
        || std::fs::symlink_metadata(&orphan.clone).is_ok()
        || leased_clone_names(main)
            .iter()
            .any(|l| l.as_os_str() == name)
    {
        return Ok(false);
    }
    let mut cmd = git(main);
    cmd.args(["update-ref", "-d", &orphan.pin, &orphan.oid]);
    run(cmd, &format!("release {}", orphan.pin)).map(|_| true)
}

/// Every `refs/aida/seats/*` pin in `main` with no `clone` lease naming its
/// clone (signoff condition 4: reap enumerates orphan pins).
// trace:TASK-2053 | ai:claude
pub(crate) fn orphan_pins(main: &Path) -> Vec<OrphanPin> {
    let mut cmd = git(main);
    cmd.args([
        "for-each-ref",
        "--format=%(objectname) %(refname)",
        PIN_PREFIX,
    ]);
    let Ok(listing) = run(cmd, "list seat-clone pins") else {
        return Vec::new();
    };
    let leased = leased_clone_names(main);
    let parent = crate::worktree_gc::worktree_pool_config_worktree_parent(main);
    listing
        .lines()
        .filter_map(|line| {
            let (oid, pin) = line.split_once(' ')?;
            let name = pin.strip_prefix(PIN_PREFIX)?;
            if name.is_empty() || leased.iter().any(|l| l.as_os_str() == name) {
                return None;
            }
            let clone =
                aida_core::worktree_pool::worktree_placement_path(main, name, parent.as_deref());
            Some(OrphanPin {
                pin: pin.to_string(),
                oid: oid.to_string(),
                clone_exists: std::fs::symlink_metadata(&clone).is_ok(),
                clone,
            })
        })
        .collect()
}

#[cfg(test)]
#[path = "tests/bug_2169_seat_clone_tests.rs"]
mod tests;

#[cfg(test)]
pub(crate) use tests::{assert_primary_survives, cleanup_checkout, fixture as publication_fixture};

#[cfg(test)]
#[path = "tests/task_2053_seat_clone_lifecycle_tests.rs"]
mod lifecycle_tests;

#[cfg(test)]
#[path = "tests/task_3922_admission_followup_tests.rs"]
mod task_3922_tests;

#[cfg(test)]
#[path = "tests/bug_2169_contained_clone_bwrap_tests.rs"]
pub(crate) mod bwrap_tests;

#[cfg(test)]
#[path = "tests/task_2032_launcher_main_ratchet_tests.rs"]
mod launcher_main_ratchet_tests;

#[cfg(test)]
#[path = "tests/task_2053_s4_host_git_tests.rs"]
mod s4_host_git_tests;

#[cfg(test)]
#[path = "tests/task_2143_clone_git_ratchet_tests.rs"]
pub(crate) mod clone_git_ratchet_tests;

#[cfg(test)]
#[path = "tests/task_2053_s4b_seat_trees_tests.rs"]
mod s4b_seat_trees_tests;

#[cfg(test)]
#[path = "tests/bug_2223_orphan_seat_reentry_tests.rs"]
mod orphan_reentry_tests;

// trace:TASK-3870 | ai:claude
#[cfg(test)]
#[path = "tests/task_3870_fold_list_tests.rs"]
mod task_3870_fold_list_tests;

// trace:TASK-2823 | ai:claude
#[cfg(test)]
#[path = "tests/task_2823_lane_worktree_reentry_tests.rs"]
mod lane_worktree_reentry_tests;

// The queue-work launch rollback against a real setup; mounted here for the
// git fixture. trace:TASK-2807 | ai:claude
#[cfg(test)]
#[path = "tests/task_2807_pickup_launch_rollback_tests.rs"]
mod pickup_launch_rollback_tests;

#[cfg(test)]
#[path = "tests/bug_2970_claim_record_tests.rs"]
mod bug_2970_claim_record_tests;

// The lane disk deferral against a real setup and a git-canonical queue.
// trace:BUG-2684 | ai:claude
#[cfg(test)]
#[path = "tests/bug_2684_disk_deferral_tests.rs"]
mod disk_deferral_tests;

#[cfg(test)]
#[path = "tests/story_1843_c2_seat_clone_retention_tests.rs"]
mod retention_tests;

// trace:BUG-B6B1278890774EF993D2EBC327862470-031 | ai:claude
#[cfg(test)]
#[path = "tests/bug_031_seat_clone_mailbox_tests.rs"]
mod seat_clone_mailbox_tests;

// trace:BUG-HOME-038 | ai:claude
#[cfg(test)]
#[path = "tests/bug_home_038_seat_publish_tests.rs"]
pub(crate) mod seat_publish_tests;

// trace:BUG-2761 | ai:claude
#[cfg(test)]
#[path = "tests/bug_2761_ended_repair_tests.rs"]
mod bug_2761_ended_repair_tests;

// trace:BUG-2705 | ai:claude
#[cfg(test)]
#[path = "tests/bug_2705_seat_clone_leftover_tests.rs"]
mod bug_2705_seat_clone_leftover_tests;

// trace:BUG-2781 | ai:claude
#[cfg(test)]
#[path = "tests/bug_2781_lane_salvage_tests.rs"]
mod bug_2781_lane_salvage_tests;

// trace:STORY-B6B1278890774EF993D2EBC327862470-100 | ai:claude
#[cfg(test)]
#[path = "tests/story_b6b_100_seat_clone_handshake_tests.rs"]
mod seat_clone_handshake_tests;

#[cfg(test)]
#[path = "tests/bug_2455_force_claim_clone_tests.rs"]
mod bug_2455_force_claim_clone_tests;
// trace:BUG-2451 | ai:codex
#[cfg(test)]
#[path = "tests/bug_2451_pickup_entry_tests.rs"]
mod pickup_entry_tests;

// trace:BUG-2457 | ai:codex
#[cfg(test)]
#[path = "tests/bug_2457_review_repickup_tests.rs"]
mod review_repickup_tests;

// Rework fixtures must carry the same host ownership evidence as queue pickup.
// trace:BUG-2633 | ai:codex
#[cfg(test)]
pub(crate) fn record_test_publication_lease(main: &Path, tree: &Path, branch: &str) {
    let tree = tree.canonicalize().unwrap();
    if crate::list_leases(main).iter().any(|lease| {
        lease
            .worktree_path
            .canonicalize()
            .is_ok_and(|path| path == tree)
    }) {
        return;
    }
    let id = uuid::Uuid::new_v4().simple().to_string();
    let path = crate::lease_path(main, &id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, format!(
        "id = {id:?}\nscope = \"BUG-2633\"\nslug = \"bug-2633\"\nowner = \"test\"\nworktree_path = {}\nbranch = {}\nstarted_at = \"2026-11-16T00:00:00Z\"\nhostname = \"h\"\nrole = \"implementer\"\n",
        aida_core::toml_quote::toml_string(&tree.display().to_string()),
        aida_core::toml_quote::toml_string(branch),
    )).unwrap();
}
