//! Tiered, dry-run-by-default worktree-pool teardown (STORY-714).
//!
//! `return_to_pool` resets-and-keeps; **only** `destroy` deletes a directory.
//! It replaces today's blunt `git worktree remove --force` with a classified,
//! salvage-aware removal: each tree is sorted into a risk class, and a tree is
//! removed only when it is `Disposable` or the caller opted into its class with
//! one `--include-*` flag. The `pre_destroy` hook (`cargo clean`) fires here —
//! the one place a tree is actually deleted — so deliberate teardown can't
//! poison sibling worktrees' cargo caches (TASK-0396).
//!
//! Ported from treehouse `DestroyOptions.missingFlags` / `classifyForDestroy`.
//!
//! trace:STORY-714 trace:TASK-0396 | ai:claude

use anyhow::Result;
use std::path::{Path, PathBuf};

use crate::worktree_pool::{self, PoolEntry};
use crate::{git_ops, primary_checkout::refuse_primary_checkout};

/// Risk class of a destroy target. Higher-risk classes win when a tree matches
/// several (leased ∧ dirty → `Leased`), mirroring treehouse's precedence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestroyClass {
    /// Clean, landed, no live owner, no lease — safe to remove.
    Disposable,
    /// Uncommitted changes present.
    Dirty,
    /// HEAD has commits not yet merged into the default branch.
    Unmerged,
    /// A live process owns the tree.
    InUse,
    /// Durably reserved (lease).
    Leased,
    /// Couldn't verify state (path/registration anomaly) — treat as risky.
    Unverified,
}

impl DestroyClass {
    pub fn label(self) -> &'static str {
        match self {
            DestroyClass::Disposable => "disposable",
            DestroyClass::Dirty => "dirty",
            DestroyClass::Unmerged => "unmerged",
            DestroyClass::InUse => "in-use",
            DestroyClass::Leased => "leased",
            DestroyClass::Unverified => "unverified",
        }
    }
}

/// What `destroy` decided to do with one tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestroyAction {
    /// Dry-run: would be removed if applied.
    WouldRemove,
    /// Actually removed.
    Removed,
    /// Left in place (names the missing flag in the target's `reason`).
    Skipped,
}

/// One classified tree in a destroy report.
#[derive(Debug, Clone)]
pub struct DestroyTarget {
    pub entry: PoolEntry,
    pub class: DestroyClass,
    pub action: DestroyAction,
    /// Human-readable reason — for a skip, names the `--include-*` flag needed.
    pub reason: String,
}

/// The outcome of a `destroy` pass.
#[derive(Debug, Clone)]
pub struct DestroyReport {
    pub dry_run: bool,
    pub targets: Vec<DestroyTarget>,
}

impl DestroyReport {
    pub fn removed_count(&self) -> usize {
        self.targets
            .iter()
            .filter(|t| t.action == DestroyAction::Removed)
            .count()
    }
    pub fn would_remove_count(&self) -> usize {
        self.targets
            .iter()
            .filter(|t| t.action == DestroyAction::WouldRemove)
            .count()
    }
}

/// Per-risk-class opt-in flags + dry-run default.
#[derive(Debug, Clone, Default)]
pub struct DestroyOptions {
    pub dry_run: bool,
    /// Allow removal of dirty / unmerged / unverified trees.
    pub include_unlanded: bool,
    /// Allow removal of a tree with a live owner process.
    pub include_in_use: bool,
    /// Allow removal of a durably-leased tree. Honored ONLY when the exact
    /// path is named (never in a bulk `--all` sweep).
    pub include_leased: bool,
    /// `pre_destroy` shell hooks (machine-global config only).
    pub pre_destroy_hooks: Vec<String>,
}

/// Which trees a destroy pass targets.
#[derive(Debug, Clone)]
pub enum DestroySelector {
    /// Every registered pool tree (bulk sweep — `--include-leased` is ignored).
    All,
    /// Specific worktree paths (a named selection — `--include-leased` honored).
    Paths(Vec<PathBuf>),
}

/// Classify a single entry for destruction. `default_ref` is the furthest-ahead
/// default ref to test "merged" against.
pub fn classify_for_destroy(entry: &PoolEntry, default_ref: &str) -> DestroyClass {
    if entry.leased {
        return DestroyClass::Leased;
    }
    if worktree_pool::owner_is_live(entry) {
        return DestroyClass::InUse;
    }
    if !entry.path.exists() {
        return DestroyClass::Unverified;
    }
    if git_ops::worktree_is_dirty(&entry.path) {
        return DestroyClass::Dirty;
    }
    if !git_ops::worktree_head_is_merged(&entry.path, default_ref) {
        return DestroyClass::Unmerged;
    }
    DestroyClass::Disposable
}

/// The `--include-*` flag a class needs, or None when it's freely removable.
/// `leased_named` is true only when the leased tree was named by exact path.
fn missing_flag(
    class: DestroyClass,
    opts: &DestroyOptions,
    leased_named: bool,
) -> Option<&'static str> {
    match class {
        DestroyClass::Disposable => None,
        DestroyClass::Dirty | DestroyClass::Unmerged | DestroyClass::Unverified => {
            if opts.include_unlanded {
                None
            } else {
                Some("--include-unlanded")
            }
        }
        DestroyClass::InUse => {
            if opts.include_in_use {
                None
            } else {
                Some("--include-in-use")
            }
        }
        DestroyClass::Leased => {
            if opts.include_leased && leased_named {
                None
            } else {
                Some("--include-leased")
            }
        }
    }
}

fn canonical(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// Run a destroy pass. Dry-run by default — `opts.dry_run` must be false to
/// actually remove anything. `salvage` is invoked on the worktree path before
/// any unlanded (dirty/unmerged) removal so uncommitted work is patch-saved
/// first (the CLI passes AIDA's `salvage_worktree_patch`).
pub fn destroy(
    project_root: &Path,
    selector: &DestroySelector,
    opts: &DestroyOptions,
    salvage: &mut dyn FnMut(&Path),
) -> Result<DestroyReport> {
    let default_ref = git_ops::furthest_ahead_default_ref(project_root)?;
    // `--include-leased` is honored only for an explicitly-named selection.
    let leased_named = matches!(selector, DestroySelector::Paths(_));

    let selected_canon: Option<Vec<PathBuf>> = match selector {
        DestroySelector::All => None,
        DestroySelector::Paths(ps) => Some(ps.iter().map(|p| canonical(p)).collect()),
    };

    let mut targets: Vec<DestroyTarget> = Vec::new();
    // (index into `targets`, class) of each tree staged for removal.
    let mut staged: Vec<(usize, DestroyClass)> = Vec::new();
    // Phase 1, under the pool lock: registry state only. Select the trees
    // and, unless this is a dry run, reserve them; a tree another pool
    // operation reserved is skipped. Classification runs Git, so it happens
    // below, outside the lock (signoff 63 #1). trace:STORY-1843 | ai:claude
    let mut selected: Vec<PoolEntry> = Vec::new();
    // This call's reservation token: the final pass releases only its own.
    let token = worktree_pool::PoolRetiring::mine();
    worktree_pool::with_state_lock(project_root, |pool| {
        for e in pool.entries.iter_mut() {
            // Skip entries outside a named selection.
            if let Some(sel) = &selected_canon {
                if !sel.iter().any(|p| *p == canonical(&e.path)) {
                    continue;
                }
            }
            if e.destroying || e.retiring.is_some() {
                targets.push(DestroyTarget {
                    entry: e.clone(),
                    class: DestroyClass::InUse,
                    action: DestroyAction::Skipped,
                    reason: "busy — skipped, another pool operation is resetting or removing it"
                        .to_string(),
                });
                continue;
            }
            if let Err(error) = refuse_primary_checkout(&e.path, project_root) {
                targets.push(DestroyTarget {
                    entry: e.clone(),
                    class: DestroyClass::Unverified,
                    action: DestroyAction::Skipped,
                    reason: error.to_string(),
                });
                continue;
            }
            selected.push(e.clone());
            if !opts.dry_run {
                e.retiring = Some(token.clone());
            }
        }
        Ok(())
    })?;

    // Phase 2, outside the lock: classify each reserved tree.
    for entry in selected {
        let class = classify_for_destroy(&entry, &default_ref);
        let missing = missing_flag(class, opts, leased_named);

        // A live process using the tree (a cwd, open file, or running
        // program under it) blocks removal unless `--include-in-use` was
        // passed. This is checked before salvage and the pre_destroy hook,
        // so a running build is never cleaned out from under it.
        // trace:BUG-1947 | ai:claude
        if missing.is_none() && !opts.include_in_use {
            if let Err(in_use) = crate::worktree_holders::check_worktree_removal(&entry.path) {
                targets.push(DestroyTarget {
                    entry: entry.clone(),
                    class,
                    action: DestroyAction::Skipped,
                    reason: format!(
                        "{} — skipped, {}; needs --include-in-use",
                        class.label(),
                        in_use.summary()
                    ),
                });
                continue;
            }
        }

        match (opts.dry_run, missing) {
            (true, None) => targets.push(DestroyTarget {
                entry: entry.clone(),
                class,
                action: DestroyAction::WouldRemove,
                reason: format!("{} — would remove (dry-run)", class.label()),
            }),
            (true, Some(flag)) => targets.push(DestroyTarget {
                entry: entry.clone(),
                class,
                action: DestroyAction::Skipped,
                reason: format!("{} — needs {} (dry-run)", class.label(), flag),
            }),
            (false, Some(flag)) => targets.push(DestroyTarget {
                entry: entry.clone(),
                class,
                action: DestroyAction::Skipped,
                reason: format!("{} — skipped, needs {}", class.label(), flag),
            }),
            (false, None) => {
                staged.push((targets.len(), class));
                targets.push(DestroyTarget {
                    entry: entry.clone(),
                    class,
                    action: DestroyAction::Skipped,
                    reason: String::new(),
                });
            }
        }
    }

    // Outside the pool lock: retire each staged tree's mail, salvage, run the
    // pre_destroy hooks and remove. A refused retirement keeps the tree.
    // trace:STORY-1843 | ai:claude
    let mut failure = None;
    for &(t, class) in &staged {
        let target = &mut targets[t];
        if failure.is_some() {
            target.reason = format!("{} — skipped, an earlier removal failed", class.label());
            continue;
        }
        let path = target.entry.path.clone();
        if let Err(error) = refuse_primary_checkout(&path, project_root) {
            target.reason = error.to_string();
            continue;
        }
        let retirement =
            match crate::mailbox_lifecycle::guard::retire_checkout(&path, "pool destroy") {
                Ok(retirement) => retirement,
                Err(refusal) => {
                    target.reason = format!("{} — kept, {refusal}", class.label());
                    continue;
                }
            };
        // Salvage unlanded work before the irreversible remove.
        if matches!(
            class,
            DestroyClass::Dirty | DestroyClass::Unmerged | DestroyClass::Unverified
        ) {
            salvage(&path);
        }
        // pre_destroy hooks (cargo clean) — TASK-0396 swept HERE.
        crate::worktree_hooks::run_hooks(&opts.pre_destroy_hooks, &path, "pre_destroy");
        match crate::mailbox_lifecycle::guard::remove_worktree_with(
            project_root,
            &path,
            true,
            retirement,
        ) {
            Ok(()) => {
                target.action = DestroyAction::Removed;
                target.reason = format!("{} — removed", class.label());
            }
            // Mail landed after the commit (a hook, a writer that took no
            // permit): the source was reopened and the tree is kept.
            // trace:STORY-1843 | ai:claude
            Err(e)
                if e.downcast_ref::<crate::mailbox_lifecycle::guard::RetentionRefusal>()
                    .is_some() =>
            {
                target.reason = format!("{} — kept, {e:#}", class.label());
            }
            Err(e) => {
                target.reason = format!("{} — removal failed: {e:#}", class.label());
                failure = Some(e);
            }
        }
    }

    // Re-take the pool lock: drop removed entries, release kept ones.
    let removed: Vec<PathBuf> = targets
        .iter()
        .filter(|t| t.action == DestroyAction::Removed)
        .map(|t| t.entry.path.clone())
        .collect();
    worktree_pool::with_state_lock(project_root, |pool| {
        pool.entries.retain(|e| !removed.contains(&e.path));
        for e in &mut pool.entries {
            if e.retiring.as_ref().is_some_and(|r| r.is(&token)) {
                e.retiring = None;
                e.destroying = false;
            }
        }
        Ok(())
    })?;
    if let Some(e) = failure {
        return Err(e);
    }

    Ok(DestroyReport {
        dry_run: opts.dry_run,
        targets,
    })
}

/// Tear down a single worktree by path, whether or not it is a pool entry.
///
/// This is the shared teardown the heal/GC paths use instead of a bare
/// `git worktree remove --force`: it runs the `pre_destroy` hooks (the one
/// place `cargo clean` should fire — TASK-0396) *before* the removal, removes
/// the worktree, and deregisters it from the pool registry if it happens to be
/// a pooled tree. Salvaging dirty state stays the caller's responsibility (the
/// doctor heals already patch-salvage before calling this).
///
/// Fails with [`crate::worktree_holders::WorktreeInUse`] when a live process
/// is using the tree; nothing is touched in that case.
///
/// Returns Ok(true) when the worktree was removed. Unlike `destroy`, this does
/// NOT classify or honor `--include-*` flags — the caller has already decided
/// the tree should go (a confirmed orphan / merged-agent worktree); this just
/// makes the teardown hook-aware and registry-consistent.
// trace:STORY-714 trace:TASK-0396 | ai:claude
pub fn teardown_worktree_path(
    project_root: &Path,
    worktree_path: &Path,
    pre_destroy_hooks: &[String],
) -> Result<bool> {
    refuse_primary_checkout(worktree_path, project_root)?;
    // Refuse while a live process is using the tree, before the cargo-clean
    // hook can touch it. The error is a `WorktreeInUse`, so callers can
    // downcast it to report the pids. No override here: reap and doctor heals
    // are automatic sweeps, and an in-use tree is simply kept.
    // trace:BUG-1947 | ai:claude
    crate::worktree_holders::check_worktree_removal(worktree_path)?;
    // BUG-2169: a contained seat's private clone is not a linked worktree;
    // only `seat_clone::destroy` removes it, after its sandboxed probe and
    // salvage. Refuse before any hook runs in it.
    // trace:TASK-2053 | ai:claude
    if let Some(clone) = crate::seat_clone_detect::seat_clone_root(worktree_path) {
        anyhow::bail!(
            "refusing to tear down {} as a worktree: it is a contained seat's private clone",
            clone.display()
        );
    }
    // Retire the tree's mail before anything irreversible; a refusal keeps
    // the tree, and no hook has run. trace:STORY-1843 | ai:claude
    let retirement =
        crate::mailbox_lifecycle::guard::retire_checkout(worktree_path, "worktree teardown")?;
    // pre_destroy hooks (cargo clean) fire while the tree still exists.
    if worktree_path.exists() {
        crate::worktree_hooks::run_hooks(pre_destroy_hooks, worktree_path, "pre_destroy");
    }
    // The Lifecycle lock is released by the time the pool lock is taken
    // below for deregistration.
    crate::mailbox_lifecycle::guard::remove_worktree_with(
        project_root,
        worktree_path,
        true,
        retirement,
    )?;

    // Deregister from the pool registry if this was a pooled tree (no-op
    // otherwise). Best-effort: a registry hiccup must not fail the teardown.
    let target = canonical(worktree_path);
    let _ = worktree_pool::with_state_lock(project_root, |pool| {
        pool.entries.retain(|e| canonical(&e.path) != target);
        Ok(())
    });
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str) -> PoolEntry {
        PoolEntry {
            name: name.into(),
            path: PathBuf::from(format!("/tmp/{name}")),
            ..Default::default()
        }
    }

    #[test]
    fn leased_outranks_other_classes() {
        let mut e = entry("a");
        e.leased = true;
        // Even though the path doesn't exist (would be Unverified), lease wins.
        assert_eq!(classify_for_destroy(&e, "main"), DestroyClass::Leased);
    }

    #[test]
    fn missing_flag_maps_class_to_opt_in() {
        let none = DestroyOptions::default();
        assert_eq!(missing_flag(DestroyClass::Disposable, &none, false), None);
        assert_eq!(
            missing_flag(DestroyClass::Dirty, &none, false),
            Some("--include-unlanded")
        );
        assert_eq!(
            missing_flag(DestroyClass::Unmerged, &none, false),
            Some("--include-unlanded")
        );
        assert_eq!(
            missing_flag(DestroyClass::InUse, &none, false),
            Some("--include-in-use")
        );
        assert_eq!(
            missing_flag(DestroyClass::Leased, &none, true),
            Some("--include-leased")
        );
    }

    #[test]
    fn include_unlanded_clears_dirty_and_unmerged() {
        let opts = DestroyOptions {
            include_unlanded: true,
            ..Default::default()
        };
        assert_eq!(missing_flag(DestroyClass::Dirty, &opts, false), None);
        assert_eq!(missing_flag(DestroyClass::Unmerged, &opts, false), None);
        assert_eq!(missing_flag(DestroyClass::Unverified, &opts, false), None);
    }

    #[test]
    fn leased_removed_only_when_named_and_flagged() {
        let opts = DestroyOptions {
            include_leased: true,
            ..Default::default()
        };
        // Named single path + flag → removable.
        assert_eq!(missing_flag(DestroyClass::Leased, &opts, true), None);
        // Bulk --all (not named) → still blocked even with the flag.
        assert_eq!(
            missing_flag(DestroyClass::Leased, &opts, false),
            Some("--include-leased")
        );
    }

    #[test]
    fn in_use_needs_include_in_use() {
        let only_unlanded = DestroyOptions {
            include_unlanded: true,
            ..Default::default()
        };
        assert_eq!(
            missing_flag(DestroyClass::InUse, &only_unlanded, false),
            Some("--include-in-use")
        );
        let with = DestroyOptions {
            include_in_use: true,
            ..Default::default()
        };
        assert_eq!(missing_flag(DestroyClass::InUse, &with, false), None);
    }
}

/// Destroy integration tests over a real git repo.
// trace:STORY-714 | ai:claude
#[cfg(test)]
mod git_integration_tests {
    use super::*;
    use crate::worktree_pool::{self, AcquireOptions};
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
        let ok = crate::test_git::git_command()
            .current_dir(dir)
            .args(args)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        assert!(ok, "git {args:?} failed");
    }

    fn init_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        git(p, &["init", "-q", "-b", "main"]);
        git(p, &["config", "user.email", "t@t.t"]);
        git(p, &["config", "user.name", "t"]);
        std::fs::write(p.join("README.md"), "seed").unwrap();
        git(p, &["add", "-A"]);
        git(p, &["commit", "-qm", "seed"]);
        dir
    }

    fn no_salvage() -> impl FnMut(&Path) {
        |_p: &Path| {}
    }

    // trace:BUG-2844 | ai:codex
    fn check_primary_refusal(remove: impl FnOnce(&Path, &Path) -> Result<()>) {
        let primary = init_repo();
        let operating = init_repo();
        let root = primary.path();
        let linked = operating.path().join("linked");
        let linked = linked.to_str().unwrap();
        git(root, &["worktree", "add", "--detach", linked]);
        let err = remove(operating.path(), root).unwrap_err();
        assert!(err.is::<crate::primary_checkout::PrimaryCheckoutRefusal>());
        assert_eq!(std::fs::read_dir(root).unwrap().count(), 2);
        assert_eq!(std::fs::read(root.join("README.md")).unwrap(), b"seed");
        assert!(root.join(".git/worktrees/linked").is_dir());
    }

    #[test]
    fn bug_2844_remove_worktree_unguarded_refuses_primary() {
        check_primary_refusal(|repo, path| git_ops::remove_worktree_unguarded(repo, path, true));
    }

    #[test]
    fn bug_2844_teardown_worktree_path_refuses_primary_before_hooks() {
        check_primary_refusal(|repo, path| {
            let result = teardown_worktree_path(repo, path, &["touch hook-ran".into()]);
            assert!(!path.join("hook-ran").exists());
            result.map(|_| ())
        });
    }

    #[test]
    fn destroy_dry_run_removes_nothing() {
        let repo = init_repo();
        let root = repo.path();
        let p1 = worktree_pool::acquire(
            root,
            &AcquireOptions {
                max_trees: Some(4),
                ..Default::default()
            },
        )
        .unwrap();
        // Return so the entry has no live owner (a clean, disposable tree).
        worktree_pool::return_to_pool(root, &p1).unwrap();

        let mut opts = DestroyOptions {
            dry_run: true,
            ..Default::default()
        };
        let mut sv = no_salvage();
        let report = destroy(root, &DestroySelector::All, &opts, &mut sv).unwrap();
        assert!(report.dry_run);
        assert_eq!(report.removed_count(), 0);
        assert_eq!(report.would_remove_count(), 1);
        assert!(p1.exists(), "dry-run must not remove the directory");

        // A stale entry naming the primary must be skipped even in a live run.
        // trace:BUG-2844 | ai:codex
        worktree_pool::with_state_lock(root, |pool| {
            pool.entries[0].path = root.into();
            Ok(())
        })
        .unwrap();
        opts.dry_run = false;
        opts.pre_destroy_hooks.push("touch hook-ran".into());
        let entries = std::fs::read_dir(root).unwrap().count();
        let report = destroy(root, &DestroySelector::All, &opts, &mut sv).unwrap();
        assert!(report.targets[0].reason.contains("is the primary checkout"));
        assert!(!root.join("hook-ran").exists());
        assert_eq!(std::fs::read_dir(root).unwrap().count(), entries);
        assert_eq!(std::fs::read(root.join("README.md")).unwrap(), b"seed");
        assert_eq!(std::fs::read(p1.join("README.md")).unwrap(), b"seed");
    }

    // Hooks run via `sh -c` and this test hands the shell an absolute host
    // path; on Windows that path carries backslashes which sh consumes as
    // escapes, so the marker never lands. The hook contract is POSIX-sh, so
    // the test is Unix-only. trace:BUG-1021 | ai:claude
    #[cfg(unix)]
    #[test]
    fn destroy_disposable_removes_and_runs_pre_destroy_hook() {
        let repo = init_repo();
        let root = repo.path();
        let p1 = worktree_pool::acquire(
            root,
            &AcquireOptions {
                max_trees: Some(4),
                ..Default::default()
            },
        )
        .unwrap();
        worktree_pool::return_to_pool(root, &p1).unwrap();

        // pre_destroy hook writes a marker into the tree BEFORE it is removed —
        // this is where TASK-0396's `cargo clean` fires on the one delete path.
        let marker = root.join("pre-destroy-ran.marker");
        let hook = format!("touch {}", marker.display());
        let opts = DestroyOptions {
            dry_run: false,
            pre_destroy_hooks: vec![hook],
            ..Default::default()
        };
        let mut sv = no_salvage();
        let report = destroy(root, &DestroySelector::All, &opts, &mut sv).unwrap();
        assert_eq!(report.removed_count(), 1);
        assert!(!p1.exists(), "disposable tree should be removed");
        assert!(marker.exists(), "pre_destroy hook must run before removal");
        // Registry no longer lists it.
        assert!(worktree_pool::read_state(root).unwrap().entries.is_empty());
    }

    #[test]
    fn destroy_skips_dirty_without_include_unlanded() {
        let repo = init_repo();
        let root = repo.path();
        let p1 = worktree_pool::acquire(
            root,
            &AcquireOptions {
                max_trees: Some(4),
                ..Default::default()
            },
        )
        .unwrap();
        worktree_pool::return_to_pool(root, &p1).unwrap();
        std::fs::write(p1.join("dirty.txt"), "x").unwrap();

        let opts = DestroyOptions {
            dry_run: false,
            ..Default::default()
        };
        let mut sv = no_salvage();
        let report = destroy(root, &DestroySelector::All, &opts, &mut sv).unwrap();
        assert_eq!(report.removed_count(), 0);
        assert!(
            p1.exists(),
            "dirty tree must be kept without --include-unlanded"
        );
        assert!(report.targets[0].reason.contains("--include-unlanded"));
    }

    #[test]
    fn destroy_all_never_removes_leased_tree() {
        let repo = init_repo();
        let root = repo.path();
        let p1 = worktree_pool::acquire(
            root,
            &AcquireOptions {
                lease_holder: Some("drain".into()),
                max_trees: Some(4),
                ..Default::default()
            },
        )
        .unwrap();
        // Leave it leased (don't return). Bulk --all must refuse even with the flag.
        let opts = DestroyOptions {
            dry_run: false,
            include_leased: true,
            ..Default::default()
        };
        let mut sv = no_salvage();
        let report = destroy(root, &DestroySelector::All, &opts, &mut sv).unwrap();
        assert_eq!(report.removed_count(), 0);
        assert!(
            p1.exists(),
            "a leased tree is never removed by a bulk --all sweep"
        );
        assert!(report.targets[0].reason.contains("--include-leased"));
    }

    // Hooks run via `sh -c` and this test hands the shell an absolute host
    // path; on Windows that path carries backslashes which sh consumes as
    // escapes, so the marker never lands. The hook contract is POSIX-sh, so
    // the test is Unix-only. trace:BUG-1021 | ai:claude
    #[cfg(unix)]
    #[test]
    fn teardown_path_runs_hook_removes_and_deregisters() {
        let repo = init_repo();
        let root = repo.path();
        let p1 = worktree_pool::acquire(
            root,
            &AcquireOptions {
                max_trees: Some(4),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(worktree_pool::read_state(root).unwrap().entries.len(), 1);

        // The pre_destroy hook fires before the removal — the one place
        // cargo clean would run on a doctor/GC teardown.
        let marker = root.join("teardown-hook.marker");
        let hook = format!("touch {}", marker.display());
        let ok = teardown_worktree_path(root, &p1, &[hook]).unwrap();
        assert!(ok);
        assert!(marker.exists(), "pre_destroy hook must run before removal");
        assert!(!p1.exists(), "worktree should be removed");
        assert!(
            worktree_pool::read_state(root).unwrap().entries.is_empty(),
            "a pooled tree must be deregistered from the registry on teardown"
        );
    }

    #[test]
    fn teardown_path_handles_non_pool_worktree() {
        // A worktree that isn't a pool entry (the common doctor case) is still
        // torn down cleanly, with no registry to touch.
        let repo = init_repo();
        let root = repo.path();
        let wt = root.parent().unwrap().join("aida-non-pool-test");
        git_ops::add_detached_worktree(root, &wt, "main").unwrap();
        assert!(wt.exists());
        assert!(worktree_pool::read_state(root).unwrap().entries.is_empty());

        let ok = teardown_worktree_path(root, &wt, &[]).unwrap();
        assert!(ok);
        assert!(!wt.exists(), "non-pool worktree should still be removed");
    }
}
