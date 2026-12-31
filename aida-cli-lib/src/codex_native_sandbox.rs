//! TASK-2712: the write set of a native Codex launch.
//!
//! Every Codex launch AIDA makes runs in Codex's own `workspace-write`
//! sandbox with approvals off (`native sandbox, not AIDA-contained`). That
//! sandbox makes the workspace writable and nothing else, and it keeps every
//! `.git` under a writable root read-only. A native Codex lane therefore could
//! not claim its spec (the cache and store live in the main checkout), could
//! not record a review verdict's merge hold (the gate ledger lives there too),
//! and could not commit.
//!
//! Per the advisor ruling on TASK-2712 (N1), a native Codex launch gets the
//! SAME write set a contained Claude lane gets, from the same function
//! ([`crate::session::contained_write_set`]): the store, the cache directory,
//! the mailbox, the deputy inbox, and the build slots or the seat clone's own
//! cargo target. On top of that it gets:
//!
//! - `<main>/.aida/gate-ledger`, ONLY for the reviewer role, so a reviewer
//!   can place the merge hold its verdict requires (the 2026-11-03 "could not
//!   protect PR-… with a merge hold" failure). An implementer has no reason to
//!   write verdict or hold events and does not get it (advisor ruling
//!   2026-11-03 18:32). A launch whose role is not known does not get it
//!   either. A contained Claude lane never gets it, so there is no Claude
//!   drift to remove. Every Codex spawn path (agent new, `--bg`, headless,
//!   `exec_codex_session`, the interactive reviewer, and resume) gets its
//!   flags from ONE role-aware helper, [`codex_native_sandbox_flags_in`],
//!   with the lane's own tree and role.
//!
//! Each grant is one `--add-dir <path>` directly after the posture flags. A
//! user `--add-dir` is never passed through: the agents.toml / `--extra-flag`
//! passthrough refuses it ([`refuse_user_add_dir`]), the `--bg` override
//! check refuses one outside AIDA's own run ([`refuse_foreign_add_dir`]), and
//! a rescope strips every `--add-dir` before it re-derives the set.
//!
//! No `.git` is ever granted. Codex 0.166 re-protects `<clone>/.git` at run
//! time even when it is named (the N3 host probe, 2026-11-03 18:45), so that
//! grant was inert and is gone; the main `.git`, the common git directory
//! and a linked worktree's git directory were never granted. AIDA does not
//! try to defeat that protection. Per the advisor's rulings, the HOST commits
//! a native seat's pending work, in AIDA's own bwrap job with the clone
//! writable and hooks off ([`crate::seat_clone::commit_pending`]): the lane's
//! own post-exit step does it when the child exits
//! ([`crate::ship_from_seat::post_exit_commit_as`]), and an operator can do it
//! with `aida ship --from-seat <clone> --commit-pending <MSG>`, which then
//! publishes through the unchanged `ship --from-seat` path (N2). `aida ship`
//! inside a native lane refuses up front with [`refuse_native_publication`]'s
//! named error and that recovery.
//!
//! trace:TASK-2712 | ai:claude

use std::path::{Path, PathBuf};

use anyhow::Result;

/// The native Codex sandbox posture: workspace-write, approvals never.
// trace:TASK-2712 trace:STORY-1124 | ai:claude
pub(crate) const CODEX_NATIVE_POSTURE: [&str; 4] = [
    "--sandbox",
    "workspace-write",
    "--ask-for-approval",
    "never",
];

/// The one role whose native Codex launch gets the gate ledger.
// trace:TASK-2712 | ai:claude
pub(crate) const GATE_LEDGER_ROLE: &str = "reviewer";

/// The directories a native Codex lane in `role` whose git root is
/// `write_roots[0]` may write beyond its workspace. Empty when there are no
/// roots (outside a git repository: fail closed). The gate ledger is added
/// only for [`GATE_LEDGER_ROLE`]. A path that does not exist is dropped (the
/// sandbox cannot bind it), as is anything at or under a denied main git
/// directory spelling, whatever produced it.
///
/// `host_main` is the launcher's pinned host main (TASK-2032): the only
/// anchor that recognises `write_roots[0]` as a host-recorded seat clone.
// trace:TASK-2712 | ai:claude
// trace:TASK-2032 | ai:claude
pub(crate) fn codex_native_write_paths(
    host_main: Option<&Path>,
    write_roots: &[PathBuf],
    role: Option<&str>,
) -> Result<Vec<PathBuf>> {
    let Some(first) = write_roots.first() else {
        return Ok(Vec::new());
    };
    let set = crate::session::contained_write_set(host_main, write_roots)?;
    native_write_paths_from_set(&set, first, role)
}

/// [`codex_native_write_paths`] over an already-built write set whose first
/// write root (or, for a preview, the root it previews from) is `first`.
// trace:TASK-2712 trace:BUG-2439 | ai:claude
fn native_write_paths_from_set(
    set: &crate::session::ContainedWriteSet,
    first: &Path,
    role: Option<&str>,
) -> Result<Vec<PathBuf>> {
    let mut paths = set.grant_paths.clone();
    // Only for a reviewer, and only beside a store grant: a launch that was
    // refused the store (an old git, an unmarkable store) stays without the
    // ledger too.
    if role == Some(GATE_LEDGER_ROLE) && !paths.is_empty() {
        let main = crate::main_worktree_root_from(first);
        paths.extend(crate::contained_boundary::contained_gate_ledger_write_paths(&main)?);
    }
    // No `.git` grant: Codex re-protects every `.git` at run time, so one
    // would be inert (the host commits a seat's work instead).
    let mut out: Vec<PathBuf> = Vec::new();
    for path in paths {
        if set.deny_paths.iter().any(|deny| path.starts_with(deny)) {
            continue;
        }
        if !path.is_dir() || out.contains(&path) {
            continue;
        }
        out.push(path);
    }
    Ok(out)
}

/// The native Codex posture plus one `--add-dir` per
/// [`codex_native_write_paths`] entry, for the lane in `role` whose git root
/// is `write_roots[0]`. A path that is not valid UTF-8 is left out (fail
/// closed).
// trace:TASK-2712 | ai:claude
// trace:TASK-2032 | ai:claude
pub(crate) fn codex_native_sandbox_flags_for_roots(
    host_main: Option<&Path>,
    workspace: &Path,
    write_roots: &[PathBuf],
    role: Option<&str>,
) -> Result<Vec<String>> {
    let paths = codex_native_write_paths(host_main, write_roots, role)?;
    let utf8 = paths.iter().filter_map(|p| p.to_str().map(Path::new));
    crate::contained_boundary::refuse_hook_overlap(std::iter::once(workspace).chain(utf8))?; // trace:BUG-2985 | ai:claude
    Ok(native_flags_for_paths(paths))
}

/// The native posture plus one `--add-dir` per UTF-8 path.
// trace:TASK-2712 trace:BUG-2439 | ai:claude
fn native_flags_for_paths(paths: Vec<PathBuf>) -> Vec<String> {
    let mut flags: Vec<String> = CODEX_NATIVE_POSTURE.iter().map(|s| s.to_string()).collect();
    for path in paths {
        if let Some(path) = path.to_str() {
            flags.push("--add-dir".to_string());
            flags.push(path.to_string());
        }
    }
    flags
}

/// BUG-2439: the flags [`codex_native_sandbox_flags_in`] will produce for a
/// lane in `role` once it runs in a linked worktree of `project_root` that
/// does not exist yet, resolved without writing anything
/// ([`crate::session::contained_write_set_for_new_linked_worktree`]). For a
/// dry-run preview; a launch always resolves from its own existing tree.
// trace:BUG-2439 | ai:claude
pub(crate) fn codex_native_sandbox_flags_for_new_linked_worktree(
    host_main: Option<&Path>,
    project_root: &Path,
    role: Option<&str>,
) -> Result<Vec<String>> {
    let roots = crate::session::contained_session_write_roots_from(project_root);
    let Some(first) = roots.first() else {
        return Ok(native_flags_for_paths(Vec::new()));
    };
    let set = crate::session::contained_write_set_for_new_linked_worktree(host_main, project_root)?;
    Ok(native_flags_for_paths(native_write_paths_from_set(
        &set, first, role,
    )?))
}

/// THE role-aware helper every native Codex spawn path uses:
/// [`codex_native_sandbox_flags_for_roots`] for the lane in `role` that runs
/// in `tree`. Pass the lane's own tree (never the launcher's cwd when they
/// differ) and its role (`None` when it is not known: no gate ledger).
// trace:TASK-2712 | ai:claude
pub(crate) fn codex_native_sandbox_flags_in(
    host_main: Option<&Path>,
    tree: &Path,
    role: Option<&str>,
) -> Result<Vec<String>> {
    codex_native_sandbox_flags_for_roots(
        host_main,
        tree,
        &crate::session::contained_session_write_roots_from(tree),
        role,
    )
}

/// [`codex_native_sandbox_flags_for_roots`] for a lane launched in this
/// process's working tree (the same resolution a contained Claude launch's
/// settings use). The role is not known yet, so there is no gate ledger: a
/// launcher that learns the lane's tree and role later rescopes with
/// [`rescope_codex_native_flags`].
// trace:TASK-2712 | ai:claude
pub(crate) fn codex_native_sandbox_flags(host_main: Option<&Path>) -> Result<Vec<String>> {
    let cwd = crate::session::contained_session_cwd().unwrap_or_default(); // trace:BUG-2985 | ai:claude
    codex_native_sandbox_flags_in(host_main, &cwd, None)
}

/// Whether `args` carry the native Codex posture.
// trace:TASK-2712 | ai:claude
pub(crate) fn carries_native_posture(args: &[String]) -> bool {
    native_posture_at(args).is_some()
}

fn native_posture_at(args: &[String]) -> Option<usize> {
    args.windows(CODEX_NATIVE_POSTURE.len())
        .position(|w| w.iter().zip(CODEX_NATIVE_POSTURE).all(|(a, b)| a == b))
}

/// Re-derive the write set of a native Codex launch whose tree and role are
/// now known to be `tree` and `role`: EVERY `--add-dir` in `args` (AIDA's
/// own run and any other, wherever it sits) is removed, and the posture is
/// replaced with the posture plus the set for `tree` and `role`. Arguments
/// without the native posture are left alone.
// trace:TASK-2712 | ai:claude
pub(crate) fn rescope_codex_native_flags(
    host_main: Option<&Path>,
    args: &mut Vec<String>,
    tree: &Path,
    role: Option<&str>,
) -> Result<()> {
    if native_posture_at(args).is_none() {
        return Ok(());
    }
    *args = strip_add_dirs(std::mem::take(args));
    let Some(start) = native_posture_at(args) else {
        return Ok(());
    };
    let fresh = codex_native_sandbox_flags_in(host_main, tree, role)?;
    args.splice(start..start + CODEX_NATIVE_POSTURE.len(), fresh);
    Ok(())
}

/// `args` without any `--add-dir <path>` or `--add-dir=<path>`.
// trace:TASK-2712 | ai:claude
pub(crate) fn strip_add_dirs(args: Vec<String>) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        if arg == "--add-dir" {
            iter.next();
            continue;
        }
        if arg.starts_with("--add-dir=") {
            continue;
        }
        out.push(arg);
    }
    out
}

/// Whether `arg` is a Codex `--add-dir` flag, in either spelling.
// trace:TASK-2712 | ai:claude
pub(crate) fn is_add_dir(arg: &str) -> bool {
    arg == "--add-dir" || arg.starts_with("--add-dir=")
}

/// A user-supplied flag list (agents.toml `default_flags`, `--extra-flag`)
/// must not name a write root: the native write set is AIDA's alone.
// trace:TASK-2712 | ai:claude
pub(crate) fn refuse_user_add_dir(flags: &[String], source: &str) -> Result<()> {
    if let Some(flag) = flags.iter().find(|f| is_add_dir(f)) {
        anyhow::bail!(
            "native sandbox, not AIDA-contained: {source} passes `{flag}`, a write root \
             outside AIDA's own write set. Remove it; AIDA grants the lane's write set itself"
        );
    }
    Ok(())
}

/// Every `--add-dir` in `args` must sit in the one `--add-dir <path>` run
/// directly after the native posture (the run AIDA's helper emits); any
/// other one, or a `--add-dir=<path>` spelling, is foreign and refused.
// trace:TASK-2712 | ai:claude
pub(crate) fn refuse_foreign_add_dir(args: &[String]) -> Result<()> {
    let mut own = std::collections::HashSet::new();
    if let Some(start) = native_posture_at(args) {
        let mut at = start + CODEX_NATIVE_POSTURE.len();
        while at + 1 < args.len() && args[at] == "--add-dir" {
            // AIDA's own grants are absolute directories, never `/` itself.
            let path = Path::new(&args[at + 1]);
            if !path.is_absolute() || path.parent().is_none() {
                break;
            }
            own.insert(at);
            at += 2;
        }
    }
    let mut i = 0;
    while i < args.len() {
        if is_add_dir(&args[i]) && !own.contains(&i) {
            let path = if args[i] == "--add-dir" {
                args.get(i + 1).map(String::as_str).unwrap_or("")
            } else {
                ""
            };
            anyhow::bail!(
                "refusing `{} {path}`: a write root outside AIDA's own native write set. A \
                 native Codex lane writes only its workspace plus the set AIDA grants",
                args[i]
            );
        }
        i += if own.contains(&i) { 2 } else { 1 };
    }
    Ok(())
}

/// A native Codex lane cannot commit anywhere: Codex keeps every `.git`
/// read-only at run time, a seat clone's included. So `aida ship` run by a
/// native lane (`AIDA_CONTAINMENT_POSTURE=native`) refuses up front with the
/// reason and the way out, instead of failing later on `index.lock`. In a
/// seat clone publication waits until the session ends. A launch that
/// is not native Codex (the posture unset or another posture) is never
/// refused here.
// trace:TASK-2712 | ai:claude
pub(crate) fn refuse_native_publication(posture: Option<&str>, tree: &Path) -> Result<()> {
    if posture != Some("native") {
        return Ok(());
    }
    anyhow::bail!(
        "native Codex sandbox: cannot publish from {} because Git metadata is read-only. Your edits are untouched. {}",
        tree.display(),
        normal_terminal_publication(tree, true)
    )
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-930 | ai:codex
pub(crate) fn normal_terminal_publication(tree: &Path, show_host_options: bool) -> String {
    use aida_core::seat_clone_detect::read_regular_file;
    normal_terminal_publication_with(tree, show_host_options, read_regular_file)
}

// trace:STORY-3665 | ai:codex
pub(crate) fn normal_terminal_publication_with(
    tree: &Path,
    show_host_options: bool,
    read: impl FnMut(&Path) -> Option<String>,
) -> String {
    use crate::session_end::shell_single_quote;
    match crate::seat_clone::main_for(tree) {
        crate::seat_clone::MainFor::Verified(_) => {
            let options = show_host_options.then_some(" with --from-seat and --commit-pending");
            return format!("Leave tested edits uncommitted and ask the operator to check the diff and untracked files after the session ends and publish any work the launcher left pending{}.", options.unwrap_or_default());
        }
        crate::seat_clone::MainFor::Unverified(_) => {
            return "Ask the operator to recover the seat clone’s lease before publishing.".into()
        }
        crate::seat_clone::MainFor::NotAClone => {}
    }
    let Some((spec, path)) = tree
        .to_str()
        .and_then(|path| linked_worktree_publish_scope(tree, read).map(|spec| (spec, path)))
    else {
        return "Ask the operator to go to the claimed feature worktree to publish.".into();
    };
    let path = shell_single_quote(path);
    format!("Leave tested edits uncommitted and ask the operator to review `git diff HEAD` and untracked files, stage intended new files, then run `cd {path} && aida ship {spec} -m '<type(scope): summary>' --no-merge` in a normal terminal, where the worktree’s Git hooks run.")
}

// trace:STORY-3665 | ai:codex
fn linked_worktree_publish_scope(
    tree: &Path,
    mut read: impl FnMut(&Path) -> Option<String>,
) -> Option<String> {
    if !tree.join(".git").is_file() {
        return None;
    }
    let branch = crate::current_branch_at(tree)?;
    if matches!(branch.as_str(), "main" | "master")
        || crate::local_default_branch_name(tree).as_deref() == Some(&branch)
    {
        return None;
    }
    let main = crate::main_worktree_root_from(tree);
    if crate::is_worktree_tangle(tree, &main) {
        return None;
    }
    let entries = match std::fs::read_dir(main.join(".aida/sessions")) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return Some("<SPEC>".into()),
    };
    let mut mcp_claims = std::collections::HashSet::new();
    let mut leases = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            return Some("<SPEC>".into());
        };
        let name = entry.file_name();
        if !name.as_encoded_bytes().ends_with(b".toml") {
            continue;
        }
        let Some(body) = read(&entry.path()) else {
            return Some("<SPEC>".into());
        };
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with("mcp-claim.") {
            if let Ok(marker) = body.parse::<toml::Table>() {
                if let Some(id) = marker.get("id").and_then(toml::Value::as_str) {
                    mcp_claims.insert(id.to_owned());
                }
            }
        } else if !name.ends_with(".manifest.toml") && !name.ends_with(".activity.toml") {
            if let Ok(lease) = toml::from_str::<crate::SessionLease>(&body) {
                leases.push(lease);
            }
        }
    }
    let tree = tree.canonicalize().ok()?;
    let lease = leases
        .into_iter()
        .filter(|lease| {
            lease.branch == branch
                && !crate::leases::is_ending_retained(lease)
                && !crate::lease_is_advisory(lease, &mcp_claims)
                && lease.worktree_path.canonicalize().ok().as_ref() == Some(&tree)
        })
        .max_by_key(|lease| lease.started_at)?;
    if let Some((prefix, rest)) = lease.scope.split_once('-') {
        let suffix = rest.rsplit('-').next().unwrap_or_default();
        if aida_core::RequirementType::ALL
            .iter()
            .any(|kind| kind.default_prefix().eq_ignore_ascii_case(prefix))
            && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !suffix.is_empty()
            && suffix.bytes().all(|b| b.is_ascii_digit())
        {
            return Some(lease.scope);
        }
    }
    Some("<SPEC>".into())
}

#[cfg(test)]
#[path = "tests/task_2712_codex_native_sandbox_tests.rs"]
mod tests;
