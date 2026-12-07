// trace:BUG-1800 | ai:antigravity
use anyhow::{bail, ensure, Context, Result};
use std::ffi::OsStr;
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

    // Identify worktrees to dismiss
    let mut targets: Vec<PathBuf> = Vec::new();

    if let Some(p) = path {
        ensure!(!p.is_empty(), "Dismiss path is empty");
        targets.push(project_root.join(p));
    } else if category.is_some() {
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

    let project_root = match crate::seat_clone::main_for(&project_root) {
        crate::seat_clone::MainFor::Verified(main) => main,
        crate::seat_clone::MainFor::Unverified(clone) => {
            return Err(crate::seat_clone::unverified_refusal(&clone));
        }
        crate::seat_clone::MainFor::NotAClone => project_root,
    };
    let actor = std::env::var("USER").unwrap_or_else(|_| "operator".to_string());
    let now = chrono::Utc::now().to_rfc3339();
    dismiss_targets(targets, path.is_some(), |requested| {
        let wt_list = dismiss_git(&project_root)
            .args(["worktree", "list", "--porcelain", "-z"])
            .output()
            .context("Could not list Git worktrees")?;
        ensure!(
            wt_list.status.success(),
            "Could not list Git worktrees: {}",
            String::from_utf8_lossy(&wt_list.stderr).trim()
        );
        let records = wt_list.stdout.split(|byte| *byte == 0);
        let main = records
            .clone()
            .next()
            .and_then(|field| field.strip_prefix(b"worktree "))
            .map(|path| Path::new(OsStr::from_bytes(path)))
            .filter(|path| path.is_absolute())
            .context("Could not identify the main checkout in Git's worktree list")?;
        let target = match requested.canonicalize() {
            Ok(path) => path,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let target = resolve_parent(requested).context("Could not resolve the path")?;
                ensure!(
                    crate::seat_clone::is_seat_clone_location(main, &target),
                    "Could not resolve the path to a seat of this project"
                );
                check_missing(&target).context("Could not resolve the path")?;
                return dismiss_seat_clone(main, &target, None, &actor, &now);
            }
            Err(error) => return Err(error).context("Could not resolve the path"),
        };
        let identity = crate::seat_clone::dir_identity(&target)?;
        check_target(&target, main)?;

        // TASK-2053: a seat clone is not in `git worktree list` and host git
        // never runs in it; it has its own teardown.
        // trace:TASK-2053 | ai:claude
        if crate::seat_clone::seat_clone_root(&target).as_deref() == Some(target.as_path())
            || crate::seat_clone::is_seat_clone_location(main, &target)
        {
            return dismiss_seat_clone(main, &target, Some(identity), &actor, &now);
        }

        eprintln!("Dismissing worktree: {}", target.display());
        let mut branch = None;
        let mut head = None;
        let mut matching = false;
        for field in records {
            if let Some(path) = field.strip_prefix(b"worktree ") {
                matching = Path::new(OsStr::from_bytes(path)) == target;
            } else if matching {
                if let Some(sha) = field.strip_prefix(b"HEAD ") {
                    head = Some(std::str::from_utf8(sha)?);
                } else if let Some(name) = field.strip_prefix(b"branch refs/heads/") {
                    branch = Some(std::str::from_utf8(name)?);
                }
            }
        }
        let branch_name = branch.context("Not on a local branch (detached or store)")?;
        let sha = head.context("No HEAD found")?;

        check_holders(&target)?;

        let archive_ref = format!("refs/archive/{branch_name}");
        let archive = dismiss_git(main)
            .args(["update-ref", &archive_ref, sha])
            .output()
            .context("Failed to archive branch tip")?;
        ensure!(
            archive.status.success(),
            "Failed to archive branch tip: {}",
            String::from_utf8_lossy(&archive.stderr).trim()
        );

        eprintln!("  Archived tip {} to {}", sha, archive_ref);

        // The tree's mail is retired first; a refused retirement keeps the tree and branch.
        // trace:STORY-1843 | ai:claude
        recheck_target(&target, main, identity)?;
        crate::mail_retention::remove_worktree(main, &target, true, "worktree dismiss")?;
        // BUG-049: the removed tree's Claude Code trust entry goes with it.
        // trace:BUG-B6B1278890774EF993D2EBC327862470-049 | ai:claude
        if let Err(error) = crate::claude_trust::remove_seat_trust(main, &target) {
            eprintln!("  could not remove the Claude Code trust entry: {error:#}");
        }

        // trace:BUG-2211 | ai:claude
        let deleted = aida_core::git_ops::output_healing_config_lock(
            main,
            || dismiss_git(main),
            &["branch", "-D", "--", branch_name],
        )
        .context("Failed to delete branch")?;

        // Ledger who decided
        let ledger_line = format!(
            "{{\"timestamp\":\"{}\",\"actor\":\"{}\",\"action\":\"worktree_dismiss\",\"worktree\":\"{}\",\"branch\":\"{}\",\"sha\":\"{}\",\"archive_ref\":\"{}\"}}",
                now, actor, target.display(), branch_name, sha, archive_ref
            );
        let ledger_path = main.join(".aida/discipline/worktree_dismiss_ledger.jsonl");
        if let Some(parent) = ledger_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        use std::io::Write;
        if let Ok(mut f) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&ledger_path)
        {
            let _ = writeln!(f, "{}", ledger_line);
        }

        ensure!(
            deleted.status.success(),
            "Failed to delete branch: {}",
            String::from_utf8_lossy(&deleted.stderr).trim()
        );
        Ok(())
    })
}

fn dismiss_git(root: &Path) -> Command {
    let mut cmd = Command::new("git");
    crate::worktree_gc::scrub_inherited_git_env(&mut cmd);
    cmd.arg("-C").arg(root);
    cmd
}

fn dismiss_targets(
    targets: Vec<PathBuf>,
    explicit: bool,
    mut dismiss: impl FnMut(&Path) -> Result<()>,
) -> Result<()> {
    for target in targets {
        if let Err(error) = dismiss(&target) {
            if explicit {
                return Err(error).with_context(|| format!("Cannot dismiss {}", target.display()));
            }
            eprintln!("  Skipping {}: {error:#}", target.display());
        }
    }
    Ok(())
}

// trace:TASK-HOME-2145 | ai:codex
fn resolve_parent(path: &Path) -> Result<PathBuf> {
    let (parent, name) = path
        .parent()
        .zip(path.file_name())
        .context("Expected a seat path")?;
    Ok(parent.canonicalize()?.join(name))
}

fn check_missing(path: &Path) -> Result<()> {
    // The reconstructed path drops trailing slashes so a dangling symlink counts as present.
    ensure!(resolve_parent(path)? == path, "Seat parent changed");
    fs::read_dir(path.parent().context("Seat path has no parent")?)
        .context("Could not read the seat parent")?;
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("Could not inspect the seat path"),
        Ok(_) => bail!("Seat path is present: {}", path.display()),
    }
}

fn check_target(target: &Path, main: &Path) -> Result<()> {
    let main = main
        .canonicalize()
        .context("Could not resolve the main checkout")?;
    ensure!(
        !main.starts_with(target),
        "this is the main checkout; never delete it ({})",
        main.display()
    );
    if let Some(home) = crate::home_dir() {
        match home.canonicalize() {
            Ok(home) => ensure!(
                !home.starts_with(target),
                "this is or contains the home folder; never delete it ({})",
                home.display()
            ),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("Could not resolve the home folder"),
        }
    }
    fs::read_dir(target)
        .and_then(|mut entries| entries.next().transpose())
        .with_context(|| format!("Could not read {}", target.display()))?;
    let store = target.join(".aida-store");
    match fs::symlink_metadata(&store) {
        Ok(meta) if meta.is_dir() => {
            bail!("{} contains a real .aida-store folder", target.display())
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("Could not inspect {}", store.display())),
    }
}

fn recheck_target(target: &Path, main: &Path, identity: (u64, u64)) -> Result<()> {
    let resolved = target
        .canonicalize()
        .context("Could not resolve the path again")?;
    ensure!(resolved == target, "Path changed before removal");
    check_target(target, main)?;
    crate::seat_clone::ensure_dir_identity(target, identity)
        .context("Refusing removal after the directory changed")
}

fn check_holders(target: &Path) -> Result<()> {
    aida_core::worktree_holders::check_worktree_removal(target).map_err(|in_use| {
        anyhow::anyhow!("{}. Stop those processes, then re-run.", in_use.summary())
    })
}

/// Dismiss a contained seat's private clone: salvage whatever origin does not
/// have, remove the clone, its cargo target directory and its base pin, then
/// release any `clone` lease naming it. There is no archive ref: the clone's
/// commits are not in main, so the salvage patch is the archive.
// trace:TASK-2053 | ai:claude
fn dismiss_seat_clone(
    project_root: &Path,
    target: &Path,
    identity: Option<(u64, u64)>,
    actor: &str,
    now: &str,
) -> Result<()> {
    use crate::{leases, LeaseState};

    eprintln!("Dismissing seat clone: {}", target.display());
    let sessions = leases::leases_dir(project_root);
    // The shared listing treats a failed existence check as absence. Check
    // that the directory is searchable before accepting an empty listing.
    match fs::symlink_metadata(&sessions) {
        Ok(_) => {
            fs::metadata(sessions.join(".")).context("Could not search the lease directory")?;
            for entry in fs::read_dir(&sessions).context("Could not read the lease directory")? {
                let entry = entry.context("Could not read a lease directory entry")?;
                if entry
                    .file_name()
                    .to_str()
                    .is_some_and(leases::is_session_lease_file)
                {
                    ensure!(
                        entry.file_type()?.is_file(),
                        "Cannot read seat lease {} as a regular file",
                        entry.path().display()
                    );
                }
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("Could not inspect the lease directory"),
    }
    let leases: Vec<_> = leases::list_leases_strict_all(project_root)
        .map_err(|why| anyhow::anyhow!("Could not read seat leases: {why}"))?
        .into_iter()
        .filter(|lease| {
            let path = &lease.worktree_path;
            lease.tree_kind == crate::seat_clone::TreeKind::Clone
                && (path == target
                    || path.canonicalize().is_ok_and(|path| path == target)
                    || (identity.is_none()
                        && resolve_parent(path).is_ok_and(|path| path == target)))
        })
        .collect();

    let mut unknown_owner = false;
    for lease in &leases {
        ensure!(
            leases::read_exact_lease(project_root, &lease.id)?.as_ref() == Some(lease),
            "Lease {} changed or its ID does not match its file",
            lease.id
        );
        match crate::ownership::reader::current_lease_state(lease) {
            LeaseState::Live => {
                let advice = if identity.is_some() {
                    format!("run `aida session end {}`", lease.id)
                } else {
                    "stop that session, then run the same dismiss again".into()
                };
                bail!("Lease {} is live; {advice}", lease.id);
            }
            LeaseState::Unknown => unknown_owner = true,
            _ => {}
        }
    }
    ensure!(
        !unknown_owner || cfg!(target_os = "linux"),
        "Seat owner is unknown and the process list cannot be verified"
    );
    if let Some(identity) = identity {
        check_holders(target)?;
        recheck_target(target, project_root, identity)?;
    } else {
        if unknown_owner {
            // Scan the parent because the holder scan skips a missing root.
            check_holders(target.parent().context("Seat path has no parent")?)?;
        }
        check_missing(target)?;
    }
    let salvage = match crate::seat_clone::destroy(
        project_root,
        target,
        crate::seat_clone::DestroyMode::SalvageUnshipped,
        None,
    )? {
        crate::seat_clone::Destroyed::Removed { salvage } => salvage,
        crate::seat_clone::Destroyed::Kept { reason, .. } => bail!("{reason}"),
    };
    match (&salvage, unknown_owner) {
        (Some(path), true) => eprintln!(
            "  Seat owner was unknown; salvaged unshipped work to {}",
            path.display()
        ),
        (Some(path), false) => eprintln!("  Salvaged unshipped work to {}", path.display()),
        (None, true) if identity.is_some() => {
            eprintln!("  Seat owner was unknown; nothing needed salvaging")
        }
        (None, _) => {}
    }
    let status = if identity.is_some() {
        "Removed the clone"
    } else {
        "Seat folder was already gone"
    };
    eprintln!("  {status}; released its base pin");
    let branch = leases
        .first()
        .map(|lease| lease.branch.clone())
        .unwrap_or_default();
    for lease in &leases {
        if !matches!(leases::read_exact_lease(project_root, &lease.id), Ok(Some(current)) if current == *lease)
        {
            eprintln!(
                "  Kept lease {} because it changed or could not be read after removal",
                lease.id
            );
            continue;
        }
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
        let _ = fs::create_dir_all(parent);
    }
    use std::io::Write;
    if let Ok(mut f) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&ledger_path)
    {
        let _ = writeln!(f, "{ledger_line}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_home_2145_dismiss_rechecks_replaced_directory() {
        let fixture = tempfile::tempdir().unwrap();
        let main = fixture.path().join("main");
        let target = fixture.path().canonicalize().unwrap().join("target");
        check_missing(&target).unwrap();
        fs::create_dir(&main).unwrap();
        fs::create_dir(&target).unwrap();
        let identity = crate::seat_clone::dir_identity(&target).unwrap();
        check_target(&target, &main).unwrap();
        let original = fixture.path().join("original");
        fs::rename(&target, &original).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(target.join("replacement"), "keep").unwrap();

        let error = recheck_target(&target, &main, identity).unwrap_err();
        assert!(format!("{error:#}").contains("was replaced"));
        assert!(check_missing(&target).is_err());
        assert!(target.join("replacement").is_file());
        assert!(original.is_dir());
    }

    #[test]
    fn task_home_2145_dismiss_category_continues_after_refusal() {
        let entries = vec![PathBuf::from("refused"), PathBuf::from("next")];
        let mut visited = Vec::new();
        dismiss_targets(entries.clone(), false, |target| {
            visited.push(target.to_path_buf());
            ensure!(target != entries[0], "fixture refusal");
            Ok(())
        })
        .unwrap();
        assert_eq!(visited, entries);
    }
}
