//! `aida ship --from-seat <clone>`: the host publishes a contained seat's
//! committed branch without running git in the seat's clone (BUG-HOME-038).
//!
//! A seat clone's `.git/config` and hooks are seat-writable, so host git
//! never runs with the clone as its repository or as a remote (the TASK-2053
//! invariant). Instead, per the advisor's ruling:
//!
//!   1. the clone must be one this checkout recorded (its `clone` lease);
//!   2. git inside the seat sandbox bundles `refs/heads/<branch>` alone
//!      ([`crate::seat_clone::bundle_branch`]: hooks and fsmonitor off);
//!   3. the host runs `git bundle verify` and accepts exactly one ref, the
//!      lease's branch, whose prerequisites the host already has;
//!   4. the bundle is fetched into `refs/aida/seat-import/<branch>`, never
//!      into `refs/heads`; the diff stat against the default branch and the
//!      clone's config/hooks report are printed, and the STORY-469 trailer
//!      check runs on the imported commits. A dry run fetches into a scratch
//!      repository instead and stops here, leaving no ref in main. A refusal
//!      here deletes the quarantine ref;
//!   5. the quarantined commit is pushed to `origin/<branch>`, the quarantine
//!      ref is deleted, and the PR is opened with a spec-derived title.
//!
//! Every run first prunes quarantine refs older than a day (by their reflog's
//! import time), so an interrupted or failed run leaves nothing for long.
//!
//! trace:BUG-HOME-038 trace:TASK-B6B1278890774EF993D2EBC327862470-138 | ai:claude

use std::path::{Path, PathBuf};

use aida_core::git_ops::RemoteCredentialsExt as _;
use anyhow::{Context, Result};
use colored::Colorize as _;

use crate::seat_clone::{HostRecordedClone, TreeKind};

/// Where an imported seat branch waits before it is pushed.
// trace:BUG-HOME-038 | ai:claude
pub(crate) const QUARANTINE_PREFIX: &str = "refs/aida/seat-import/";

/// `aida ship --from-seat` options.
// trace:BUG-HOME-038 | ai:claude
pub(crate) struct FromSeatOptions {
    /// The seat clone to publish from.
    pub(crate) clone: PathBuf,
    /// Explicit spec; `None` resolves it from the lease's branch or scope.
    pub(crate) spec: Option<String>,
    /// Push without opening the PR.
    pub(crate) no_pr: bool,
    /// Verify and report in a scratch repository; import and push nothing.
    pub(crate) dry_run: bool,
    /// TASK-2712: first commit the seat's pending work with this message,
    /// host-side in AIDA's own sandbox ([`crate::seat_clone::commit_pending`]),
    /// for a native Codex seat that cannot commit in its own sandbox.
    pub(crate) commit_pending: Option<String>,
}

/// `clone` as a seat clone `main` recorded, or the refusal.
// trace:BUG-HOME-038 | ai:claude
// trace:BUG-2657 | ai:codex
pub(crate) fn recorded_seat(main: &Path, clone: &Path) -> Result<HostRecordedClone> {
    aida_core::seat_clone_detect::note_host_main(main);
    let main = main.canonicalize().unwrap_or_else(|_| main.to_path_buf());
    // trace:TASK-2032 | ai:claude
    crate::seat_clone::host_recorded_clone(&main, clone).ok_or_else(|| {
        anyhow::anyhow!(
            "refusing to publish from {}: it is not a seat clone this checkout recorded \
                 (the clone marker, alternates and host lease must agree). \
                 Inspect host leases with `aida session leases --all` in {}; \
                 run `aida queue recover <SPEC> --dry-run` there to inspect recovery. \
                 Keep the seat and its pending merge; do not bypass clone verification",
            clone.display(),
            main.display()
        )
    })
}

// trace:BUG-3105 | ai:codex
pub(crate) fn publication_lock(
    main: &Path,
    lease: &str,
    keep: bool,
) -> Result<Option<std::fs::File>> {
    use fs2::FileExt;
    let path = crate::lease_path(main, lease).with_extension("no-publish.lock");
    if keep {
        let file = std::fs::File::create(path)?;
        file.try_lock_exclusive()?;
        return Ok(Some(file));
    }
    let file = match std::fs::File::open(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    if let Err(e) = FileExt::try_lock_shared(&file) {
        if aida_core::file_lock::is_lock_contended(&e) {
            return Err(e)
                .context("This lane is running with --no-publish, so publication is refused.");
        }
        return Err(e.into());
    }
    Ok(Some(file))
}

// trace:BUG-3105 | ai:codex
pub(crate) fn branch_locks(root: &Path, branch: &str) -> Result<Vec<Option<std::fs::File>>> {
    let main = crate::main_worktree_root_from(root);
    crate::list_leases(&main)
        .into_iter()
        .filter(|lease| lease.branch == branch)
        .map(|lease| publication_lock(&main, &lease.id, false))
        .collect()
}

/// Host-side publication failures stay distinguishable from transport errors.
// trace:BUG-2633 | ai:codex
#[derive(Debug)]
pub(crate) struct PublicationOwnershipRefusal {
    branch: String,
    owner: String,
}
impl std::fmt::Display for PublicationOwnershipRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "publication refused for branch `{}`: owned by {}; retain the lane and ask its owning seat", self.branch, self.owner)
    }
}
impl std::error::Error for PublicationOwnershipRefusal {}

// The host lease, never child environment or spec mentions, grants the exact
// destination. Reserved refs cannot be granted by an implementer lease.
// trace:BUG-2633 | ai:codex
fn check_publication_branch(role: Option<&str>, owned: &str, branch: &str) -> Result<()> {
    let reserved = branch == "integration" || branch.starts_with("promote/");
    if reserved && !matches!(role, Some("integrator" | "integration" | "advisor")) {
        return Err(PublicationOwnershipRefusal {
            branch: branch.into(),
            owner: "the integration seat".into(),
        }
        .into());
    }
    if branch != owned {
        return Err(PublicationOwnershipRefusal {
            branch: branch.into(),
            owner: "another seat (not this lane's host lease)".into(),
        }
        .into());
    }
    Ok(())
}

// Also used by the alternate host rework publisher before importing objects.
// trace:BUG-2633 | ai:codex
pub(crate) fn require_publication_branch(main: &Path, tree: &Path, branch: &str) -> Result<()> {
    let tree = tree.canonicalize()?;
    let leases = crate::leases::list_leases_strict_all(main).map_err(anyhow::Error::msg)?;
    let mut owners = leases.iter().filter(|lease| {
        lease
            .worktree_path
            .canonicalize()
            .is_ok_and(|path| path == tree)
    });
    let lease = owners
        .next()
        .context("publication ownership unknown: no host lease for seat")?;
    anyhow::ensure!(
        owners.next().is_none(),
        "publication ownership ambiguous: multiple host leases for seat"
    );
    if branch == "integration" || branch.starts_with("promote/") {
        check_publication_branch(lease.role.as_deref(), &lease.branch, branch)?;
    }
    if let Some(other) = leases
        .iter()
        .find(|other| other.id != lease.id && other.branch == branch)
    {
        return Err(PublicationOwnershipRefusal {
            branch: branch.into(),
            owner: format!("seat {} ({})", other.id, other.worktree_path.display()),
        }
        .into());
    }
    check_publication_branch(lease.role.as_deref(), &lease.branch, branch)
}

/// Validate forge evidence before a host lane changes PR metadata.
// trace:BUG-2633 | ai:codex
pub(crate) fn require_publication_change(
    owned: &str,
    head: &str,
    cross_repository: bool,
) -> Result<()> {
    // Reserved-ref authority was checked against the host lease by the caller.
    // Here both integration and implementer publishers must match the forge head.
    if head != owned {
        return Err(PublicationOwnershipRefusal {
            branch: head.into(),
            owner: if head == "integration" || head.starts_with("promote/") {
                "the integration seat".into()
            } else {
                "another seat (not this lane's host lease)".into()
            },
        }
        .into());
    }
    anyhow::ensure!(
        !cross_repository && !head.is_empty(),
        "publication ownership unknown: PR head repository is foreign or unavailable"
    );
    Ok(())
}

/// The branch and scope of `seat`'s `clone` lease, read from the host-side
/// lease, never from the clone. The branch must be a plain branch name.
// trace:BUG-HOME-038 | ai:claude
fn lease_branch(seat: &HostRecordedClone) -> Result<(String, String)> {
    let lease = seat_lease(seat)?;
    Ok((lease.branch, lease.scope))
}

/// `seat`'s `clone` lease, read host-side, with its branch validated as a
/// plain branch name. An ended lease is gone, so it is refused here.
// trace:BUG-HOME-038 trace:TASK-2712 | ai:claude
fn seat_lease(seat: &HostRecordedClone) -> Result<crate::SessionLease> {
    let lease = crate::list_leases(&seat.main)
        .into_iter()
        .find(|lease| {
            lease.tree_kind == TreeKind::Clone
                && lease
                    .worktree_path
                    .canonicalize()
                    .is_ok_and(|p| p == seat.root)
        })
        .with_context(|| format!("the lease for {} disappeared", seat.root.display()))?;
    crate::git_arg_guard::reject_option_like("seat branch", &lease.branch)?;
    let valid = aida_core::git_ops::host_git_command(&seat.main)
        .args(["check-ref-format", "--branch", &lease.branch])
        .output()
        .is_ok_and(|o| o.status.success());
    if !valid || lease.branch.is_empty() {
        anyhow::bail!(
            "the seat's lease names `{}`, which is not a valid branch name",
            lease.branch.escape_debug()
        );
    }
    require_publication_branch(&seat.main, &seat.root, &lease.branch)?;
    Ok(lease)
}

/// TASK-2712: what a host commit of a seat's pending work has checked before
/// any git runs, and the clone identity it must still have when it commits.
// trace:TASK-2712 | ai:claude
pub(crate) struct PendingCommit {
    pub(crate) seat: HostRecordedClone,
    pub(crate) branch: String,
    lease_id: String,
    /// `(device, inode)` of the clone root when it was checked.
    pub(crate) pinned: (u64, u64),
}

/// TASK-2712: every refusal a host commit of `clone`'s pending work runs
/// BEFORE git touches the clone, so a refusal leaves nothing committed:
///
/// - `clone` itself is a symbolic link (only the real clone path is named);
/// - `clone` is not a seat clone `main` recorded (a foreign clone, a path
///   with no `clone` lease) or its lease has ended;
/// - the lease's worker is a live process other than this one (a competing
///   owner may still be writing);
/// - `message` has no `(SPEC-ID)` / `(Refs SPEC-ID)` trailer, names a spec
///   that does not resolve, or does not name `explicit_spec`.
// trace:TASK-2712 | ai:claude
pub(crate) fn pending_commit_preflight(
    main: &Path,
    clone: &Path,
    explicit_spec: Option<&str>,
    message: &str,
) -> Result<PendingCommit> {
    seat_write_preflight(
        main,
        clone,
        explicit_spec,
        |host| pending_message_check(host, message, explicit_spec),
        "commit the seat's pending work",
        "Nothing was committed",
    )
}

// trace:TASK-2879 | ai:codex
fn seat_write_preflight(
    main: &Path,
    clone: &Path,
    explicit_spec: Option<&str>,
    check_message: impl FnOnce(&Path) -> Result<()>,
    action: &str,
    unchanged: &str,
) -> Result<PendingCommit> {
    let meta = std::fs::symlink_metadata(clone)
        .with_context(|| format!("could not read the seat path {}", clone.display()))?;
    anyhow::ensure!(
        !meta.file_type().is_symlink(),
        "refusing to {action}: {} is a symbolic link; name the seat \
         clone itself. {unchanged}",
        clone.display()
    );
    let seat = recorded_seat(main, clone)?;
    let lease = seat_lease(&seat).map_err(|e| {
        anyhow::anyhow!(
            "refusing to {action}: {e:#} (an ended lease no longer \
             vouches for the clone). {unchanged}"
        )
    })?;
    if let Some(pid) = lease.active_pid {
        let own = crate::agent_launch::agent_codex_background::own_process_chain();
        anyhow::ensure!(
            own.contains(&pid)
                || !aida_core::liveness::process_identity_is_alive(
                    pid,
                    lease.active_pid_start_time.as_deref()
                ),
            "refusing to {action} in {}: its lease is held by live \
             process {pid}, which may still be writing. Let that lane finish (or end its \
             lease), then rerun. {unchanged}",
            seat.root.display()
        );
    }
    // trace:BUG-2648 | ai:codex — wrappers cannot commit around a lane veto.
    refuse_publication_veto(&seat.main, &seat.root, &lease.scope)?;
    if let Some(spec) = explicit_spec {
        refuse_publication_veto(&seat.main, &seat.root, spec)?;
    }
    check_message(&seat.main)?;
    let pinned = crate::seat_clone::dir_identity(&seat.root)?;
    Ok(PendingCommit {
        branch: lease.branch,
        lease_id: lease.id,
        seat,
        pinned,
    })
}

/// TASK-2712: the STORY-469 trailer rules applied to a commit message that
/// does not exist yet, against `main`'s store: [`seat_trailer_check`] and
/// [`explicit_spec_check`] on the message's subject.
// trace:TASK-2712 | ai:claude
pub(crate) fn pending_message_check(
    main: &Path,
    message: &str,
    explicit_spec: Option<&str>,
) -> Result<()> {
    let (store, _, _aliases) = host_trailer_store(main);
    pending_message_check_in(store.as_ref(), message, explicit_spec)
}

fn pending_message_check_in(
    store: Option<&aida_core::RequirementsStore>,
    message: &str,
    explicit_spec: Option<&str>,
) -> Result<()> {
    let subject = message.lines().next().unwrap_or("").trim().to_string();
    anyhow::ensure!(
        !subject.is_empty(),
        "refusing to commit the seat's pending work with an empty message"
    );
    let commits = vec![("(pending)".to_string(), subject)];
    let trailer_ids = trailer_ids_checked(&commits, |id| resolve_seat_trailer(store, None, id))
        .map_err(|e| anyhow::anyhow!("{e:#}. Nothing was committed"))?;
    if let Some(explicit) = explicit_spec {
        explicit_spec_check(store, explicit, &trailer_ids)
            .map_err(|e| anyhow::anyhow!("{e:#}. Nothing was committed"))?;
    }
    Ok(())
}

/// TASK-2712: commit `clone`'s pending work with `message` through `commit`,
/// after [`pending_commit_preflight`], and only while the clone root is still
/// the directory that was checked (a replaced path is refused).
// trace:TASK-2712 | ai:claude
pub(crate) fn commit_seat_pending(
    main: &Path,
    clone: &Path,
    explicit_spec: Option<&str>,
    message: &str,
    commit: &dyn Fn(&Path, &Path, &str, &str) -> Result<Option<String>>,
) -> Result<Option<String>> {
    let plan = pending_commit_preflight(main, clone, explicit_spec, message)?;
    commit_planned(&plan, message, commit)
}

fn commit_planned(
    plan: &PendingCommit,
    message: &str,
    commit: &dyn Fn(&Path, &Path, &str, &str) -> Result<Option<String>>,
) -> Result<Option<String>> {
    crate::seat_clone::ensure_dir_identity(&plan.seat.root, plan.pinned)?;
    let main = &plan.seat.main;
    let (_, note) = crate::lane_job::test_result(main, &plan.lease_id, None);
    let failed = note.starts_with("last targeted test failed:");
    let message = pending_test_summary(message, &note);
    let dir = crate::lane_job::results_dir(main, &plan.lease_id);
    if failed {
        let parent = crate::seat_clone::pending_commit_parent(main, &plan.seat.root)?;
        aida_core::fs_atomic::write_atomic(&dir.join(format!("host-pending-{parent}")), &message)?;
        crate::seat_clone::ensure_dir_identity(&plan.seat.root, plan.pinned)?;
    }
    let tip = commit(main, &plan.seat.root, &plan.branch, &message)?;
    if let Some(tip) = tip.as_ref().filter(|_| failed) {
        let receipt = dir.join("host-pending-commit");
        if let Err(error) = aida_core::fs_atomic::write_atomic(&receipt, tip) {
            eprintln!("warning: committed {tip}; could not save test receipt: {error:#}");
        }
    }
    Ok(tip)
}

/// TASK-2712: what the lane's post-exit step did with a seat's pending work.
// trace:TASK-2712 | ai:claude
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PostExitCommit {
    /// The tree is not a seat clone this checkout recorded: nothing to do.
    NotASeat,
    /// The seat had nothing pending.
    Clean,
    /// The host committed the pending work as this commit.
    Committed(String),
    /// The host could not confirm a commit. trace:BUG-2869 | ai:codex
    Failed(String),
}

/// Persist the agreed display ID when available, otherwise the origin ID.
/// Friendly aliases are input/display conveniences, not trailer identities.
// trace:BUG-2459 | ai:codex
fn canonical_trailer_spec(store: Option<&aida_core::RequirementsStore>, spec: &str) -> String {
    let origin = aida_core::node_alias::expand_or_keep(spec);
    store
        .and_then(|store| store.get_requirement_by_spec_id(&origin))
        .map(|requirement| requirement.display_id()) // canonical-id: commit trailer
        .unwrap_or(origin)
}

/// The message the host commits a native lane's leftover work with. Only a
/// clean child exit (status 0) earns a completing `(SPEC)` trailer; the
/// leftovers of a crashed or failed lane are salvage, committed with
/// `(Refs SPEC)` so they never complete the spec at merge (advisor F4).
// trace:TASK-2712 | ai:claude
// trace:BUG-2461 | ai:codex
pub(crate) fn post_exit_message(
    requirement: Option<&aida_core::Requirement>,
    spec: &str,
    lane: &str,
    clean_exit: bool,
) -> Result<String> {
    // Trailers are persisted lookup keys, never friendly node labels.
    // trace:BUG-2459 | ai:codex
    let spec = aida_core::node_alias::expand_or_keep(spec);
    if clean_exit {
        // An unprefixed generic seed lets the shared formatter derive the
        // conventional type/scope from the spec, without inheriting chore(seat).
        seat_pr_title(
            requirement,
            &format!("[AI:codex] address CI failures and review findings ({spec})"),
        )
    } else {
        Ok(format!(
            "[AI:codex] chore(seat): salvage work native Codex lane {lane} left uncommitted \
             after a failed exit (Refs {spec})"
        ))
    }
}

/// A rework's host commit must not turn a Refs PR into completion evidence.
/// Missing/failed title evidence is conservative: only an observed completing
/// title or an observed absent PR permits a completing trailer.
// trace:TASK-2879 | ai:codex
fn post_exit_completion_allowed(lookup: &crate::forge::ChangeLookup) -> bool {
    match lookup {
        crate::forge::ChangeLookup::NoChange => true,
        // The pure-Git provider's id=0 sentinel represents no PR concept.
        crate::forge::ChangeLookup::Found(change) if change.id == 0 => true,
        crate::forge::ChangeLookup::Found(change) => change.title.as_deref().is_some_and(|title| {
            crate::pr_ship::refs_spec_ids_in_text(title).is_empty()
                && !crate::pr_ship::extract_trailing_spec_ids_from_subject(title).is_empty()
        }),
        _ => false,
    }
}

// trace:TASK-2879 | ai:codex
fn post_exit_message_with_completion(
    requirement: Option<&aida_core::Requirement>,
    spec: &str,
    lane: &str,
    clean_exit: bool,
    completing: bool,
) -> Result<String> {
    let mut message = post_exit_message(requirement, spec, lane, clean_exit)?;
    if clean_exit && !completing {
        let display = aida_core::node_alias::expand_or_keep(spec);
        message = message
            .trim_end_matches(&format!("({display})"))
            .to_string()
            + &format!("(Refs {display})");
    }
    Ok(message)
}

/// TASK-2712 (advisor ruling F1): after a native Codex implementer's child
/// exits, the lane's own host-side step commits whatever it left pending in
/// its seat clone, with every [`pending_commit_preflight`] refusal, through
/// `commit` ([`crate::seat_clone::commit_pending`] in production: AIDA's own
/// bwrap job, hooks off, the host's identity). A tree that is not a recorded
/// seat clone is left alone. Publication stays a separate, gated step
/// (`aida ship --from-seat`).
// trace:TASK-2712 | ai:claude
#[cfg(test)]
pub(crate) fn post_exit_commit(
    main: &Path,
    tree: &Path,
    spec: &str,
    lane: &str,
    clean_exit: bool,
    commit: &dyn Fn(&Path, &Path, &str, &str) -> Result<Option<String>>,
) -> PostExitCommit {
    post_exit_commit_as(main, tree, spec, lane, clean_exit, None, false, commit)
}

/// The host's default post-exit message carries the `[AI:<tool>]` tag of the
/// lane it was built for; a lane of another vendor re-tags it as itself.
// trace:BUG-2705 | ai:claude
fn retag_post_exit_message(message: String, tool: Option<&str>) -> String {
    let Some(tool) = tool else {
        return message;
    };
    match message
        .strip_prefix("[AI:")
        .and_then(|rest| rest.split_once(']'))
    {
        Some((_, rest)) => format!("[AI:{tool}]{rest}"),
        None => message,
    }
}

/// After a native implementer's child exits, commit what it left pending in its
/// seat clone, with every [`pending_commit_preflight`] refusal, through
/// `commit`. A tree that is not a recorded seat clone is left alone;
/// publication stays a separate step. The host's default message is tagged
/// `[AI:<tool>]` (`None` keeps the default tag).
// trace:BUG-2705 | ai:claude
pub(crate) fn post_exit_commit_as(
    main: &Path,
    tree: &Path,
    spec: &str,
    lane: &str,
    clean_exit: bool,
    tool: Option<&str>,
    declared_once: bool,
    commit: &dyn Fn(&Path, &Path, &str, &str) -> Result<Option<String>>,
) -> PostExitCommit {
    let main = crate::main_worktree_root_from(main);
    aida_core::seat_clone_detect::note_host_main(&main);
    // TASK-2032: anchored on the host main the lane recorded, never the cwd.
    // trace:TASK-2032 | ai:claude
    if crate::seat_clone::host_recorded_clone(&main, tree).is_none() {
        return PostExitCommit::NotASeat;
    }
    // trace:TASK-2902 | ai:codex
    // Every exit path honors vetoes before resolving or inspecting intent.
    match report_publication_veto(&main, tree, spec) {
        Ok(true) => {
            // trace:BUG-2675 | ai:codex
            eprintln!(
                "Native publication vetoed for {spec} by punt/hold; pending work remains uncommitted in {}",
                tree.display()
            );
            return PostExitCommit::Clean;
        }
        Ok(false) => {}
        Err(e) => return PostExitCommit::Failed(format!("{e:#}")),
    }
    let validated = (|| -> Result<(String, Option<String>)> {
        let canonical = crate::native_publication::resolve_scope(&main, spec)?;
        let declared = crate::native_publication::read(&main, tree, &canonical)?;
        Ok((canonical, declared))
    })();
    let (spec, declared) = match validated {
        Ok(value) => value,
        Err(e) => return PostExitCommit::Failed(format!("{e:#}")),
    };
    let spec = spec.as_str();
    if let Some(mut message) = declared {
        // D2: a declaration's trailer already derives from its declared
        // completeness, on a rework round too; only a failed exit downgrades
        // it to salvage. trace:BUG-2696 | ai:claude
        if !clean_exit {
            // trace:BUG-2493 | ai:codex
            let (subject, body) = crate::native_publication::split_message(&message);
            // trace:TASK-3870 | ai:claude — every ID of the group, folded ones too.
            message = match crate::native_publication::salvage_subject(subject) {
                Ok(subject) => crate::native_publication::join_message(&subject, body),
                Err(e) => return PostExitCommit::Failed(format!("{e:#}")),
            };
        }
        return match commit_seat_pending(&main, tree, Some(spec), &message, commit) {
            Ok(Some(tip)) => PostExitCommit::Committed(tip),
            Ok(None) => PostExitCommit::Clean,
            Err(e) => PostExitCommit::Failed(format!("{e:#}")),
        };
    }
    // Resolve against the host forge, never seat-controlled remote config.
    // trace:TASK-2879 | ai:codex
    let completing = recorded_seat(&main, tree)
        .and_then(|seat| lease_branch(&seat))
        .ok()
        .and_then(|(branch, _)| {
            crate::forge::forge_for_open_change(&main)
                .change_for_branch(&branch)
                .ok()
        })
        .is_some_and(|lookup| post_exit_completion_allowed(&lookup));
    // Resolve the lease's origin ID against the host store before formatting.
    // trace:BUG-2459 | ai:codex
    let store = crate::load_store_for_lookup(&main);
    let trailer_spec = canonical_trailer_spec(store.as_ref(), spec);
    // trace:BUG-2461 | ai:codex
    let requirement = store
        .as_ref()
        .and_then(|store| store.get_requirement_by_spec_id(spec));
    // D1: outstanding slices make the host's default message partial too.
    // trace:BUG-2696 | ai:claude
    let completing =
        completing && crate::publication_completion::completes_spec(store.as_ref(), spec, false);
    let message = match post_exit_message_with_completion(
        requirement,
        &trailer_spec,
        lane,
        clean_exit,
        completing,
    ) {
        Ok(message) => retag_post_exit_message(message, tool),
        Err(e) => return PostExitCommit::Failed(format!("{e:#}")),
    };
    match commit_seat_pending(&main, tree, Some(spec), &message, commit) {
        // trace:BUG-3109 | ai:codex
        Ok(Some(tip)) if !declared_once => {
            let dir = crate::lane_job::results_dir(&main, "host-commits");
            match std::fs::create_dir_all(&dir)
                .and_then(|_| aida_core::fs_atomic::write_atomic(&dir.join(&tip), b"leftovers\n"))
            {
                Ok(()) => PostExitCommit::Committed(tip),
                Err(e) => PostExitCommit::Failed(format!(
                    "Commit {tip} exists, but the host could not write its receipt in {}: {e}. \
                     Nothing was published. A request opened by hand would look finished. \
                     Its text must say that the lane did not declare the work finished.",
                    dir.display()
                )),
            }
        }
        Ok(Some(tip)) => PostExitCommit::Committed(tip),
        Ok(None) => PostExitCommit::Clean,
        Err(e) => PostExitCommit::Failed(format!("{e:#}")),
    }
}

/// The lanes' post-exit step as a test sees it: `(main, tree, spec, lane,
/// clean_exit)`. A test installs one on its own thread through
/// [`with_post_exit_step`] to observe the step the lane itself runs.
#[cfg(test)]
pub(crate) type PostExitStep = dyn Fn(&Path, &Path, &str, &str, bool) -> PostExitCommit;

#[cfg(test)]
thread_local! {
    static POST_EXIT_STEP: std::cell::RefCell<Option<Box<PostExitStep>>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `body` with `step` standing in for the production post-exit step on
/// this thread (the lane drivers call [`post_exit_commit_reported`] on the
/// thread that waited for the child).
// trace:TASK-2712 | ai:claude
#[cfg(test)]
pub(crate) fn with_post_exit_step<R>(step: Box<PostExitStep>, body: impl FnOnce() -> R) -> R {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            POST_EXIT_STEP.with(|s| *s.borrow_mut() = None);
        }
    }
    POST_EXIT_STEP.with(|s| *s.borrow_mut() = Some(step));
    let _reset = Reset;
    body()
}

/// [`post_exit_commit_as`] with the production commit, reported on stderr.
/// `clean_exit` is whether the child exited with status 0.
// trace:TASK-2712 | ai:claude
pub(crate) fn post_exit_commit_reported(
    main: &Path,
    tree: &Path,
    spec: &str,
    lane: &str,
    clean_exit: bool,
) -> PostExitCommit {
    post_exit_commit_reported_as(main, tree, spec, lane, clean_exit, None, false)
}

// trace:BUG-2821 | ai:codex
const PENDING_NOTE: &str = "Host committed pending work after the last targeted test failed:";
pub(crate) fn pending_test_summary(message: &str, note: &str) -> String {
    if note.starts_with("last targeted test failed:") {
        let (subject, body) = crate::native_publication::split_message(message);
        let summary = format!("Host committed pending work after the {note}.");
        let body = match body {
            Some(body) => format!("{summary}\n\n{body}"),
            None => summary,
        };
        crate::native_publication::join_message(subject, Some(&body))
    } else {
        message.to_owned()
    }
}

/// [`post_exit_commit_reported`] tagged `[AI:<tool>]` (see
/// [`post_exit_commit_as`]).
// trace:BUG-2705 | ai:claude
pub(crate) fn post_exit_commit_reported_as(
    main: &Path,
    tree: &Path,
    spec: &str,
    lane: &str,
    clean_exit: bool,
    tool: Option<&str>,
    declared_once: bool,
) -> PostExitCommit {
    #[cfg(test)]
    if let Some(outcome) = POST_EXIT_STEP.with(|s| {
        s.borrow()
            .as_ref()
            .map(|step| step(main, tree, spec, lane, clean_exit))
    }) {
        return outcome;
    }
    let outcome = post_exit_commit_as(
        main,
        tree,
        spec,
        lane,
        clean_exit,
        tool,
        declared_once,
        &crate::seat_clone::commit_pending,
    );
    match &outcome {
        PostExitCommit::Committed(tip) => eprintln!(
            "  committed the work lane {lane} left pending in {} as {tip} (host, hooks off). \
             Publish it with `aida ship --from-seat {}`",
            tree.display(),
            tree.display()
        ),
        PostExitCommit::Failed(why) => eprintln!(
            "  {} could not confirm the host commit for lane {lane} in {}: {why}",
            "warning:".yellow().bold(),
            tree.display()
        ),
        PostExitCommit::NotASeat | PostExitCommit::Clean => {}
    }
    outcome
}

// trace:TASK-3608 | ai:codex
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum QueueExitOutcome {
    Continue,
    NoChange,
}

// Host-only outcome, scoped to the lease and replaced at every publication exit.
// trace:TASK-3608 | ai:codex
fn no_change_path(main: &Path, lane: &str) -> std::path::PathBuf {
    let key: String = lane.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
    crate::main_worktree_root_from(main)
        .join(".aida/native-no-change")
        .join(key)
}

// trace:TASK-3608 | ai:codex
pub(crate) fn take_no_change(main: &Path, lane: &str) -> bool {
    std::fs::remove_file(no_change_path(main, lane)).is_ok()
}

/// Queue-work publication runs in the host after the child and test runner
/// have stopped, while the clone lease still vouches for the seat. Explicit
/// punts and holds retain their publication veto, including in drain/resume.
// trace:STORY-2475 | ai:codex
pub(crate) fn publish_queue_exit(
    main: &Path,
    tree: &Path,
    spec: &str,
    lane: &str,
    clean_exit: bool,
) -> Result<QueueExitOutcome> {
    publish_queue_exit_recorded(main, tree, spec, lane, clean_exit, false)
}

// Only drain callers need a durable handoff to lease discovery.
// trace:TASK-3608 | ai:codex
pub(crate) fn publish_queue_exit_recorded(
    main: &Path,
    tree: &Path,
    spec: &str,
    lane: &str,
    clean_exit: bool,
    record: bool,
) -> Result<QueueExitOutcome> {
    // trace:BUG-2761 | ai:claude
    let host = crate::main_worktree_root_from(main);
    let lane_branch = crate::list_leases(&host)
        .into_iter()
        .find(|lease| lease.id == lane)
        .map(|lease| lease.branch);
    let published = std::cell::Cell::new(false);
    let result = record_queue_exit(main, lane, clean_exit, record, || {
        let main = crate::main_worktree_root_from(main);
        // trace:BUG-2488 | ai:codex
        crate::standalone_implementer::reconcile_signals(&main, tree, spec)?;
        if report_publication_veto(&main, tree, spec)? {
            return Ok(QueueExitOutcome::Continue);
        }
        // trace:BUG-2648 | ai:codex — failed children never publish automatically.
        if !clean_exit {
            eprintln!("PUBLISH SKIPPED: implementer failed; seat retained");
            return Ok(QueueExitOutcome::Continue);
        }
        let no_change =
            || -> Result<bool> { Ok(!crate::seat_clone::has_commits_beyond_base(&main, tree)?) };
        let publish = || {
            require_lease_branch_work(&main, tree)?;
            // trace:STORY-2640 | ai:codex — all native exit surfaces share this fence.
            let branch = lease_branch(&recorded_seat(&main, tree)?)?.0;
            crate::lane_fast_gate::publication_ready(&main, tree, &branch)?;
            let result = run_at_with_fast_gate(
                &main,
                FromSeatOptions {
                    clone: tree.to_path_buf(),
                    // trace:TASK-2902 | ai:codex — match the canonical post-exit trailer.
                    spec: Some(crate::native_publication::resolve_scope(&main, spec)?),
                    no_pr: false,
                    dry_run: false,
                    commit_pending: None,
                },
                true,
            );
            result?;
            published.set(true);
            crate::lane_fast_gate::finish_publication(&main, &branch, || {
                let (pr, _) = crate::standalone_implementer::lookup_pr(&main, &branch)
                    .context("published PR unavailable for fast gate annotation")?;
                let head = crate::lane_fast_gate::head(&main, &branch)
                    .context("fast gate head unavailable")?;
                crate::lane_fast_gate::annotate(
                    &main,
                    pr,
                    &branch,
                    &head,
                    &crate::lane_fast_gate::marker(&main, &branch),
                )
            })?;
            eprintln!(
                "fast_gate={}",
                crate::lane_fast_gate::marker(&main, &branch)
            );
            Ok(())
        };
        publish_queue_exit_with(
            &main,
            spec,
            || post_exit_commit_reported(&main, tree, spec, lane, clean_exit),
            || crate::seat_clone::probe(&main, tree),
            publish,
            || {
                if skip_unchanged_notice(clean_exit, no_change)? {
                    eprintln!("implementer: no-change (seat has no commits beyond its base)");
                    return Ok(());
                }
                notify_unchanged_lane(
                    || {
                        let branch = lease_branch(&recorded_seat(&main, tree)?)?.0;
                        crate::lane_fast_gate::publication_ready(&main, tree, &branch)?;
                        crate::lane_fast_gate::finish_publication(&main, &branch, || {
                            let (pr, _) = crate::standalone_implementer::lookup_pr(&main, &branch)
                                .context(
                                    "unchanged lane PR unavailable for fast gate annotation",
                                )?;
                            let head = crate::lane_fast_gate::head(&main, &branch)
                                .context("fast gate head unavailable")?;
                            crate::lane_fast_gate::annotate(
                                &main,
                                pr,
                                &branch,
                                &head,
                                &crate::lane_fast_gate::marker(&main, &branch),
                            )
                        })
                    },
                    |gate| {
                        advisor_request(
                            &main,
                            "Queue-work lane exited without changes",
                            &format!(
                        "Codex queue-work lane {lane} for {spec} exited with no pending changes in {} \
                     (clean_exit={clean_exit}). Check its existing PR and failing checks; a still-red \
                     PR needs a new rework assignment. Fast-gate settlement: {gate:?}",
                        tree.display()
                    ),
                        )
                    },
                )
            },
        )
    });
    // The round records its own end, so a later round may take its head over.
    // trace:BUG-2761 | ai:claude
    // A push that happened stays `published` even if a later step failed.
    let end = match (published.get(), &result) {
        (true, _) => crate::repair_journal::EndResult::Published,
        (false, Err(_)) => crate::repair_journal::EndResult::Refused,
        (false, Ok(_)) => crate::repair_journal::EndResult::Skipped,
    };
    let marked = lane_branch.map_or(Ok(()), |branch| {
        crate::repair_journal::RepairGuard::mark_lane(&host, tree, &branch, lane, Some(end))
    });
    if let Err(error) = marked {
        eprintln!("warning: could not record the repair round's end: {error:#}");
    }
    result
}

// Share the real writer/reader key and failure cleanup with boundary tests.
// trace:TASK-3608 | ai:codex
pub(crate) fn record_queue_exit(
    main: &Path,
    lane: &str,
    clean_exit: bool,
    record: bool,
    publish: impl FnOnce() -> Result<QueueExitOutcome>,
) -> Result<QueueExitOutcome> {
    let receipt = no_change_path(main, lane);
    match std::fs::remove_file(&receipt) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let outcome = publish()?;
    if record && clean_exit && outcome == QueueExitOutcome::NoChange {
        std::fs::create_dir_all(receipt.parent().unwrap())?;
        std::fs::write(receipt, b"no-change")?;
    }
    Ok(if clean_exit {
        outcome
    } else {
        QueueExitOutcome::Continue
    })
}

// Always attempt advisor delivery, including when the gate refuses settlement.
// trace:STORY-2640 | ai:codex
fn notify_unchanged_lane(
    gate: impl FnOnce() -> Result<()>,
    notify: impl FnOnce(&Result<()>) -> Result<()>,
) -> Result<()> {
    let gate = gate();
    let notice = notify(&gate);
    gate.and(notice)
}

#[cfg(test)]
mod fast_gate_notice_tests {
    use super::*;

    #[test]
    fn unchanged_lane_notifies_advisor_even_when_gate_is_stale() {
        let mut delivered = false;
        let result = notify_unchanged_lane(
            || anyhow::bail!("fast gate pending or stale"),
            |gate| {
                assert!(gate.as_ref().unwrap_err().to_string().contains("stale"));
                delivered = true;
                Ok(())
            },
        );
        assert!(delivered);
        assert!(result.is_err());
    }
}

// Invoked only when the exit probe found committed or unpushed work.
// trace:BUG-2488 | ai:codex
pub(crate) fn require_lease_branch_work(main: &Path, tree: &Path) -> Result<()> {
    if !crate::seat_clone::has_commits_beyond_base(main, tree)? {
        anyhow::bail!("seat has unpublished work outside its leased branch; retain the seat and inspect its local branches");
    }
    Ok(())
}

// Failed exits must still ask the advisor even when no work was produced.
// trace:BUG-2488 | ai:codex
fn skip_unchanged_notice(
    clean_exit: bool,
    no_change: impl FnOnce() -> Result<bool>,
) -> Result<bool> {
    Ok(clean_exit && no_change()?)
}

#[cfg(test)]
#[test]
fn bug_2488_failed_unchanged_exit_retains_advisor_notice() {
    assert!(!skip_unchanged_notice(false, || panic!("failed exit must notify")).unwrap());
    assert!(skip_unchanged_notice(true, || Ok(true)).unwrap());
    assert!(!skip_unchanged_notice(true, || Ok(false)).unwrap());
}

// trace:BUG-3017 | ai:codex
pub(crate) fn clean_lane_has_work(probe: crate::seat_clone::Probe) -> Result<bool> {
    use crate::seat_clone::Probe::*;
    match probe {
        Known(facts) if facts.unpushed > 0 => Ok(true),
        Known(facts) if facts.dirty.is_empty() => Ok(false),
        Known(_) => anyhow::bail!("clean lane still has pending file changes"),
        Unknown(why) | HasSubmodules(why) => {
            anyhow::bail!("could not inspect clean lane for pending publication: {why}")
        }
    }
}

// These effects are injected at the publication boundary so tests exercise
// the same veto, probe and dispatch as all three lane exit paths.
// trace:STORY-2475 | ai:codex
pub(crate) fn publish_queue_exit_with(
    main: &Path,
    spec: &str,
    commit: impl FnOnce() -> PostExitCommit,
    probe: impl FnOnce() -> crate::seat_clone::Probe,
    publish: impl Fn() -> Result<()>,
    notify: impl FnOnce() -> Result<()>,
) -> Result<QueueExitOutcome> {
    if let Some(message) = host_veto_message(main, spec) {
        eprintln!("{message}");
        return Ok(QueueExitOutcome::Continue);
    }
    let no_change = std::cell::Cell::new(false);
    finish_queue_exit(commit(), &publish, || {
        if clean_lane_has_work(probe())? {
            return publish();
        }
        notify()?;
        no_change.set(true);
        Ok(())
    })?;
    Ok(if no_change.get() {
        QueueExitOutcome::NoChange
    } else {
        QueueExitOutcome::Continue
    })
}

// trace:BUG-2648 | ai:codex
// trace:BUG-3000 | ai:codex
fn punt_message(spec: &str, signal: crate::punt::PuntSignal) -> String {
    let safe = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_');
    let action = if !spec.is_empty() && spec.bytes().all(safe) {
        format!("run `aida edit {spec} --status approved`")
    } else {
        "return the spec to approved".into()
    };
    format!("PUBLISH SKIPPED: implementer punted ({}). Once the question is answered, {action} on this machine.", signal.detail)
}

#[cfg(test)]
pub(crate) fn test_punt(root: &Path, id: &str, spec: &str) -> std::path::PathBuf {
    let path = crate::punt::signal_path(root, id);
    let signal = crate::punt::PuntSignal {
        spec: spec.into(),
        category: aida_core::PuntCategory::DesignFork,
        detail: "question".into(),
        lean: None,
    };
    crate::punt::write_signal(&path, &signal).unwrap();
    path
}

fn hold_message(signal: crate::punt::HoldSignal) -> String {
    format!(
        "PUBLISH SKIPPED: implementer held ({})",
        signal.reason.as_deref().unwrap_or("publication hold")
    )
}

fn host_veto_message(main: &Path, spec: &str) -> Option<String> {
    crate::punt::read_signal(&crate::punt::signal_path(main, spec))
        .map(|signal| punt_message(spec, signal))
        .or_else(|| {
            crate::punt::read_hold_signal(&crate::punt::hold_signal_path(main, spec))
                .map(hold_message)
        })
}

fn publication_veto_message(main: &Path, tree: &Path, spec: &str) -> Result<Option<String>> {
    // Validate both seat signals even when the host already vetoes.
    let punt = crate::punt::read_seat_signal(tree, spec)?;
    let hold = crate::punt::read_seat_hold_signal(tree, spec)?;
    Ok(host_veto_message(main, spec)
        .or_else(|| punt.map(|signal| punt_message(spec, signal)))
        .or_else(|| hold.map(hold_message)))
}

pub(crate) fn report_publication_veto(main: &Path, tree: &Path, spec: &str) -> Result<bool> {
    if let Some(message) = publication_veto_message(main, tree, spec)? {
        eprintln!("{message}");
        return Ok(true);
    }
    Ok(false)
}

pub(crate) fn refuse_publication_veto(main: &Path, tree: &Path, spec: &str) -> Result<()> {
    if let Some(message) = publication_veto_message(main, tree, spec)? {
        anyhow::bail!("{message}");
    }
    Ok(())
}

// trace:TASK-2902 | ai:codex
#[cfg(test)]
fn publication_veto(main: &Path, spec: &str) -> bool {
    crate::punt::read_signal(&crate::punt::signal_path(main, spec)).is_some()
        || crate::punt::read_hold_signal(&crate::punt::hold_signal_path(main, spec)).is_some()
}

// trace:STORY-2475 | ai:codex
fn finish_queue_exit(
    outcome: PostExitCommit,
    publish: impl FnOnce() -> Result<()>,
    notify: impl FnOnce() -> Result<()>,
) -> Result<()> {
    match outcome {
        // Failed exits retain the existing salvage-only Refs trailer, but
        // the work is still published for review rather than stranded.
        PostExitCommit::Committed(_) => publish(),
        PostExitCommit::Clean => notify(),
        PostExitCommit::NotASeat => Ok(()),
        PostExitCommit::Failed(why) => anyhow::bail!("host post-exit commit failed: {why}"),
    }
}

/// Send through the ordinary mailbox resolver, with bounded CLI execution.
/// Queue the request when the advisor has no current reader.
// trace:STORY-2475 | ai:codex
pub(crate) fn advisor_request(main: &Path, subject: &str, message: &str) -> Result<()> {
    advisor_request_on_thread(main, subject, message, None)
}

/// `thread` names a caller-owned delivery identity, so the caller can find an
/// accepted message again after losing its own acceptance receipt.
// trace:TASK-3804 | ai:claude
pub(crate) fn advisor_request_on_thread(
    main: &Path,
    subject: &str,
    message: &str,
    thread: Option<&str>,
) -> Result<()> {
    let mut cmd = std::process::Command::new(crate::resolve_aida_exe());
    cmd.current_dir(main).args([
        "mailbox",
        "send",
        "--to",
        "advisor",
        "--queue-for-role",
        "--intent",
        "request",
        "--subject",
        subject,
    ]);
    if let Some(thread) = thread {
        cmd.args(["--thread", thread]);
    }
    cmd.args(["--", message]);
    match crate::command_output_with_timeout_detail(cmd, std::time::Duration::from_secs(20)) {
        crate::BoundedCommandOutput::Completed(out) if out.status.success() => Ok(()),
        crate::BoundedCommandOutput::Completed(out) => anyhow::bail!(
            "could not notify advisor: {}",
            String::from_utf8_lossy(&out.stderr)
        ),
        _ => anyhow::bail!("advisor request did not finish: {message}"),
    }
}

#[cfg(test)]
mod queue_exit_tests {
    use super::*;
    // trace:BUG-2461 | ai:codex
    #[test]
    fn bug_2461_post_exit_derives_spec_subject_and_preserves_refs() {
        use aida_core::{Requirement, RequirementType};
        let mut requirement = Requirement::new("Repair native publication".into(), String::new());
        requirement.feature = "uncategorized".into();
        for (kind, prefix) in [
            (RequirementType::Bug, "fix"),
            (RequirementType::Task, "chore"),
            (RequirementType::Story, "feat"),
            (RequirementType::Doc, "docs"),
        ] {
            requirement.req_type = kind;
            for completing in [true, false] {
                let message = post_exit_message_with_completion(
                    Some(&requirement),
                    "BUG-2461",
                    "lane",
                    true,
                    completing,
                )
                .unwrap();
                let trailer = if completing {
                    "BUG-2461"
                } else {
                    "Refs BUG-2461"
                };
                assert_eq!(
                    message,
                    format!("[AI:codex] {prefix}: Repair native publication ({trailer})")
                );
            }
        }
        requirement.title = "fix(seat):   Repair native publication".into();
        assert_eq!(
            post_exit_message(Some(&requirement), "BUG-2461", "lane", true).unwrap(),
            "[AI:codex] fix(seat): Repair native publication (BUG-2461)"
        );
        assert!(post_exit_message(None, "BUG-2461", "lane", true).is_err());
        // Failed exits remain salvage even without readable spec prose.
        let salvage = post_exit_message(None, "BUG-2461", "lane", false).unwrap();
        assert!(salvage.ends_with("(Refs BUG-2461)"));
        requirement.title = "Repair (Refs TASK-1)".into();
        assert!(post_exit_message(Some(&requirement), "BUG-2461", "lane", true).is_err());
    }

    // trace:TASK-2879 | ai:codex
    #[test]
    fn task_2879_post_exit_preserves_refs_and_unknown_titles() {
        use crate::forge::{ChangeLookup, ChangeRef};
        for (title, completing) in [
            (Some("fix: full work (TASK-2879)"), true),
            (Some("fix: partial work (Refs TASK-2879)"), false),
            (
                Some("fix: partial (Refs TASK-2879) then (TASK-2879)"),
                false,
            ),
            (Some("fix: no trailer"), false),
            (None, false),
        ] {
            let found = ChangeLookup::Found(ChangeRef {
                id: 1,
                url: String::new(),
                branch: "task".into(),
                base: "main".into(),
                title: title.map(str::to_string),
            });
            assert_eq!(
                post_exit_completion_allowed(&found),
                completing,
                "{title:?}"
            );
            let requirement =
                aida_core::Requirement::new("Preserve references".into(), String::new());
            let message = post_exit_message_with_completion(
                Some(&requirement),
                "TASK-2879",
                "lane",
                true,
                post_exit_completion_allowed(&found),
            )
            .unwrap();
            assert_eq!(
                crate::pr_ship::extract_trailing_spec_ids_from_subject(&message).is_empty(),
                !completing
            );
            assert!(message.ends_with(if completing {
                "(TASK-2879)"
            } else {
                "(Refs TASK-2879)"
            }));
            let failed =
                post_exit_message_with_completion(None, "TASK-2879", "lane", false, completing)
                    .unwrap();
            assert!(failed.ends_with("(Refs TASK-2879)"));
        }
        assert!(post_exit_completion_allowed(&ChangeLookup::NoChange));
        for unknown in [
            ChangeLookup::CliMissing,
            ChangeLookup::CliFailed("failed".into()),
            ChangeLookup::Unreachable("timeout".into()),
        ] {
            assert!(!post_exit_completion_allowed(&unknown));
        }
    }

    // trace:TASK-2879 | ai:codex
    #[test]
    fn task_2879_remote_pin_observes_absence_and_cleans_private_ref() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().join("main");
        let origin = tmp.path().join("origin.git");
        std::fs::create_dir(&main).unwrap();
        let git = |root: &Path, args: &[&str]| {
            let out = crate::test_git::git_command()
                .current_dir(root)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&main, &["init", "-b", "main"]);
        git(
            &main,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "--allow-empty",
                "-m",
                "seed",
            ],
        );
        git(
            tmp.path(),
            &[
                "clone",
                "--bare",
                main.to_str().unwrap(),
                origin.to_str().unwrap(),
            ],
        );
        git(
            &main,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        assert!(pin_remote_branch(&main, "missing").unwrap().is_none());
        let fetch_head = main.join(".git/FETCH_HEAD");
        std::fs::write(&fetch_head, "retain fetch head\n").unwrap();
        let pin = pin_remote_branch(&main, "main").unwrap().unwrap();
        assert_eq!(pin.tip, git(&main, &["rev-parse", "HEAD"]));
        assert_eq!(
            std::fs::read_to_string(&fetch_head).unwrap(),
            "retain fetch head\n"
        );
        let reference = pin.reference.clone();
        assert_eq!(git(&main, &["rev-parse", &reference]), pin.tip);
        drop(pin);
        assert!(git(
            &main,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/aida/publication/"
            ]
        )
        .is_empty());
        git(&main, &["remote", "set-url", "origin", "/no-such-remote"]);
        assert!(pin_remote_branch(&main, "main").is_err());
    }

    #[test]
    fn bug_3000_refusal_uses_lookup_id() {
        let tmp = tempfile::tempdir().unwrap();
        let (main, tree) = (tmp.path(), &tmp.path().join("seat"));
        for root in [main, tree] {
            for spec in ["BUG-2", "x; touch y"] {
                let path = test_punt(root, "BUG-1", spec);
                assert_eq!(publication_veto_message(main, tree, "BUG-1").unwrap().unwrap(), "PUBLISH SKIPPED: implementer punted (question). Once the question is answered, run `aida edit BUG-1 --status approved` on this machine.");
                std::fs::remove_file(path).unwrap();
            }
        }
        test_punt(main, "x; touch y", "BUG-1");
        assert_eq!(host_veto_message(main, "x; touch y").unwrap(), "PUBLISH SKIPPED: implementer punted (question). Once the question is answered, return the spec to approved on this machine.");
    }

    // trace:STORY-2475 | ai:codex
    #[test]
    fn story_2475_punt_and_hold_veto_every_publication_effect() {
        for hold in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let main = tmp.path();
            let spec = "STORY-2475";
            if hold {
                crate::punt::write_hold_signal(
                    &crate::punt::hold_signal_path(main, spec),
                    &crate::punt::HoldSignal {
                        spec: spec.into(),
                        branch: "rework".into(),
                        reason: None,
                        spec_key: None,
                    },
                )
                .unwrap();
            } else {
                crate::punt::write_signal(
                    &crate::punt::signal_path(main, spec),
                    &crate::punt::PuntSignal {
                        spec: spec.into(),
                        category: aida_core::PuntCategory::DesignFork,
                        detail: "advisor decision needed".into(),
                        lean: None,
                    },
                )
                .unwrap();
            }
            publish_queue_exit_with(
                main,
                spec,
                || panic!("veto must precede commit"),
                || panic!("veto must precede probe"),
                || panic!("veto must precede publication"),
                || panic!("veto must precede no-change mail"),
            )
            .unwrap();
            // Also cover the public boundary with actual on-disk signals.
            publish_queue_exit(main, &main.join("missing-seat"), spec, "lane", true).unwrap();
        }
    }

    // trace:BUG-2648 | ai:codex
    #[test]
    fn bug_2648_direct_publication_veto_checks_host_and_seat() {
        for host in [false, true] {
            for hold in [false, true] {
                let main = tempfile::tempdir().unwrap();
                let tree = tempfile::tempdir().unwrap();
                let spec = "BUG-2648";
                assert!(refuse_publication_veto(main.path(), tree.path(), spec).is_ok());
                let root = if host { main.path() } else { tree.path() };
                if hold {
                    crate::punt::write_hold_signal(
                        &crate::punt::hold_signal_path(root, spec),
                        &crate::punt::HoldSignal {
                            spec: spec.into(),
                            branch: "rework".into(),
                            reason: Some("do not publish".into()),
                            spec_key: None,
                        },
                    )
                    .unwrap();
                } else {
                    crate::punt::write_signal(
                        &crate::punt::signal_path(root, spec),
                        &crate::punt::PuntSignal {
                            spec: spec.into(),
                            category: aida_core::PuntCategory::DesignFork,
                            detail: "do not publish".into(),
                            lean: None,
                        },
                    )
                    .unwrap();
                }
                let err = refuse_publication_veto(main.path(), tree.path(), spec).unwrap_err();
                let expected = if hold {
                    "PUBLISH SKIPPED: implementer held (do not publish)"
                } else {
                    "PUBLISH SKIPPED: implementer punted (do not publish). Once the question is answered, run `aida edit BUG-2648 --status approved` on this machine."
                };
                assert_eq!(err.to_string(), expected);
                for clean in [false, true] {
                    publish_queue_exit(main.path(), tree.path(), spec, "lane", clean).unwrap();
                }
            }
        }
    }

    // trace:BUG-2488 | ai:codex
    #[test]
    fn bug_2488_case_variant_resume_signals_veto_publication_and_reach_driver() {
        for hold in [false, true] {
            let main = tempfile::tempdir().unwrap();
            let tree = tempfile::tempdir().unwrap();
            let lease_scope = "TASK-b6b1278890774ef993d2ebc327862470-941";
            let publication_scope = lease_scope.to_ascii_uppercase();
            crate::standalone_implementer::provision_attempt_signals(
                main.path(),
                tree.path(),
                &publication_scope,
            )
            .unwrap();
            let mut cmd = std::process::Command::new("unused");
            crate::standalone_implementer::apply_seat_signals(&mut cmd, tree.path(), lease_scope);
            let key = if hold {
                crate::punt::HOLD_SIGNAL_FILE_ENV
            } else {
                crate::punt::SIGNAL_FILE_ENV
            };
            let path = std::path::PathBuf::from(
                cmd.get_envs().find(|(k, _)| *k == key).unwrap().1.unwrap(),
            );
            if hold {
                crate::punt::write_hold_signal(
                    &path,
                    &crate::punt::HoldSignal {
                        spec: lease_scope.into(),
                        branch: "resume".into(),
                        reason: None,
                        spec_key: None,
                    },
                )
                .unwrap();
            } else {
                crate::punt::write_signal(
                    &path,
                    &crate::punt::PuntSignal {
                        spec: lease_scope.into(),
                        category: aida_core::PuntCategory::DesignFork,
                        detail: "manual decision".into(),
                        lean: None,
                    },
                )
                .unwrap();
            }
            assert!(publication_veto(tree.path(), &publication_scope));
            // The public boundary would fail preparing publication in this non-repo
            // fixture if the case-variant signal were missed.
            publish_queue_exit(main.path(), tree.path(), &publication_scope, "resume", true)
                .unwrap();
            assert!(publication_veto(main.path(), &publication_scope));
            // The drain reads the mirrored signal using its own spec spelling.
            if hold {
                assert!(
                    crate::punt::read_hold_signal(&crate::punt::hold_signal_path(
                        main.path(),
                        &publication_scope
                    ))
                    .is_some()
                );
            } else {
                assert!(crate::punt::read_signal(&crate::punt::signal_path(
                    main.path(),
                    &publication_scope
                ))
                .is_some());
            }
            crate::standalone_implementer::provision_attempt_signals(
                main.path(),
                tree.path(),
                &publication_scope,
            )
            .unwrap();
            assert!(!publication_veto(main.path(), lease_scope));
            assert!(!publication_veto(tree.path(), lease_scope));
        }
    }

    // trace:TASK-3608 | ai:codex
    #[test]
    fn task_3608_receipt_writer_and_dirty_probe() {
        use crate::seat_clone::{Probe, ProbeFacts};
        let tmp = tempfile::tempdir().unwrap();
        for clean in [false, true] {
            for drain in [false, true] {
                let outcome =
                    record_queue_exit(tmp.path(), "lease/with spaces", clean, drain, || {
                        publish_queue_exit_with(
                            tmp.path(),
                            "TASK-3608",
                            || PostExitCommit::Clean,
                            || Probe::Known(ProbeFacts::default()),
                            || panic!("no bundle for clean no-change"),
                            || Ok(()),
                        )
                    })
                    .unwrap();
                assert_eq!(
                    outcome,
                    if clean {
                        QueueExitOutcome::NoChange
                    } else {
                        QueueExitOutcome::Continue
                    }
                );
                assert_eq!(
                    take_no_change(tmp.path(), "lease/with spaces"),
                    clean && drain
                );
                assert!(!take_no_change(tmp.path(), "lease/with spaces"));
            }
        }
        record_queue_exit(tmp.path(), "lane", true, true, || {
            Ok(QueueExitOutcome::NoChange)
        })
        .unwrap();
        let error = record_queue_exit(tmp.path(), "lane", true, true, || {
            publish_queue_exit_with(
                tmp.path(),
                "TASK-3608",
                || PostExitCommit::Clean,
                || {
                    Probe::Known(ProbeFacts {
                        dirty: vec!["? pending".into()],
                        ..Default::default()
                    })
                },
                || panic!("dirty probe must refuse"),
                || panic!("dirty must not notify"),
            )
        })
        .unwrap_err();
        assert!(error.to_string().contains("pending file changes"));
        assert!(
            !take_no_change(tmp.path(), "lane"),
            "failed publication clears stale evidence"
        );
    }

    // trace:STORY-2475 | ai:codex
    #[test]
    fn story_2475_clean_unpushed_publishes_without_no_change_mail() {
        use crate::seat_clone::{Probe, ProbeFacts};
        use std::cell::Cell;
        let tmp = tempfile::tempdir().unwrap();
        for unpushed in [0, 1] {
            let published = Cell::new(0);
            let notified = Cell::new(0);
            let outcome = publish_queue_exit_with(
                tmp.path(),
                "STORY-2475",
                || PostExitCommit::Clean,
                || {
                    Probe::Known(ProbeFacts {
                        unpushed,
                        ..Default::default()
                    })
                },
                || {
                    published.set(published.get() + 1);
                    Ok(())
                },
                || {
                    notified.set(notified.get() + 1);
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(
                outcome,
                if unpushed == 0 {
                    QueueExitOutcome::NoChange
                } else {
                    QueueExitOutcome::Continue
                }
            );
            assert_eq!(published.get(), unpushed);
            assert_eq!(notified.get(), usize::from(unpushed == 0));
        }
        for probe in [
            Probe::Unknown("probe failed".into()),
            Probe::HasSubmodules("submodules".into()),
        ] {
            let why = publish_queue_exit_with(
                tmp.path(),
                "STORY-2475",
                || PostExitCommit::Clean,
                || probe,
                || panic!("unknown must not publish"),
                || panic!("unknown must not claim no changes"),
            )
            .unwrap_err();
            assert!(why.to_string().contains("could not inspect clean lane"));
        }
        assert!(publish_queue_exit_with(
            tmp.path(),
            "STORY-2475",
            || PostExitCommit::Clean,
            || Probe::Known(ProbeFacts {
                unpushed: 1,
                ..Default::default()
            }),
            || anyhow::bail!("push refused"),
            || panic!("failed publication is not no changes")
        )
        .is_err());
    }

    #[test]
    fn story_2475_publication_and_notification_are_exclusive_and_fail_closed() {
        use std::cell::Cell;
        for (outcome, expected) in [
            (PostExitCommit::Committed("tip".into()), (true, false, true)),
            (PostExitCommit::Clean, (false, true, true)),
            (PostExitCommit::NotASeat, (false, false, true)),
            (
                PostExitCommit::Failed("refused".into()),
                (false, false, false),
            ),
        ] {
            let published = Cell::new(false);
            let notified = Cell::new(false);
            let result = finish_queue_exit(
                outcome,
                || {
                    published.set(true);
                    Ok(())
                },
                || {
                    notified.set(true);
                    Ok(())
                },
            );
            assert_eq!((published.get(), notified.get(), result.is_ok()), expected);
        }
        assert!(finish_queue_exit(
            PostExitCommit::Committed("tip".into()),
            || anyhow::bail!("push refused"),
            || panic!("must not notify clean exit")
        )
        .is_err());
        assert!(finish_queue_exit(
            PostExitCommit::Clean,
            || panic!("must not publish"),
            || anyhow::bail!("mail refused")
        )
        .is_err());
    }
}

/// The one head `git bundle list-heads` printed, when it is exactly
/// `refs/heads/<branch>` at a full object id; the refusal otherwise.
// trace:BUG-HOME-038 | ai:claude
pub(crate) fn single_branch_head(list_heads: &str, branch: &str) -> Result<String> {
    let heads: Vec<&str> = list_heads
        .lines()
        .filter(|l| !l.trim().is_empty())
        .collect();
    let want = format!("refs/heads/{branch}");
    let [line] = heads.as_slice() else {
        anyhow::bail!(
            "refusing the seat bundle: it carries {} refs, and only `{want}` is accepted",
            heads.len()
        );
    };
    let (oid, name) = line
        .split_once(' ')
        .context("refusing the seat bundle: its head list is malformed")?;
    let full_hex = matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit());
    if name != want || !full_hex {
        anyhow::bail!(
            "refusing the seat bundle: it carries `{}`, and only `{want}` is accepted",
            name.escape_debug()
        );
    }
    Ok(oid.to_string())
}

/// `git bundle verify` in `main` (every prerequisite must already be there),
/// then the one-ref check. Returns the branch tip.
// trace:BUG-HOME-038 | ai:claude
pub(crate) fn verify_bundle(main: &Path, bundle: &Path, branch: &str) -> Result<String> {
    let verify = aida_core::git_ops::host_git_command(main)
        .args(["bundle", "verify", "--quiet"])
        .arg(bundle)
        .output()
        .context("could not run `git bundle verify`")?;
    if !verify.status.success() {
        anyhow::bail!(
            "refusing the seat bundle: `git bundle verify` failed (are its prerequisites in \
             this repository?): {}",
            String::from_utf8_lossy(&verify.stderr).trim()
        );
    }
    let heads = aida_core::git_ops::host_git_command(main)
        .args(["bundle", "list-heads"])
        .arg(bundle)
        .output()
        .context("could not run `git bundle list-heads`")?;
    if !heads.status.success() {
        anyhow::bail!(
            "refusing the seat bundle: `git bundle list-heads` failed: {}",
            String::from_utf8_lossy(&heads.stderr).trim()
        );
    }
    single_branch_head(&String::from_utf8_lossy(&heads.stdout), branch)
}

/// Fetch a verified bundle's branch into its quarantine ref in `main` and
/// check the ref landed on `tip`. Returns the quarantine ref.
// trace:BUG-HOME-038 | ai:claude
pub(crate) fn quarantine_bundle(
    main: &Path,
    bundle: &Path,
    branch: &str,
    tip: &str,
) -> Result<String> {
    let quarantine = format!("{QUARANTINE_PREFIX}{branch}");
    // The reflog records when the host imported the ref, which is what
    // [`prune_stale_quarantine`] ages it by (the commit date is the seat's).
    // trace:TASK-B6B1278890774EF993D2EBC327862470-138 | ai:claude
    // remote-creds-ok(TASK-2001): fetches from a local bundle file; contacts no remote.
    let fetch = aida_core::git_ops::host_git_command(main)
        .args(["-c", "core.logAllRefUpdates=always"])
        .args(["fetch", "--quiet", "--no-tags", "--no-write-fetch-head"])
        .arg(bundle)
        .arg(format!("+refs/heads/{branch}:{quarantine}"))
        .output()
        .context("could not run `git fetch` from the seat bundle")?;
    if !fetch.status.success() {
        anyhow::bail!(
            "could not fetch the seat bundle into {quarantine}: {}",
            String::from_utf8_lossy(&fetch.stderr).trim()
        );
    }
    let landed = git_text(main, &["rev-parse", "--verify", &quarantine])?;
    if landed != tip {
        let _ = git_text(main, &["update-ref", "-d", &quarantine, &landed]);
        anyhow::bail!("{quarantine} is at {landed}, not the bundle's {tip}");
    }
    Ok(quarantine)
}

/// How long a quarantine ref may outlive its run before
/// [`prune_stale_quarantine`] deletes it.
// trace:TASK-B6B1278890774EF993D2EBC327862470-138 | ai:claude
pub(crate) const QUARANTINE_MAX_AGE_SECS: u64 = 24 * 60 * 60;

/// When `reference` was last written in `main`: its newest reflog entry
/// (the host's import time), else, for a ref with no reflog, its commit's
/// committer date. `None` when neither can be read.
// trace:TASK-B6B1278890774EF993D2EBC327862470-138 | ai:claude
fn quarantine_written_at(main: &Path, reference: &str) -> Option<u64> {
    let reflog = git_text(
        main,
        &[
            "reflog",
            "show",
            "--date=unix",
            "--format=%gd",
            "-n1",
            reference,
        ],
    )
    .ok()
    .and_then(|line| {
        let stamp = line.rsplit_once("@{")?.1.strip_suffix('}')?;
        stamp.parse::<u64>().ok()
    });
    reflog.or_else(|| {
        git_text(main, &["log", "-1", "--format=%ct", reference, "--"])
            .ok()?
            .parse()
            .ok()
    })
}

/// Delete every `refs/aida/seat-import/*` ref in `main` written more than
/// `max_age` seconds before `now` (unix seconds): what a refused, failed or
/// interrupted `--from-seat` run left behind. Returns the deleted refs.
// trace:TASK-B6B1278890774EF993D2EBC327862470-138 | ai:claude
pub(crate) fn prune_stale_quarantine(main: &Path, now: u64, max_age: u64) -> Vec<String> {
    let Ok(listed) = git_text(
        main,
        &[
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            QUARANTINE_PREFIX,
        ],
    ) else {
        return Vec::new();
    };
    let mut pruned = Vec::new();
    for line in listed.lines() {
        let Some((oid, reference)) = line.split_once(' ') else {
            continue;
        };
        let stale = quarantine_written_at(main, reference)
            .is_some_and(|written| now.saturating_sub(written) > max_age);
        // Delete only if it still points where it did when listed, so a
        // concurrent run's fresh import of the same branch survives.
        if stale && git_text(main, &["update-ref", "-d", reference, oid]).is_ok() {
            pruned.push(reference.to_string());
        }
    }
    pruned
}

/// Delete a real run's quarantine ref after a refusal, and pass the refusal
/// on. A dry run's ref lives in its scratch repository and goes with it.
// trace:TASK-B6B1278890774EF993D2EBC327862470-138 | ai:claude
fn drop_quarantine_on_refusal<T>(staged: &Staged, dry_run: bool, result: Result<T>) -> Result<T> {
    if result.is_err() && !dry_run {
        if let Err(err) = git_text(
            &staged.repo,
            &["update-ref", "-d", &staged.reference, &staged.tip],
        ) {
            eprintln!(
                "{} could not delete {}: {err:#}",
                "warning:".yellow().bold(),
                staged.reference
            );
        }
    }
    result
}

/// Host git in `main`, stdout trimmed; an error carries stderr.
pub(crate) fn git_text(main: &Path, args: &[&str]) -> Result<String> {
    let out = aida_core::git_ops::host_git_command(main)
        .args(args)
        .output()
        .with_context(|| format!("could not run `git {}`", args.join(" ")))?;
    if !out.status.success() {
        anyhow::bail!(
            "`git {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Refuse publishing a host-prepared conflict merge (first parent the journaled
/// original head, second parent its base) whose exact tree has no successful
/// host compile validation: e.g. one the lane committed itself. Commits already
/// on the default branch or the remote-tracking PR branch are not re-judged.
// trace:TASK-3804 | ai:claude
fn refuse_unvalidated_repair_merges(main: &Path, branch: &str, tip: &str) -> Result<()> {
    let mut args = vec![
        "log".to_string(),
        "--merges".into(),
        "--format=%T %P".into(),
        tip.into(),
        "--not".into(),
    ];
    let base = crate::detect_default_branch_ref(main).unwrap_or_else(|| "origin/main".into());
    for published in [base, format!("refs/remotes/origin/{branch}")] {
        let probe = format!("{published}^{{commit}}");
        if git_text(main, &["rev-parse", "-q", "--verify", &probe]).is_ok() {
            args.push(published);
        }
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let log = git_text(main, &args).context("could not list merges to publish; nothing pushed")?;
    let merges: Vec<[String; 3]> = log
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            match fields.as_slice() {
                [tree, first, second] => Some([*tree, *first, *second].map(str::to_owned)),
                _ => None,
            }
        })
        .collect();
    crate::repair_journal::RepairGuard::lock(main)?.require_validated_merges(branch, &merges)
}

// Test seam between the first journal read and the second one before the push.
// trace:BUG-2761 | ai:claude
#[cfg(test)]
thread_local! {
    pub(crate) static BEFORE_SECOND_JOURNAL_READ: std::cell::RefCell<Option<Box<dyn Fn(&Path)>>> =
        std::cell::RefCell::new(None);
}
#[cfg(test)]
fn before_second_journal_read(main: &Path) {
    BEFORE_SECOND_JOURNAL_READ.with(|hook| {
        if let Some(hook) = hook.borrow().as_ref() {
            hook(main)
        }
    });
}

/// A verified seat branch fetched into a quarantine ref: in main for a real
/// run, or in a scratch repository borrowing main's objects for a dry run, so
/// a dry run leaves no ref in main.
// trace:BUG-HOME-038 | ai:claude
pub(crate) struct Staged {
    /// The repository holding `reference`.
    pub(crate) repo: PathBuf,
    /// The quarantine ref.
    pub(crate) reference: String,
    /// The branch tip the bundle carried.
    pub(crate) tip: String,
    /// The dry run's scratch repository, removed on drop.
    _scratch: Option<tempfile::TempDir>,
}

/// Verify the seat's bundle `bytes` against `main`, then fetch it into
/// quarantine: main's `refs/aida/seat-import/<branch>`, or with `dry_run` the
/// same ref in a scratch bare repository whose alternates borrow main's
/// objects (`git bundle verify` and that fetch write nothing to main).
// trace:BUG-HOME-038 | ai:claude
pub(crate) fn stage_bundle(
    main: &Path,
    branch: &str,
    bytes: &[u8],
    dry_run: bool,
) -> Result<Staged> {
    let mut bundle = tempfile::Builder::new()
        .prefix("aida-from-seat-")
        .suffix(".bundle")
        .tempfile()
        .context("could not create a temporary bundle file")?;
    std::io::Write::write_all(&mut bundle, bytes).context("could not write the seat bundle")?;
    let tip = verify_bundle(main, bundle.path(), branch)?;
    if !dry_run {
        let reference = quarantine_bundle(main, bundle.path(), branch, &tip)?;
        return Ok(Staged {
            repo: main.to_path_buf(),
            reference,
            tip,
            _scratch: None,
        });
    }
    let scratch = tempfile::Builder::new()
        .prefix("aida-from-seat-dry-run-")
        .tempdir()
        .context("could not create the dry run's scratch repository")?;
    let init = aida_core::git_ops::host_git_command(scratch.path())
        .args(["init", "--bare", "--quiet"])
        .output()
        .context("could not run `git init` for the dry run")?;
    if !init.status.success() {
        anyhow::bail!(
            "could not create the dry run's scratch repository: {}",
            String::from_utf8_lossy(&init.stderr).trim()
        );
    }
    let objects = main
        .join(".git")
        .join("objects")
        .canonicalize()
        .context("could not resolve main's object directory")?;
    std::fs::write(
        scratch
            .path()
            .join("objects")
            .join("info")
            .join("alternates"),
        format!("{}\n", objects.display()),
    )
    .context("could not point the dry run's scratch repository at main's objects")?;
    let reference = quarantine_bundle(scratch.path(), bundle.path(), branch, &tip)?;
    Ok(Staged {
        repo: scratch.path().to_path_buf(),
        reference,
        tip,
        _scratch: Some(scratch),
    })
}

/// Import a recorded seat's branch into main's quarantine: bundle it in the
/// seat sandbox, verify it, fetch it. Returns the quarantine ref and the tip.
// trace:BUG-HOME-038 | ai:claude
#[cfg(test)]
pub(crate) fn import_seat_branch(
    seat: &HostRecordedClone,
    branch: &str,
) -> Result<(String, String)> {
    let bytes = crate::seat_clone::bundle_branch(&seat.main, &seat.root, branch)?;
    let staged = stage_bundle(&seat.main, branch, &bytes, false)?;
    Ok((staged.reference, staged.tip))
}

/// The STORY-469 commit-trailer check on the seat's commits in `range`
/// (read in `repo`): some commit names a spec, either in a completing
/// `(SPEC-ID)` trailer or a non-completing `(Refs SPEC-ID)` group (the shape
/// of a partial slice of a multi-PR spec, BUG-2431), and every named ID
/// resolves to a live spec through `resolve`. A seat branch with no commit in
/// `range` has nothing to publish. Returns every named ID. Accepting `Refs`
/// here never completes the spec: merge-time completion still skips `Refs`.
// trace:BUG-HOME-038 trace:STORY-469 trace:BUG-2431 | ai:claude
pub(crate) fn seat_trailer_check<F>(repo: &Path, range: &str, resolve: F) -> Result<Vec<String>>
where
    F: FnMut(&str) -> crate::trace::SpecResolution,
{
    // trace:BUG-2632 | ai:codex — publication checks the exact imported range.
    let commits = crate::trace::read_commits_in_range_unadjusted(repo, range)?;
    if commits.is_empty() {
        anyhow::bail!("refusing to publish: the seat branch adds no commit ({range})");
    }
    trailer_ids_checked(&commits, resolve)
}

/// Scope trailer parsing and lookup to the store that supplied the host graph.
// trace:BUG-2827 | ai:codex
pub(crate) fn host_trailer_store(
    main: &Path,
) -> (
    Option<aida_core::RequirementsStore>,
    Option<crate::gate::dispatch_deps::LookupStoreSource>,
    aida_core::node_alias::ThreadMapGuard,
) {
    use aida_core::node_alias::{install_for_thread_with_literals, NodeAliasMap};

    let Some((store, source)) = crate::gate::dispatch_deps::load_store_for_lookup_with_path(main)
    else {
        return (
            None,
            None,
            aida_core::node_alias::install_for_thread(NodeAliasMap::default()),
        );
    };
    let map = if source.distributed {
        NodeAliasMap::load(&source.path)
    } else {
        NodeAliasMap::default()
    };
    let literals: std::collections::HashSet<_> = store
        .requirements
        .iter()
        .flat_map(|req| [req.spec_id.as_deref(), req.agreed_id.as_deref()])
        .flatten()
        .map(aida_core::id_identity::id_key)
        .collect();
    let aliases = install_for_thread_with_literals(map, move |id| {
        literals.contains(&aida_core::id_identity::id_key(id))
    });
    (Some(store), Some(source), aliases)
}

// trace:BUG-2827 | ai:codex — resolve aliases the same way as merge completion.
fn resolve_seat_trailer(
    store: Option<&aida_core::RequirementsStore>,
    fresh: Option<&aida_core::RequirementsStore>,
    id: &str,
) -> crate::trace::SpecResolution {
    use crate::trace::SpecResolution;
    let Some(store) = store else {
        return SpecResolution::Live;
    };
    match store.get_requirement_unambiguous(id) {
        Ok(Some(req)) if req.status == aida_core::RequirementStatus::Rejected => {
            SpecResolution::Rejected
        }
        Ok(Some(req)) => match fresh.and_then(|graph| graph.get_requirement_by_id(&req.id)) {
            Some(req) if req.status == aida_core::RequirementStatus::Rejected => {
                SpecResolution::Rejected
            }
            None if fresh.is_some() => SpecResolution::Missing,
            _ => SpecResolution::Live,
        },
        Ok(None) => SpecResolution::Missing,
        Err(error) => SpecResolution::Ambiguous(error),
    }
}

/// [`seat_trailer_check`]'s rules on `(sha, subject)` pairs: some subject
/// names a spec, and every named ID resolves to a live spec.
// trace:BUG-HOME-038 trace:BUG-2431 trace:TASK-2712 | ai:claude
fn trailer_ids_checked<F>(commits: &[(String, String)], mut resolve: F) -> Result<Vec<String>>
where
    F: FnMut(&str) -> crate::trace::SpecResolution,
{
    let mut trailer_ids: Vec<String> = Vec::new();
    let mut refs_only: Vec<(&String, &String, String)> = Vec::new();
    for (sha, subject) in commits {
        let completing = crate::extract_spec_ids_from_commit(subject);
        for id in crate::pr_ship::extract_authorship_spec_ids_from_subject(subject) {
            if !completing.iter().any(|c| {
                aida_core::id_identity::same_id(&aida_core::node_alias::expand_or_keep(c), &id)
            }) {
                trailer_ids.push(id.clone());
                refs_only.push((sha, subject, id));
            }
        }
        trailer_ids.extend(completing);
    }
    if trailer_ids.is_empty() {
        anyhow::bail!(
            "refusing to publish: no seat commit (or `--commit-pending` message) carries a \
             `(SPEC-ID)` or `(Refs SPEC-ID)` trailer. Fix the message, or amend the commit \
             inside the seat, then publish again"
        );
    }
    let mut violations = crate::trace::validate_trailer_references(commits, &mut resolve);
    // The STORY-469 guard reads completing trailers only; a `Refs` ID must
    // name a live spec too. // trace:BUG-2431 | ai:claude
    for (sha, subject, id) in refs_only {
        let Some(verdict) = resolve(&id).violation() else {
            continue;
        };
        violations.push(crate::trace::TrailerViolation {
            sha: sha.clone(),
            subject: subject.clone(),
            spec_id: id,
            verdict,
        });
    }
    if !violations.is_empty() {
        let lines =
            crate::trace::format_trailer_guard_refusal("ship --from-seat", &violations, false);
        anyhow::bail!("{}", lines.join("\n"));
    }
    Ok(trailer_ids)
}

/// An explicit `aida ship <SPEC> --from-seat` spec must be one the seat's
/// commits name in their trailers (origin/agreed IDs resolved through the host
/// store, aliases expanded, case ignored); a branch
/// whose commits name another spec is refused rather than published under
/// the wrong one.
// trace:BUG-HOME-038 | ai:claude
// trace:BUG-2459 | ai:codex
pub(crate) fn explicit_spec_check(
    store: Option<&aida_core::RequirementsStore>,
    explicit: &str,
    trailer_ids: &[String],
) -> Result<()> {
    // trace:BUG-B6B1278890774EF993D2EBC327862470-046 | ai:claude — numeric identity.
    let resolve = |id: &str| {
        store
            .map(|store| store.get_requirement_unambiguous(id))
            .transpose()
            .map(|found| found.flatten().map(|req| req.id))
    };
    let want = resolve(explicit)?;
    for id in trailer_ids {
        let found = resolve(id)?;
        if match (want, found) {
            (Some(want), Some(found)) => want == found,
            (None, None) => aida_core::id_identity::same_id(
                &aida_core::node_alias::expand_or_keep(explicit),
                &aida_core::node_alias::expand_or_keep(id),
            ),
            _ => false,
        } {
            return Ok(());
        }
    }
    let mut named: Vec<String> = trailer_ids
        .iter()
        .map(|id| aida_core::node_alias::display_spec_id(id))
        .collect();
    named.sort();
    named.dedup();
    anyhow::bail!(
        "refusing to publish: you named {}, but the seat's commits name {}. Drop the spec \
         argument, or fix the commit trailer inside the seat",
        aida_core::node_alias::display_spec_id(explicit),
        named.join(", ")
    )
}

/// What `aida ship --from-seat` needs from outside the repository, so a test
/// can drive the handler without bwrap, a forge or a requirement store.
// trace:BUG-HOME-038 | ai:claude
pub(crate) struct Deps<'a> {
    /// Bundle `refs/heads/<branch>` of the clone (`main`, `clone`, `branch`).
    pub(crate) bundle: &'a dyn Fn(&Path, &Path, &str) -> Result<Vec<u8>>,
    /// Commit the clone's pending work (`main`, `clone`, `branch`,
    /// `message`); the new tip, or `None` when there was nothing to commit.
    // trace:TASK-2712 | ai:claude
    pub(crate) commit: &'a dyn Fn(&Path, &Path, &str, &str) -> Result<Option<String>>,
    /// The forge to open the PR on, for `main`.
    pub(crate) forge: &'a dyn Fn(&Path) -> Box<dyn crate::forge::Forge>,
    /// Called with `main` and the branch once the PR is open.
    pub(crate) after_open: &'a dyn Fn(&Path, &str),
}

/// The `aida ship --from-seat` handler.
// trace:BUG-HOME-038 | ai:claude
pub(crate) fn run(opts: FromSeatOptions) -> Result<()> {
    let cwd = std::env::current_dir().context("could not read the current directory")?;
    run_at(&cwd, opts)
}

// trace:STORY-2475 | ai:codex
pub(crate) fn run_at(cwd: &Path, opts: FromSeatOptions) -> Result<()> {
    run_at_with_fast_gate(cwd, opts, false)
}

// trace:STORY-2640 | ai:codex
fn run_at_with_fast_gate(cwd: &Path, opts: FromSeatOptions, automatic: bool) -> Result<()> {
    run_from_with_reconciliation(
        cwd,
        opts,
        &Deps {
            bundle: &crate::seat_clone::bundle_branch,
            commit: &crate::seat_clone::commit_pending,
            forge: &|main| crate::forge::forge_for_open_change(main),
            after_open: &|main, branch| {
                let _ = crate::queue_review_for_open_pr(main, branch);
            },
        },
        true,
        automatic,
    )
}

// trace:TASK-2879 | ai:codex
pub(crate) struct RemoteBranchPin {
    main: PathBuf,
    reference: String,
    pub(crate) tip: String,
}
impl Drop for RemoteBranchPin {
    fn drop(&mut self) {
        // If a fetch failed after writing its ref, resolve its current tip
        // before compare-deleting. Never delete a different observed value.
        let tip = if self.tip.is_empty() {
            git_text(&self.main, &["rev-parse", "--verify", &self.reference]).ok()
        } else {
            Some(self.tip.clone())
        };
        if let Some(tip) = tip {
            let _ = git_text(&self.main, &["update-ref", "-d", &self.reference, &tip]);
        }
    }
}

/// Observe absence separately from transport failure. Fetch through the host
/// remote into an invocation-private ref, leaving FETCH_HEAD untouched.
// trace:TASK-2879 | ai:codex
pub(crate) fn pin_remote_branch(main: &Path, branch: &str) -> Result<Option<RemoteBranchPin>> {
    let mut observe = aida_core::git_ops::host_remote_git_command(main, "origin");
    observe
        .args([
            "ls-remote",
            "--exit-code",
            "--heads",
            "origin",
            &format!("refs/heads/{branch}"),
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null());
    let out = crate::command_output_with_timeout(observe, std::time::Duration::from_secs(20))
        .context("remote branch observation timed out; nothing pushed")?;
    if out.status.code() == Some(2) {
        return Ok(None);
    }
    anyhow::ensure!(
        out.status.success(),
        "remote branch observation failed: {}; nothing pushed",
        String::from_utf8_lossy(&out.stderr)
    );
    let reference = format!("refs/aida/publication/{}", uuid::Uuid::new_v4());
    let mut pin = RemoteBranchPin {
        main: main.into(),
        reference,
        tip: String::new(),
    };
    let mut fetch = aida_core::git_ops::host_remote_git_command(main, "origin");
    fetch
        .args([
            "fetch",
            "--no-write-fetch-head",
            "origin",
            &format!("refs/heads/{branch}:{}", pin.reference),
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null());
    let out = crate::command_output_with_timeout(fetch, std::time::Duration::from_secs(20))
        .context("remote PR head fetch timed out; nothing pushed")?;
    anyhow::ensure!(
        out.status.success(),
        "remote PR head fetch failed: {}; nothing pushed",
        String::from_utf8_lossy(&out.stderr)
    );
    pin.tip = git_text(
        main,
        &[
            "rev-parse",
            "--verify",
            &format!("{}^{{commit}}", pin.reference),
        ],
    )?;
    Ok(Some(pin))
}

/// [`run`] from `cwd`.
// trace:BUG-HOME-038 | ai:claude
#[cfg(test)]
pub(crate) fn run_from(cwd: &Path, opts: FromSeatOptions, deps: &Deps<'_>) -> Result<()> {
    run_from_with_reconciliation(cwd, opts, deps, false, false)
}

// Reconciliation belongs after admission of the original bundle. Passing the
// resolved spec here preserves explicit specs on otherwise unscoped branches.
// trace:TASK-2879 | ai:codex
pub(crate) fn run_from_with_reconciliation(
    cwd: &Path,
    opts: FromSeatOptions,
    deps: &Deps<'_>,
    reconcile: bool,
    automatic: bool,
) -> Result<()> {
    if let Some(clone) = aida_core::seat_clone_detect::seat_clone_root(cwd) {
        anyhow::bail!(
            "`aida ship --from-seat` runs from the main checkout, not from inside the seat \
             clone {}",
            clone.display()
        );
    }
    let project_root = crate::find_project_root_from(cwd)?;
    let main = crate::main_worktree_root_from(&project_root);
    let seat = recorded_seat(&main, &opts.clone)?;
    let main = seat.main.clone();
    // trace:BUG-3105 | ai:codex
    let lease = seat_lease(&seat)?;
    let _publication = publication_lock(&main, &lease.id, false)?;
    let (branch, scope) = (lease.branch, lease.scope);
    // trace:BUG-2596 | ai:codex — explicit publication shares the red-gate veto.
    crate::lane_fast_gate::refuse_failed_gate(&main, &branch)?;
    let spec = crate::ship::resolve_spec(opts.spec.as_deref(), &branch, Some(&scope)).ok_or_else(
        || {
            anyhow::anyhow!(
                "could not resolve a spec from the seat's branch `{branch}` — pass one \
                 explicitly: `aida ship <SPEC> --from-seat {}`",
                seat.root.display()
            )
        },
    )?;
    // trace:BUG-2827 | ai:codex — pin the graph and aliases for the veto and admission.
    let explicit = opts.spec.as_deref();
    let target_id = explicit.unwrap_or(&spec);
    anyhow::ensure!(
        uuid::Uuid::parse_str(target_id.trim()).is_err(),
        "refusing to publish: UUID targets are unsupported; pass a spec ID"
    );
    use aida_core::store_locate::{locate_distributed_store_from, StoreMiss};
    const STORE_REFUSAL: &str =
        "refusing to publish: the configured host store did not supply the requirement graph";
    let configured = match locate_distributed_store_from(&main) {
        Ok(path) if path.join("objects").is_dir() => Some(path),
        Ok(_) | Err(StoreMiss::StoreMissing { .. }) => anyhow::bail!("{STORE_REFUSAL}"),
        Err(_) => None,
    };
    let (store, source, _aliases) = host_trailer_store(&main);
    anyhow::ensure!(
        configured.is_none()
            || configured.as_ref() == source.as_ref().filter(|s| s.distributed).map(|s| &s.path),
        "{STORE_REFUSAL}"
    );
    // trace:BUG-2827 | ai:codex
    let loaded_path = source
        .map(|s| {
            s.real_path
                .map(|real_path| (s.path, real_path, s.distributed))
        })
        .transpose()
        .context("refusing to publish: the admission store's real path is unreadable")?;
    let (spec, target_keys) = {
        let target = store
            .as_ref()
            .map(|store| store.get_requirement_unambiguous(target_id))
            .transpose()?
            .flatten();
        let keys = target
            .into_iter()
            .flat_map(|req| [req.spec_id.as_deref(), req.agreed_id.as_deref()])
            .flatten();
        (aida_core::node_alias::expand_or_keep(&spec), keys)
    };
    // trace:BUG-2648 | ai:codex — before pruning, committing, bundling or pushing.
    refuse_publication_veto(&main, &seat.root, &scope)?;
    refuse_publication_veto(&main, &seat.root, &spec)?;
    for key in target_keys {
        refuse_publication_veto(&main, &seat.root, key)?;
    }
    eprintln!(
        "{} aida ship --from-seat — {} on branch {} from {}{}",
        "→".cyan().bold(),
        aida_core::node_alias::display_spec_id(&spec).bold(),
        branch,
        seat.root.display(),
        if opts.dry_run { " (dry run)" } else { "" }
    );
    for line in crate::seat_clone::config_hooks_report(&main, &seat.root) {
        eprintln!("  seat {line}");
    }
    // trace:TASK-B6B1278890774EF993D2EBC327862470-138 | ai:claude
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    for pruned in prune_stale_quarantine(&main, now, QUARANTINE_MAX_AGE_SECS) {
        eprintln!("  pruned stale {pruned}");
    }

    // TASK-2712: the host commits a native Codex seat's pending work first,
    // in AIDA's own sandbox with the seat's hooks off. Every refusal (seat,
    // lease, live owner, the message's trailer and the explicit spec) runs
    // BEFORE the commit, a dry run included, so a refused message leaves
    // nothing committed. The trailer check below then judges the commit like
    // any other seat commit.
    // trace:TASK-2712 | ai:claude
    if let Some(message) = &opts.commit_pending {
        let plan = seat_write_preflight(
            &main,
            &opts.clone,
            explicit,
            |_| pending_message_check_in(store.as_ref(), message, explicit),
            "commit the seat's pending work",
            "Nothing was committed",
        )?;
        if opts.dry_run {
            eprintln!(
                "  dry run: the message and seat checks pass; would commit the seat's pending \
                 work first; committed nothing"
            );
        } else {
            match commit_planned(&plan, message, deps.commit)? {
                Some(tip) => eprintln!("  committed the seat's pending work as {tip} (hooks off)"),
                None => eprintln!("  the seat had no pending work to commit"),
            }
        }
    }
    // trace:BUG-2488 | ai:codex
    // An unchanged seat cannot produce a nonempty bundle. Inspect before
    // invoking the bundler, including direct host publication retries.
    if !crate::seat_clone::branch_has_commits_beyond_base(&seat, &branch)? {
        println!("implementer: no-change (seat has no commits beyond its base)");
        return Ok(());
    }
    let bytes = (deps.bundle)(&main, &seat.root, &branch)?;
    let mut staged = stage_bundle(&main, &branch, &bytes, opts.dry_run)?;
    let check =
        |staged: &Staged| check_staged(&main, staged, &opts, store.as_ref(), loaded_path.as_ref());
    drop_quarantine_on_refusal(&staged, opts.dry_run, check(&staged))?;
    // A plain publish never writes the seat unless the pinned remote head is
    // missing from its committed history. Live/dirty seats remain publishable
    // when their existing commits already contain that head (or it is absent).
    // trace:TASK-2879 | ai:codex
    let mut merged = false;
    if reconcile && !opts.dry_run {
        let result = (|| -> Result<()> {
            if let Some(remote) = pin_remote_branch(&main, &branch)? {
                let ancestry = aida_core::git_ops::host_git_command(&main)
                    .args(["merge-base", "--is-ancestor", &remote.tip, &staged.tip])
                    .status()?;
                match ancestry.code() {
                    Some(0) => return Ok(()),
                    Some(1) => {}
                    _ => anyhow::bail!("could not check remote PR head ancestry; nothing pushed"),
                }
                let message = format!("{HOST_RECONCILE_SUBJECT} (Refs {spec})");
                let plan = seat_write_preflight(
                    &main,
                    &opts.clone,
                    Some(&spec),
                    |_| pending_message_check_in(store.as_ref(), &message, Some(target_id)),
                    "merge the remote PR head",
                    "Nothing was merged or pushed",
                )?;
                crate::seat_clone::merge_publication_head(
                    &main,
                    &seat.root,
                    &branch,
                    &remote.tip,
                    &message,
                    plan.pinned,
                )?;
                merged = true;
                let bytes = (deps.bundle)(&main, &seat.root, &branch)?;
                staged = stage_bundle(&main, &branch, &bytes, false)?;
                check(&staged)?;
            }
            Ok(())
        })();
        let result = if merged {
            result.context("the reconciled commit remains in the seat; nothing pushed; fix the refusal and rerun publication")
        } else {
            result
        };
        drop_quarantine_on_refusal(&staged, false, result)?;
    }
    let (quarantine, tip) = (&staged.reference, &staged.tip);
    if opts.dry_run {
        eprintln!(
            "  dry run: would push {tip} to origin/{branch}{}; nothing was imported",
            if opts.no_pr { "" } else { " and open the PR" }
        );
        return Ok(());
    }

    if automatic && merged {
        drop_quarantine_on_refusal(
            &staged,
            false,
            crate::lane_fast_gate::reconciled_import(&main, &branch, tip),
        )?;
    }
    // trace:STORY-2640 | ai:codex — bind evidence to the actual imported tip.
    drop_quarantine_on_refusal(
        &staged,
        false,
        crate::lane_fast_gate::check_import(&main, &branch, tip, automatic),
    )?;
    // A host-prepared conflict merge reaches origin only after the host compile
    // check passed on its exact tree. trace:TASK-3804 | ai:claude
    drop_quarantine_on_refusal(
        &staged,
        false,
        refuse_unvalidated_repair_merges(&main, &branch, tip),
    )?;
    // trace:BUG-2618 | ai:codex
    drop_quarantine_on_refusal(
        &staged,
        false,
        crate::pr_head_guard::check_branch(&main, &branch),
    )?;
    // Re-read ownership after preparation, before the remote mutation.
    // trace:BUG-2633 | ai:codex
    drop_quarantine_on_refusal(
        &staged,
        false,
        require_publication_branch(&main, &seat.root, &branch),
    )?;
    // Read the journal again just before the push: a takeover since the first
    // read refuses here; the lock is never held across the push.
    // trace:BUG-2761 | ai:claude
    #[cfg(test)]
    before_second_journal_read(&main);
    drop_quarantine_on_refusal(
        &staged,
        false,
        refuse_unvalidated_repair_merges(&main, &branch, tip),
    )?;
    eprintln!("  pushing {tip} to origin/{branch}");
    aida_core::git_ops::clear_sandbox_config_lock(&main);
    let push = aida_core::git_ops::host_git_command(&main)
        .args([
            "push",
            "origin",
            // Use the checked commit even if the quarantine ref moved.
            &format!("{tip}:refs/heads/{branch}"),
        ])
        .remote_credentials(&main, "origin")
        .status()
        .context("could not invoke `git push`")?;
    if !push.success() {
        let recovery = if merged {
            "; the reconciled commit remains in the seat; push not confirmed; inspect origin before retrying publication"
        } else {
            ""
        };
        anyhow::bail!(
            "`git push origin {tip}:refs/heads/{branch}` failed — investigate before \
             retrying{recovery}"
        );
    }
    // D3 (BUG-2696): a completing push sets Done, first round and rework
    // alike. The publication's own subject carries the trailer derived from
    // the declared completeness; a host reconciliation merge on top of it
    // (F2) does not cancel it. An unreadable subject sets nothing (A2).
    // Vetoed and refused publications never reach this line. The write runs
    // as soon as origin has confirmed the code push, before the quarantine
    // cleanup and PR bookkeeping, so a failure there cannot strand pushed
    // complete work without its Done (round-4 finding 1).
    // trace:BUG-2696 | ai:claude
    // Round 7 (finding 1): the host's decision travels with the publication.
    // A partial verdict (an outstanding child, a graph that changed under the
    // writer lock, an unreadable subject or store) makes the PR title a
    // `(Refs SPEC)` however the seat's commit was titled.
    let completes = mark_done_after_confirmed_push(&main, &spec, tip);
    // Pushed: the quarantine ref has done its job (a failure above keeps it
    // for investigation; a later run prunes it once stale).
    let lease = seat_lease(&seat).ok();
    let (untested, note) = lease.as_ref().map_or((true, String::new()), |lease| {
        let result = crate::lane_job::test_result(&main, &lease.id, Some(tip));
        crate::lane_job::record_untested(&main, &lease.id, result.0);
        result
    });
    let pending_note = lease.and_then(|lease| {
        let dir = crate::lane_job::results_dir(&main, &lease.id);
        let args = ["log", "--first-parent", "-32", "--format=%H %P%x09%s", tip];
        let history = git_text(&main, &args).ok()?;
        let (ids, _) = history
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .find(|(_, subject)| !subject.starts_with(HOST_RECONCILE_SUBJECT))?;
        let (pending, parents) = ids.split_once(' ')?;
        let message = git_text(&main, &["log", "-1", "--format=%B", pending]).ok()?;
        let note = message.lines().nth(2)?;
        note.strip_prefix(PENDING_NOTE)?;
        if !std::fs::read_to_string(dir.join("host-pending-commit")).is_ok_and(|oid| oid == pending)
        {
            let parent = parents.split_whitespace().next()?;
            std::fs::read_to_string(dir.join(format!("host-pending-{parent}")))
                .ok()
                .filter(|intended| intended.trim() == message)?;
        }
        Some(note.to_owned())
    });
    let summary = pending_note.as_deref().unwrap_or(&note);
    eprintln!("  {branch} pushed untested={untested} {summary}");
    // trace:BUG-2827 | ai:codex — a moved import belongs to its new writer.
    if let Err(err) = git_text(&main, &["update-ref", "-d", quarantine, tip]) {
        let moved = git_text(&main, &["rev-parse", "--verify", quarantine]);
        match moved {
            Ok(current) if current != *tip => {
                eprintln!("warning: {quarantine} moved to {current}; left it in place after pushing {tip}");
            }
            _ => return Err(err),
        }
    }
    finish_published(
        &main,
        &seat,
        &branch,
        &spec,
        tip,
        Publication {
            no_pr: opts.no_pr,
            completes,
        },
        pending_note.as_deref(),
        deps,
    )?;
    Ok(())
}

/// D3 (BUG-2696): after origin confirmed the push of `tip`, set `spec` Done
/// when the publication subject behind `tip` completes it. Reported on
/// stderr; never fails the caller: the code push already succeeded. Returns
/// the host's completion decision (`false` whenever it could not decide).
// trace:BUG-2696 | ai:claude
pub(crate) fn mark_done_after_confirmed_push(main: &Path, spec: &str, tip: &str) -> bool {
    publication_subject(main, tip).is_some_and(|subject| {
        crate::publication_completion::mark_done_after_push_reported(main, spec, &subject, tip)
    })
}

/// D3 (BUG-2696 reopen): the Done write for a SELF-PUBLISHED lane round. A
/// lane the host does not publish for (a Claude lane, an uncontained Codex
/// lane) pushes its own branch from the seat, so the host never runs
/// [`run_from_with_reconciliation`] and its D3 hook. Each self-published exit
/// (`aida queue work` through the standalone implementer, a queue resume and
/// a drain lane) calls this once its fast gate has settled.
///
/// Sets nothing (A2: fail closed) unless every one of these holds:
/// - the child exited cleanly and left no punt or hold;
/// - the fast gate did not fail for `branch`;
/// - this run pushed: the seat `HEAD` moved past `launch_head` (which must be
///   known) and `origin` is at it, so an earlier round's completing tip that
///   a no-op round leaves on the PR never sets Done;
/// - the host's own fetch of `origin/<branch>` confirms that tip.
///
/// Then the same decision as a host-published push applies, bounded to this
/// round: the publication subject, looked up only among commits above
/// `launch_head` (reconciliation merges skipped), must complete the spec, so
/// a round that pushed only a reconciliation merge over an earlier round's
/// completing commit sets nothing. A `launch_head` the host cannot resolve
/// (a rewritten branch) sets nothing either. The slice graph re-read
/// under the writer lock must have no outstanding child. Reported on stderr;
/// never fails the caller, because the code push already succeeded. Returns
/// whether the host decided the round completes the spec.
// trace:BUG-2696 | ai:claude
pub(crate) fn mark_done_after_self_published_round(
    main: &Path,
    tree: &Path,
    spec: &str,
    branch: &str,
    launch_head: Option<&str>,
    clean_exit: bool,
) -> bool {
    if !clean_exit || crate::lane_fast_gate::veto(main, spec) {
        return false;
    }
    // An unreadable seat signal is a veto too (A2).
    if !matches!(publication_veto_message(main, tree, spec), Ok(None)) {
        return false;
    }
    if crate::lane_fast_gate::refuse_failed_gate(main, branch).is_err() {
        return false;
    }
    let Some(launch_head) = launch_head else {
        return false;
    };
    let seat = crate::headless_background::SeatState::read(tree, branch);
    if seat.pushed_since(Some(launch_head)) != Some(true) {
        return false;
    }
    let Some(pushed) = seat.pushed_head().map(str::to_string) else {
        return false;
    };
    let shown = aida_core::node_alias::display_spec_id(spec);
    // The host fetches the pushed tip itself: origin, not the seat's view of
    // it, is what confirms the push, and the subject walk needs the commit.
    let pin = match pin_remote_branch(main, branch) {
        Ok(Some(pin)) if pin.tip == pushed => pin,
        Ok(_) => {
            eprintln!(
                "  warning: {shown} not marked Done: origin/{branch} is not at the lane's push \
                 {pushed}"
            );
            return false;
        }
        Err(e) => {
            eprintln!(
                "  warning: {shown} not marked Done: could not confirm the lane's push: {e:#}"
            );
            return false;
        }
    };
    let scope = match crate::native_publication::resolve_scope(main, spec) {
        Ok(scope) => scope,
        Err(e) => {
            eprintln!("  warning: {shown} not marked Done: {e:#}");
            return false;
        }
    };
    // Only a completion this round declared counts: the subject comes from a
    // commit above `launch_head`, never an earlier round's completing commit
    // that a reconciliation-only push leaves beneath the new tip.
    publication_subject_since(main, &pin.tip, Some(launch_head)).is_some_and(|subject| {
        crate::publication_completion::mark_done_after_push_reported(
            main, &scope, &subject, &pin.tip,
        )
    })
}

/// How [`finish_published`] finishes a pushed publication.
// trace:BUG-2696 | ai:claude
#[derive(Debug, Clone, Copy)]
pub(crate) struct Publication {
    pub(crate) no_pr: bool,
    /// The host's completion decision for the pushed tip.
    pub(crate) completes: bool,
}

/// Subject prefix of the host's reconciliation merge of a diverged remote PR
/// head into a seat branch. Always a `(Refs SPEC)` subject: it carries no
/// completeness of its own.
// trace:TASK-2879 trace:BUG-2696 | ai:claude
pub(crate) const HOST_RECONCILE_SUBJECT: &str = "[host] chore(seat): merge remote PR head";

/// F2 (BUG-2696): the subject of the publication commit behind `tip`: the
/// first commit on `tip`'s first-parent line, above the default branch, that
/// is not a host reconciliation merge. A reconciliation merge's first parent
/// is the seat's own tip, so this is the subject the lane (or the host, from
/// its declaration) wrote. The walk never reaches default-branch history, so
/// a round whose only new commit is a reconciliation merge has no
/// publication subject. `None` when git cannot be read (A2: no completion).
// trace:BUG-2696 | ai:claude
pub(crate) fn publication_subject(main: &Path, tip: &str) -> Option<String> {
    publication_subject_since(main, tip, None)
}

/// [`publication_subject`] bounded to one round: with `since` (the seat head
/// the round launched on), the walk also stops at everything reachable from
/// `since`, so only a commit THIS round added can supply the subject. A round
/// that pushed only a host reconciliation merge on top of an earlier round's
/// completing commit has no publication subject (A2: no completion).
/// `since` must be a full commit id; an unreadable one yields `None`.
// trace:BUG-2696 | ai:claude
pub(crate) fn publication_subject_since(
    main: &Path,
    tip: &str,
    since: Option<&str>,
) -> Option<String> {
    publication_commit(main, tip, since).map(|(_, subject)| subject)
}

// trace:BUG-3151 | ai:codex
fn publication_commit(main: &Path, tip: &str, since: Option<&str>) -> Option<(String, String)> {
    let base = crate::detect_default_branch_ref(main).unwrap_or_else(|| "origin/main".into());
    let base_oid = git_text(
        main,
        &["rev-parse", "--verify", &format!("{base}^{{commit}}")],
    )
    .ok()?;
    let mut range = vec![tip.to_string(), format!("^{base_oid}")];
    if let Some(since) = since {
        // A launch head is a commit id from git, never a ref or an option.
        if since.is_empty() || !since.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let since_oid = git_text(
            main,
            &["rev-parse", "--verify", &format!("{since}^{{commit}}")],
        )
        .ok()?;
        range.push(format!("^{since_oid}"));
    }
    let mut args = vec![
        "log",
        "--first-parent",
        "-n",
        "32",
        "--format=%H%x09%s",
        crate::git_arg_guard::END_OF_OPTIONS,
    ];
    args.extend(range.iter().map(String::as_str));
    let log = git_text(main, &args).ok()?;
    log.lines()
        .filter_map(|line| line.split_once('\t'))
        .find(|(_, subject)| !subject.trim().starts_with(HOST_RECONCILE_SUBJECT))
        .filter(|(_, subject)| !subject.trim().is_empty())
        .map(|(id, subject)| (id.to_owned(), subject.trim().to_owned()))
}

/// Everything a publication ([`run_from_with_reconciliation`]) checks on a
/// staged import before it pushes: the
/// diff stat against the default branch, the STORY-469 trailer check and an
/// explicit spec's match. A refusal here deletes the quarantine ref.
// trace:BUG-HOME-038 trace:TASK-B6B1278890774EF993D2EBC327862470-138 | ai:claude
fn check_staged(
    main: &Path,
    staged: &Staged,
    opts: &FromSeatOptions,
    store: Option<&aida_core::RequirementsStore>,
    loaded_path: Option<&(PathBuf, PathBuf, bool)>,
) -> Result<()> {
    let tip = &staged.tip;
    eprintln!(
        "  {} bundle verified ({tip}){}",
        crate::glyph(crate::glyphs::Glyph::Check).green(),
        if opts.dry_run {
            " into a scratch repository"
        } else {
            ""
        }
    );
    let base = crate::detect_default_branch_ref(main).unwrap_or_else(|| "origin/main".into());
    // trace:BUG-2811 | ai:claude
    fetch_base(main, &base)?;
    let base_oid = git_text(
        main,
        &["rev-parse", "--verify", &format!("{base}^{{commit}}")],
    )?;
    let stat = git_text(
        &staged.repo,
        &["diff", "--stat", &format!("{base_oid}...{tip}")],
    )?;
    eprintln!("  changes against {base}:");
    for line in stat.lines() {
        eprintln!("    {line}");
    }
    // trace:BUG-2827 | ai:codex — refresh status without re-resolving identity.
    let fresh = store
        .map(|_| {
            crate::gate::dispatch_deps::load_store_for_lookup_with_path(main)
                .filter(|(_, source)| {
                    loaded_path.is_some_and(|(path, real_path, distributed)| {
                        &source.path == path
                            && source.distributed == *distributed
                            && source.real_path.as_ref().is_ok_and(|p| p == real_path)
                    })
                })
                .map(|(graph, _)| graph)
                .context("refusing to publish: the admission store changed or is unreadable")
        })
        .transpose()?;
    if store.is_none() {
        eprintln!(
            "{} ship --from-seat: no requirement store reachable; trailer spec-IDs are not \
             resolved",
            "warning:".yellow().bold()
        );
    }
    let resolve = |id: &str| resolve_seat_trailer(store, fresh.as_ref(), id);
    let trailer_ids = seat_trailer_check(&staged.repo, &format!("{base_oid}..{tip}"), resolve)?;
    if let Some(explicit) = opts.spec.as_deref() {
        explicit_spec_check(store, explicit, &trailer_ids)?;
    }
    Ok(())
}

/// Refresh `base`'s tracking ref from origin before the trailer walk, so base
/// commits the seat already merged are not revalidated as the seat's own. A
/// failed fetch refuses. A local base (no `origin/` tracking ref) has no
/// remote to fetch from and is left as it is.
// trace:BUG-2811 | ai:claude
fn fetch_base(main: &Path, base: &str) -> Result<()> {
    let Some(name) = base.strip_prefix("origin/") else {
        return Ok(());
    };
    let mut fetch = aida_core::git_ops::host_remote_git_command(main, "origin");
    fetch
        .args([
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "origin",
        ])
        .arg(format!("+refs/heads/{name}:refs/remotes/origin/{name}"))
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null());
    let out = crate::command_output_with_timeout(fetch, std::time::Duration::from_secs(20))
        .with_context(|| format!("refusing to publish: could not fetch the base {base}"))?;
    anyhow::ensure!(
        out.status.success(),
        "refusing to publish: could not fetch the base {base}: {}; nothing pushed",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}

/// The open-PR lookup, retried while it fails transiently (at most three
/// attempts, short backoff). Only `NoChange` is a confirmed absence; the
/// last failure is returned for the caller to refuse.
// trace:BUG-2811 | ai:claude
fn lookup_change_with_retry(
    forge: &dyn crate::forge::Forge,
    branch: &str,
) -> Result<crate::forge::ChangeLookup> {
    use crate::forge::ChangeLookup::{CliFailed, Unreachable};
    let mut lookup = forge.change_for_branch(branch);
    for attempt in 1..3 {
        if !matches!(lookup, Err(_) | Ok(CliFailed(_) | Unreachable(_))) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250 * attempt));
        lookup = forge.change_for_branch(branch);
    }
    lookup
}

/// After the push: open (or find) the PR unless `no_pr`.
// trace:BUG-HOME-038 | ai:claude
fn finish_published(
    main: &Path,
    seat: &HostRecordedClone,
    branch: &str,
    spec: &str,
    tip: &str,
    publication: Publication,
    pending_note: Option<&str>,
    deps: &Deps<'_>,
) -> Result<()> {
    if publication.no_pr {
        eprintln!(
            "{} aida ship --from-seat — {branch} pushed (--no-pr; no PR opened)",
            crate::glyph(crate::glyphs::Glyph::Check).green().bold()
        );
        return Ok(());
    }

    let forge = (deps.forge)(main);
    // Only a clean "no open change" opens one: a failed lookup could hide an
    // open PR, and opening another would duplicate it.
    // trace:BUG-2811 | ai:claude
    let change = match lookup_change_with_retry(&*forge, branch) {
        Ok(crate::forge::ChangeLookup::Found(change)) => {
            require_publication_branch(main, &seat.root, branch)?;
            eprintln!("  found open PR-{} for branch {branch}", change.id);
            // trace:BUG-3151 | ai:codex
            if let Err(error) = post_repair_text(main, &change, branch, tip, pending_note) {
                eprintln!("warning: no repair text posted: {error:#}");
            }
            // Repair titles left by older rework publishers without overwriting
            // a descriptive title an author has already chosen.
            // trace:TASK-2891 | ai:codex
            let mut current = change.title.clone();
            if let Some(subject) = change
                .title
                .as_deref()
                .filter(|title| generic_rework_title(title))
            {
                let metadata =
                    forge.change_metadata(change.id, &mut crate::network_retry::NoopSink)?;
                require_publication_change(
                    branch,
                    &metadata.head_ref,
                    metadata.is_cross_repository,
                )?;
                let title = publication_title(main, spec, subject)?;
                forge.set_change_title(change.id, &title, branch)?;
                current = Some(title);
            }
            // D2 (BUG-2696): the PR title's trailer follows the publication's
            // derived trailer, so a rework round that changes the declared
            // completeness changes what the squash merge says. F2: read past
            // a host reconciliation merge; an unreadable subject retitles
            // nothing.
            // trace:BUG-2696 | ai:claude
            let tip_subject = publication_subject(main, tip).unwrap_or_default();
            let store = crate::load_store_for_lookup(main);
            if let Some(title) = current.as_deref().and_then(|title| {
                aligned_title(
                    store.as_ref(),
                    title,
                    spec,
                    &tip_subject,
                    publication.completes,
                )
            }) {
                let metadata =
                    forge.change_metadata(change.id, &mut crate::network_retry::NoopSink)?;
                require_publication_change(
                    branch,
                    &metadata.head_ref,
                    metadata.is_cross_repository,
                )?;
                eprintln!("  retitled PR-{} to match the push: {title}", change.id);
                forge.set_change_title(change.id, &title, branch)?;
                if let Some(note) = completion_loss_note(
                    change.id,
                    change.title.as_deref(),
                    &title,
                    &tip_subject,
                    store.as_ref(),
                    spec,
                ) {
                    eprintln!("{note}");
                }
            }
            // trace:STORY-2492 | ai:claude — a rework push is a new head; its
            // author sessions travel with it so a remote re-review can publish.
            let message = git_text(main, &["log", "-1", "--format=%B", tip]).unwrap_or_default();
            crate::gate::review_publication::publish_change_authorship(
                main,
                crate::gate::ledger::ChangeKey::pr(change.id),
                branch,
                &crate::extract_spec_ids_from_commit(&message),
            );
            change
        }
        Ok(crate::forge::ChangeLookup::NoChange) => open_seat_pr(
            &*forge,
            main,
            seat,
            branch,
            spec,
            tip,
            publication.completes,
        )?,
        Ok(other) => anyhow::bail!(
            "{branch} was pushed, but looking up its open PR failed ({}); no PR was opened. \
             Check the forge CLI, then run `aida ship --from-seat {}` again",
            describe_lookup(&other),
            seat.root.display()
        ),
        Err(err) => {
            return Err(err.context(format!(
                "{branch} was pushed, but looking up its open PR failed; no PR was opened"
            )))
        }
    };
    let pr = change.id;
    // trace:BUG-2821 | ai:codex
    let notice = (|| -> Result<()> {
        let Some(note) = pending_note.filter(|_| pr != 0) else {
            return Ok(());
        };
        let dir = crate::lane_job::results_dir(main, "published-notices");
        std::fs::create_dir_all(&dir)?;
        let receipt = dir.join(format!("{pr}-{tip}"));
        if std::fs::read_to_string(&receipt).is_ok_and(|state| state == "delivered") {
            return Ok(());
        }
        let head = forge.change_metadata(pr, &mut crate::network_retry::NoopSink)?;
        require_publication_change(branch, &head.head_ref, head.is_cross_repository)?;
        // Reserve before posting because an error can leave delivery ambiguous.
        std::fs::File::create_new(&receipt).context("a prior notice attempt may have posted")?;
        forge.comment(&change, &format!("Published commit `{tip}`. {note}"))?;
        Ok(aida_core::fs_atomic::write_atomic(&receipt, "delivered")?)
    })();
    (deps.after_open)(main, branch);
    // Dual-write, host side: the contained seat never writes `.aida/` itself
    // (A6); the host that verified and pushed its bundle records the
    // handoff. // trace:STORY-2325 | ai:claude
    crate::ownership::dual::handed_off_from_seat(main, spec, tip, pr);
    eprintln!(
        "{} aida ship --from-seat — PR-{pr} open for {} (not merged)",
        "⏸".yellow().bold(),
        aida_core::node_alias::display_spec_id(spec).bold()
    );
    if let Err(error) = notice {
        eprintln!(
            "warning: published, notice failed for PR-{pr} at {tip}: {error:#}. \
             Check the PR before posting the notice manually. {}",
            pending_note.unwrap_or_default()
        );
    }
    Ok(())
}

/// D2 (BUG-2696): `title` with its single-spec trailer switched to the form
/// the pushed tip carries, or `None` when they already agree, the title
/// names more than this spec, or the tip names neither form. The tip
/// completes only when its subject does AND `host_completes`, the host's own
/// decision for the push (round-7 finding 1): a host veto turns a completing
/// subject into a `(Refs SPEC)` title, never the reverse.
// trace:BUG-2696 | ai:claude
pub(crate) fn aligned_title(
    store: Option<&aida_core::RequirementsStore>,
    title: &str,
    spec: &str,
    tip_subject: &str,
    host_completes: bool,
) -> Option<String> {
    let req = store?.get_requirement_unambiguous(spec).ok()??;
    let completing = crate::pr_ship::extract_trailing_spec_ids_from_subject(title);
    let refs = crate::pr_ship::extract_trailing_refs_spec_ids_from_subject(title);
    let single = match (completing.as_slice(), refs.as_slice()) {
        ([id], []) | ([], [id]) => id.clone(),
        _ => return None,
    };
    let names = |id: &str| {
        store
            .and_then(|s| s.get_requirement_unambiguous(id).ok().flatten())
            .is_some_and(|r| r.id == req.id)
    };
    if !names(&single) {
        return None;
    }
    let subject_completes =
        crate::publication_completion::subject_completes(store, tip_subject, req);
    let tip_completes = subject_completes && host_completes;
    let tip_refs = crate::pr_ship::extract_trailing_refs_spec_ids_from_subject(tip_subject)
        .iter()
        .any(|id| names(id));
    let title_completes = !completing.is_empty();
    if tip_completes == title_completes || !(subject_completes || tip_refs) {
        return None;
    }
    crate::publication_completion::derive_trailer(title, &single, tip_completes).ok()
}

// trace:TASK-4414 | ai:codex
pub(crate) fn completion_loss_note(
    pr: u64,
    old: Option<&str>,
    new: &str,
    subject: &str,
    store: Option<&aida_core::RequirementsStore>,
    spec: &str,
) -> Option<String> {
    use crate::pr_ship::{
        extract_trailing_refs_spec_ids_from_subject, extract_trailing_spec_ids_from_subject,
    };
    let refs = extract_trailing_refs_spec_ids_from_subject(new);
    let [id] = refs.as_slice() else {
        return None;
    };
    let old = old?;
    if extract_trailing_spec_ids_from_subject(old) != refs
        || !crate::pr_ship::refs_spec_ids_in_text(old).is_empty()
    {
        return None;
    }
    let target = store?.get_requirement_unambiguous(spec).ok()??;
    // Only the claims at the end count; the prose may name other specs.
    let mut claimed = Vec::new();
    crate::pr_lookup::push_paren_spec_ids_from_line(old, &mut claimed);
    for other in &claimed {
        let known = store?.get_requirement_unambiguous(other).ok()?;
        if known.is_some_and(|r| r.id != target.id) {
            return None;
        }
    }
    if store?.get_requirement_unambiguous(id).ok()??.id != target.id {
        return None;
    }
    let reason = if !crate::publication_completion::completes_spec(store, spec, false) {
        "the spec still has open parts."
    } else if !crate::publication_completion::subject_completes(store, subject, target) {
        "this push was declared a partial slice. If only this repair round is partial, publish again without --partial-slice."
    } else {
        "the host did not confirm that the spec is complete."
    };
    Some(format!(
        "PR-{pr} completed {id} until now and no longer does, because {reason}"
    ))
}

/// Why a lookup that neither found nor ruled out an open change failed.
fn describe_lookup(lookup: &crate::forge::ChangeLookup) -> String {
    use crate::forge::ChangeLookup;
    match lookup {
        ChangeLookup::CliMissing => "the forge CLI is not on PATH".to_string(),
        ChangeLookup::CliFailed(why) => format!("the forge CLI failed: {}", why.trim()),
        ChangeLookup::Unreachable(why) => format!("the forge is unreachable: {}", why.trim()),
        ChangeLookup::Found(_) | ChangeLookup::NoChange => "no failure".to_string(),
    }
}

/// The PR body for a published seat commit: the commit body, then the note
/// that it was published from the seat by the host.
// trace:BUG-HOME-038 | ai:claude
pub(crate) fn seat_pr_body(message: &str, seat_name: &str) -> String {
    let body = crate::pr_ship::derive_pr_body_from_commit(message);
    let mut body = crate::pr_ship::without_commands(&body);
    if !body.trim().is_empty() {
        body.push_str("\n\n");
    }
    body.push_str(&format!(
        "Published from seat `{seat_name}` with `aida ship --from-seat`: bundled inside the \
         seat sandbox, verified and pushed by the host; no seat hook ran."
    ));
    body.push_str("\n\nLater rounds: see the comments headed 'Repair round'.");
    body
}

// trace:BUG-3151 | ai:codex
pub(crate) const REPAIR_HEADING: &str = "Repair round, commit ";

pub(crate) fn repair_comments(
    forge: &dyn crate::forge::Forge,
    change: &crate::forge::ChangeRef,
) -> Result<Vec<crate::forge::ForgeComment>> {
    let author = forge.comment_author_login()?;
    let mut comments = forge.list_change_comments(change)?;
    comments.retain(|c| {
        c.author == author
            && matches!(c.kind, "issue_comment" | "mr_note")
            && c.body
                .lines()
                .next()
                .and_then(|s| s.strip_prefix(REPAIR_HEADING))
                .is_some_and(|id| id.len() == 12 && id.bytes().all(|b| b.is_ascii_hexdigit()))
    });
    Ok(comments)
}

// trace:BUG-3151 | ai:codex
fn repair_lines(main: &Path, message: &str, pending_note: Option<&str>) -> Result<String> {
    use std::io::Write;
    let body = crate::pr_ship::derive_pr_body_from_commit(message);
    let mut lines: Vec<_> = body.lines().collect();
    if pending_note.is_some() && lines.first().copied() == pending_note {
        lines.remove(0);
    }
    while lines.last().is_some_and(|s| {
        let s = s.trim();
        s.is_empty() || (s.starts_with("(Refs ") && s.ends_with(')'))
    }) {
        lines.pop();
    }
    let mut input = tempfile::tempfile()?;
    writeln!(input, "subject\n\n{}", lines.join("\n"))?;
    std::io::Seek::rewind(&mut input)?;
    let parsed = aida_core::git_ops::host_git_command(main)
        .args(["interpret-trailers", "--parse", "--no-divider"])
        .stdin(input)
        .output()?;
    anyhow::ensure!(
        parsed.status.success(),
        "git trailer parsing failed: {}",
        String::from_utf8_lossy(&parsed.stderr)
    );
    // Git takes a block for trailers that also holds other lines: these stay.
    // It prints each trailer on one line, with blanks of its own.
    // trace:BUG-3151 | ai:claude
    let bare = |s: &str| s.split_whitespace().collect::<String>();
    let mut end = lines.len();
    for trailer in String::from_utf8(parsed.stdout)?.lines().rev() {
        let mut after = end;
        for at in (0..end).rev() {
            if lines[at].starts_with([' ', '\t']) {
                continue;
            }
            if bare(&lines[at..after].concat()) == bare(trailer) {
                lines.drain(at..after);
                end = at;
                break;
            }
            after = at;
        }
    }
    let mut text = String::new();
    for line in lines.into_iter().skip_while(|s| s.trim().is_empty()) {
        if line.starts_with(REPAIR_HEADING) {
            text.push(' ');
        }
        text.push_str(line);
        text.push('\n');
    }
    Ok(text.trim_end().to_owned())
}

// trace:BUG-3151 | ai:codex
fn post_repair_text(
    main: &Path,
    change: &crate::forge::ChangeRef,
    branch: &str,
    tip: &str,
    pending_note: Option<&str>,
) -> Result<()> {
    let (id, _) = publication_commit(main, tip, None).context("publication commit unavailable")?;
    let message = git_text(main, &["log", "-1", "--format=%B", &id])?;
    let mut text = repair_lines(main, &message, pending_note)?;
    // A reconciliation alone carries no new declaration.
    if id != tip && git_text(main, &["merge-base", &id, &format!("{tip}^2")])? == id {
        text.clear();
    }
    if text.is_empty() {
        eprintln!("no repair text posted: the lane gave none");
        return Ok(());
    }
    let forge = crate::review_comments::publication_forge(main)?;
    // The number of a GitLab request counts only in the project it came from,
    // and the caller's lookup may have asked another. trace:BUG-3151 | ai:claude
    let own;
    let change = match forge.kind() {
        crate::forge::ForgeKind::GitLab => match forge.change_for_branch(branch)? {
            crate::forge::ChangeLookup::Found(found) => {
                own = found;
                &own
            }
            other => anyhow::bail!("no open request of `{branch}` in origin's project: {other:?}"),
        },
        _ => change,
    };
    for attempt in 1..=3 {
        let head = forge.change_metadata(change.id, &mut crate::network_retry::NoopSink)?;
        require_publication_change(branch, &head.head_ref, head.is_cross_repository)?;
        if head.head_sha == tip {
            break;
        }
        anyhow::ensure!(attempt < 3, "stale head {}, expected {tip}", head.head_sha);
        std::thread::sleep(std::time::Duration::from_millis(250 * attempt));
    }
    let heading = format!("{REPAIR_HEADING}{}", &tip[..12]);
    if repair_comments(&*forge, change)?
        .iter()
        .any(|c| c.body.lines().next() == Some(&heading))
    {
        return Ok(());
    }
    // Before the cut, which only removes whole lines and keeps the forge's limit.
    let mut comment = crate::pr_ship::without_commands(&format!("{heading}\n\n{text}"));
    const CUT: &str = "\n(cut here: the rest is in the commit message)";
    if comment.len() > 65536 {
        let limit = comment.floor_char_boundary(65536 - CUT.len());
        comment.truncate(comment[..limit].rfind('\n').unwrap());
        comment.push_str(CUT);
    }
    forge.comment(change, &comment)
}

// trace:BUG-3109 | ai:codex
const DRAFT_NOTICE: &str = "The lane ended without committing these files; the host committed them. The lane did not say that the work is finished. Check it before you mark this ready.";

// trace:BUG-3130 | ai:codex
pub(crate) fn host_leftovers(main: &Path, tip: &str) -> Result<PathBuf> {
    let id = git_text(
        main,
        &[
            "log",
            "--first-parent",
            "--no-merges",
            "-1",
            "--format=%H",
            tip,
            "--",
        ],
    )
    .context("git log failed")?;
    anyhow::ensure!(!id.is_empty(), "git log found no non-merge commit");
    Ok(crate::lane_job::results_dir(main, "host-commits").join(id))
}

/// Open the PR for a published seat branch at `tip`: titled from the owning
/// spec when the commit subject is generic, its body [`seat_pr_body`].
// trace:BUG-HOME-038 | ai:claude
fn open_seat_pr(
    forge: &dyn crate::forge::Forge,
    main: &Path,
    seat: &HostRecordedClone,
    branch: &str,
    spec: &str,
    tip: &str,
    completes: bool,
) -> Result<crate::forge::ChangeRef> {
    let message = git_text(main, &["log", "-1", "--format=%B", tip])?;
    let subject = git_text(main, &["log", "-1", "--format=%s", tip])?;
    let title = publication_title(main, spec, &subject)?;
    // Round 7 (finding 1): a host veto downgrades a completing title.
    // trace:BUG-2696 | ai:claude
    let title = if completes {
        title
    } else {
        let store = crate::load_store_for_lookup(main);
        let tip_subject = publication_subject(main, tip).unwrap_or_default();
        aligned_title(store.as_ref(), &title, spec, &tip_subject, false).unwrap_or(title)
    };
    let seat_name = seat
        .root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let specs = crate::extract_spec_ids_from_commit(&message);
    let receipt = host_leftovers(main, tip).and_then(|path| {
        path.try_exists()
            .map_err(|e| anyhow::anyhow!("it could not check .aida/lane-jobs/host-commits ({e})"))
    });
    let notice = match receipt {
        Ok(false) => None,
        Ok(true) => Some(DRAFT_NOTICE.to_owned()),
        Err(reason) => Some(format!(
            "The host could not check whether the lane declared the work finished because {reason}. Check it before you mark this ready."
        )),
    };
    let mut body = seat_pr_body(&message, &seat_name);
    if let Some(notice) = &notice {
        body = format!("{notice}\n\n{body}");
    }
    let req = crate::forge::OpenChange {
        branch: branch.to_string(),
        // trace:BUG-2604 | ai:codex — integration lanes must never open against main.
        base: match crate::queue_cmd::launcher_track().as_str() {
            "integration" => "integration".to_string(),
            _ => crate::forge::default_branch_of(main),
        },
        title,
        body,
        draft: notice.is_some(),
    };
    crate::review_prepare::pre_pr_review(main, &req.base, tip);
    // trace:BUG-2826 | ai:claude
    crate::trailer_coverage::warn_title_coverage(main, branch, &req.title);
    let change = crate::gate::ledger::open_change_bound(forge, main, req, &specs)
        .map_err(crate::forge::open_change_error)?;
    if change.id == 0 {
        anyhow::bail!(
            "the PR was created but its number could not be read: {}",
            change.url
        );
    }
    eprintln!(
        "  {} created PR-{}",
        crate::glyph(crate::glyphs::Glyph::Check).green(),
        change.id
    );
    if let Some(notice) = notice {
        crate::lane_result::emit_line(&format!("PR-{} is a draft. {notice}", change.id));
    }
    Ok(change)
}

/// Recognize the old rework summary independently of AI attribution/scope.
// trace:TASK-2891 | ai:codex
fn generic_rework_title(title: &str) -> bool {
    let title = title.trim();
    let title = if title.starts_with("[AI:") {
        title.split_once(']').map_or(title, |(_, rest)| rest.trim())
    } else {
        title
    };
    let summary = title.split_once(": ").map_or(title, |(_, rest)| rest);
    let summary = summary.split_once('(').map_or(summary, |(head, _)| head);
    summary
        .trim()
        .eq_ignore_ascii_case("address CI failures and review findings")
}

// trace:TASK-2891 | ai:codex
fn publication_title(main: &Path, spec: &str, subject: &str) -> Result<String> {
    if !generic_rework_title(subject) {
        return seat_pr_title(None, subject);
    }
    let store = crate::load_store_for_lookup(main);
    let requirement = store.as_ref().and_then(|store| {
        store.requirements.iter().find(|r| {
            r.spec_id
                .as_deref()
                .is_some_and(|id| id.eq_ignore_ascii_case(spec))
                || r.agreed_id
                    .as_deref()
                    .is_some_and(|id| id.eq_ignore_ascii_case(spec))
        })
    });
    seat_pr_title(requirement, subject)
}

/// Spec text supplies the summary and, when conventional, its type/scope.
/// Preserve descriptive commit subjects. For generic subjects, prefer the
/// commit's conventional prefix over the requirement type/feature default.
/// Keep the commit's AI tag
/// and exact authority-bearing suffix: a salvage Refs must stay a Refs, and
/// a multi-spec completion group must neither lose nor gain IDs.
// trace:TASK-2891 | ai:codex
pub(crate) fn seat_pr_title(
    requirement: Option<&aida_core::Requirement>,
    subject: &str,
) -> Result<String> {
    let subject = subject.trim();
    anyhow::ensure!(
        !subject.is_empty(),
        "the seat's commit has an empty subject; cannot title the PR"
    );
    if !generic_rework_title(subject) {
        return Ok(subject.to_string());
    }
    let requirement = requirement.ok_or_else(|| anyhow::anyhow!(
        "cannot derive a descriptive PR title: the owning spec is unavailable; restore store access and retry"
    ))?;
    // Retain all adjacent completing/reference groups verbatim. Do not infer
    // completion authority from the spec whose prose supplies the summary.
    let mut head = subject;
    loop {
        if crate::pr_ship::extract_trailing_spec_ids_from_subject(head).is_empty()
            && crate::pr_ship::extract_trailing_refs_spec_ids_from_subject(head).is_empty()
        {
            break;
        }
        let Some(at) = head.rfind('(') else { break };
        head = head[..at].trim_end();
    }
    let suffix = &subject[head.len()..];
    let retained_refs = crate::pr_ship::refs_spec_ids_in_text(suffix);
    let missing_refs: Vec<_> = crate::pr_ship::refs_spec_ids_in_text(subject)
        .into_iter()
        .filter(|id| !retained_refs.contains(id))
        .collect();
    let refs = if missing_refs.is_empty() {
        String::new()
    } else {
        format!(" (Refs {})", missing_refs.join(" "))
    };
    let ai = subject
        .strip_prefix("[AI:")
        .and_then(|_| subject.find(']'))
        .map(|end| &subject[..=end]);
    let title = requirement
        .title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    anyhow::ensure!(
        !title.is_empty() && !generic_rework_title(&title),
        "the owning spec needs a descriptive title before publication"
    );
    let conventional = regex::Regex::new(
        r"^(feat|fix|docs|style|refactor|perf|test|build|ci|chore|revert)(\([A-Za-z0-9_.-]+\))?!?: .+"
    ).expect("constant conventional title regex");
    let summary = if conventional.is_match(&title) {
        title
    } else {
        use aida_core::RequirementType;
        let kind = match requirement.req_type {
            RequirementType::Bug => "fix",
            RequirementType::Doc | RequirementType::Faq => "docs",
            RequirementType::Task
            | RequirementType::Spike
            | RequirementType::Decision
            | RequirementType::Meta => "chore",
            _ => "feat",
        };
        let feature = requirement.feature.trim();
        let scope = if feature.is_empty() || feature.eq_ignore_ascii_case("uncategorized") {
            String::new()
        } else {
            let token = feature
                .to_ascii_lowercase()
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("-");
            if token.is_empty() {
                String::new()
            } else {
                format!("({token})")
            }
        };
        let commit_head = ai
            .and_then(|tag| head.strip_prefix(tag))
            .unwrap_or(head)
            .trim();
        let prefix = if conventional.is_match(commit_head) {
            commit_head.split_once(':').map(|(prefix, _)| prefix)
        } else {
            None
        };
        format!(
            "{}: {title}",
            prefix
                .map(str::to_string)
                .unwrap_or_else(|| format!("{kind}{scope}"))
        )
    };
    let title = format!(
        "{}{summary}{refs}{suffix}",
        ai.map(|tag| format!("{tag} ")).unwrap_or_default()
    );
    anyhow::ensure!(
        crate::pr_ship::extract_trailing_spec_ids_from_subject(&title)
            == crate::pr_ship::extract_trailing_spec_ids_from_subject(subject)
            && crate::pr_ship::refs_spec_ids_in_text(&title)
                == crate::pr_ship::refs_spec_ids_in_text(subject),
        "the owning spec title would change completion/reference credit; remove authority-bearing groups from its summary"
    );
    Ok(title)
}

// trace:BUG-2633 | ai:codex
#[cfg(test)]
mod bug_2633_tests {
    use super::*;

    #[test]
    fn bug_2633_reserved_and_foreign_destinations_refuse_with_typed_owner() {
        for branch in ["promote/integration-15", "integration"] {
            let error = check_publication_branch(Some("implementer"), branch, branch).unwrap_err();
            assert!(error
                .downcast_ref::<PublicationOwnershipRefusal>()
                .is_some());
            assert!(error.to_string().contains("integration seat"));
        }
        assert!(check_publication_branch(Some("implementer"), "bug-1", "bug-2").is_err());
        assert!(check_publication_branch(Some("implementer"), "bug-1", "bug-1").is_ok());
        for role in ["integrator", "integration", "advisor"] {
            assert!(check_publication_branch(Some(role), "promote/p15", "promote/p15").is_ok());
        }
    }

    #[test]
    fn bug_2633_foreign_pr_head_refuses_before_metadata_mutation() {
        for head in ["promote/p15", "integration", "bug-2", ""] {
            assert!(require_publication_change("bug-1", head, false).is_err());
        }
        assert!(require_publication_change("bug-1", "bug-1", true).is_err());
        assert!(require_publication_change("bug-1", "bug-1", false).is_ok());
    }
}
