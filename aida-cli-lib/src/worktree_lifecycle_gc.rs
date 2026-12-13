//! Host-side, dry-run-first lifecycle GC for linked worktrees and ended seat clones.
// trace:TASK-1222 | ai:codex
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

// trace:TASK-4324 | ai:claude — `aida gc` reads the scan's rows.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Candidate {
    pub(crate) path: PathBuf,
    clone: bool,
    branch: Option<String>,
    head: Option<String>,
    pub(crate) bytes: u64,
    pub(crate) bytes_complete: bool,
    pub(crate) eligible: bool,
    pub(crate) reason: String,
    removed: bool,
    /// `worktree`, `seat-clone`, `lane-overlay` or `seat-target`.
    // trace:BUG-2587 | ai:claude
    kind: &'static str,
    /// A kept merge-only seat: its unpushed automatic merge and source parent.
    // trace:BUG-2868 | ai:claude
    #[serde(skip_serializing_if = "Option::is_none")]
    merge: Option<[String; 2]>,
    #[serde(skip)]
    identity: Option<(u64, u64)>,
}

/// Bound Git commands and preserve diagnostics; an error is never a clean tree.
fn git(root: &Path, args: &[&str]) -> Result<String> {
    let out = git_output(root, args)?;
    anyhow::ensure!(out.status.success(), "{}", git_failure(args, &out));
    Ok(String::from_utf8(out.stdout)?.trim_end().to_owned())
}

fn git_output(root: &Path, args: &[&str]) -> Result<std::process::Output> {
    let mut cmd = aida_core::git_ops::host_git_command(root);
    cmd.args(args);
    crate::command_output_with_timeout(cmd, Duration::from_secs(10))
        .context("GC Git command timed out")
}

/// A quiet Git failure (`--quiet`, `--verify`) prints nothing: name the
/// command and its exit status, so the reason is never blank.
// trace:BUG-2587 | ai:claude
fn git_failure(args: &[&str], out: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&out.stderr);
    match stderr.trim() {
        "" => format!(
            "GC Git command failed: `git {}` ended with {} and no message",
            args.join(" "),
            out.status
        ),
        message => format!("GC Git command failed: {message}"),
    }
}

/// The checked-out local branch, or `None` on a detached HEAD.
// Full refs avoid Git's ambiguous short names when a tag shares the branch name.
// trace:TASK-1222.acfbfd06 | ai:codex
fn linked_branch(path: &Path) -> Result<Option<String>> {
    let args = ["symbolic-ref", "--quiet", "HEAD"];
    let out = git_output(path, &args)?;
    // `--quiet` reports a detached HEAD as exit 1 with no output at all. That
    // is a healthy checkout with no branch, not a Git failure.
    // trace:BUG-2587 | ai:claude
    if out.status.code() == Some(1) && out.stdout.is_empty() && out.stderr.is_empty() {
        return Ok(None);
    }
    anyhow::ensure!(out.status.success(), "{}", git_failure(&args, &out));
    Ok(Some(
        String::from_utf8(out.stdout)?
            .trim_end()
            .strip_prefix("refs/heads/")
            .context("linked checkout does not name a local branch")?
            .to_owned(),
    ))
}

/// Commits `remote` advertises as branch tips and PR / merge-request heads.
/// One listing; nothing is fetched.
// trace:BUG-2587 | ai:claude
fn remote_heads(main: &Path, remote: &str) -> Result<Vec<String>> {
    use aida_core::git_ops::RemoteCredentialsExt as _;
    let mut cmd = aida_core::git_ops::host_git_command(main);
    cmd.args([
        "ls-remote",
        remote,
        "refs/heads/*",
        "refs/pull/*/head",
        "refs/merge-requests/*/head",
    ])
    .env("GIT_TERMINAL_PROMPT", "0")
    .stdin(std::process::Stdio::null())
    .remote_credentials(main, remote);
    let out = crate::command_output_with_timeout(cmd, Duration::from_secs(30))
        .context("remote branch and PR head listing timed out")?;
    anyhow::ensure!(
        out.status.success(),
        "remote branch and PR heads unknown: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8(out.stdout)?
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|oid| matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_owned)
        .collect())
}

/// Whether `head` is reachable from one of `heads`. A listed commit this
/// repository does not hold proves nothing and is ignored.
// trace:BUG-2587 | ai:claude
fn reachable_from(main: &Path, head: &str, heads: &[String]) -> Result<bool> {
    use std::io::{Seek, Write};
    if heads.is_empty() {
        return Ok(false);
    }
    let mut input = tempfile::tempfile()?;
    for oid in heads {
        writeln!(input, "^{oid}")?;
    }
    input.rewind()?;
    let args = ["rev-list", "--count", "--ignore-missing", head, "--stdin"];
    let mut cmd = aida_core::git_ops::host_git_command(main);
    cmd.args(args).stdin(input);
    let out = crate::command_output_with_timeout(cmd, Duration::from_secs(30))
        .context("GC Git command timed out")?;
    anyhow::ensure!(out.status.success(), "{}", git_failure(&args, &out));
    Ok(String::from_utf8(out.stdout)?.trim() == "0")
}

/// The remote the default branch ref names (`origin/main` -> `origin`).
fn default_remote(default: &str) -> &str {
    default
        .split_once('/')
        .map_or("origin", |(remote, _)| remote)
}

/// Logical bytes, without following symlinks (including a symlinked root),
/// and whether every directory could be read.
fn bytes(path: &Path) -> Result<(u64, bool)> {
    bytes_until(path, Instant::now() + Duration::from_secs(5))
}

// Bound large build-directory walks as well as the outer inventory scan.
fn bytes_until(path: &Path, deadline: Instant) -> Result<(u64, bool)> {
    anyhow::ensure!(
        Instant::now() < deadline,
        "byte estimate budget exhausted; retained"
    );
    let meta = std::fs::symlink_metadata(path)?;
    if meta.is_symlink() {
        return Ok((0, true));
    }
    if !meta.is_dir() {
        return Ok((meta.len(), true));
    }
    let (mut total, mut complete) = (0u64, true);
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        // An unreadable directory counts its own entry, keeps the bytes beside
        // it, and leaves the size incomplete unless it is an empty scratch.
        // trace:BUG-2587 | ai:claude
        // trace:TASK-3793 | ai:claude
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return Ok((meta.len(), overlay_scratch(path, &meta)))
        }
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let (bytes, done) = bytes_until(&entry?.path(), deadline)?;
        total = total.saturating_add(bytes);
        complete &= done;
    }
    Ok((total, complete))
}

/// A lane overlay's kernel scratch directory,
/// `target/lane-overlay/<id>/work/work`: mode 000 and empty.
// trace:TASK-3793 | ai:claude
fn overlay_scratch(path: &Path, meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    let names: Vec<_> = path.iter().rev().take(5).collect();
    names.len() == 5
        && names[..2] == ["work", "work"]
        && names[3..] == [LANE_OVERLAY, "target"]
        && meta.mode() & 0o7777 == 0
        && empty_dir_links(meta.nlink(), meta.len())
}

/// Two links: no subdirectory (ext4, xfs). Btrfs keeps one link per
/// directory and sizes it by its entry names, so only size 0 is empty.
// trace:TASK-3793 | ai:claude
fn empty_dir_links(nlink: u64, len: u64) -> bool {
    nlink == 2 || (nlink == 1 && len == 0)
}

// Runtime noise is shared with seat probes; tracked changes always retain work.
// trace:TASK-1222 | ai:codex
fn linked_clean(path: &Path) -> Result<bool> {
    let status = git(
        path,
        &[
            "status",
            "--porcelain=v2",
            "--untracked-files=all",
            "--ignore-submodules=none",
            "-z",
        ],
    )?;
    for entry in status.split('\0').filter(|s| !s.is_empty()) {
        if !crate::seat_clone::is_runtime_noise_entry(path, entry) {
            return Ok(false);
        }
    }
    let ignored = git(
        path,
        &[
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "-z",
        ],
    )?;
    Ok(ignored
        .split('\0')
        .filter(|s| !s.is_empty())
        .all(|entry| crate::seat_clone::is_runtime_noise_entry(path, &format!("? {entry}"))))
}

fn same_path(a: &Path, b: &Path) -> bool {
    a.canonicalize().unwrap_or_else(|_| a.to_owned())
        == b.canonicalize().unwrap_or_else(|_| b.to_owned())
}

/// An ended lease is absent, not merely old or attached to an exited process.
/// Require explicit session retirement; GC never releases someone else's lease.
fn ownership_clear(main: &Path, path: &Path, branch: Option<&str>) -> Result<()> {
    // Pool reservations survive session retirement; unreadable inventory retains work.
    // trace:TASK-1222 | ai:codex
    let directory = aida_core::worktree_pool::pool_dir(main);
    match std::fs::symlink_metadata(&directory) {
        Ok(meta) => anyhow::ensure!(
            meta.is_dir() && !meta.is_symlink(),
            "unreadable worktree pool directory"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("unreadable worktree pool directory"),
    }
    let registry = directory.join("pool.json");
    match std::fs::symlink_metadata(&registry) {
        Ok(_) => {
            let body = aida_core::seat_clone_detect::read_regular_file(&registry)
                .context("unreadable worktree pool registry")?;
            let pool: aida_core::worktree_pool::Pool =
                serde_json::from_str(&body).context("invalid worktree pool registry")?;
            anyhow::ensure!(
                !pool.entries.iter().any(|entry| same_path(&entry.path, path)
                    && (entry.leased
                        || entry.destroying
                        || entry.retiring.is_some()
                        || aida_core::worktree_pool::owner_is_live(entry))),
                "worktree pool reservation or owner still exists"
            );
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("unreadable worktree pool registry"),
    }
    let leases = crate::leases::list_leases_strict_all(main).map_err(anyhow::Error::msg)?;
    anyhow::ensure!(
        !leases.iter().any(|l| same_path(&l.worktree_path, path)
            || branch.is_some_and(|branch| l.branch == branch)),
        "session lease still exists; end/reap the session first"
    );
    let entries = session_ownership_entries(main)?;
    for entry in entries.into_iter().flatten() {
        let entry = entry?;
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with(crate::worktree_lock::LOCK_ONLY_PREFIX)
        {
            continue;
        }
        let body = aida_core::seat_clone_detect::read_regular_file(&entry.path())
            .context("unreadable worktree lock")?;
        let lock = crate::worktree_lock::parse_lock_only_entry(&body)?;
        anyhow::ensure!(
            !same_path(Path::new(&lock.worktree_path), path),
            "operator worktree lock exists"
        );
    }
    Ok(())
}

// Share strict directory evidence with the build-output report.
// trace:BUG-2587 | ai:codex
fn session_ownership_entries(main: &Path) -> Result<Option<std::fs::ReadDir>> {
    let dir = aida_core::liveness::leases_dir(main);
    // exists() also returns false on permission errors and dangling links.
    // Only an actually absent directory proves the lock inventory empty.
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && matches!(std::fs::symlink_metadata(&dir), Err(missing)
                if missing.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(None)
        }
        Err(error) => return Err(error).context("unreadable session ownership directory"),
    };
    Ok(Some(entries))
}

fn inspect(
    main: &Path,
    invoking: &Path,
    path: &Path,
    is_clone: bool,
    default: &str,
    heads: &mut impl FnMut(&Path, &str) -> Result<Vec<String>>,
) -> Candidate {
    let mut row = inspect_full(
        main,
        path,
        is_clone,
        default,
        &mut crate::forge::observe_gc_branch_closed,
        heads,
    );
    protect_invoking(&mut row, invoking);
    row
}

/// One remote listing serves a whole scan; removal rereads it.
// trace:BUG-2587 | ai:claude
fn memoized_heads() -> impl FnMut(&Path, &str) -> Result<Vec<String>> {
    let mut memo: Option<std::result::Result<Vec<String>, String>> = None;
    move |main: &Path, remote: &str| {
        memo.get_or_insert_with(|| remote_heads(main, remote).map_err(|error| format!("{error:#}")))
            .clone()
            .map_err(anyhow::Error::msg)
    }
}

/// Whether `path` is the AIDA store worktree, whatever it has checked out.
/// A detached HEAD has no `aida-store` branch for the branch guard to see, so
/// the store is recognized by where and what it is: the attached
/// `.aida-store` directory, the store the project configuration resolves to,
/// or a tree with the store layout.
// trace:BUG-2587 | ai:claude
fn store_worktree(main: &Path, path: &Path) -> bool {
    aida_core::git_ops::is_store_tree(path)
        || same_path(&main.join(".aida-store"), path)
        || aida_core::store_locate::detect_distributed_store_from(main)
            .is_some_and(|store| same_path(&store, path))
}

/// Trees that are never eligible, on a branch or detached: the primary
/// checkout (and anything containing it) and the store worktree.
// trace:BUG-2587 | ai:claude
fn protected_identity(main: &Path, path: &Path, is_clone: bool) -> Result<()> {
    anyhow::ensure!(
        !same_path(main, path) && !main.starts_with(path),
        "protected main checkout"
    );
    anyhow::ensure!(!store_worktree(main, path), "protected store worktree");
    // A linked worktree's `.git` is a pointer file. A directory there is a
    // repository of its own, which this path must never tear down.
    if !is_clone {
        let dot_git = std::fs::symlink_metadata(path.join(".git"))
            .context("unreadable worktree .git pointer")?;
        anyhow::ensure!(
            dot_git.is_file(),
            "protected primary checkout: not a linked worktree"
        );
    }
    Ok(())
}

// The holder guard exempts this process; explicitly retain its checkout.
// trace:TASK-1222 | ai:codex
fn protect_invoking(row: &mut Candidate, invoking: &Path) {
    if same_path(&row.path, invoking) || invoking.starts_with(&row.path) {
        row.eligible = false;
        row.reason = "protected invoking checkout".into();
    }
}

fn inspect_with(
    main: &Path,
    path: &Path,
    is_clone: bool,
    default: &str,
    closed: &mut impl FnMut(&Path, &str, &str) -> crate::forge_observed::Observed<bool>,
) -> Candidate {
    inspect_full(main, path, is_clone, default, closed, &mut remote_heads)
}

fn inspect_full(
    main: &Path,
    path: &Path,
    is_clone: bool,
    default: &str,
    closed: &mut impl FnMut(&Path, &str, &str) -> crate::forge_observed::Observed<bool>,
    heads: &mut impl FnMut(&Path, &str) -> Result<Vec<String>>,
) -> Candidate {
    let mut row = Candidate {
        path: path.to_owned(),
        clone: is_clone,
        branch: None,
        head: None,
        bytes: 0,
        bytes_complete: true,
        eligible: false,
        reason: String::new(),
        removed: false,
        kind: if is_clone { "seat-clone" } else { "worktree" },
        merge: None,
        identity: None,
    };
    let result = (|| -> Result<()> {
        row.identity = Some(crate::seat_clone::dir_identity(path)?);
        // Identity first: no branch, HEAD or remote evidence is read for a
        // tree that is protected by what it is.
        // trace:BUG-2587 | ai:claude
        protected_identity(main, path, is_clone)?;
        if is_clone {
            anyhow::ensure!(
                crate::seat_clone::is_seat_clone_location(main, path),
                "outside this project's seat parent"
            );
            anyhow::ensure!(
                aida_core::seat_clone_detect::seat_clone_root(path).as_deref() == Some(path),
                "not a recognized seat clone"
            );
            // A shared seat parent can contain several projects. Require this
            // host's base pin plus matching marker and object-store binding.
            let body = aida_core::seat_clone_detect::read_regular_file(
                &path.join(aida_core::seat_clone_detect::MARKER_RELATIVE),
            )
            .context("unreadable seat marker")?;
            let marker: crate::seat_clone::SeatCloneMarker = toml::from_str(&body)?;
            anyhow::ensure!(
                same_path(&marker.main, main),
                "seat belongs to another project"
            );
            let pin =
                crate::seat_clone::pinned_base(main, path).context("missing host seat pin")?;
            anyhow::ensure!(
                pin == marker.base_sha,
                "host seat pin does not match marker"
            );
            let alternates = aida_core::seat_clone_detect::read_regular_file(
                &path.join(".git/objects/info/alternates"),
            )
            .context("unreadable seat alternates")?;
            anyhow::ensure!(
                alternates.lines().count() == 1
                    && same_path(Path::new(alternates.trim()), &main.join(".git/objects")),
                "seat object store does not match host"
            );
            row.branch = crate::seat_clone::checked_out_branch(path);
        } else {
            row.branch = linked_branch(path)?;
        }
        // A linked worktree on a detached HEAD has no branch to prove merged
        // or to delete; its commit alone decides. A seat clone always has one.
        // trace:BUG-2587 | ai:claude
        let branch = row.branch.clone();
        if is_clone || branch.is_some() {
            let branch = branch.as_deref().context("detached or unreadable branch")?;
            anyhow::ensure!(
                !["main", "master", "aida-store"].contains(&branch)
                    && branch != default.trim_start_matches("origin/"),
                "protected branch"
            );
        }
        ownership_clear(main, path, branch.as_deref())?;
        // Git worktree locks live in its administrative gitdir.
        if !is_clone {
            let dir = git(path, &["rev-parse", "--absolute-git-dir"])?;
            anyhow::ensure!(
                !Path::new(&dir).join("locked").try_exists()?,
                "Git worktree lock exists"
            );
            anyhow::ensure!(linked_clean(path)?, "uncommitted work");
            anyhow::ensure!(
                !path.join(".gitmodules").try_exists()?
                    || (crate::seat_clone::is_empty_gitmodules_placeholder(path)
                        && git(path, &["ls-files", "--", ".gitmodules"])?.is_empty()),
                "submodules require operator inspection"
            );
            row.head = Some(git(path, &["rev-parse", "HEAD^{commit}"])?);
        } else {
            match crate::seat_clone::probe(main, path) {
                crate::seat_clone::Probe::Known(facts) => {
                    anyhow::ensure!(facts.dirty.is_empty(), "uncommitted work in seat clone");
                    anyhow::ensure!(
                        facts.branch == row.branch,
                        "seat branch changed during inspection"
                    );
                    row.head = facts.head;
                }
                crate::seat_clone::Probe::Unknown(why)
                | crate::seat_clone::Probe::HasSubmodules(why) => {
                    bail!("seat inspection refused: {why}")
                }
            }
            let branch = branch.as_deref().unwrap_or_default();
            let missing = crate::seat_clone::origin_missing_commits(main, path, branch)?;
            if missing == 1 {
                let merge = merge_candidate(main, path, branch, row.head.as_deref());
                row.merge = Some(merge.context("seat clone has commits missing from origin")?);
            }
            anyhow::ensure!(
                missing == 0 || row.merge.is_some(),
                "seat clone has commits missing from origin"
            );
        }
        // A merge-only seat's PR is proven at the merge's source parent.
        // trace:BUG-2868 | ai:claude
        let head = match &row.merge {
            Some([_, source]) => source.as_str(),
            None => row.head.as_deref().context("missing HEAD")?,
        };
        // Linked ancestry needs no network. Squashes/closed PRs require the
        // forge's exact head, never just a reused branch name.
        let ancestor = !is_clone
            && git(
                main,
                &["rev-list", "--count", &format!("{default}..{head}")],
            )? == "0";
        if let (false, Some(branch)) = (ancestor, branch.as_deref()) {
            match closed(main, branch, head) {
                crate::forge_observed::Observed::Known(true) => {}
                crate::forge_observed::Observed::Known(false) => {
                    bail!("PR is open, absent, or has a different head")
                }
                crate::forge_observed::Observed::Pending(why)
                | crate::forge_observed::Observed::Transient(why) => {
                    bail!("PR state unknown: {why}")
                }
            }
        } else if !ancestor {
            // Detached: the commit must already be on the remote, under a
            // branch tip or a PR head, so removing the tree loses nothing.
            // trace:BUG-2587 | ai:claude
            let heads = heads(main, default_remote(default))?;
            anyhow::ensure!(
                reachable_from(main, head, &heads)?,
                "detached HEAD: no branch to prove merged, and its commit is on neither \
                 the default branch nor a remote branch or PR head"
            );
        }
        aida_core::worktree_holders::check_worktree_removal(path)?;
        if let Some([merge, source]) = &row.merge {
            check_overlay_mounts(&test_proc::root(), path)?;
            // Removal (lock, salvage, re-proof on the salvaged objects) is
            // not enabled: the proven seat is reported and kept.
            // trace:BUG-2868 | ai:claude
            bail!(
                "kept: merge-only GC not enabled; only the clean automatic merge is unpushed \
                 (merge {merge}, source {source}){}; salvage none",
                note_disagrees(main, path, merge)
            );
        }
        estimate_bytes(&mut row, bytes(path));
        row.reason = match (branch.is_some(), ancestor) {
            (true, true) => "branch merged into default branch",
            (true, false) => "matching PR merged or closed",
            (false, true) => "detached HEAD is on the default branch",
            (false, false) => "detached HEAD is on a remote branch or PR head",
        }
        .into();
        row.eligible = true;
        Ok(())
    })();
    if let Err(error) = result {
        row.reason = format!("{error:#}");
        // A kept tree still reports its size; a short walk, never a veto.
        // trace:BUG-2587 | ai:claude
        if row.identity.is_some() {
            let size = bytes_until(path, Instant::now() + Duration::from_secs(2));
            estimate_bytes(&mut row, size);
        }
    }
    row
}

/// The merge and source parent of a seat whose one commit origin lacks is a
/// clean automatic merge: GitHub origin, the sandboxed proof against a fresh
/// read of origin's branches, and the merge absent from main's objects.
// trace:BUG-2868 | ai:claude
fn merge_candidate(
    main: &Path,
    path: &Path,
    branch: &str,
    head: Option<&str>,
) -> Result<[String; 2]> {
    let url = git(main, &["config", "--get", "remote.origin.url"])?;
    anyhow::ensure!(
        url.starts_with("https://github.com/"),
        "origin is not an https://github.com/ repository"
    );
    // GC only: linked-worktree metadata, even an empty directory, refuses;
    // session end's shared proof stays as on main. trace:BUG-2868 | ai:claude
    anyhow::ensure!(
        std::fs::symlink_metadata(path.join(".git/worktrees")).is_err(),
        "the seat has linked-worktree metadata"
    );
    let heads = crate::seat_clone::fresh_origin_heads(main)?;
    let (ids, missing) = crate::seat_clone::merge_only_proof(main, path, branch, &heads)
        .context("the one unpushed commit is not a proven clean automatic merge")?;
    let [merge, _, source, ..] = ids;
    anyhow::ensure!(
        missing == [merge.clone()] && head == Some(merge.as_str()),
        "the merge is not the one commit origin lacks"
    );
    let local = git_output(main, &["cat-file", "-e", &merge])?;
    anyhow::ensure!(
        local.status.code() == Some(1) && local.stderr.is_empty(),
        "the merge is in main's object store"
    );
    Ok([merge, source])
}

/// The session-end note is only a hint: a different recorded merge is reported.
/// Read bounded, never through a symlink and never blocking on a FIFO; an
/// unreadable note keeps the ordinary report.
// trace:BUG-2868 | ai:claude
fn note_disagrees(main: &Path, path: &Path, merge: &str) -> &'static str {
    let note = path.file_name().map(|name| {
        main.join(".aida/salvage")
            .join(name)
            .join("merge-only-note.toml")
    });
    let recorded = note
        .and_then(|note| aida_core::seat_clone_detect::read_regular_file(&note))
        .and_then(|body| toml::from_str::<toml::Table>(&body).ok())
        .and_then(|note| note.get("merge")?.as_str().map(str::to_owned));
    match recorded {
        Some(recorded) if recorded != merge => "; note disagrees",
        _ => "",
    }
}

// Accounting is informational: incomplete walks must never veto safe cleanup.
// trace:TASK-1222 | ai:codex
fn estimate_bytes(row: &mut Candidate, estimate: Result<(u64, bool)>) {
    match estimate {
        Ok((size, complete)) => {
            row.bytes = row.bytes.saturating_add(size);
            row.bytes_complete &= complete;
        }
        Err(_) => row.bytes_complete = false,
    }
}

fn inventory(main: &Path) -> Result<Vec<(PathBuf, bool)>> {
    // Read the actual registration list; a failed listing must not mean empty.
    let raw = git(main, &["worktree", "list", "--porcelain"])?;
    let mut paths: Vec<_> = crate::worktree_reclaim::parse_worktree_entries(&raw)
        .into_iter()
        // The store is never a candidate, by branch or, detached, by identity.
        // trace:BUG-2587 | ai:claude
        .filter(|w| {
            !same_path(main, &w.path)
                && w.branch.as_deref() != Some("aida-store")
                && !store_worktree(main, &w.path)
        })
        .map(|w| (w.path, false))
        .collect();
    let parent = seat_parent(main)?;
    if parent.try_exists()? {
        for entry in std::fs::read_dir(&parent)? {
            let entry = entry?;
            let name = entry.file_name();
            if !name
                .to_str()
                .is_some_and(|name| name.starts_with("aida-seat-"))
                || !entry.file_type()?.is_dir()
            {
                continue;
            }
            let path = entry.path();
            if !paths.iter().any(|(p, _)| same_path(p, &path)) {
                paths.push((path, true));
            }
        }
    }
    paths.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(paths)
}

/// The directory this project's seat clones and placed worktrees live in.
fn seat_parent(main: &Path) -> Result<PathBuf> {
    let configured = crate::worktree_gc::worktree_pool_config_worktree_parent(main);
    let sample = aida_core::worktree_pool::worktree_placement_path(
        main,
        "aida-seat-placeholder",
        configured.as_deref(),
    );
    Ok(sample.parent().context("no seat parent")?.to_owned())
}

/// Preserve the fast session-end and lane-preparation cleanup behavior.
/// Lifecycle GC separately checks ownership of orphan overlays.
// trace:BUG-2651 | ai:codex
pub(crate) fn overlays_retained_for_salvage(main: &Path) -> Result<bool> {
    let mut clones = Vec::new();
    for entry in std::fs::read_dir(seat_parent(main)?)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with("aida-seat-")
        {
            clones.push(entry.path());
        }
    }
    if clones.is_empty() {
        return Ok(false);
    }
    let leases = crate::leases::list_leases_strict_all(main).map_err(anyhow::Error::msg)?;
    Ok(clones
        .iter()
        .any(|path| !leases.iter().any(|lease| lease.worktree_path == *path)))
}

// Per-seat build output under the main checkout's `target/`. A lane's overlay
// (`lane-overlay/<session id>`) outlives its session, and a seat's target
// (`worktrees/<checkout name>`) outlives a checkout removed by other means.
// trace:BUG-2587 | ai:claude
const LANE_OVERLAY: &str = "lane-overlay";
const SEAT_TARGET: &str = "seat-target";
/// A directory this young may belong to a session that is still starting.
const TARGET_GRACE: Duration = Duration::from_secs(600);
/// A lane overlay whose name is no session ID has no owner GC can check, so
/// it is kept this long after its last change. Overlays of provably ended
/// sessions need no age. Internal, not a user setting.
// trace:BUG-2684 | ai:claude
const UNKNOWN_OWNER_GRACE: Duration = Duration::from_secs(6 * 60 * 60);

/// Check direct mounts, lane overlays mounted at a separate seat target, and
/// bind mounts whose source lies inside the candidate, in every visible mount
/// namespace.
// trace:BUG-2684 | ai:codex
// trace:BUG-2684 | ai:claude
pub(crate) fn check_overlay_mounts(proc_root: &Path, path: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    let path = path.canonicalize()?;
    let mut inspected = std::collections::BTreeSet::new();
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let own_mounts = parse_mountinfo(&std::fs::read(proc_root.join("self/mountinfo"))?)?;
    anyhow::ensure!(!own_mounts.is_empty(), "empty mount inventory");
    // A bind mount names its source by device and path inside that
    // filesystem, not by the path this process sees. Without that
    // attribution, a bind of the candidate cannot be ruled out.
    let source = mount_source(&own_mounts, &path)?;
    let check = |mounts: &[MountEntry]| -> Result<()> {
        anyhow::ensure!(
            !overlay_in_mountinfo(mounts, &path, &source),
            "overlay is mounted or backs a mount; retained"
        );
        Ok(())
    };
    check(&own_mounts)?;
    for entry in std::fs::read_dir(proc_root)? {
        let entry = entry?;
        if !entry
            .file_name()
            .as_encoded_bytes()
            .iter()
            .all(u8::is_ascii_digit)
        {
            continue;
        }
        let process = entry.path();
        // mountinfo is relative to the process root. Reuse inventories only
        // when both the mount namespace and process root match.
        let key = std::fs::metadata(process.join("ns/mnt")).and_then(|ns| {
            std::fs::metadata(process.join("root")).map(|root| (ns.ino(), root.dev(), root.ino()))
        });
        if key.as_ref().is_ok_and(|key| inspected.contains(key)) {
            continue;
        }
        let info = test_proc::mountinfo_of(&process);
        // Opening mountinfo returns EINVAL if the task has no mount
        // namespace (for example an exiting task or a kernel thread).
        let mut file = match std::fs::File::open(&info) {
            Ok(file) => file,
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    || matches!(error.raw_os_error(), Some(libc::EINVAL | libc::ESRCH))
                    || (error.kind() == std::io::ErrorKind::PermissionDenied
                        && entry.metadata().is_ok_and(|meta| meta.uid() != uid)) =>
            {
                continue
            }
            Err(error) => return Err(error).with_context(|| format!("opening {}", info.display())),
        };
        let mut mounts = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut mounts)
            .with_context(|| format!("reading {}", info.display()))?;
        // The kernel can omit all entries for a process rooted below every
        // visible mountpoint.
        parse_mountinfo(&mounts)
            .and_then(|mounts| check(&mounts))
            .with_context(|| format!("checking {}", info.display()))?;
        inspected.extend(key);
    }
    Ok(())
}

/// The proc root ownership checks read: `/proc`, or in a test a view of it.
// trace:BUG-2684 | ai:claude
pub(crate) mod test_proc {
    use std::path::PathBuf;

    #[cfg(test)]
    thread_local! {
        static VIEW: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    }

    pub(crate) fn root() -> PathBuf {
        #[cfg(test)]
        if let Some(view) = VIEW.with(|v| v.borrow().clone()) {
            return view;
        }
        PathBuf::from("/proc")
    }

    /// The mountinfo of `process`; a test view may supply it as
    /// `<pid>.mountinfo` beside the link to a real process.
    // trace:TASK-3793 | ai:claude
    pub(super) fn mountinfo_of(process: &std::path::Path) -> PathBuf {
        #[cfg(test)]
        if let Some(supplied) = Some(process.with_extension("mountinfo")).filter(|p| p.exists()) {
            return supplied;
        }
        process.join("mountinfo")
    }

    /// A test's proc view, in force until dropped. The cache-removal scan
    /// rightly keeps everything when it cannot read a process, so a test that
    /// expects a removal must not see processes it did not start.
    // trace:BUG-2934 | ai:claude
    #[cfg(test)]
    pub(crate) struct View {
        _dir: tempfile::TempDir,
    }

    #[cfg(test)]
    impl Drop for View {
        fn drop(&mut self) {
            VIEW.with(|v| *v.borrow_mut() = None);
        }
    }

    /// A test's proc view holding only this process and `child`, so the
    /// ownership scan cannot be perturbed by unrelated host processes
    /// starting or exiting between scans.
    // trace:TASK-3821 | ai:claude
    #[cfg(test)]
    #[cfg(target_os = "linux")]
    pub(crate) fn fixture_processes(child: Option<u32>) -> View {
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/proc/self", dir.path().join("self")).unwrap();
        for pid in std::iter::once(std::process::id()).chain(child) {
            let name = pid.to_string();
            std::os::unix::fs::symlink(PathBuf::from("/proc").join(&name), dir.path().join(&name))
                .unwrap();
        }
        VIEW.with(|v| *v.borrow_mut() = Some(dir.path().to_path_buf()));
        View { _dir: dir }
    }

    /// A proc view holding only `self/mountinfo` with `mounts`.
    // trace:BUG-2868 | ai:claude
    #[cfg(test)]
    pub(crate) fn mountinfo(mounts: &str) -> View {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("self")).unwrap();
        std::fs::write(dir.path().join("self/mountinfo"), mounts).unwrap();
        VIEW.with(|v| *v.borrow_mut() = Some(dir.path().to_path_buf()));
        View { _dir: dir }
    }

    /// Off Linux there is no `/proc` to filter.
    #[cfg(all(test, not(target_os = "linux")))]
    pub(crate) fn fixture_processes(_child: Option<u32>) -> View {
        View {
            _dir: tempfile::tempdir().unwrap(),
        }
    }
}

// trace:TASK-3793 | ai:claude
#[cfg(target_os = "linux")]
#[path = "worktree_lifecycle_gc_layers.rs"]
mod layers;
#[cfg(not(target_os = "linux"))]
mod layers {
    use std::path::Path;
    pub(super) fn prove_disjoint(_: &Path, _: &Path, _: &[(u32, String)]) -> anyhow::Result<()> {
        anyhow::bail!("no layer proof on this system")
    }
}

/// One decoded `/proc/<pid>/mountinfo` line.
#[derive(PartialEq)] // trace:TASK-3793 | ai:claude
struct MountEntry {
    /// The mount ID, matched against `statx(STATX_MNT_ID)`; `None` if unparsable.
    // trace:TASK-3793 | ai:claude
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    id: Option<u64>,
    /// `major:minor` of the mounted filesystem.
    dev: Vec<u8>,
    /// The mount's root inside that filesystem (a bind mount's source).
    root: PathBuf,
    mountpoint: PathBuf,
    fs: Vec<u8>,
    options: Vec<u8>,
}

// mountinfo encodes path whitespace and backslashes as octal escapes.
fn decode_mount_path(field: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;

    let mut decoded = Vec::with_capacity(field.len());
    let mut rest = field;
    while let Some((&byte, tail)) = rest.split_first() {
        match tail {
            [a @ b'0'..=b'3', b @ b'0'..=b'7', c @ b'0'..=b'7', tail @ ..] if byte == b'\\' => {
                decoded.push((a - b'0') * 64 + (b - b'0') * 8 + (c - b'0'));
                rest = tail;
            }
            _ => {
                decoded.push(byte);
                rest = tail;
            }
        }
    }
    PathBuf::from(std::ffi::OsStr::from_bytes(&decoded))
}

fn parse_mountinfo(mounts: &[u8]) -> Result<Vec<MountEntry>> {
    let mut entries = Vec::new();
    for line in mounts
        .split(|&b| b == b'\n')
        .filter(|line| !line.is_empty())
    {
        let mut fields = line.split(|&b| b == b' ');
        let id = fields
            .next()
            .and_then(|f| std::str::from_utf8(f).ok()?.parse().ok());
        let dev = fields.nth(1).context("missing device in mountinfo")?;
        let root = fields.next().context("missing mount root in mountinfo")?;
        let mountpoint = fields.next().context("missing mount point in mountinfo")?;
        let separator = fields.find(|field| *field == b"-");
        anyhow::ensure!(separator.is_some(), "missing separator in mountinfo");
        let fs = fields
            .next()
            .context("missing filesystem type in mountinfo")?;
        let options = fields
            .nth(1)
            .context("missing super options in mountinfo")?;
        entries.push(MountEntry {
            id,
            dev: dev.to_vec(),
            root: decode_mount_path(root),
            mountpoint: decode_mount_path(mountpoint),
            fs: fs.to_vec(),
            options: options.to_vec(),
        });
    }
    Ok(entries)
}

/// The candidate as a bind mount would name it: the device of the mount it
/// resolves through (the last, topmost, of the longest matching mountpoints)
/// and its path inside that filesystem.
// trace:BUG-2684 | ai:claude
fn mount_source(mounts: &[MountEntry], path: &Path) -> Result<(Vec<u8>, PathBuf)> {
    let mut best: Option<&MountEntry> = None;
    for mount in mounts.iter().filter(|m| path.starts_with(&m.mountpoint)) {
        if best.is_none_or(|b| {
            mount.mountpoint.components().count() >= b.mountpoint.components().count()
        }) {
            best = Some(mount);
        }
    }
    let mount = best.with_context(|| {
        format!(
            "cannot attribute {} to a mount, so bind mounts of it are unverified; retained",
            path.display()
        )
    })?;
    let inner = path.strip_prefix(&mount.mountpoint)?;
    Ok((mount.dev.clone(), mount.root.join(inner)))
}

fn overlay_in_mountinfo(mounts: &[MountEntry], path: &Path, source: &(Vec<u8>, PathBuf)) -> bool {
    mounts.iter().any(|mount| {
        mount.mountpoint.starts_with(path)
            // A bind mount of the candidate or anything inside it, wherever
            // it is mounted and whatever the filesystem type.
            || (mount.dev == source.0 && mount.root.starts_with(&source.1))
            || (mount.fs == b"overlay"
                && mount.options.split(|&b| b == b',').any(|option| {
                    option
                        .strip_prefix(b"upperdir=")
                        .or_else(|| option.strip_prefix(b"workdir="))
                        .is_some_and(|dir| decode_mount_path(dir).starts_with(path))
                }))
    })
}

struct TargetOwners {
    sessions: PathBuf,
    lease_ids: Vec<String>,
    checkout_names: std::collections::BTreeSet<std::ffi::OsString>,
    seat_parent: PathBuf,
}

// Unreadable leases or registrations are an error, never an empty owner list.
fn target_owners(main: &Path) -> Result<TargetOwners> {
    for entry in session_ownership_entries(main)?.into_iter().flatten() {
        entry.context("unreadable session ownership entry")?;
    }
    let leases = crate::leases::list_leases_strict_all(main).map_err(anyhow::Error::msg)?;
    let registered = git(main, &["worktree", "list", "--porcelain"])?;
    let mut checkout_names: std::collections::BTreeSet<_> =
        crate::worktree_reclaim::parse_worktree_entries(&registered)
            .iter()
            .filter_map(|w| w.path.file_name().map(ToOwned::to_owned))
            .collect();
    checkout_names.extend(
        leases
            .iter()
            .filter_map(|l| l.worktree_path.file_name().map(ToOwned::to_owned)),
    );
    Ok(TargetOwners {
        sessions: aida_core::liveness::leases_dir(main),
        lease_ids: leases.into_iter().map(|l| l.id).collect(),
        checkout_names,
        seat_parent: seat_parent(main)?,
    })
}

// exists() is also false on a permission error; only NotFound proves absence.
fn absent(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error).with_context(|| format!("unreadable {}", path.display())),
    }
}

/// `Ok(None)`: the owning session or checkout still exists. `Ok(Some(why))`:
/// the owner is gone and the directory may be removed. `Err`: the owner is
/// gone, but something else retains the directory.
fn target_verdict(
    kind: &str,
    path: &Path,
    owners: &TargetOwners,
    grace: Duration,
) -> Result<Option<(bool, String)>> {
    let name = path.file_name().context("unnamed build directory")?;
    let why = if kind == LANE_OVERLAY {
        // An overlay named for a session is owned by that session's lease. A
        // name that is no session ID leaves ownership undetermined, so the
        // overlay is kept for `grace` after its last change.
        // trace:BUG-2684 | ai:claude
        let lease_path = match name.to_str().filter(|id| crate::lane_job::valid_id(id)) {
            Some(id) => {
                let lease_path = owners.sessions.join(format!("{id}.toml"));
                if owners.lease_ids.iter().any(|lease| lease == id) || !absent(&lease_path)? {
                    return Ok(None);
                }
                Some(lease_path)
            }
            None => {
                if let Some(retained) = too_young(path, grace, "owner unknown; ")? {
                    return Ok(Some((false, retained)));
                }
                None
            }
        };
        let proc_root = test_proc::root();
        // trace:TASK-3793 | ai:claude
        use aida_core::worktree_holders::{check_cache_removal_in, uninspectable_reason};
        let skipped = check_cache_removal_in(&proc_root, path, std::process::id())?;
        check_overlay_mounts(&proc_root, path)?;
        // A skipped process may have the overlay mounted under another name:
        // only a proof that no mounted layer overlaps it frees it.
        let mut note = String::new();
        if !skipped.is_empty() {
            let reason = uninspectable_reason(&skipped);
            let holders = reason.strip_suffix("; retained").unwrap_or(&reason);
            layers::prove_disjoint(&proc_root, path, &skipped).map_err(|why| {
                anyhow::anyhow!("{holders}; layer overlap unproven: {why:#}; retained")
            })?;
            let named = holders.trim_start_matches("holder uninspectable: ");
            note = format!("; uninspectable {named}, no mounted layer overlaps");
        }
        return match lease_path {
            Some(lease_path) if !absent(&lease_path)? => Ok(None),
            Some(_) => Ok(Some((
                true,
                format!("build output of an ended session{note}"),
            ))),
            None => Ok(Some((
                true,
                format!(
                    "build output with no recognizable owning session, unchanged for {} hours{note}",
                    grace.as_secs() / 3600
                ),
            ))),
        };
    } else {
        if owners.checkout_names.contains(name) || !absent(&owners.seat_parent.join(name))? {
            return Ok(None);
        }
        "build output of a removed worktree; report-only, retained"
    };
    if let Some(retained) = too_young(path, grace, "")? {
        return Ok(Some((false, retained)));
    }
    aida_core::worktree_holders::check_worktree_removal(path)?;
    Ok(Some((true, why.to_owned())))
}

/// `Some(reason)` when `path` changed within `grace` (or in the future).
fn too_young(path: &Path, grace: Duration, prefix: &str) -> Result<Option<String>> {
    let modified = std::fs::symlink_metadata(path)?.modified()?;
    Ok((!std::time::SystemTime::now()
        .duration_since(modified)
        .is_ok_and(|age| age >= grace))
    .then(|| {
        format!(
            "{prefix}created or changed in the last {} minutes; retained",
            grace.as_secs() / 60
        )
    }))
}

// trace:BUG-2587 | ai:codex
fn collect_target_entries(
    entries: impl IntoIterator<Item = std::io::Result<PathBuf>>,
    deferred: &mut usize,
) -> Vec<PathBuf> {
    entries
        .into_iter()
        .filter_map(|entry| match entry {
            Ok(path) => Some(path),
            Err(error) => {
                eprintln!("warning: partial scan: unreadable build entry: {error}");
                *deferred += 1;
                None
            }
        })
        .collect()
}

/// Ownerless build directories and an incomplete-work count (budget or read failures).
fn scan_targets(
    main: &Path,
    deadline: Option<Instant>,
    kinds: &[(&'static str, &str, Duration)],
) -> (Vec<Candidate>, usize) {
    let mut rows = Vec::new();
    let mut deferred = 0usize;
    let owners = match target_owners(main) {
        Ok(owners) => owners,
        Err(error) => {
            eprintln!("warning: partial scan: per-seat build output not inspected: {error:#}");
            return (rows, deferred + 1);
        }
    };
    for &(kind, dir, grace) in kinds {
        let dir = main.join("target").join(dir);
        if absent(&dir).unwrap_or(false) {
            continue;
        }
        if let Err(error) = CleanupRoot::pin(&dir) {
            eprintln!("warning: partial scan: {}: {error:#}", dir.display());
            deferred += 1;
            continue;
        }
        let mut paths: Vec<PathBuf> = match std::fs::read_dir(&dir) {
            Ok(entries) => {
                collect_target_entries(entries.map(|entry| entry.map(|e| e.path())), &mut deferred)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                eprintln!(
                    "warning: partial scan: {} not inspected: {error}",
                    dir.display()
                );
                deferred += 1;
                continue;
            }
        };
        paths.sort();
        for path in paths {
            // Lock files, and anything that is not a real directory, stay.
            let identity = match std::fs::symlink_metadata(&path) {
                Ok(meta) if !meta.is_dir() || meta.is_symlink() => continue,
                Ok(_) => match crate::seat_clone::dir_identity(&path) {
                    Ok(identity) => identity,
                    Err(_) => {
                        deferred += 1;
                        continue;
                    }
                },
                Err(_) => {
                    deferred += 1;
                    continue;
                }
            };
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                deferred += 1;
                continue;
            }
            let (eligible, reason) = match target_verdict(kind, &path, &owners, grace) {
                Ok(None) => continue,
                Ok(Some(verdict)) => verdict,
                Err(error) => {
                    deferred += 1;
                    (false, format!("{error:#}"))
                }
            };
            let mut row = Candidate {
                path,
                clone: false,
                branch: None,
                head: None,
                bytes: 0,
                bytes_complete: true,
                eligible,
                reason,
                removed: false,
                kind,
                merge: None,
                identity: Some(identity),
            };
            let budget = Instant::now() + Duration::from_secs(15);
            let size = bytes_until(&row.path, deadline.map_or(budget, |d| d.min(budget)));
            estimate_bytes(&mut row, size);
            rows.push(row);
        }
    }
    (rows, deferred)
}

// trace:BUG-2587 | ai:codex
// Refuse report roots that pass through symlinks or unreadable directories.
struct CleanupRoot;

impl CleanupRoot {
    fn pin(path: &Path) -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        for ancestor in path.ancestors() {
            crate::seat_clone::dir_identity(ancestor)?;
            let handle = std::fs::File::open(ancestor)
                .with_context(|| format!("unsafe cleanup root {}", ancestor.display()))?;
            let metadata = handle.metadata()?;
            crate::seat_clone::ensure_dir_identity(ancestor, (metadata.dev(), metadata.ino()))?;
        }
        Ok(())
    }
}

// Only unheld, ended overlays are reclaimable; other build output stays report-only.
// trace:BUG-2587 | ai:codex
// trace:BUG-2651 | ai:codex
fn remove_target(main: &Path, row: &Candidate) -> Result<bool> {
    anyhow::ensure!(
        row.kind == LANE_OVERLAY,
        "seat targets remain report-only; retained"
    );
    let root = main.join("target/lane-overlay");
    anyhow::ensure!(
        row.path.parent() == Some(root.as_path()),
        "overlay is outside its cleanup root"
    );
    CleanupRoot::pin(&root)?;
    let identity = row.identity.context("overlay has no scanned identity")?;
    crate::seat_clone::ensure_dir_identity(&row.path, identity)?;
    let owners = target_owners(main)?;
    anyhow::ensure!(
        target_verdict(LANE_OVERLAY, &row.path, &owners, UNKNOWN_OWNER_GRACE)?
            .is_some_and(|(eligible, _)| eligible),
        "overlay owner changed; retained"
    );
    crate::seat_clone::ensure_dir_identity(&row.path, identity)?;
    crate::seat_target_overlay::remove_any(&row.path)?;
    Ok(true)
}

/// Reclaim unheld, ended lane overlays from the scheduled disk floor guard, using the
/// same scan and removal checks as interactive lifecycle GC.
// trace:BUG-2681 | ai:codex
pub(crate) fn reclaim_lane_overlays(main: &Path, deadline: Instant) -> u64 {
    if Instant::now() >= deadline || !main.join("target/lane-overlay").is_dir() {
        return 0;
    }
    // Reserve time for removal even if estimating a large overlay is slow.
    let scan_deadline = deadline.min(Instant::now() + Duration::from_secs(10));
    let (rows, _) = scan_targets(
        main,
        Some(scan_deadline),
        &[(LANE_OVERLAY, LANE_OVERLAY, UNKNOWN_OWNER_GRACE)],
    );
    let mut freed = 0u64;
    for row in rows.iter().filter(|row| row.eligible) {
        if Instant::now() >= deadline {
            break;
        }
        match remove_target(main, row) {
            Ok(true) => freed = freed.saturating_add(row.bytes),
            Ok(false) => {}
            Err(error) => eprintln!(
                "warning: could not reclaim {}: {error:#}",
                row.path.display()
            ),
        }
    }
    freed
}

fn remove(main: &Path, row: &Candidate, default: &str) -> Result<bool> {
    if row.kind == LANE_OVERLAY || row.kind == SEAT_TARGET {
        return remove_target(main, row);
    }
    remove_with(
        main,
        row,
        default,
        // GC must not run cargo-clean hooks while build output is report-only.
        &[],
        &mut crate::forge::observe_gc_branch_closed,
    )
}

fn remove_with(
    main: &Path,
    row: &Candidate,
    default: &str,
    pre_destroy_hooks: &[String],
    closed: &mut impl FnMut(&Path, &str, &str) -> crate::forge_observed::Observed<bool>,
) -> Result<bool> {
    // Reread ownership, clean state, remote coverage, forge status, HEAD and
    // directory identity immediately before the existing guarded teardown.
    crate::seat_clone::ensure_dir_identity(
        &row.path,
        row.identity.context("missing scan identity")?,
    )?;
    let fresh = inspect_with(main, &row.path, row.clone, default, closed);
    anyhow::ensure!(
        fresh.eligible
            && fresh.head == row.head
            && fresh.branch == row.branch
            && fresh.identity == row.identity,
        "candidate changed or became unsafe: {}",
        fresh.reason
    );
    if row.clone {
        // Ended clones no longer have a lease for verified_clone_main.
        // The fresh host pin + marker + alternates proof above anchors their
        // mailbox to this host without manufacturing a replacement lease.
        let retired = aida_core::mailbox_lifecycle::guard::retire_clone_checkout(
            Some(main),
            &row.path,
            "ended seat lifecycle GC",
        )
        .map_err(|refusal| {
            anyhow::anyhow!(crate::mail_retention::refusal_lines(&refusal).join("; "))
        })?;
        let final_check = crate::seat_clone::ensure_dir_identity(
            &row.path,
            row.identity.context("missing scan identity")?,
        )
        .and_then(|_| ownership_clear(main, &row.path, row.branch.as_deref()));
        if let Err(error) = final_check {
            crate::mail_retention::reopen_quietly(retired);
            return Err(error);
        }
        // The strict origin check proved this exact HEAD remotely covered,
        // including an advertised PR ref after source-branch deletion. Carry
        // only that pinned proof into the existing salvage-aware teardown.
        let remotely_covered_head: Vec<String> = row.head.iter().cloned().collect();
        match crate::seat_clone::destroy_retained_preserving_target(
            main,
            &row.path,
            crate::seat_clone::DestroyMode::KeepUnshipped,
            crate::seat_clone::TeardownIdentity::Directory(row.identity, row.head.as_deref()),
            &remotely_covered_head,
            retired,
        )? {
            crate::seat_clone::Destroyed::Removed { .. } => Ok(true),
            crate::seat_clone::Destroyed::Kept { reason, .. } => bail!("{reason}"),
        }
    } else {
        crate::seat_clone::ensure_dir_identity(
            &row.path,
            row.identity.context("missing scan identity")?,
        )?;
        ownership_clear(main, &row.path, row.branch.as_deref())?;
        // Forge and byte-size reads can take time. Reread the local mutation
        // evidence after those reads, directly before shared teardown.
        anyhow::ensure!(
            Some(git(&row.path, &["rev-parse", "HEAD^{commit}"])?).as_ref() == row.head.as_ref()
                && linked_branch(&row.path)? == row.branch
                && linked_clean(&row.path)?,
            "linked worktree changed before teardown"
        );
        let removed = aida_core::worktree_pool_destroy::teardown_worktree_path(
            main,
            &row.path,
            pre_destroy_hooks,
        )?;
        // Keep the ref if it moved or another checkout adopted it; cleanup
        // must not delete a new branch incarnation after removing an old tree.
        // A detached tree had no branch, so there is no ref to delete.
        if let (true, Some(branch)) = (removed, row.branch.as_deref()) {
            let registered = git(main, &["worktree", "list", "--porcelain"])?;
            if !crate::worktree_reclaim::parse_worktree_entries(&registered)
                .iter()
                .any(|w| w.branch.as_deref() == Some(branch))
            {
                git(
                    main,
                    &[
                        "update-ref",
                        "-d",
                        &format!("refs/heads/{branch}"),
                        row.head.as_deref().context("missing head")?,
                    ],
                )?;
            }
        }
        Ok(removed)
    }
}

// Count only confirmed removals, including teardown errors after path removal.
// trace:TASK-1222 | ai:codex
fn freed_bytes(main: &Path, rows: &[Candidate]) -> u64 {
    rows.iter()
        .filter(|row| row.removed)
        .map(|row| freed_estimate(main, row))
        .sum()
}

fn freed_estimate(_main: &Path, row: &Candidate) -> u64 {
    row.bytes
}

// Keep the existing front door's global --format and agent-mode behavior.
fn render_toon(report: &serde_json::Value) -> String {
    use crate::toon::{scalar, table_raw};
    let mut blocks: Vec<String> = [
        "partial",
        "remaining",
        "dry_run",
        "scanned",
        "eligible",
        "kept",
        "removed",
        "failures",
        "reclaimable_bytes",
        "freed_bytes",
        "bytes_complete",
    ]
    .into_iter()
    .map(|key| scalar(key, &report[key].to_string()))
    .collect();
    if report["partial"] == true {
        blocks.push(scalar("finding", "partial-scan"));
    }
    let fields = [
        "path",
        "clone",
        "branch",
        "head",
        "bytes",
        "eligible",
        "removed",
        "reason",
        "bytes_complete",
        "kind",
    ];
    let rows: Vec<Vec<String>> = report["items"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|item| {
            fields
                .iter()
                .map(|field| match &item[*field] {
                    serde_json::Value::String(value) => value.clone(),
                    serde_json::Value::Null => String::new(),
                    value => value.to_string(),
                })
                .collect()
        })
        .collect();
    blocks.push(table_raw("items", &fields, &rows));
    blocks.join("\n")
}

// Shared by dispatch and authority regressions, including legacy flags.
// trace:TASK-1222 | ai:codex
pub(crate) fn apply_requested(apply: bool, yes: bool, force: bool) -> bool {
    apply || (yes && force)
}

// trace:TASK-1222 | ai:codex
fn authorize_apply(apply: bool, seat: bool, autonomous: bool) -> Result<()> {
    if apply && seat {
        bail!("worktree gc --apply must run on the host, outside a seat clone");
    }
    if apply && autonomous {
        bail!("worktree gc --apply requires an interactive operator terminal; scheduled/headless cleanup is refused");
    }
    Ok(())
}

// Leave enough of the scheduler's 300s ceiling for a final bounded inspection
// and report delivery. Never silently claim a complete inventory.
fn scan_budgeted<T, R>(
    items: impl IntoIterator<Item = T>,
    budget: Duration,
    mut inspect: impl FnMut(T) -> R,
) -> Vec<R> {
    let deadline = Instant::now() + budget;
    items
        .into_iter()
        .take_while(|_| Instant::now() < deadline)
        .map(&mut inspect)
        .collect()
}

// The cursor is only a scan-order hint; it grants no eligibility authority.
// Resume after the last inspected path, including when inventory changes.
// trace:TASK-1222 | ai:codex
fn rotate_inventory(items: &mut [(PathBuf, bool)], after: Option<&Path>) {
    if let Some(after) = after {
        let start = items.partition_point(|(path, _)| path.as_path() <= after);
        if start < items.len() {
            items.rotate_left(start);
        }
    }
}

// Only scheduled reports consume the weekly scan-order hint. Piped advisor
// previews keep a stable start and cannot move the next scheduled window.
// trace:TASK-1222 | ai:codex
fn scheduled_scan(environment: &aida_core::exec_context::Environment) -> bool {
    environment.var("AIDA_SCHEDULE_CHILD") == Ok("1")
}

// Scheduled children can inherit a terminal from a manual schedule tick.
// trace:TASK-1222.ac14b158 | ai:codex
fn scan_requires_budget(autonomous: bool, scheduled: bool) -> bool {
    autonomous || scheduled
}

// trace:TASK-1222 | ai:codex
fn save_scan_cursor(cursor: &Path, scheduled: bool, last: Option<&Path>) -> Result<()> {
    if !scheduled {
        return Ok(());
    }
    if let Some(last) = last {
        // Atomic replacement avoids following a cursor symlink.
        use std::io::Write;
        let mut file = tempfile::NamedTempFile::new_in(cursor.parent().unwrap())?;
        file.write_all(&serde_json::to_vec(last)?)?;
        file.persist(cursor).map_err(|e| e.error)?;
    }
    Ok(())
}

/// One lifecycle scan: the inspected rows, the uninspected count and the last
/// inspected checkout (the scheduled cursor's next start, saved by `run` only).
// trace:TASK-4324 | ai:claude
pub(crate) struct Scan {
    pub(crate) rows: Vec<Candidate>,
    pub(crate) remaining: usize,
    last_checkout: Option<PathBuf>,
}

/// Inventory, budget, inspect and build-folder scan. It renders nothing,
/// removes nothing and writes no cursor; with `scheduled` false it ignores the
/// scheduled cursor entirely.
// trace:TASK-4324 | ai:claude
pub(crate) fn scan(main: &Path, invoking: &Path, default: &str, scheduled: bool) -> Result<Scan> {
    let mut inventory = inventory(main)?;
    let autonomous = crate::doctor_cmd::doctor_running_autonomously(main);
    if scheduled {
        let cursor = main.join(".aida/worktree-gc-cursor.json");
        let after: Option<PathBuf> = aida_core::seat_clone_detect::read_regular_file(&cursor)
            .and_then(|body| serde_json::from_str(&body).ok());
        rotate_inventory(&mut inventory, after.as_deref());
    }
    let total = inventory.len();
    let budgeted = scan_requires_budget(autonomous, scheduled);
    let mut heads = memoized_heads();
    let mut rows: Vec<Candidate> = if budgeted {
        scan_budgeted(inventory, Duration::from_secs(60), |(p, c)| {
            inspect(main, invoking, &p, c, default, &mut heads)
        })
    } else {
        inventory
            .into_iter()
            .map(|(p, c)| inspect(main, invoking, &p, c, default, &mut heads))
            .collect()
    };
    let last_checkout = rows.last().map(|r| r.path.clone());
    let mut remaining = total - rows.len();
    // Build output whose session or worktree is gone, after the checkouts.
    // trace:BUG-2587 | ai:claude
    let (targets, deferred) = scan_targets(
        main,
        budgeted.then(|| Instant::now() + Duration::from_secs(30)),
        &[
            (LANE_OVERLAY, LANE_OVERLAY, UNKNOWN_OWNER_GRACE),
            (SEAT_TARGET, "worktrees", TARGET_GRACE),
        ],
    );
    rows.extend(targets);
    remaining += deferred;
    Ok(Scan {
        rows,
        remaining,
        last_checkout,
    })
}

pub(crate) fn run(apply: bool, json: bool, fail_on_findings: bool) -> Result<()> {
    let invoking = crate::find_project_root()?;
    let main = crate::worktree_gc::main_worktree_root_from(&invoking);
    authorize_apply(
        apply,
        aida_core::seat_clone_detect::seat_clone_root(&invoking).is_some(),
        crate::doctor_cmd::doctor_running_autonomously(&main),
    )?;
    let default =
        crate::resolve_default_branch_ref(&main).context("cannot resolve default branch")?;
    let scheduled = scheduled_scan(&aida_core::exec_context::Environment::capture());
    let cursor = main.join(".aida/worktree-gc-cursor.json");
    let Scan {
        mut rows,
        remaining,
        last_checkout,
    } = scan(&main, &invoking, &default, scheduled)?;
    // A failed hint write is visible but cannot discard scan results.
    if let Err(error) = save_scan_cursor(&cursor, scheduled, last_checkout.as_deref()) {
        eprintln!("warning: GC scan cursor not saved: {error:#}");
    }
    let eligible = rows.iter().filter(|r| r.eligible).count();
    let reclaimable_bytes: u64 = rows.iter().filter(|r| r.eligible).map(|r| r.bytes).sum();
    let mut failures = 0usize;
    for row in rows
        .iter_mut()
        .filter(|r| r.eligible && apply && r.kind != SEAT_TARGET)
    {
        match remove(&main, row, &default) {
            Ok(true) => {
                row.removed = true;
            }
            Ok(false) => {
                failures += 1;
                row.reason = "teardown kept worktree".into();
            }
            Err(error) => {
                failures += 1;
                // A compare-delete of the branch can fail after tree teardown.
                row.reason = format!("cleanup incomplete: {error:#}");
                match row.path.try_exists() {
                    Ok(exists) => row.removed = !exists,
                    Err(stat_error) => {
                        row.removed = false;
                        row.reason
                            .push_str(&format!("; removal unconfirmed: {stat_error}"));
                    }
                }
            }
        }
    }
    let freed_bytes = freed_bytes(&main, &rows);
    let removed = rows.iter().filter(|r| r.removed).count();
    let kept = rows
        .iter()
        .filter(|r| !r.eligible || (apply && !r.removed))
        .count();
    let report = serde_json::json!({
        "partial": remaining > 0, "remaining": remaining, "dry_run": !apply, "eligible": eligible, "kept": kept, "scanned": rows.len(), "failures": failures,
        "bytes_complete": remaining == 0 && rows.iter().all(|r| r.bytes_complete),
        "findings": if remaining > 0 { vec!["partial-scan"] } else { vec![] },
        "removed": removed, "reclaimable_bytes": reclaimable_bytes, "freed_bytes": freed_bytes, "items": &rows
    });
    use crate::doctor_cmd::DoctorRenderMode;
    match crate::doctor_cmd::doctor_render_mode_from(
        json,
        crate::output_format_override(),
        crate::agent_output_mode(),
    ) {
        DoctorRenderMode::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        DoctorRenderMode::Toon => println!("{}", render_toon(&report)),
        DoctorRenderMode::Human => {
            println!(
                "Scan: {} inspected; {remaining} uninspected (budget or read failure).",
                rows.len()
            );
            if remaining > 0 {
                println!("Finding: partial-scan; byte accounting is incomplete.");
            }
            for row in &rows {
                println!(
                    "{} {} ({} bytes{}): {}",
                    if row.removed {
                        "removed"
                    } else if row.eligible && !apply {
                        "eligible"
                    } else {
                        "kept"
                    },
                    row.path.display(),
                    row.bytes,
                    if row.bytes_complete {
                        ""
                    } else {
                        "+; estimate incomplete"
                    },
                    row.reason
                );
            }
            println!("{} eligible; {kept} kept; {removed} removed; {reclaimable_bytes} bytes reclaimable; {freed_bytes} bytes freed (estimated logical size).", eligible);
        }
    }
    if apply && failures > 0 {
        bail!("some GC candidates were retained; inspect item reasons");
    }
    if fail_on_findings && (eligible > 0 || remaining > 0) {
        bail!(
            "{}",
            findings_summary(
                rows.len(),
                eligible,
                kept,
                remaining,
                reclaimable_bytes,
                remaining == 0 && rows.iter().all(|r| r.bytes_complete)
            )
        );
    }
    Ok(())
}

// The scheduler routes only this final error line to the advisor.
// trace:TASK-1222 | ai:codex
fn findings_summary(
    scanned: usize,
    eligible: usize,
    kept: usize,
    remaining: usize,
    bytes: u64,
    bytes_complete: bool,
) -> String {
    format!("lifecycle GC: scanned={scanned}; eligible={eligible}; kept={kept}; remaining={remaining}; reclaimable_bytes={bytes}; bytes_complete={bytes_complete}; operator review required")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::forge_observed::Observed;

    fn orphan_targets(
        main: &Path,
        deadline: Option<Instant>,
        grace: Duration,
    ) -> (Vec<Candidate>, usize) {
        scan_targets(
            main,
            deadline,
            &[
                (LANE_OVERLAY, LANE_OVERLAY, UNKNOWN_OWNER_GRACE),
                (SEAT_TARGET, "worktrees", grace),
            ],
        )
    }

    // trace:BUG-2587 | ai:codex
    #[test]
    fn dangling_or_unreadable_session_inventory_makes_target_report_partial() {
        for dangling in [true, false] {
            let (_tmp, main) = fixture();
            let dir = aida_core::liveness::leases_dir(&main);
            std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
            if dangling {
                std::os::unix::fs::symlink(main.join("missing-sessions"), &dir).unwrap();
            } else {
                std::fs::write(&dir, "not a directory").unwrap();
            }
            let (rows, remaining) = orphan_targets(&main, None, Duration::ZERO);
            assert!(rows.is_empty());
            assert!(remaining > 0);
            assert!(target_owners(&main).is_err());
        }
    }

    // trace:BUG-2587 | ai:codex
    #[test]
    fn symlinked_cleanup_roots_preserve_outside_sentinel() {
        for component in ["target", "target/worktrees", "target/lane-overlay"] {
            let (_tmp, main) = fixture();
            let outside = tempfile::tempdir().unwrap();
            let root = main.join(component);
            std::fs::create_dir_all(root.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(outside.path(), &root).unwrap();
            let path = if component == "target/lane-overlay" {
                root.join("gone")
            } else {
                main.join("target/worktrees/gone")
            };
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("sentinel"), "precious").unwrap();
            assert!(CleanupRoot::pin(&root).is_err());
            let (rows, deferred) = orphan_targets(&main, None, Duration::ZERO);
            assert!(deferred > 0);
            assert!(rows.iter().all(|row| !row.eligible));
            // Exercise the apply deletion function even with an injected candidate.
            let row = Candidate {
                identity: Some(crate::seat_clone::dir_identity(&path).unwrap()),
                path: path.clone(),
                clone: false,
                branch: None,
                head: None,
                bytes: 0,
                bytes_complete: true,
                eligible: true,
                reason: String::new(),
                removed: false,
                merge: None,
                kind: if component == "target/lane-overlay" {
                    LANE_OVERLAY
                } else {
                    SEAT_TARGET
                },
            };
            assert!(remove_target(&main, &row).is_err());
            assert!(path.join("sentinel").exists());
        }
    }

    // trace:BUG-2587 | ai:codex
    #[test]
    fn root_and_entry_read_failures_make_scan_partial() {
        let (_tmp, main) = fixture();
        std::fs::create_dir_all(main.join("target")).unwrap();
        // ENOTDIR deterministically exercises a root read failure, even as root.
        std::fs::write(main.join("target/worktrees"), "not a directory").unwrap();
        let (_, deferred) = orphan_targets(&main, None, Duration::ZERO);
        assert!(deferred > 0);
        let mut deferred = 0;
        let paths = collect_target_entries(
            [
                Ok(main.join("good")),
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
            ],
            &mut deferred,
        );
        assert_eq!(paths, vec![main.join("good")]);
        assert_eq!(deferred, 1);
        let leases = aida_core::liveness::leases_dir(&main);
        std::fs::create_dir_all(&leases).unwrap();
        std::fs::write(leases.join("broken.toml"), "invalid lease").unwrap();
        assert!(orphan_targets(&main, None, Duration::ZERO).1 > 0);
    }

    #[test]
    fn task_1222_branch_tag_collision_preserves_branch_identity() {
        // trace:TASK-1222.acfbfd06 | ai:codex
        // trace:TASK-1222.ac5418e8 | ai:codex
        let (_tmp, main) = fixture();
        let tree = linked(&main, "feature");
        git_ok(&main, &["tag", "feature"]);
        assert_eq!(linked_branch(&tree).unwrap().as_deref(), Some("feature"));
        let row = inspect_with(&main, &tree, false, "origin/main", &mut absent);
        assert!(row.eligible, "{}", row.reason);
        assert_eq!(row.branch.as_deref(), Some("feature"));
        assert!(remove_with(&main, &row, "origin/main", &[], &mut absent).unwrap());
        assert!(!tree.exists());
        assert!(git(&main, &["show-ref", "--verify", "refs/heads/feature"]).is_err());
        assert!(git(&main, &["show-ref", "--verify", "refs/tags/feature"]).is_ok());

        git_ok(&main, &["tag", "main"]);
        git_ok(&main, &["checkout", "-qb", "host"]);
        let protected_tree = main.parent().unwrap().join("protected");
        git_ok(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                protected_tree.to_str().unwrap(),
                "refs/heads/main",
            ],
        );
        // An explicit branch checkout keeps HEAD symbolic despite the tag collision.
        git_ok(
            &protected_tree,
            &["symbolic-ref", "HEAD", "refs/heads/main"],
        );
        let protected = inspect_with(&main, &protected_tree, false, "origin/main", &mut absent);
        assert!(!protected.eligible);
        assert!(
            protected.reason.contains("protected branch"),
            "{}",
            protected.reason
        );
    }

    #[test]
    fn task_1222_scheduled_terminal_scan_has_budget() {
        // trace:TASK-1222.ac14b158 | ai:codex
        for (autonomous, scheduled, expected) in [
            (false, false, false),
            (true, false, true),
            (false, true, true),
            (true, true, true),
        ] {
            assert_eq!(scan_requires_budget(autonomous, scheduled), expected);
        }
    }

    #[test]
    fn task_1222_caller_pool_reservations_and_freed_estimates() {
        // trace:TASK-1222 | ai:codex
        let (_tmp, main) = fixture();
        let tree = linked(&main, "reserved");
        let mut row = inspect_with(&main, &tree, false, "origin/main", &mut absent);
        assert!(row.eligible, "{}", row.reason);
        assert_eq!(freed_estimate(&main, &row), row.bytes);
        protect_invoking(&mut row, &tree.join("subdir"));
        assert!(!row.eligible);
        assert!(row.reason.contains("invoking"));

        let registry = aida_core::worktree_pool::pool_dir(&main).join("pool.json");
        std::fs::create_dir_all(registry.parent().unwrap()).unwrap();
        for entry in [
            serde_json::json!({"name":"reserved", "path":tree, "leased":true}),
            serde_json::json!({"name":"reserved", "path":tree, "owner_pid":std::process::id()}),
        ] {
            std::fs::write(
                &registry,
                serde_json::json!({"entries":[entry]}).to_string(),
            )
            .unwrap();
            let held = inspect_with(&main, &tree, false, "origin/main", &mut absent);
            assert!(
                !held.eligible && held.reason.contains("pool"),
                "{}",
                held.reason
            );
        }
        std::fs::write(&registry, "corrupt").unwrap();
        assert!(!inspect_with(&main, &tree, false, "origin/main", &mut absent).eligible);
        std::fs::remove_file(&registry).unwrap();
        std::fs::remove_dir(registry.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(main.join("missing-pool"), registry.parent().unwrap()).unwrap();
        assert!(!inspect_with(&main, &tree, false, "origin/main", &mut absent).eligible);

        row.clone = true;
        row.bytes = 100;
        let target = main
            .join("target/worktrees")
            .join(tree.file_name().unwrap());
        assert_eq!(freed_estimate(&main, &row), 100);
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("cache"), [0u8; 30]).unwrap();
        // Clone bytes exclude the separately retained build output.
        assert_eq!(freed_estimate(&main, &row), 100);
        assert_eq!(freed_bytes(&main, &[row.clone()]), 0);
        row.removed = true;
        assert_eq!(freed_bytes(&main, &[row.clone()]), 100);
        row.bytes = 10;
        assert_eq!(freed_estimate(&main, &row), 10);
    }

    #[test]
    fn task_1222_runtime_layout_and_placeholders_are_disposable() {
        // trace:TASK-1222.acfbfd06 | ai:codex
        // trace:TASK-1222.ac5418e8 | ai:codex
        let (_tmp, main) = fixture();
        let tree = linked(&main, "runtime");
        std::fs::write(tree.join(".gitignore"), ".aida/\ntarget/\n.aida-store\n.codegraph\n.claude/\n.bashrc\n.gitconfig\n.gitmodules\n.env\nnotes\n__pycache__/\ntests/local-notes\n").unwrap();
        git_ok(&tree, &["add", ".gitignore"]);
        git_ok(&tree, &["commit", "-qm", "runtime ignores"]);
        for directory in [
            ".aida/agents",
            ".aida/cache-db",
            ".aida/sessions",
            "target",
            ".claude",
            "tests/__pycache__",
            "scripts/__pycache__",
            "docs/__pycache__",
        ] {
            std::fs::create_dir_all(tree.join(directory)).unwrap();
        }
        for file in [
            ".aida/agents/registry",
            ".aida/cache-db/cache",
            ".aida/sessions/ended.toml",
            ".aida/session-env.sh",
            "target/cache",
            "tests/__pycache__/fixture.cpython-313.pyc",
            "scripts/__pycache__/gate.cpython-313.pyc",
            "docs/__pycache__/check.cpython-313.pyc",
            ".aida/team-onboarded",
            ".aida/upstream-report-notice-version",
            ".aida/.format-hint-shown",
        ] {
            std::fs::write(tree.join(file), "runtime").unwrap();
        }
        for file in [".bashrc", ".gitconfig", ".gitmodules"] {
            std::fs::write(tree.join(file), "").unwrap();
        }
        for link in [".aida-store", ".codegraph", ".claude/skills"] {
            std::os::unix::fs::symlink(main.join("missing-runtime"), tree.join(link)).unwrap();
        }
        let row = inspect_with(&main, &tree, false, "origin/main", &mut closed);
        assert!(row.eligible, "{}", row.reason);
        for file in [
            ".aida/sessions/precious-notes",
            "tests/local-notes",
            "tests/__pycache__/precious-notes",
            ".aida/brief.md",
            ".aida/events.jsonl",
            ".aida/merge-holds",
            ".aida/review-verdicts",
            ".env",
            "notes",
            ".claude/local-notes",
            ".gitmodules",
            ".bashrc",
        ] {
            std::fs::write(tree.join(file), "precious").unwrap();
            assert!(
                !inspect_with(&main, &tree, false, "origin/main", &mut closed).eligible,
                "{file}"
            );
            std::fs::remove_file(tree.join(file)).unwrap();
        }
        std::fs::write(tree.join(".gitmodules"), "").unwrap();
        git_ok(&tree, &["add", "-f", ".gitmodules"]);
        git_ok(&tree, &["commit", "-qm", "tracked modules"]);
        assert!(!inspect_with(&main, &tree, false, "origin/main", &mut closed).eligible);
    }

    #[test]
    fn task_1222_only_scheduled_scans_consume_weekly_cursor() {
        // trace:TASK-1222.ac14b158 | ai:codex
        use aida_core::exec_context::Environment;
        assert!(!scheduled_scan(&Environment::default()));
        let temp = tempfile::tempdir().unwrap();
        let cursor = temp.path().join("cursor.json");
        save_scan_cursor(&cursor, true, Some(Path::new("tree-029"))).unwrap();
        let previous = std::fs::read(&cursor).unwrap();
        // A piped advisor preview must not change the next weekly window.
        save_scan_cursor(&cursor, false, Some(Path::new("tree-059"))).unwrap();
        assert_eq!(std::fs::read(&cursor).unwrap(), previous);
        save_scan_cursor(&cursor, true, None).unwrap();
        assert_eq!(std::fs::read(&cursor).unwrap(), previous);
        save_scan_cursor(&cursor, true, Some(Path::new("tree-059"))).unwrap();
        let after: PathBuf = serde_json::from_slice(&std::fs::read(&cursor).unwrap()).unwrap();
        let mut inventory = vec![
            (PathBuf::from("tree-000"), false),
            (PathBuf::from("tree-060"), false),
        ];
        rotate_inventory(&mut inventory, Some(&after));
        assert_eq!(inventory[0].0, Path::new("tree-060"));
        for (value, expected) in [("1", true), ("0", false), ("", false)] {
            let environment =
                Environment::from_pairs([("AIDA_SCHEDULE_CHILD".into(), value.into())]);
            assert_eq!(scheduled_scan(&environment), expected);
        }
    }

    #[test]
    fn task_1222_weekly_rotation_reaches_budget_deferred_tail() {
        // trace:TASK-1222.ac14b158 | ai:codex
        // trace:TASK-1222.ac5418e8 | ai:codex
        let mut after = None;
        let mut inspected = std::collections::BTreeSet::new();
        // A realistic 270-tree inventory is exhausted in nine 30-row scans,
        // rather than advancing by only one row on each weekly invocation.
        for _ in 0..9 {
            let mut inventory: Vec<_> = (0..270)
                .map(|n| (PathBuf::from(format!("tree-{n:03}")), false))
                .collect();
            rotate_inventory(&mut inventory, after.as_deref());
            for (path, _) in inventory.iter().take(30) {
                assert!(inspected.insert(path.clone()));
                after = Some(path.clone());
            }
        }
        assert_eq!(inspected.len(), 270);
        let mut empty = vec![];
        rotate_inventory(&mut empty, after.as_deref());
    }

    #[test]
    fn task_1222_partial_advisor_summary_has_all_counts() {
        // trace:TASK-1222.ac14b158 | ai:codex
        assert_eq!(findings_summary(3, 0, 3, 12, 0, false),
            "lifecycle GC: scanned=3; eligible=0; kept=3; remaining=12; reclaimable_bytes=0; bytes_complete=false; operator review required");
    }

    #[test]
    fn task_1222_byte_budget_does_not_veto_eligibility() {
        // trace:TASK-1222.ac683e0c | ai:codex
        // trace:TASK-1222.ac5418e8 | ai:codex
        let (_tmp, main) = fixture();
        let tree = linked(&main, "feature");
        let mut row = inspect_with(&main, &tree, false, "origin/main", &mut absent);
        assert!(row.eligible, "{}", row.reason);
        let known = row.bytes;
        estimate_bytes(&mut row, bytes_until(&tree, Instant::now()));
        assert!(row.eligible);
        assert!(!row.bytes_complete);
        assert_eq!(row.bytes, known);
        assert!(tree.exists());
    }

    #[test]
    fn task_1222_budget_and_apply_authority() {
        assert!(scan_budgeted([1, 2], Duration::ZERO, |_| panic!("must defer")).is_empty());
        assert_eq!(
            scan_budgeted([1, 2], Duration::from_secs(1), |v| v),
            vec![1, 2]
        );
        for apply in [
            apply_requested(true, false, false),
            apply_requested(false, true, true),
        ] {
            assert!(authorize_apply(apply, true, false).is_err());
            assert!(authorize_apply(apply, false, true).is_err());
        }
        assert!(!apply_requested(false, true, false));
        assert!(!apply_requested(false, false, true));
        assert!(authorize_apply(false, true, true).is_ok());
        assert!(authorize_apply(true, false, false).is_ok());
    }

    #[test]
    fn task_1222_ignored_local_state_is_retained() {
        let (_tmp, main) = fixture();
        let tree = linked(&main, "feature");
        std::fs::create_dir_all(tree.join(".aida")).unwrap();
        std::fs::write(tree.join(".aida/merge-hold"), "retain").unwrap();
        let row = inspect_with(&main, &tree, false, "origin/main", &mut absent);
        assert!(
            !row.eligible && row.reason.contains("uncommitted"),
            "{}",
            row.reason
        );
        assert!(tree.join(".aida/merge-hold").exists());
        std::fs::remove_dir_all(tree.join(".aida")).unwrap();
        std::fs::create_dir_all(tree.join("target")).unwrap();
        std::fs::write(tree.join("target/cache"), "regenerable").unwrap();
        assert!(linked_clean(&tree).unwrap());
        git_ok(&tree, &["add", "-f", "target/cache"]);
        git_ok(&tree, &["commit", "-qm", "tracked target"]);
        std::fs::write(tree.join("target/cache"), "modified tracked work").unwrap();
        assert!(!linked_clean(&tree).unwrap());
    }

    #[test]
    fn task_1222_live_holder_retains_linked_tree() {
        // trace:TASK-1222.acfbfd06 | ai:codex
        // trace:TASK-1222.ac5418e8 | ai:codex
        let (_tmp, main) = fixture();
        let tree = linked(&main, "feature");
        let _held_file = std::fs::File::open(tree.join("seed")).unwrap();
        // The caller is intentionally exempt; a separate process must hold it.
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .current_dir(&tree)
            .spawn()
            .unwrap();
        let result = aida_core::worktree_holders::check_worktree_removal(&tree);
        let row = inspect_with(&main, &tree, false, "origin/main", &mut absent);
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(result.is_err());
        assert!(!row.eligible, "{}", row.reason);
        assert!(tree.exists());
    }

    pub(crate) fn git_ok(root: &Path, args: &[&str]) -> String {
        let out = crate::test_git::git_command()
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().into()
    }
    pub(crate) fn fixture() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let main = temp.path().join("project");
        std::fs::create_dir(&main).unwrap();
        git_ok(&main, &["init", "-q", "-b", "main"]);
        git_ok(&main, &["config", "user.email", "test@example.com"]);
        git_ok(&main, &["config", "user.name", "Test"]);
        std::fs::write(main.join(".gitignore"), ".aida/\ntarget/\n").unwrap();
        std::fs::write(main.join("seed"), "seed\n").unwrap();
        git_ok(&main, &["add", "."]);
        git_ok(&main, &["commit", "-qm", "seed"]);
        let origin = temp.path().join("origin.git");
        git_ok(
            temp.path(),
            &[
                "clone",
                "-q",
                "--bare",
                main.to_str().unwrap(),
                origin.to_str().unwrap(),
            ],
        );
        git_ok(
            &main,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git_ok(&main, &["fetch", "-q", "origin"]);
        (temp, main)
    }
    pub(crate) fn linked(main: &Path, name: &str) -> PathBuf {
        let path = main.parent().unwrap().join(name);
        git_ok(
            main,
            &["worktree", "add", "-q", "-b", name, path.to_str().unwrap()],
        );
        path
    }
    fn detached(main: &Path, name: &str) -> PathBuf {
        let path = main.parent().unwrap().join(name);
        git_ok(
            main,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                path.to_str().unwrap(),
                "origin/main",
            ],
        );
        path
    }
    fn commit(tree: &Path, file: &str) -> String {
        std::fs::write(tree.join(file), "work").unwrap();
        git_ok(tree, &["add", file]);
        git_ok(tree, &["commit", "-qm", file]);
        git_ok(tree, &["rev-parse", "HEAD"])
    }
    pub(crate) fn lease(main: &Path, id: &str, worktree: &Path) -> PathBuf {
        let dir = aida_core::liveness::leases_dir(main);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{id}.toml"));
        std::fs::write(&path, format!("id = '{id}'\nscope = 'BUG-2587'\nslug = 'test'\nowner = 'test'\nworktree_path = '{}'\nbranch = 'leased'\nstarted_at = '2026-10-01T00:00:00Z'\nhostname = 'test'\ntree_kind = 'clone'\nactive_pid = 4294967294\n", worktree.display())).unwrap();
        path
    }

    #[test]
    fn bug_2587_git_failure_with_empty_stderr_names_the_command() {
        // trace:BUG-2587 | ai:claude
        // trace:BUG-b6b1278890774ef993d2ebc327862470-352.acc62c33 | ai:claude
        let (_tmp, main) = fixture();
        let tree = detached(&main, "integ-quiet");
        // `--quiet` exits 1 and prints nothing on a detached HEAD.
        let args = ["symbolic-ref", "--quiet", "HEAD"];
        let reason = format!("{:#}", git(&tree, &args).unwrap_err());
        assert!(
            reason.contains("`git symbolic-ref --quiet HEAD`") && reason.contains("exit status: 1"),
            "{reason}"
        );
        assert!(!reason.trim_end().ends_with(':'), "{reason}");
        // A failure that does print keeps its message.
        let loud = format!(
            "{:#}",
            git(&tree, &["rev-parse", "no-such-ref^{commit}"]).unwrap_err()
        );
        assert!(loud.contains("no-such-ref"), "{loud}");
        assert_eq!(linked_branch(&tree).unwrap(), None);
    }

    #[test]
    fn bug_2587_detached_head_is_reported_plainly_with_its_size() {
        // trace:BUG-2587 | ai:claude
        // trace:BUG-b6b1278890774ef993d2ebc327862470-352.ac0e26fa | ai:claude
        // trace:BUG-b6b1278890774ef993d2ebc327862470-352.acc62c33 | ai:claude
        let (_tmp, main) = fixture();
        let tree = detached(&main, "integ-local");
        let head = commit(&tree, "local-only");
        let row = inspect_with(&main, &tree, false, "origin/main", &mut closed);
        assert!(!row.eligible);
        assert!(
            row.reason
                .starts_with("detached HEAD: no branch to prove merged"),
            "{}",
            row.reason
        );
        assert_eq!(row.branch, None);
        assert_eq!(row.head.as_deref(), Some(head.as_str()));
        assert!(row.bytes > 0 && row.bytes_complete);
        // A kept tree of any kind reports its size, not 0 bytes.
        std::fs::write(tree.join("untracked"), "precious").unwrap();
        let dirty = inspect_with(&main, &tree, false, "origin/main", &mut closed);
        assert!(
            !dirty.eligible && dirty.reason.contains("uncommitted"),
            "{}",
            dirty.reason
        );
        assert!(dirty.bytes > row.bytes);
        assert!(remove_with(&main, &row, "origin/main", &[], &mut closed).is_err());
        assert!(tree.join("local-only").exists());
    }

    #[test]
    fn bug_2587_detached_head_on_default_or_remote_pr_head_is_removed() {
        // trace:BUG-2587 | ai:claude
        // trace:BUG-b6b1278890774ef993d2ebc327862470-352.ac82fd75 | ai:claude
        let (_tmp, main) = fixture();
        // On the default branch: no forge and no remote listing is consulted.
        let merged = detached(&main, "integ-merged");
        let row = inspect_full(
            &main,
            &merged,
            false,
            "origin/main",
            &mut |_, _, _| panic!("a detached HEAD has no PR branch to look up"),
            &mut |_, _| panic!("merged needs no remote listing"),
        );
        assert!(row.eligible, "{}", row.reason);
        assert_eq!(row.reason, "detached HEAD is on the default branch");
        assert!(row.bytes > 0);
        assert!(remove_with(&main, &row, "origin/main", &[], &mut absent).unwrap());
        assert!(!merged.exists());
        assert!(git(&main, &["show-ref", "--verify", "refs/heads/main"]).is_ok());

        // Behind a PR head the remote advertises, at or below its tip.
        let tree = detached(&main, "integ-pr");
        let below = commit(&tree, "first");
        let tip = commit(&tree, "second");
        assert!(!inspect_with(&main, &tree, false, "origin/main", &mut absent).eligible);
        git_ok(&tree, &["push", "-q", "origin", "HEAD:refs/pull/7/head"]);
        git_ok(&tree, &["checkout", "-q", "--detach", &below]);
        let row = inspect_with(&main, &tree, false, "origin/main", &mut absent);
        assert!(row.eligible, "{}", row.reason);
        assert_eq!(row.reason, "detached HEAD is on a remote branch or PR head");
        assert_eq!(row.head.as_deref(), Some(below.as_str()));
        assert!(reachable_from(&main, &tip, &remote_heads(&main, "origin").unwrap()).unwrap());
        // A listed commit this repository lacks proves nothing.
        assert!(!reachable_from(&main, &tip, &["1".repeat(40)]).unwrap());
        // An unknown remote listing retains the tree.
        let unknown = inspect_full(
            &main,
            &tree,
            false,
            "origin/main",
            &mut absent,
            &mut |_, _| bail!("remote branch and PR heads unknown: offline"),
        );
        assert!(
            !unknown.eligible && unknown.reason.contains("offline"),
            "{}",
            unknown.reason
        );
        // A session lease on the tree retains it, at scan and at removal.
        let held = lease(&main, "held", &tree);
        let leased = inspect_with(&main, &tree, false, "origin/main", &mut absent);
        assert!(
            !leased.eligible && leased.reason.contains("session lease still exists"),
            "{}",
            leased.reason
        );
        assert!(remove_with(&main, &row, "origin/main", &[], &mut absent).is_err());
        std::fs::remove_file(held).unwrap();
        // The HEAD moved since the scan: the stale plan removes nothing.
        git_ok(&tree, &["checkout", "-q", "--detach", &tip]);
        assert!(remove_with(&main, &row, "origin/main", &[], &mut absent).is_err());
        assert!(tree.exists());
        let row = inspect_with(&main, &tree, false, "origin/main", &mut absent);
        assert!(remove_with(&main, &row, "origin/main", &[], &mut absent).unwrap());
        assert!(!tree.exists());
    }

    #[test]
    fn bug_2587_detached_store_and_primary_trees_are_never_eligible() {
        // trace:BUG-2587 | ai:claude
        // trace:BUG-b6b1278890774ef993d2ebc327862470-352.ac82fd75 | ai:claude
        let (_tmp, main) = fixture();
        let detached_at = |path: &Path| {
            git_ok(
                &main,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "--detach",
                    path.to_str().unwrap(),
                    "origin/main",
                ],
            );
        };
        let kept = |path: &Path, row: &Candidate| {
            assert!(!row.eligible, "{}", row.reason);
            assert_eq!(row.reason, "protected store worktree");
            // A plan that claims eligibility is still refused at removal.
            let mut forged = row.clone();
            forged.eligible = true;
            let refused = remove_with(&main, &forged, "origin/main", &[], &mut absent);
            assert!(
                format!("{:#}", refused.unwrap_err()).contains("protected store worktree"),
                "removal must name the protection"
            );
            assert!(path.join("seed").exists());
            assert!(!inventory(&main)
                .unwrap()
                .iter()
                .any(|(listed, _)| same_path(listed, path)));
        };

        // The attached store, detached, clean, unleased, its HEAD published
        // on the remote: everything the detached path asks for, and kept.
        let store = main.join(".aida-store");
        detached_at(&store);
        let head = commit(&store, "requirement.yaml");
        git_ok(
            &store,
            &["push", "-q", "origin", "HEAD:refs/heads/aida-store"],
        );
        assert_eq!(linked_branch(&store).unwrap(), None);
        assert!(reachable_from(&main, &head, &remote_heads(&main, "origin").unwrap()).unwrap());
        let row = inspect_with(&main, &store, false, "origin/main", &mut absent);
        assert_eq!(row.head, None, "no HEAD evidence is read for a store");
        kept(&store, &row);
        // The same holds on the default branch, with no remote consulted.
        git_ok(&store, &["checkout", "-q", "--detach", "origin/main"]);
        let row = inspect_full(
            &main,
            &store,
            false,
            "origin/main",
            &mut |_, _, _| panic!("a store is never looked up on the forge"),
            &mut |_, _| panic!("a store needs no remote listing"),
        );
        kept(&store, &row);

        // A store the project configuration names, under any directory name.
        let named = main.parent().unwrap().join("team-store");
        detached_at(&named);
        let control = inspect_with(&main, &named, false, "origin/main", &mut absent);
        assert!(control.eligible, "{}", control.reason);
        std::fs::create_dir_all(main.join(".aida")).unwrap();
        std::fs::write(
            main.join(".aida/config.toml"),
            "[deployment]\nstore_path = '../team-store'\n",
        )
        .unwrap();
        // The attached store is gone, so the configured one resolves.
        git_ok(&main, &["worktree", "remove", "--force", ".aida-store"]);
        let row = inspect_with(&main, &named, false, "origin/main", &mut absent);
        kept(&named, &row);
        std::fs::remove_file(main.join(".aida/config.toml")).unwrap();

        // A tree holding the store layout, wherever it is and unconfigured.
        let layout = main.parent().unwrap().join("integ-store-copy");
        detached_at(&layout);
        std::fs::create_dir(layout.join("objects")).unwrap();
        std::fs::write(layout.join("objects/a.yaml"), "a").unwrap();
        std::fs::write(layout.join("metadata.yaml"), "m").unwrap();
        git_ok(&layout, &["add", "."]);
        git_ok(&layout, &["commit", "-qm", "store"]);
        git_ok(&layout, &["push", "-q", "origin", "HEAD:refs/pull/9/head"]);
        let row = inspect_with(&main, &layout, false, "origin/main", &mut absent);
        kept(&layout, &row);

        // The primary checkout, detached or presented as a linked worktree.
        git_ok(&main, &["checkout", "-q", "--detach", "origin/main"]);
        let row = inspect_with(&main, &main, false, "origin/main", &mut absent);
        assert!(!row.eligible);
        assert_eq!(row.reason, "protected main checkout");
        let other = main.parent().unwrap().join("other-primary");
        git_ok(
            main.parent().unwrap(),
            &[
                "clone",
                "-q",
                main.to_str().unwrap(),
                other.to_str().unwrap(),
            ],
        );
        git_ok(&other, &["checkout", "-q", "--detach"]);
        let row = inspect_with(&main, &other, false, "origin/main", &mut absent);
        assert!(!row.eligible);
        assert!(
            row.reason.starts_with("protected primary checkout"),
            "{}",
            row.reason
        );
    }

    // trace:BUG-2681 BUG-2684 TASK-3821 | ai:codex
    // Holder detection reads `/proc`; off Linux the scan reports no holders,
    // so the occupied/open-file refusals this test proves cannot occur there.
    // trace:TASK-3821 | ai:claude
    #[cfg(target_os = "linux")]
    #[test]
    fn bug_2684_floor_reclaims_ended_overlays_by_ownership() {
        let (_tmp, main) = fixture();
        let salvage = main.parent().unwrap().join("aida-seat-retained");
        std::fs::create_dir(&salvage).unwrap();
        std::fs::write(salvage.join("uncommitted"), "keep me").unwrap();
        let overlays = main.join("target/lane-overlay");
        for id in [
            "ended",
            "another-ended",
            "live",
            "occupied",
            "open-fd",
            ".unexpected",
            "stale.unknown",
        ] {
            let path = overlays.join(id);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("cache"), [0u8; 16]).unwrap();
        }
        // An overlay whose name is no session ID has an undetermined owner:
        // the young one is kept by the age guard, the aged one is reclaimed.
        // trace:BUG-2684 | ai:claude
        std::fs::File::open(overlays.join("stale.unknown"))
            .unwrap()
            .set_modified(
                std::time::SystemTime::now() - UNKNOWN_OWNER_GRACE - Duration::from_secs(60),
            )
            .unwrap();
        let ended = lease(&main, "ended", &salvage);
        std::fs::remove_file(ended).unwrap();
        lease(&main, "live", &main.parent().unwrap().join("another-seat"));
        // An unverified scan keeps the overlay. An empty proc root hides the
        // caller itself, so the refusal does not depend on host processes.
        // trace:TASK-3821 BUG-2926 | ai:claude
        let proc = tempfile::tempdir().unwrap();
        let refused = aida_core::worktree_holders::check_cache_removal_in(
            proc.path(),
            &overlays.join("ended"),
            std::process::id(),
        )
        .unwrap_err();
        let why = refused.unverified.unwrap_or_default();
        assert!(why.contains("not visible"), "{why}");
        assert!(overlays.join("ended").is_dir());
        let mut holder = std::process::Command::new("/bin/sleep")
            .arg("60")
            .current_dir(overlays.join("occupied"))
            .spawn()
            .unwrap();
        let open = std::fs::File::open(overlays.join("open-fd/cache")).unwrap();
        // Keep the real holder links without depending on unrelated host PIDs
        // surviving every scan and removal recheck.
        let view = test_proc::fixture_processes(Some(holder.id()));
        let (rows, _) = orphan_targets(&main, None, TARGET_GRACE);
        let timed_out = reclaim_lane_overlays(&main, Instant::now());
        let reclaimable = ["ended", "another-ended", "stale.unknown"];
        let reclaimable_paths = reclaimable.map(|id| overlays.join(id));
        let deadline = || Instant::now() + Duration::from_secs(20);
        // The fixture's `main` is a private tempdir, so every overlay the
        // reclaimer can see is one this test created. Prove that before each
        // pass, then require the credited bytes to equal exactly the 16-byte
        // fixture caches of the paths that pass removed: zeroing or inflating
        // the accumulator fails, and a repeated pass must credit nothing.
        // trace:TASK-3821 | ai:claude
        let fixture_ids = [
            "ended",
            "another-ended",
            "live",
            "occupied",
            "open-fd",
            ".unexpected",
            "stale.unknown",
        ];
        let present = || -> Vec<&str> {
            let on_disk: std::collections::BTreeSet<String> = std::fs::read_dir(&overlays)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            assert!(
                on_disk
                    .iter()
                    .all(|name| fixture_ids.contains(&name.as_str())),
                "overlay root holds entries this fixture did not create: {on_disk:?}"
            );
            fixture_ids
                .into_iter()
                .filter(|id| on_disk.contains(*id))
                .collect()
        };
        let reclaim_credits = |expected_removed: &[&str]| {
            let before = present();
            let freed = reclaim_lane_overlays(&main, deadline());
            let after = present();
            let removed: Vec<&str> = before
                .into_iter()
                .filter(|id| !after.contains(id))
                .collect();
            assert_eq!(removed, expected_removed, "overlays removed by this pass");
            assert_eq!(
                freed,
                16 * removed.len() as u64,
                "bytes credited for removed fixture overlays {removed:?}"
            );
        };
        reclaim_credits(&["ended", "another-ended", "stale.unknown"]);
        // Idempotence: nothing reclaimable remains while holders are live.
        reclaim_credits(&[]);
        holder.kill().unwrap();
        holder.wait().unwrap();
        drop(open);
        drop(view);
        let _view = test_proc::fixture_processes(None);

        assert_eq!(timed_out, 0);
        assert_eq!(
            rows.iter()
                .filter(|row| row.eligible && reclaimable_paths.contains(&row.path))
                .count(),
            3,
            "reasons: {:?}",
            rows.iter()
                .map(|row| (&row.path, &row.reason))
                .collect::<Vec<_>>()
        );
        assert!(rows.iter().any(|row| row.path == overlays.join("occupied")
            && !row.eligible
            && row.reason.contains("working directory")));
        assert!(rows.iter().any(|row| row.path == overlays.join("open-fd")
            && !row.eligible
            && row.reason.contains("cache open")));
        assert!(rows
            .iter()
            .any(|row| row.path == overlays.join(".unexpected")
                && !row.eligible
                && row
                    .reason
                    .contains("owner unknown; created or changed in the last 360 minutes")));
        assert!(rows
            .iter()
            .any(|row| row.path == overlays.join("stale.unknown")
                && row.eligible
                && row.reason.contains("no recognizable owning session")));
        for id in reclaimable {
            let path = overlays.join(id);
            let row = rows.iter().find(|row| row.path == path).unwrap();
            assert_eq!(row.bytes, 16, "estimated bytes for {id}");
            assert!(super::absent(&path).unwrap(), "{id} was retained");
        }
        for id in ["live", "occupied", "open-fd", ".unexpected"] {
            assert!(overlays.join(id).exists());
        }
        assert!(salvage.join("uncommitted").exists());
        let (rows, _) = orphan_targets(&main, None, TARGET_GRACE);
        for id in ["occupied", "open-fd"] {
            let path = overlays.join(id);
            let row = rows.iter().find(|row| row.path == path).unwrap();
            assert!(row.eligible, "{id}: {}", row.reason);
            assert_eq!(row.bytes, 16, "estimated bytes for {id}");
        }
        for pass in 0..2 {
            let expected: &[&str] = if pass == 0 {
                &["occupied", "open-fd"]
            } else {
                &[]
            };
            reclaim_credits(expected);
            for id in ["occupied", "open-fd"] {
                assert!(
                    super::absent(&overlays.join(id)).unwrap(),
                    "{id} was retained"
                );
            }
            for id in ["live", ".unexpected"] {
                assert!(overlays.join(id).is_dir(), "{id} was removed");
            }
        }
    }

    /// A readable neighbour that already runs is not in the view, so nothing it
    /// does later can make a removal scan refuse.
    // trace:BUG-2934 | ai:claude
    #[cfg(target_os = "linux")]
    #[test]
    fn bug_2934_fixture_view_holds_only_this_process() {
        let mut neighbour = std::process::Command::new("/bin/sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let readable = std::fs::read_link(format!("/proc/{}/cwd", neighbour.id()));
        let _view = test_proc::fixture_processes(None);
        let listed = std::fs::read_dir(test_proc::root()).map(|entries| {
            entries
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect::<std::collections::BTreeSet<_>>()
        });
        neighbour.kill().unwrap();
        neighbour.wait().unwrap();
        assert!(readable.is_ok(), "{readable:?}");
        let own = ["self".to_string(), std::process::id().to_string()];
        assert_eq!(listed.unwrap(), own.into());
    }

    /// The verdicts on an ended overlay behind the skipped `holder` (proc dir `real`).
    // trace:TASK-3793 | ai:claude
    #[cfg(target_os = "linux")]
    fn check_layer_proof(main: &Path, holder: u32, real: &Path) {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let main = main.canonicalize().unwrap();
        let t = main.parent().unwrap().to_path_buf();
        let cand = main.join("target/lane-overlay/ended");
        for dir in [cand.join("lower/a:b"), t.join("base"), t.join("data")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        symlink(cand.join("lower"), t.join("live")).unwrap();
        symlink("nowhere", t.join("dang")).unwrap();
        // The view: we and the holder (mountinfo supplied),
        // and pid 77, a readable process of ours whose root is `/`.
        let _view = test_proc::mountinfo("");
        let (proc, me) = (test_proc::root(), std::process::id());
        for pid in [me, 77] {
            std::fs::create_dir(proc.join(pid.to_string())).unwrap();
        }
        symlink("/", proc.join("77/root")).unwrap();
        let held = format!("{holder}.mountinfo");
        symlink(real, proc.join(holder.to_string())).unwrap();
        let host = layers::fixture_rows(&cand);
        let set = |ours: &str, holders: &str, other: &str| {
            for (file, rows) in [
                ("self/mountinfo", ours),
                (&*format!("{me}/mountinfo"), ours),
                (&held, holders),
                ("77/mountinfo", other),
            ] {
                std::fs::write(proc.join(file), format!("{host}{rows}")).unwrap();
            }
        };
        let overlay = |opts: &str| format!("900001 1 0:999 / /m rw - overlay none rw,{opts}\n");
        let owners = target_owners(&main).unwrap();
        let verdict = || match target_verdict(LANE_OVERLAY, &cand, &owners, UNKNOWN_OWNER_GRACE) {
            Ok(verdict) => verdict.expect("the owner is gone"),
            Err(why) => (false, format!("{why:#}")),
        };
        let who = format!(r"pid {holder} (forged\x0apid 1)");
        let free = format!(
            "build output of an ended session; uninspectable {who}, no mounted layer overlaps"
        );
        let unproven = format!("holder uninspectable: {who}; layer overlap unproven: ");
        let (c, t, up) = (cand.display(), t.display(), main.join("target"));
        let apart = overlay(&format!("lowerdir={t}/base::{t}/data"));
        let tmpfs = "900002 1 0:998 / /n rw - tmpfs none rw\n";
        let (up, lanes) = (up.display(), up.join("lane-overlay/"));
        let mut wrong = Vec::new();
        let mut check = |name: &str, want: bool| {
            let (eligible, why) = verdict();
            let named = why == free || (!want && why.starts_with(&unproven));
            if eligible != want || !named {
                wrong.push(format!("{name}: eligible={eligible}: {why}"));
            }
        };
        for (name, opts) in [
            ("(a) symlink", format!("lowerdir={t}/live")),
            (
                "(b) //",
                format!("lowerdir={}/ended/lower", lanes.display()),
            ),
            ("(c) escaped colon", format!("lowerdir={c}/lower/a\\134:b")),
            ("(d) lowerdir+", format!("lowerdir+={c}/lower")),
            ("(e) datadir+", format!("datadir+={c}/lower")),
            ("(f) dangling", format!("lowerdir={t}/dang")),
            ("(g) candidate inside", format!("lowerdir={up}")),
        ] {
            let row = overlay(&opts);
            set(&row, &row, &row);
            check(name, false);
            set("", "", &row);
            check(&format!("{name}, foreign set"), false);
        }
        set("", &apart, "");
        let root_read = real.join("root").read_link().is_ok();
        check("(h) foreign overlay, free if root is read", root_read);
        set("", "", &apart.replace("900001", "x"));
        check("overlay row without a mount ID", false);
        set("", "", "");
        check("no overlay", true);
        set(&apart, &apart, &apart);
        check("unrelated layers", true);
        set("", "", &apart);
        check("unrelated layers in a foreign set", true);
        set("", tmpfs, "");
        check("foreign set without overlay", true);
        set("", "", "");
        let moved = host.replace(" rw\n", " ro\n");
        let own = proc.join("self/mountinfo");
        layers::BEFORE_REREAD.set(Some(Box::new(move || std::fs::write(own, moved).unwrap())));
        check("RECYCLE: used rows changed before the re-read", false);
        assert!(wrong.is_empty(), "WRONG ROWS: {wrong:#?}");
        set("", "", "");
        let info = proc.join("77/mountinfo");
        std::fs::set_permissions(&info, std::fs::Permissions::from_mode(0)).unwrap();
        let (eligible, why) = verdict();
        assert!(
            !eligible && why.contains("opening") && why.contains("77/mountinfo"),
            "(i) {why}"
        );
        std::fs::set_permissions(&info, std::fs::Permissions::from_mode(0o600)).unwrap();

        // Eligible at the scan, then a layer inside it is mounted: kept.
        let scan = || {
            let (rows, _) = orphan_targets(&main, None, TARGET_GRACE);
            rows.into_iter().find(|row| row.path == cand).unwrap()
        };
        let row = scan();
        assert!(row.eligible, "{}", row.reason);
        set("", "", &overlay(&format!("lowerdir={t}/live")));
        let kept = remove_target(&main, &row).map_err(|why| format!("{why:#}"));
        assert!(
            cand.is_dir() && kept.as_ref().is_err_and(|why| why.starts_with(&unproven)),
            "APPEARED: {kept:?}"
        );
        set("", "", "");
        assert!(remove_target(&main, &scan()).unwrap());
        assert!(super::absent(&cand).unwrap(), "eligible control was kept");
    }

    // trace:TASK-3793 | ai:claude
    #[cfg(target_os = "linux")]
    #[test]
    fn task_3793_uninspectable_process_is_named_and_judged_by_the_layer_proof() {
        use aida_core::worktree_holders as holders;
        let _env = crate::test_env::EnvVarGuard::set(holders::TRUST_PID_NAMESPACE_ENV, "1");
        let (_tmp, main) = fixture();
        let overlay = main.join("target/lane-overlay/ended");
        std::fs::create_dir_all(&overlay).unwrap();
        // SAFETY: until it is killed, the child makes only raw system calls.
        let child = unsafe { libc::fork() };
        if child == 0 {
            unsafe {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                libc::syscall(libc::SYS_close_range, 3, libc::c_uint::MAX, 0);
                libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
                libc::prctl(libc::PR_SET_NAME, c"forged\npid 1".as_ptr());
                loop {
                    libc::pause();
                }
            }
        }
        assert!(child > 0, "fork: {}", std::io::Error::last_os_error());
        let (pid, proc) = (child as u32, PathBuf::from(format!("/proc/{child}")));
        let deadline = Instant::now() + Duration::from_secs(20);
        while std::fs::read(proc.join("comm")).unwrap() != b"forged\npid 1\n" {
            assert!(Instant::now() < deadline, "child never became ready");
            std::thread::sleep(Duration::from_millis(5));
        }
        let cwd = std::fs::read_link(proc.join("cwd")).map_err(|e| e.raw_os_error());
        let _view = test_proc::fixture_processes(Some(pid));
        let (root, me) = (test_proc::root(), std::process::id());
        let skipped = holders::check_cache_removal_in(&root, &overlay, me);
        let wrapper = holders::check_cache_unheld_in(&root, &overlay, me);
        let public = holders::check_cache_removal(&overlay);
        if cwd == Err(Some(libc::EACCES)) {
            check_layer_proof(&main, pid, &proc); // a panic here also ends the child
        }
        // SAFETY: our own unreaped child.
        unsafe { (libc::kill(child, 9), libc::waitpid(child, &mut 0, 0)) };
        if cwd != Err(Some(libc::EACCES)) {
            println!("SKIPPED non-dumpable holder: no EACCES on its cwd here: {cwd:?}");
            return;
        }
        let comm = r"forged\x0apid 1".to_string();
        let reason = format!("holder uninspectable: pid {pid} ({comm}); retained");
        assert_eq!(skipped.unwrap(), [(pid, comm)]);
        let wrapper = wrapper.expect_err("WRAPPER: cache freed on a skip");
        assert_eq!(wrapper.unverified.as_ref(), Some(&reason));
        assert!(public.is_err(), "WRAPPER: public check freed on a skip");
        println!("RAN non-dumpable holder: {reason}");
    }

    /// cwd, root and exe are read and outside; the open files cannot be listed.
    // trace:TASK-3793 | ai:claude
    #[cfg(target_os = "linux")]
    #[test]
    fn task_3793_process_with_unlisted_open_files_is_judged_by_the_layer_proof() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let trust = aida_core::worktree_holders::TRUST_PID_NAMESPACE_ENV;
        let _env = crate::test_env::EnvVarGuard::set(trust, "1");
        let (_tmp, main) = fixture();
        let tmp = tempfile::tempdir().unwrap();
        let (dir, fd) = (tmp.path(), tmp.path().join("fd"));
        ["cwd", "root", "exe"].map(|link| symlink("/", dir.join(link)).unwrap());
        let uid = unsafe { libc::geteuid() };
        let status = format!("Uid:\t{uid}\t{uid}\t{uid}\t{uid}\n");
        std::fs::write(dir.join("status"), status).unwrap();
        std::fs::write(dir.join("stat"), "1 (x) S 1 1 1 0").unwrap();
        std::fs::write(dir.join("comm"), "forged\npid 1\n").unwrap();
        std::fs::create_dir(&fd).unwrap();
        std::fs::set_permissions(&fd, PermissionsExt::from_mode(0)).unwrap();
        if std::fs::read_dir(&fd).is_ok() {
            return println!("SKIPPED refused fd listing: mode 000 is readable here (root)");
        }
        check_layer_proof(&main, 4_300_000, dir); // above the kernel's highest pid
        std::fs::set_permissions(&fd, PermissionsExt::from_mode(0o700)).unwrap();
    }

    // trace:BUG-2684 | ai:codex
    #[test]
    fn bug_2684_mount_inventory_retains_direct_and_private_overlay_mounts() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().canonicalize().unwrap().join("young overlay");
        std::fs::create_dir(&path).unwrap();
        let proc_root = temp.path().join("proc");
        std::fs::create_dir_all(proc_root.join("self")).unwrap();
        std::fs::create_dir(proc_root.join("234")).unwrap();
        let host = proc_root.join("self/mountinfo");
        let private = proc_root.join("234/mountinfo");
        let root_mount = "23 1 0:1 / / rw - tmpfs tmpfs rw\n";
        std::fs::write(&host, root_mount).unwrap();
        let encoded = path.to_str().unwrap().replace(' ', "\\040");
        std::fs::write(
            &private,
            format!("24 23 0:2 / /seat/agent rw - overlay overlay rw,upperdir={encoded}/upper,workdir={encoded}/work\n"),
        ).unwrap();
        assert!(check_overlay_mounts(&proc_root, &path)
            .unwrap_err()
            .to_string()
            .contains("234/mountinfo"));
        std::fs::write(
            &private,
            format!("24 23 0:2 / {encoded}-other rw - tmpfs tmpfs rw\n"),
        )
        .unwrap();
        check_overlay_mounts(&proc_root, &path).unwrap();
        std::fs::write(
            &host,
            format!("{root_mount}25 23 0:3 / {encoded}/child rw - tmpfs tmpfs rw\n"),
        )
        .unwrap();
        assert!(check_overlay_mounts(&proc_root, &path)
            .unwrap_err()
            .to_string()
            .contains("overlay is mounted"));

        // A bind mount whose source lies inside the candidate is named only by
        // device and path inside that filesystem, and may be mounted anywhere,
        // on any filesystem type.
        // trace:BUG-2684 | ai:claude
        std::fs::write(&host, root_mount).unwrap();
        for (bind, kept) in [
            (
                format!("26 23 0:1 {encoded}/upper /some/other/cache rw - ext4 /dev/sda1 rw\n"),
                true,
            ),
            (
                format!("26 23 0:1 {encoded} /cache rw - xfs /dev/sda1 rw\n"),
                true,
            ),
            (
                format!("26 23 0:9 {encoded}/upper /some/other/cache rw - ext4 /dev/sdb1 rw\n"),
                false,
            ),
            (
                format!("26 23 0:1 {encoded}-other/upper /cache rw - ext4 /dev/sda1 rw\n"),
                false,
            ),
        ] {
            std::fs::write(&private, &bind).unwrap();
            assert_eq!(
                check_overlay_mounts(&proc_root, &path).is_err(),
                kept,
                "{bind}"
            );
        }
        // The candidate resolves through a mount rooted at a subtree.
        let parent = path.parent().unwrap().to_str().unwrap();
        std::fs::write(
            &host,
            format!("{root_mount}27 23 0:4 /vol {parent} rw - btrfs /dev/sdc rw\n"),
        )
        .unwrap();
        std::fs::write(
            &private,
            "28 23 0:4 /vol/young\\040overlay/upper /c rw - btrfs /dev/sdc rw\n",
        )
        .unwrap();
        assert!(check_overlay_mounts(&proc_root, &path).is_err());
        std::fs::write(
            &private,
            format!("28 23 0:4 {encoded}/upper /c rw - btrfs /dev/sdc rw\n"),
        )
        .unwrap();
        check_overlay_mounts(&proc_root, &path).unwrap();
        // Without a mount to attribute the candidate to, bind mounts of it
        // cannot be ruled out.
        std::fs::write(&host, "23 1 0:1 / /elsewhere rw - tmpfs tmpfs rw\n").unwrap();
        assert!(check_overlay_mounts(&proc_root, &path)
            .unwrap_err()
            .to_string()
            .contains("cannot attribute"));
    }

    #[test]
    fn bug_2651_orphan_overlays_reclaim_but_seat_targets_remain_report_only() {
        // trace:BUG-2587 | ai:claude
        // trace:BUG-b6b1278890774ef993d2ebc327862470-352.acd1fb99 | ai:claude
        use std::os::unix::fs::PermissionsExt;
        let (_tmp, main) = fixture();
        let tree = linked(&main, "feature");
        lease(&main, "live", &main.parent().unwrap().join("leased-seat"));
        let overlays = main.join("target/lane-overlay");
        let targets = main.join("target/worktrees");
        for dir in [
            overlays.join("live/upper"),
            overlays.join("gone/upper/agent"),
            overlays.join("gone/work/work"),
            targets.join("feature"),
            targets.join("leased-seat"),
            targets.join("vanished/agent"),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(overlays.join(".lock"), "").unwrap();
        std::fs::write(overlays.join("live/upper/lib"), [0u8; 10]).unwrap();
        std::fs::write(overlays.join("gone/upper/agent/lib"), [0u8; 1000]).unwrap();
        std::fs::write(targets.join("feature/lib"), [0u8; 10]).unwrap();
        std::fs::write(targets.join("vanished/agent/lib"), [0u8; 500]).unwrap();
        // The kernel leaves an overlay's scratch directory unreadable.
        let scratch = overlays.join("gone/work/work");
        std::fs::set_permissions(&scratch, std::fs::Permissions::from_mode(0)).unwrap();

        // A young seat target retains the report's age guard. An ended
        // overlay is already eligible, including its mode-zero scratch dir.
        let _view = test_proc::fixture_processes(None);
        let (young, _) = orphan_targets(&main, None, TARGET_GRACE);
        assert_eq!(young.len(), 2);
        assert!(young[0].eligible, "{}", young[0].reason);
        assert!(!young[1].eligible && young[1].reason.contains("last 10 minutes"));

        let (rows, deferred) = orphan_targets(&main, None, Duration::ZERO);
        assert_eq!(deferred, 0);
        let found: Vec<_> = rows
            .iter()
            .map(|row| {
                (
                    row.kind,
                    row.path.clone(),
                    row.eligible,
                    row.reason.as_str(),
                )
            })
            .collect();
        assert_eq!(
            found,
            vec![
                (
                    LANE_OVERLAY,
                    overlays.join("gone"),
                    true,
                    "build output of an ended session"
                ),
                (
                    SEAT_TARGET,
                    targets.join("vanished"),
                    true,
                    "build output of a removed worktree; report-only, retained"
                ),
            ]
        );
        assert!(rows[0].bytes >= 1000 && rows[0].bytes_complete);
        assert!(rows[1].bytes >= 500 && rows[1].bytes_complete);
        // An exhausted budget defers every directory instead of guessing.
        let (none, deferred) = orphan_targets(&main, Some(Instant::now()), Duration::ZERO);
        assert!(none.is_empty());
        assert_eq!(deferred, 5);

        // Any other unreadable directory keeps the measured bytes and leaves
        // the size incomplete: one case per condition of the exception.
        // trace:TASK-3793 | ai:claude
        assert!(empty_dir_links(2, 4096) && empty_dir_links(1, 0));
        assert!(!empty_dir_links(1, 12) && !empty_dir_links(3, 4096));
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            let perm = |dir: &Path, bits| {
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(bits)).unwrap()
            };
            let mode = |dir: &Path, bits| {
                perm(dir, bits);
                let denied = std::fs::read_dir(dir).map(|_| ()).unwrap_err().kind();
                assert_eq!(denied, std::io::ErrorKind::PermissionDenied);
            };
            let sizes = || -> Vec<(bool, bool)> {
                let rows = orphan_targets(&main, None, Duration::ZERO).0;
                rows.iter()
                    .map(|r| (r.bytes >= 500, r.bytes_complete))
                    .collect()
            };
            mode(&scratch, 0);
            let locked = targets.join("vanished/agent/locked");
            std::fs::create_dir_all(&locked).unwrap();
            std::fs::write(locked.join("lib"), [0u8; 700]).unwrap();
            mode(&locked, 0);
            assert_eq!(sizes(), vec![(true, true), (true, false)]);
            perm(&locked, 0o755);
            std::fs::remove_dir_all(&locked).unwrap();
            // An empty mode-000 work/work outside a lane overlay.
            let elsewhere = targets.join("vanished/work/work");
            std::fs::create_dir_all(&elsewhere).unwrap();
            mode(&elsewhere, 0);
            assert_eq!(sizes(), vec![(true, true), (true, false)]);
            perm(&elsewhere, 0o755);
            std::fs::remove_dir_all(targets.join("vanished/work")).unwrap();
            // The scratch directory unreadable, but not mode 000.
            mode(&scratch, 0o300);
            assert_eq!(sizes(), vec![(true, false), (true, true)]);
            // The scratch directory with a subdirectory in it.
            std::fs::create_dir(scratch.join("index")).unwrap();
            mode(&scratch, 0);
            assert_eq!(sizes(), vec![(true, false), (true, true)]);
            perm(&scratch, 0o700);
        }

        // A session that starts after the scan keeps its overlay.
        let reborn = lease(&main, "gone", &tree);
        assert!(remove_target(&main, &rows[0]).is_err());
        std::fs::remove_file(reborn).unwrap();
        assert!(remove_target(&main, &rows[0]).unwrap());
        assert!(!rows[0].path.exists());
        assert!(remove(&main, &rows[1], "origin/main").is_err());
        assert!(rows[1].path.exists());
        assert!(overlays.join("live").exists());
        // Only a direct child of the two per-seat roots is ever removed.
        let mut stray = rows[1].clone();
        stray.path = main.join("target/agent");
        std::fs::create_dir_all(&stray.path).unwrap();
        stray.identity = Some(crate::seat_clone::dir_identity(&stray.path).unwrap());
        assert!(remove_target(&main, &stray).is_err());
        assert!(stray.path.exists());
    }

    fn closed(_: &Path, _: &str, _: &str) -> Observed<bool> {
        Observed::Known(true)
    }
    fn absent(_: &Path, _: &str, _: &str) -> Observed<bool> {
        Observed::Known(false)
    }

    #[test]
    fn task_1222_toon_report_preserves_counts_bytes_and_quoted_paths() {
        let report = serde_json::json!({
            "dry_run":true, "scanned":1, "eligible":0, "kept":1, "removed":0,
            "failures":0, "reclaimable_bytes":0, "freed_bytes":0, "bytes_complete":false,
            "items":[{"path":"seat,one", "clone":true, "branch":null,
                "head":null, "bytes":42, "eligible":false, "removed":false,
                "reason":"retained, dirty", "bytes_complete":false}]
        });
        let output = render_toon(&report);
        assert!(output.contains("kept: 1"));
        assert!(output.contains("freed_bytes: 0"));
        let table = crate::toon::parse_table(&output[output.find("items[").unwrap()..]).unwrap();
        assert_eq!(table.rows.len(), 1);
        assert_eq!(table.rows[0][0], "seat,one");
        assert_eq!(table.rows[0][4], "42");
        assert_eq!(table.rows[0][7], "retained, dirty");
        assert_eq!(table.rows[0][8], "false");
        assert!(output.contains("bytes_complete: false"));
    }

    #[test]
    fn task_1222_linked_preview_and_removal_revalidate_dirty_and_locks() {
        // trace:TASK-1222.acfbfd06 | ai:codex
        // trace:TASK-1222.ac5418e8 | ai:codex
        let (_tmp, main) = fixture();
        let tree = linked(&main, "feature");
        let plan = inspect_with(&main, &tree, false, "origin/main", &mut absent);
        assert!(plan.eligible, "{}", plan.reason);
        assert!(plan.bytes > 0);
        assert!(tree.exists(), "preview must not remove");
        std::fs::write(tree.join("untracked"), "precious").unwrap();
        assert!(remove_with(&main, &plan, "origin/main", &[], &mut absent).is_err());
        assert!(tree.exists());
        std::fs::remove_file(tree.join("untracked")).unwrap();
        git_ok(&main, &["worktree", "lock", tree.to_str().unwrap()]);
        let locked = inspect_with(&main, &tree, false, "origin/main", &mut absent);
        assert!(
            !locked.eligible && locked.reason.contains("lock"),
            "{}",
            locked.reason
        );
        git_ok(&main, &["worktree", "unlock", tree.to_str().unwrap()]);
        assert!(remove_with(&main, &plan, "origin/main", &[], &mut absent).unwrap());
        assert!(!tree.exists());
        assert!(git(&main, &["rev-parse", "--verify", "refs/heads/feature"]).is_err());
        assert!(main.join("seed").exists());
    }

    #[test]
    fn task_1222_replaced_directory_is_retained() {
        let (_tmp, main) = fixture();
        let tree = linked(&main, "feature");
        let row = inspect_with(&main, &tree, false, "origin/main", &mut absent);
        assert!(row.eligible, "{}", row.reason);
        let moved = tree.with_extension("original");
        std::fs::rename(&tree, &moved).unwrap();
        std::fs::create_dir(&tree).unwrap();
        std::fs::write(tree.join("precious"), "replacement").unwrap();
        assert!(remove_with(&main, &row, "origin/main", &[], &mut absent).is_err());
        assert!(tree.join("precious").exists());
        assert!(moved.join("seed").exists());
    }

    #[test]
    fn task_1222_linked_closed_pr_and_unknown_or_reopened_pr() {
        // trace:TASK-1222.acfbfd06 | ai:codex
        // trace:TASK-1222.ac5418e8 | ai:codex
        let (_tmp, main) = fixture();
        let tree = linked(&main, "unmerged");
        std::fs::write(tree.join("new"), "published work").unwrap();
        git_ok(&tree, &["add", "."]);
        git_ok(&tree, &["commit", "-qm", "new"]);
        assert!(!inspect_with(&main, &tree, false, "origin/main", &mut absent).eligible);
        let row = inspect_with(&main, &tree, false, "origin/main", &mut closed);
        assert!(row.eligible, "{}", row.reason);
        assert!(
            remove_with(&main, &row, "origin/main", &[], &mut absent).is_err(),
            "reopened PR must keep tree"
        );
        let unknown = inspect_with(&main, &tree, false, "origin/main", &mut |_, _, _| {
            Observed::Transient("offline".into())
        });
        assert!(!unknown.eligible);
        assert!(remove_with(&main, &row, "origin/main", &[], &mut closed).unwrap());
    }

    #[test]
    fn task_1222_ownership_unknown_and_locks_keep_linked_tree() {
        // trace:TASK-1222.acfbfd06 | ai:codex
        // trace:TASK-1222.ac5418e8 | ai:codex
        let (_tmp, main) = fixture();
        let tree = linked(&main, "feature");
        crate::worktree_lock::acquire(&main, &tree, "advisor").unwrap();
        let locked = inspect_with(&main, &tree, false, "origin/main", &mut absent);
        assert!(!locked.eligible, "{}", locked.reason);
        crate::worktree_lock::release(&main, &tree).unwrap();
        let dir = aida_core::liveness::leases_dir(&main);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("broken.toml"), "not a valid lease").unwrap();
        assert!(!inspect_with(&main, &tree, false, "origin/main", &mut absent).eligible);
        assert!(tree.exists());
    }

    #[test]
    fn task_1222_unreadable_ownership_directory_retains_worktree() {
        let (_tmp, main) = fixture();
        let tree = linked(&main, "feature");
        let dir = aida_core::liveness::leases_dir(&main);
        std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(main.join("missing-sessions"), &dir).unwrap();
        let row = inspect_with(&main, &tree, false, "origin/main", &mut absent);
        assert!(
            !row.eligible && row.reason.contains("unreadable session ownership"),
            "{}",
            row.reason
        );
        assert!(tree.join("seed").exists());
    }

    #[test]
    fn task_1222_ended_clone_requires_origin_coverage_and_closed_pr() {
        // The fixture supplies its writer inventory independently of host processes.
        // trace:BUG-2587 | ai:codex
        let _writers = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
        // trace:TASK-1222.ac683e0c | ai:codex
        // trace:TASK-1222.ac5418e8 | ai:codex
        let (_tmp, main) = fixture();
        let clone = main.parent().unwrap().join("aida-seat-project-test");
        git_ok(&main, &["checkout", "-qb", "host-only"]);
        std::fs::write(main.join("host-note"), "host history").unwrap();
        git_ok(&main, &["add", "."]);
        git_ok(&main, &["commit", "-qm", "host only"]);
        git_ok(&main, &["tag", "host-backup"]);
        git_ok(&main, &["checkout", "-q", "main"]);
        crate::seat_clone::create(&main, &clone, "feature", "origin/main").unwrap();
        // Legacy host-cloned seats inherited host-local tags. Current origin
        // clones need the same ref installed explicitly to model that layout.
        let host_tag = git_ok(&main, &["rev-parse", "refs/tags/host-backup"]);
        git_ok(&clone, &["update-ref", "refs/tags/host-backup", &host_tag]);
        assert_eq!(
            git_ok(&clone, &["rev-parse", "refs/tags/host-backup"]),
            host_tag
        );
        git_ok(&clone, &["branch", "seat-at-host-tag", &host_tag]);
        assert!(!inspect_with(&main, &clone, true, "origin/main", &mut closed).eligible);
        git_ok(&clone, &["branch", "-D", "seat-at-host-tag"]);
        let target = main
            .join("target/worktrees")
            .join(clone.file_name().unwrap());
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("cache"), "build cache").unwrap();
        let row = inspect_with(&main, &clone, true, "origin/main", &mut closed);
        assert!(row.eligible, "{}", row.reason);
        assert_eq!(row.bytes, bytes(&clone).unwrap().0);
        assert!(inventory(&main)
            .unwrap()
            .iter()
            .any(|(p, c)| p == &clone && *c));
        assert!(!inspect_with(&main, &clone, true, "origin/main", &mut absent).eligible);
        // A lease is still owning even when its PID has exited.
        let dir = aida_core::liveness::leases_dir(&main);
        std::fs::create_dir_all(&dir).unwrap();
        let lease = format!("id = 'gc-test'\nscope = 'TASK-1222'\nslug = 'test'\nowner = 'test'\nworktree_path = '{}'\nbranch = 'feature'\nstarted_at = '2026-10-01T00:00:00Z'\nhostname = 'test'\ntree_kind = 'clone'\nactive_pid = 4294967294\n", clone.display());
        let lease_path = dir.join("gc-test.toml");
        std::fs::write(&lease_path, lease).unwrap();
        let held = inspect_with(&main, &clone, true, "origin/main", &mut closed);
        assert!(
            !held.eligible && held.reason.contains("lease"),
            "{}",
            held.reason
        );
        std::fs::remove_file(lease_path).unwrap();
        std::fs::write(clone.join("precious"), "uncommitted").unwrap();
        assert!(remove_with(&main, &row, "origin/main", &[], &mut closed).is_err());
        std::fs::remove_file(clone.join("precious")).unwrap();
        // Use the accessor's sandboxed commit interface in production; fixture
        // Git is deliberately allowed by the shared test command builder.
        git_ok(&clone, &["config", "user.email", "test@example.com"]);
        git_ok(&clone, &["config", "user.name", "Test"]);
        std::fs::write(clone.join("new"), "local-only commit").unwrap();
        git_ok(&clone, &["add", "."]);
        git_ok(&clone, &["commit", "-qm", "local"]);
        let missing = inspect_with(&main, &clone, true, "origin/main", &mut closed);
        assert!(
            !missing.eligible && missing.reason.contains("missing from origin"),
            "{}",
            missing.reason
        );
        // A second remote's ref is insufficient; only origin grants coverage.
        let head = git_ok(&clone, &["rev-parse", "HEAD"]);
        git_ok(
            &clone,
            &["update-ref", "refs/remotes/backup/feature", &head],
        );
        assert!(!inspect_with(&main, &clone, true, "origin/main", &mut closed).eligible);
        // A forged seat-local origin ref cannot supply host origin evidence.
        git_ok(&clone, &["update-ref", "refs/remotes/origin/forged", &head]);
        assert!(!inspect_with(&main, &clone, true, "origin/main", &mut closed).eligible);
        git_ok(&clone, &["push", "-q", "origin", "HEAD:refs/heads/feature"]);
        let published = inspect_with(&main, &clone, true, "origin/main", &mut closed);
        assert!(published.eligible, "{}", published.reason);
        // A squash merge / closed PR can leave only its origin PR ref. The
        // source head is not an ancestor of main, and no tracking ref in the
        // clone or host may serve as a substitute for that advertisement.
        let origin = main.parent().unwrap().join("origin.git");
        git_ok(
            &main,
            &[
                "fetch",
                "-q",
                "--no-write-fetch-head",
                "origin",
                "refs/heads/feature:refs/aida/gc-fixture-source",
            ],
        );
        git_ok(&main, &["merge", "--squash", "refs/aida/gc-fixture-source"]);
        git_ok(&main, &["commit", "-qm", "squash"]);
        git_ok(&main, &["push", "-q", "origin", "main"]);
        git_ok(&main, &["update-ref", "-d", "refs/aida/gc-fixture-source"]);
        git_ok(&main, &["update-ref", "-d", "refs/remotes/origin/feature"]);
        assert_ne!(
            git_ok(
                &main,
                &["rev-list", "--count", &format!("origin/main..{head}")]
            ),
            "0"
        );
        git_ok(&origin, &["update-ref", "refs/pull/1/head", &head]);
        git_ok(&clone, &["push", "-q", "origin", ":refs/heads/feature"]);
        git_ok(&clone, &["update-ref", "-d", "refs/remotes/origin/feature"]);
        git_ok(&clone, &["update-ref", "-d", "refs/remotes/origin/forged"]);
        git_ok(&clone, &["update-ref", "-d", "refs/remotes/backup/feature"]);
        let published = inspect_with(&main, &clone, true, "origin/main", &mut closed);
        assert!(published.eligible, "{}", published.reason);
        std::fs::write(clone.join("new"), "stashed work").unwrap();
        git_ok(&clone, &["stash", "push", "-qm", "keep"]);
        let stashed = inspect_with(&main, &clone, true, "origin/main", &mut closed);
        assert!(
            !stashed.eligible && stashed.reason.contains("missing from origin"),
            "{}",
            stashed.reason
        );
        git_ok(&clone, &["stash", "drop", "-q"]);
        git_ok(&clone, &["checkout", "-qb", "spare"]);
        std::fs::write(clone.join("side"), "work on another branch").unwrap();
        git_ok(&clone, &["add", "."]);
        git_ok(&clone, &["commit", "-qm", "side"]);
        git_ok(&clone, &["checkout", "-q", "feature"]);
        let side = inspect_with(&main, &clone, true, "origin/main", &mut closed);
        assert!(
            !side.eligible && side.reason.contains("missing from origin"),
            "{}",
            side.reason
        );
        git_ok(&clone, &["tag", "seat-only", "spare"]);
        git_ok(&clone, &["branch", "-D", "spare"]);
        assert!(!inspect_with(&main, &clone, true, "origin/main", &mut closed).eligible);
        git_ok(&clone, &["tag", "-f", "host-backup", "seat-only"]);
        git_ok(&clone, &["tag", "-d", "seat-only"]);
        assert!(!inspect_with(&main, &clone, true, "origin/main", &mut closed).eligible);
        git_ok(&clone, &["tag", "-d", "host-backup"]);
        // trace:TASK-3122 | ai:codex
        {
            let _unknown = aida_core::mailbox_lifecycle::activation::test_writer_scan(false);
            let refusal = remove_with(&main, &published, "origin/main", &[], &mut closed)
                .unwrap_err()
                .to_string();
            assert!(
                refusal.contains("fresh writer-admission scan could not verify every mail writer"),
                "{refusal}"
            );
            assert!(clone.join("seed").is_file());
        }
        assert!(remove_with(&main, &published, "origin/main", &[], &mut closed).unwrap());
        assert!(!clone.exists());
        assert!(target.join("cache").exists());
        assert!(crate::seat_clone::pinned_base(&main, &clone).is_none());
    }

    #[test]
    fn task_1222_never_counts_symlink_targets_or_accepts_foreign_clone() {
        let (_tmp, main) = fixture();
        let link = main.parent().unwrap().join("aida-seat-foreign");
        std::os::unix::fs::symlink(&main, &link).unwrap();
        assert_eq!(bytes(&link).unwrap(), (0, true));
        assert!(!inventory(&main).unwrap().iter().any(|(p, _)| p == &link));
        assert!(!inspect_with(&main, &main, false, "origin/main", &mut closed).eligible);
        let clone = main.parent().unwrap().join("aida-seat-project-test");
        crate::seat_clone::create(&main, &clone, "feature", "origin/main").unwrap();
        let marker_path = clone.join(aida_core::seat_clone_detect::MARKER_RELATIVE);
        let mut marker: crate::seat_clone::SeatCloneMarker =
            toml::from_str(&std::fs::read_to_string(&marker_path).unwrap()).unwrap();
        marker.main = main.parent().unwrap().to_owned();
        std::fs::write(marker_path, toml::to_string(&marker).unwrap()).unwrap();
        let row = inspect_with(&main, &clone, true, "origin/main", &mut closed);
        assert!(
            !row.eligible && row.reason.contains("another project"),
            "{}",
            row.reason
        );
    }

    /// A seat whose one unpushed commit is the clean automatic merge of
    /// origin's main into its published branch, behind a GitHub origin URL.
    // trace:BUG-2868 | ai:claude
    fn merge_seat() -> (tempfile::TempDir, PathBuf, PathBuf, [String; 2]) {
        let (tmp, main) = fixture();
        let clone = main.parent().unwrap().join("aida-seat-project-merge");
        crate::seat_clone::create(&main, &clone, "feature", "origin/main").unwrap();
        git_ok(&clone, &["config", "user.email", "test@example.com"]);
        git_ok(&clone, &["config", "user.name", "Test"]);
        let source = commit(&clone, "work");
        git_ok(&clone, &["push", "-q", "origin", "HEAD:refs/heads/feature"]);
        commit(&main, "upstream");
        git_ok(&main, &["push", "-q", "origin", "main"]);
        git_ok(&clone, &["fetch", "-q", "origin"]);
        git_ok(&clone, &["merge", "-q", "--no-edit", "origin/main"]);
        let merge = git_ok(&clone, &["rev-parse", "HEAD"]);
        github_origin(&main, "https://github.com/aida/fixture.git");
        (tmp, main, clone, [merge, source])
    }
    fn github_origin(main: &Path, url: &str) {
        let origin = main.parent().unwrap().join("origin.git");
        let key = format!("url.{}.insteadOf", origin.display());
        git_ok(main, &["config", "--add", &key, url]);
        git_ok(main, &["remote", "set-url", "origin", url]);
    }

    fn note(main: &Path, clone: &Path, merge: &str) {
        let dir = main.join(".aida/salvage").join(clone.file_name().unwrap());
        std::fs::create_dir_all(&dir).unwrap();
        let body = format!("merge = '{merge}'\n");
        std::fs::write(dir.join("merge-only-note.toml"), body).unwrap();
    }

    #[test]
    fn bug_2868_merge_only_seat_is_proven_reported_and_kept() {
        // trace:BUG-2868 | ai:claude
        let _writers = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
        let not_github = "not an https://github.com/";
        let mut flipped = Vec::new();
        for (case, proven, expect) in [
            (
                "positive",
                true,
                "only the clean automatic merge is unpushed (merge ",
            ),
            (
                "seat-local origin ref at the merge",
                true,
                "merge-only GC not enabled",
            ),
            ("note disagrees", true, "; note disagrees; salvage none"),
            ("PR closed only at the merge", true, "PR is open"),
            (
                "amended merge, forged note",
                false,
                "not a proven clean automatic merge",
            ),
            ("SSH origin", false, not_github),
            ("GitLab origin", false, not_github),
            ("unparseable lease", false, "x.toml"),
            ("two leases", false, "session lease still exists"),
            (
                "stale remote-tracking side commit",
                false,
                "missing from origin",
            ),
            ("detached at the merge", false, "detached"),
            (".git/modules", false, "seat inspection refused"),
            ("merge in main's objects", false, "in main's object store"),
            ("FIFO note", true, "); salvage none"),
            ("symlink to a FIFO note", true, "); salvage none"),
            // Negative rows decided only by each new check.
            (
                "origin dropped the source",
                false,
                "not the one commit origin lacks",
            ),
            ("live mount on the seat", true, "overlay is mounted"),
            (".git/worktrees metadata", false, "linked-worktree metadata"),
        ] {
            let (_tmp, main, clone, ids) = merge_seat();
            let c = clone.as_path();
            let mut _view = None;
            match case {
                "FIFO note" | "symlink to a FIFO note" => {
                    let dir = main.join(".aida/salvage").join(c.file_name().unwrap());
                    std::fs::create_dir_all(&dir).unwrap();
                    let (note, fifo) = (dir.join("merge-only-note.toml"), dir.join("fifo"));
                    let made = std::process::Command::new("mkfifo").arg(&fifo).status();
                    assert!(made.unwrap().success());
                    match case {
                        "FIFO note" => std::fs::rename(&fifo, &note).unwrap(),
                        _ => std::os::unix::fs::symlink(&fifo, &note).unwrap(),
                    }
                }
                // The host's tracking ref still covers the source; a fresh
                // read of origin no longer does. trace:BUG-2868 | ai:antigravity
                "origin dropped the source" => {
                    git_ok(&main, &["fetch", "-q", "origin"]);
                    let origin = main.parent().unwrap().join("origin.git");
                    git_ok(&origin, &["update-ref", "-d", "refs/heads/feature"]);
                    assert_eq!(
                        git_ok(
                            &main,
                            &["rev-parse", "--verify", "refs/remotes/origin/feature"]
                        ),
                        ids[1],
                        "host tracking ref must remain stale at the source parent"
                    );
                    assert!(
                        git(&origin, &["show-ref", "--verify", "refs/heads/feature"]).is_err(),
                        "bare origin must no longer advertise feature"
                    );
                    assert!(
                        !crate::seat_clone::fresh_origin_heads(&main)
                            .unwrap()
                            .contains(&ids[1]),
                        "fresh origin ls-remote must not cover the source parent"
                    );
                    assert_eq!(
                        crate::seat_clone::origin_missing_commits(&main, c, "feature").unwrap(),
                        1,
                        "pre-filter must still count only the merge as missing"
                    );
                }
                "live mount on the seat" => {
                    let seat = c.canonicalize().unwrap();
                    let root = "23 1 0:1 / / rw - tmpfs tmpfs rw";
                    let mounts = format!(
                        "{root}\n25 23 0:3 / {}/t rw - tmpfs tmpfs rw\n",
                        seat.display()
                    );
                    _view = Some(test_proc::mountinfo(&mounts));
                }
                ".git/worktrees metadata" => std::fs::create_dir(c.join(".git/worktrees")).unwrap(),
                "seat-local origin ref at the merge" => {
                    git_ok(c, &["update-ref", "refs/remotes/origin/feature", &ids[0]]);
                }
                "note disagrees" => note(&main, c, &ids[1]),
                "amended merge, forged note" => {
                    std::fs::write(c.join("extra"), "conflict-free").unwrap();
                    git_ok(c, &["add", "extra"]);
                    git_ok(c, &["commit", "-q", "--amend", "--no-edit"]);
                    note(&main, c, &git_ok(c, &["rev-parse", "HEAD"]));
                }
                "SSH origin" => github_origin(&main, "git@github.com:aida/fixture.git"),
                "GitLab origin" => github_origin(&main, "https://gitlab.com/aida/fixture.git"),
                "unparseable lease" => {
                    let dir = aida_core::liveness::leases_dir(&main);
                    std::fs::create_dir_all(&dir).unwrap();
                    std::fs::write(dir.join("x.toml"), "not = = toml").unwrap();
                }
                "two leases" => {
                    lease(&main, "first", c);
                    lease(&main, "second", c);
                }
                "stale remote-tracking side commit" => {
                    git_ok(c, &["checkout", "-qb", "side"]);
                    git_ok(
                        c,
                        &["update-ref", "refs/remotes/origin/side", &commit(c, "s")],
                    );
                    git_ok(c, &["checkout", "-q", "feature"]);
                    git_ok(c, &["branch", "-qD", "side"]);
                }
                "detached at the merge" => drop(git_ok(c, &["checkout", "-q", "--detach"])),
                ".git/modules" => std::fs::create_dir_all(c.join(".git/modules/x")).unwrap(),
                "merge in main's objects" => {
                    let from = format!("HEAD:refs/aida/{}", ids[0]);
                    git_ok(&main, &["fetch", "-q", c.to_str().unwrap(), &from]);
                }
                _ => {}
            }
            // The forge reports the PR closed at the source parent only.
            let pr = &ids[usize::from(case != "PR closed only at the merge")];
            let mut at = |_: &Path, _: &str, head: &str| Observed::Known(head == pr);
            let row = inspect_with(&main, c, true, "origin/main", &mut at);
            // Every row is checked, so a mutant names each row it flips.
            if row.eligible
                || !row.reason.contains(expect)
                || (row.merge.as_ref() == Some(&ids)) != proven
            {
                flipped.push(format!("{case}: {}", row.reason));
                continue;
            }
            if matches!(case, "positive" | "FIFO note" | "symlink to a FIFO note") {
                let named = format!("kept: merge-only GC not enabled; only the clean automatic merge is unpushed (merge {}, source {}); salvage none", ids[0], ids[1]);
                assert_eq!(row.reason, named);
                assert_eq!(
                    serde_json::to_value(&row).unwrap()["merge"],
                    serde_json::json!(ids)
                );
            }
            // Removal stays refused, even when the boundary hook writes.
            let mut write = |_: &Path, _: &str, _: &str| {
                std::fs::write(c.join("late"), "late").unwrap();
                Observed::Known(true)
            };
            assert!(remove_with(&main, &row, "origin/main", &[], &mut write).is_err());
            assert!(
                c.join("seed").is_file() && c.join(".git/HEAD").is_file(),
                "{case}"
            );
        }
        assert!(flipped.is_empty(), "{flipped:#?}");
    }
    // The pre-refactor scan sequence of `run`, kept verbatim as the reference.
    fn scan_before_refactor(main: &Path, scheduled: bool) -> (Vec<Candidate>, usize) {
        let mut inventory = inventory(main).unwrap();
        let autonomous = crate::doctor_cmd::doctor_running_autonomously(main);
        let cursor = main.join(".aida/worktree-gc-cursor.json");
        let after: Option<PathBuf> = aida_core::seat_clone_detect::read_regular_file(&cursor)
            .and_then(|body| serde_json::from_str(&body).ok());
        if scheduled {
            rotate_inventory(&mut inventory, after.as_deref());
        }
        let total = inventory.len();
        let budgeted = scan_requires_budget(autonomous, scheduled);
        let mut heads = memoized_heads();
        let mut rows: Vec<Candidate> = inventory
            .into_iter()
            .map(|(p, c)| inspect(main, main, &p, c, "origin/main", &mut heads))
            .collect();
        let mut remaining = total - rows.len();
        let (targets, deferred) = scan_targets(
            main,
            budgeted.then(|| Instant::now() + Duration::from_secs(30)),
            &[
                (LANE_OVERLAY, LANE_OVERLAY, UNKNOWN_OWNER_GRACE),
                (SEAT_TARGET, "worktrees", TARGET_GRACE),
            ],
        );
        rows.extend(targets);
        remaining += deferred;
        (rows, remaining)
    }

    // trace:TASK-4324 | ai:claude
    #[test]
    fn task_4324_shared_scan_matches_pre_refactor_rows() {
        let (_tmp, main) = fixture();
        let clean = linked(&main, "clean");
        let dirty = linked(&main, "dirty");
        std::fs::write(dirty.join("untracked"), "keep me").unwrap();
        std::fs::create_dir_all(main.join(".aida")).unwrap();
        let cursor = main.join(".aida/worktree-gc-cursor.json");
        std::fs::write(&cursor, serde_json::to_vec(&clean).unwrap()).unwrap();
        for scheduled in [false, true] {
            let (rows, remaining) = scan_before_refactor(&main, scheduled);
            let scan = scan(&main, &main, "origin/main", scheduled).unwrap();
            assert_eq!(
                serde_json::to_value(&scan.rows).unwrap(),
                serde_json::to_value(&rows).unwrap()
            );
            assert_eq!(scan.remaining, remaining);
            assert_eq!(
                scan.last_checkout.as_deref(),
                rows.last().map(|r| r.path.as_path())
            );
            assert_eq!(rows.len(), 2);
            assert!(rows.iter().any(|r| r.eligible) && rows.iter().any(|r| !r.eligible));
        }
    }
}

#[cfg(test)]
mod task_1222_cli_tests {
    use crate::worktree_gc::{WorktreeArgs, WorktreeCommand};
    #[test]
    fn task_1222_gc_cli_defaults_to_preview_and_rejects_apply_guard_combo() {
        let cli = crate::TEST_CLI
            .try_parse_from(["aida", "worktree", "gc"])
            .unwrap();
        let WorktreeArgs {
            inner:
                WorktreeCommand::Gc {
                    apply,
                    yes,
                    force,
                    fail_on_findings,
                    ..
                },
            ..
        } = cli.command.registered::<WorktreeArgs>()
        else {
            panic!("expected gc");
        };
        assert!(!apply && !yes && !force && !fail_on_findings);
        assert!(crate::TEST_CLI
            .try_parse_from(["aida", "worktree", "gc", "--apply"])
            .is_ok());
        assert!(crate::TEST_CLI
            .try_parse_from(["aida", "worktree", "gc", "--apply", "--fail-on-findings"])
            .is_err());
        assert!(crate::TEST_CLI
            .try_parse_from(["aida", "worktree", "gc", "--force", "--fail-on-findings"])
            .is_err());
    }
}
