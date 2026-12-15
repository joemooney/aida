// trace:BUG-1800 | ai:antigravity
use aida_core::mailbox_lifecycle::guard;
use anyhow::{anyhow, bail, ensure, Context, Result};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn handle_dismiss(path: Option<&str>, category: Option<&str>) -> Result<()> {
    let project_root = crate::find_project_root()?;

    if path.is_none() && category.is_none() {
        bail!("Must specify either a <path> or --category <category> to dismiss");
    }
    if let Some(c) = category {
        if c != "batched-undecidable" {
            bail!("Only --category batched-undecidable is supported currently");
        }
    }

    let verified_main = match crate::seat_clone::main_for(&project_root) {
        crate::seat_clone::MainFor::Verified(main) => Some(main),
        crate::seat_clone::MainFor::NotAClone => None,
        crate::seat_clone::MainFor::Unverified(clone) => {
            return Err(crate::seat_clone::unverified_refusal(&clone));
        }
    };
    // Identify worktrees to dismiss
    let mut targets: Vec<PathBuf> = Vec::new();

    if let Some(p) = path {
        let full = project_root.join(p);
        let canon = full
            .canonicalize()
            .or_else(|error| {
                let (parent, name) = full.parent().zip(full.file_name()).ok_or(error)?;
                parent.canonicalize().map(|dir| dir.join(name))
            })
            .unwrap_or(full);
        targets.push(canon);
    } else if let Some(_) = category {
        // Run the scan
        let scan = crate::worktree_gc::scan_merged_agent_worktrees(&project_root);
        for finding in scan {
            if finding.action.contains("batched content is undecidable")
                || finding.summary.contains("batched content is undecidable")
            {
                targets.push(PathBuf::from(finding.id));
            }
        }
    }

    if targets.is_empty() {
        eprintln!("No worktrees matched for dismissal.");
        return Ok(());
    }

    let explicit = path.is_some();
    let actor = std::env::var("USER").unwrap_or_else(|_| "operator".to_string());
    let now = chrono::Utc::now().to_rfc3339();

    for target in targets {
        // Compare the judged directory without changing the selected path.
        let check = || judge_target(&target, &project_root, verified_main.as_deref());
        let judged = match check() {
            Ok(checked) => checked,
            Err(error) => {
                report_protected_target(&target, explicit, error)?;
                continue;
            }
        };
        let recheck = || {
            #[cfg(test)]
            if let Some(hook) = BEFORE_RECHECK.with(|hook| hook.borrow_mut().take()) {
                hook();
            }
            ensure!(check()? == judged, "the directory changed before removal");
            Ok(())
        };
        // TASK-2053: a seat clone is not in `git worktree list` and host git
        // never runs in it; it has its own teardown.
        // trace:TASK-2053 | ai:claude
        // trace:TASK-4348 | ai:codex
        let main = verified_main.as_deref().unwrap_or(&project_root);
        if (judged.is_some()
            && crate::seat_clone::seat_clone_root(&target).as_deref() == Some(target.as_path()))
            || crate::seat_clone::is_seat_clone_location(&project_root, &target)
                && (judged.is_some()
                    || crate::seat_clone::pinned_base(main, &target).is_some()
                    || crate::leases::list_clone_reclaim_leases(&project_root).is_ok_and(
                        |leases| leases.iter().any(|lease| lease_names_clone(lease, &target)),
                    ))
        {
            if let Err(error) = dismiss_seat_clone(&project_root, &target, &actor, &now, recheck) {
                report_protected_target(&target, explicit, error)?;
            }
            continue;
        }
        eprintln!("Dismissing worktree: {}", target.display());
        // 1. Find branch tip SHA
        // We can get branch from git worktree list
        let wt_list = Command::new("git")
            .arg("-C")
            .arg(&project_root)
            .args(["worktree", "list", "--porcelain"])
            .output()?;
        let porcelain = String::from_utf8_lossy(&wt_list.stdout);
        let mut branch = None;
        let mut head = None;

        let mut current_wt = None;
        for line in porcelain.lines() {
            if let Some(wt) = line.strip_prefix("worktree ") {
                current_wt = Some(PathBuf::from(wt));
            } else if let Some(h) = line.strip_prefix("HEAD ") {
                if current_wt.as_ref() == Some(&target) {
                    head = Some(h.to_string());
                }
            } else if let Some(b) = line.strip_prefix("branch refs/heads/") {
                if current_wt.as_ref() == Some(&target) {
                    branch = Some(b.to_string());
                }
            }
        }

        let Some(branch_name) = branch else {
            let reason = if judged.is_none() && head.is_none() {
                "path does not exist and Git does not list it as a worktree"
            } else {
                "not on a local branch (detached or store)"
            };
            report_protected_target(&target, explicit, anyhow!(reason))?;
            continue;
        };
        // trace:TASK-4348 | ai:codex
        let Some(sha) = head.filter(|oid| {
            matches!(oid.len(), 40 | 64)
                && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
                && oid.bytes().any(|byte| byte != b'0')
        }) else {
            report_protected_target(&target, explicit, anyhow!("no HEAD found"))?;
            continue;
        };

        // A live process inside the tree (cwd, open file, running program)
        // keeps it: skip before archiving or deleting anything.
        // trace:BUG-1947 | ai:claude
        if let Err(in_use) = aida_core::worktree_holders::check_worktree_removal(&target) {
            let reason = anyhow!("{}. Stop those processes, then re-run.", in_use.summary());
            report_protected_target(&target, explicit, reason)?;
            continue;
        }

        let archive_ref = format!("refs/archive/{}", branch_name);
        let remove = || {
            let out = Command::new("git")
                .arg("-C")
                .arg(&project_root)
                .args(["update-ref", &archive_ref, &sha])
                .output()
                .context("Failed to archive branch tip")?;
            ensure!(
                out.status.success(),
                "Failed to archive branch tip: {}",
                String::from_utf8_lossy(&out.stderr).trim_end()
            );
            eprintln!("  Archived tip {} to {}", sha, archive_ref);
            recheck()?;
            aida_core::git_ops::remove_worktree_unguarded(&project_root, &target, true)
        };
        // A mail refusal must also precede the archive write. trace:STORY-1843 | ai:claude
        let removed = recheck().and_then(|()| {
            let retirement = guard::retire_checkout(&target, "worktree dismiss")?;
            guard::remove_retired(&target, retirement, remove, guard::Retirement::complete)
        });
        if let Err(error) = removed {
            report_protected_target(&target, explicit, error)?;
            continue;
        }
        // BUG-049: the removed tree's Claude Code trust entry goes with it.
        // trace:BUG-B6B1278890774EF993D2EBC327862470-049 | ai:claude
        if let Err(error) = crate::claude_trust::remove_seat_trust(&project_root, &target) {
            eprintln!("  could not remove the Claude Code trust entry: {error:#}");
        }

        // trace:BUG-2211 | ai:claude
        aida_core::git_ops::output_healing_config_lock(
            &project_root,
            || {
                let mut cmd = Command::new("git");
                cmd.arg("-C").arg(&project_root);
                cmd
            },
            &["branch", "-D", &branch_name],
        )
        .context("Failed to delete branch")?;

        // Ledger who decided
        let ledger_line = format!(
            "{{\"timestamp\":\"{}\",\"actor\":\"{}\",\"action\":\"worktree_dismiss\",\"worktree\":\"{}\",\"branch\":\"{}\",\"sha\":\"{}\",\"archive_ref\":\"{}\"}}",
            now, actor, target.display(), branch_name, sha, archive_ref
        );
        let ledger_path = project_root.join(".aida/discipline/worktree_dismiss_ledger.jsonl");
        if let Some(parent) = ledger_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&ledger_path)
        {
            let _ = writeln!(f, "{}", ledger_line);
        }
    }

    Ok(())
}

fn report_protected_target(target: &Path, explicit: bool, error: anyhow::Error) -> Result<()> {
    if explicit {
        bail!("Cannot dismiss {}: {error:#}", target.display());
    }
    eprintln!("  Skipping {}: {error:#}", target.display());
    Ok(())
}

#[cfg(test)]
thread_local! {
    pub(crate) static BEFORE_RECHECK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    /// Root reads every folder, so a test running as root injects the error.
    pub(crate) static DENY_READ: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

type DirIdentity = (u64, u64);

// trace:TASK-HOME-2145 | ai:codex
fn judge_target(
    path: &Path,
    project_root: &Path,
    verified_main: Option<&Path>,
) -> Result<Option<(PathBuf, DirIdentity)>> {
    let target = match path.canonicalize() {
        Ok(resolved) => resolved,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("Could not resolve the dismissal path"),
    };
    let root = verified_main
        .unwrap_or(project_root)
        .canonicalize()
        .context("Could not resolve the project root")?;
    let main = if verified_main.is_some() {
        root.clone()
    } else {
        // trace:TASK-4348 | ai:codex
        let mut git = aida_core::git_ops::host_fetch_git_command(&root);
        crate::worktree_gc::scrub_inherited_git_env(&mut git);
        let listing = git
            .args(["worktree", "list", "--porcelain"])
            .output()
            .context("Could not list Git worktrees")?;
        ensure!(listing.status.success(), "Git worktree list failed");
        listing
            .stdout
            .split(|&byte| byte == b'\n')
            .next()
            .and_then(|field| field.strip_prefix(b"worktree "))
            .map(|path| Path::new(std::ffi::OsStr::from_bytes(path)))
            .filter(|path| path.is_absolute())
            .context("Could not identify the main checkout")?
            .canonicalize()
            .context("Could not resolve the main checkout")?
    };
    let home = crate::home_dir()
        .context("Could not identify the home folder")?
        .canonicalize()
        .context("Could not resolve the home folder")?;
    for (protected, name) in [
        (&main, "main checkout"),
        (&root, "project root"),
        (&home, "home folder"),
    ] {
        ensure!(!protected.starts_with(&target), "protected {name}");
    }
    match main.join(".aida-store").canonicalize() {
        Ok(store) => ensure!(target != store, "this is the main checkout's .aida-store"),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("Could not resolve the main .aida-store"),
    }
    let listing = fs::read_dir(&target);
    #[cfg(test)]
    let listing = match DENY_READ.get() {
        true => Err(ErrorKind::PermissionDenied.into()),
        false => listing,
    };
    listing.context("Could not read the dismissal directory")?;
    match fs::symlink_metadata(target.join(".aida-store")) {
        Ok(meta) => ensure!(!meta.is_dir(), "this folder contains a real .aida-store"),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("Could not inspect the target's .aida-store"),
    }
    let identity = crate::seat_clone::dir_identity(&target)?;
    Ok(Some((target, identity)))
}

#[cfg(test)]
#[test]
fn task_2145_dismiss_protects_resolved_directories() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let main = root.join("project/main checkout");
    let home = root.join("homes/test");
    let store = main.join(".aida-store");
    let other = root.join("other");
    for dir in [&home, &store, &other.join(".aida-store")] {
        fs::create_dir_all(dir).unwrap();
    }
    let git = |args: &[&str]| {
        let out = crate::test_git::git_command()
            .current_dir(&main)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", out);
        out.stdout
    };
    let _ambient =
        crate::test_env::AmbientGuard::hermetic_and(&main, None, &[("HOME", home.to_str())]);
    crate::test_git::commit_fixture(&main);
    git(&["worktree", "add", "-b", "linked", "../../linked"]);
    let refs = git(&["show-ref"]);
    for (target, reason) in [
        (main.as_path(), "main checkout"),
        (main.parent().unwrap(), "main checkout"),
        (&home, "home folder"),
        (home.parent().unwrap(), "home folder"),
        (&store, ".aida-store"),
        (&other, "real .aida-store"),
    ] {
        let alias = root.join("alias");
        std::os::unix::fs::symlink(target, &alias).unwrap();
        for path in [target, &alias] {
            let error = handle_dismiss(path.to_str(), None).unwrap_err();
            assert!(error.to_string().contains(reason), "{error:#}");
        }
        fs::remove_file(alias).unwrap();
        assert!(target.is_dir());
    }
    assert_eq!(git(&["show-ref"]), refs);
    let linked = root.join("linked");
    assert!(judge_target(&main, &linked, None).is_err());
    std::os::unix::fs::symlink(&store, linked.join(".aida-store")).unwrap();
    let identity = judge_target(&linked, &main, None).unwrap();
    fs::rename(&linked, root.join("old")).unwrap();
    fs::create_dir(&linked).unwrap();
    assert_ne!(judge_target(&linked, &main, None).unwrap(), identity);
    assert!(linked.is_dir());
}

// trace:TASK-4348 | ai:codex
fn lease_names_clone(lease: &crate::SessionLease, target: &Path) -> bool {
    lease.tree_kind == crate::seat_clone::TreeKind::Clone && lease.worktree_path == target
}

/// Dismiss a contained seat's private clone: salvage whatever origin does not
/// have, remove the clone, its cargo target directory and its base pin, then
/// release any `clone` lease naming it. There is no archive ref: the clone's
/// commits are not in main, so the salvage patch is the archive.
// trace:TASK-2053 | ai:claude
fn dismiss_seat_clone(
    project_root: &Path,
    target: &Path,
    actor: &str,
    now: &str,
    recheck: impl FnOnce() -> Result<()>,
) -> Result<()> {
    eprintln!("Dismissing seat clone: {}", target.display());
    // trace:TASK-4348 | ai:codex
    if let Err(in_use) = aida_core::worktree_holders::check_worktree_removal(target) {
        bail!("{}. Stop those processes, then re-run.", in_use.summary());
    }
    recheck()?;
    let salvage = match crate::seat_clone::destroy(
        project_root,
        target,
        crate::seat_clone::DestroyMode::SalvageUnshipped,
        None,
    )? {
        crate::seat_clone::Destroyed::Removed { salvage } => salvage,
        crate::seat_clone::Destroyed::Kept { reason, .. } => bail!("{reason}"),
    };
    if let Some(path) = &salvage {
        eprintln!("  Salvaged unshipped work to {}", path.display());
    }
    eprintln!("  Removed the clone and released its base pin");
    let leases: Vec<_> = crate::list_leases(project_root)
        .into_iter()
        .filter(|lease| lease_names_clone(lease, target))
        .collect();
    let branch = leases
        .first()
        .map(|lease| lease.branch.clone())
        .unwrap_or_default();
    for lease in &leases {
        crate::session_reap::release_lease_files(project_root, &lease.id);
        eprintln!("  Released lease {}", lease.id);
    }
    let ledger_line = serde_json::json!({
        "timestamp": now,
        "actor": actor,
        "action": "seat_clone_dismiss",
        "worktree": target.display().to_string(),
        "branch": branch,
        "salvage": salvage.map(|p| p.display().to_string()),
    });
    let ledger_path = project_root.join(".aida/discipline/worktree_dismiss_ledger.jsonl");
    if let Some(parent) = ledger_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&ledger_path)
    {
        let _ = writeln!(f, "{ledger_line}");
    }
    Ok(())
}
