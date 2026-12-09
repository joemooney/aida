// trace:BUG-2844 | ai:codex
use std::{
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

use crate::seat_clone_detect::{read_regular_file_result, CLONE_DIR_PREFIX};

#[derive(Debug, thiserror::Error)]
#[error("{0} is the primary checkout; never delete it")]
pub struct PrimaryCheckoutRefusal(PathBuf);

fn absent<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn directory(path: &Path) -> io::Result<bool> {
    match absent(fs::symlink_metadata(path))? {
        Some(meta) if meta.is_symlink() => Err(io::Error::other("symlink in checkout evidence")),
        meta => Ok(meta.is_some_and(|meta| meta.is_dir())),
    }
}

pub fn refuse_primary_checkout(path: &Path, project: &Path) -> Result<(), PrimaryCheckoutRefusal> {
    if matches!(primary(path, project), Ok(false)) {
        return Ok(());
    }
    Err(PrimaryCheckoutRefusal(path.into()))
}

fn primary(path: &Path, project: &Path) -> anyhow::Result<bool> {
    let Some(path) = absent(path.canonicalize())? else {
        return Ok(false);
    };
    if absent(project.canonicalize())?.as_ref() == Some(&path) {
        return Ok(true);
    }
    let git = path.join(".git");
    if !directory(&git)? {
        return Ok(false);
    }
    if absent(fs::symlink_metadata(git.join("worktrees")))?.is_some() {
        return Ok(true);
    }

    let config = absent(read_regular_file_result(&path.join(".aida/config.toml")))?
        .map(|body| toml::from_str::<toml::Value>(&body))
        .transpose()?;
    let configured = config
        .as_ref()
        .and_then(|value| value.get("worktree_pool")?.get("worktree_parent")?.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|raw| match (raw, crate::home::home_dir()) {
            ("~", Some(home)) => home,
            (raw, Some(home)) if raw.starts_with("~/") => home.join(&raw[2..]),
            _ => PathBuf::from(raw),
        });
    let placement =
        crate::worktree_pool::worktree_placement_path(&path, "seat", configured.as_deref());
    let objects = absent(git.join("objects").canonicalize())?;
    let mut budget = 2048; // At most 128 MiB of alternates reads.
    let parents = [path.parent(), configured.and(placement.parent())];
    for parent in parents.into_iter().flatten() {
        let Some(entries) = absent(fs::read_dir(parent))? else {
            continue;
        };
        for entry in entries {
            anyhow::ensure!(budget > 0, "seat discovery limit");
            budget -= 1;
            let entry = entry?;
            let name = entry.file_name();
            if !name.to_string_lossy().starts_with(CLONE_DIR_PREFIX) {
                continue;
            }
            let seat = entry.path();
            if seat == path || !directory(&seat)? || !directory(&seat.join(".git"))? {
                continue;
            }
            let own = seat.join(".git/objects");
            if !directory(&own)? || !directory(&own.join("info"))? {
                continue;
            }
            if let Some(body) = absent(read_regular_file_result(&own.join("info/alternates")))? {
                for line in body
                    .lines()
                    .filter(|line| !line.is_empty() && !line.starts_with('#'))
                {
                    anyhow::ensure!(budget > 0 && !line.starts_with('"'), "unresolved alternate");
                    budget -= 1;
                    let target = own.join(line).canonicalize()?;
                    if target == path || Some(&target) == objects.as_ref() {
                        return Ok(true);
                    }
                }
            }
        }
    }
    Ok(false)
}

// Flock the Git directory itself so read-only mounts and path aliases share
// the same lock without creating a file in the checkout.
fn lock_git(dir: &Path, exclusive: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(dir)?;
    if exclusive {
        fs2::FileExt::try_lock_exclusive(&file)?;
    } else {
        fs2::FileExt::try_lock_shared(&file)?;
    }
    Ok(file)
}

pub fn lock_dependency_source(git_dir: &Path) -> io::Result<File> {
    lock_git(git_dir, false)
}

pub fn with_checkout_removal(
    path: &Path,
    project: &Path,
    remove: impl FnOnce() -> io::Result<()>,
) -> anyhow::Result<()> {
    let git = path.join(".git");
    let _lock = directory(&git)
        .and_then(|exists| exists.then(|| lock_git(&git, true)).transpose())
        .map_err(|_| PrimaryCheckoutRefusal(path.into()))?;
    refuse_primary_checkout(path, project)?;
    Ok(remove()?)
}

pub fn remove_checkout(path: &Path, project: &Path) -> anyhow::Result<()> {
    with_checkout_removal(path, project, || fs::remove_dir_all(path))
}

#[cfg(test)]
#[test]
fn bug_2844_checkout_guard_alternates_target_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let checkout = &tmp.path().join("local/candidate");
    let remote = tmp.path().join("remote");
    let objects = checkout.join(".git/objects");
    fs::create_dir_all(&objects).unwrap();
    fs::create_dir(checkout.join(".aida")).unwrap();
    let config = format!("[worktree_pool]\nworktree_parent = {remote:?}");
    fs::write(checkout.join(".aida/config.toml"), config).unwrap();
    let info = remote.join("aida-seat-borrower/.git/objects/info");
    fs::create_dir_all(&info).unwrap();
    let file = info.join("alternates");
    let other = checkout.join("other");
    assert!(refuse_primary_checkout(checkout, &other).is_ok());
    let target = objects.display().to_string();
    for body in [target, "missing".into(), "x".repeat(65537)] {
        fs::write(&file, body).unwrap();
        assert!(refuse_primary_checkout(checkout, &other).is_err());
    }
    fs::remove_file(&file).unwrap();
    fs::create_dir(&file).unwrap();
    assert!(refuse_primary_checkout(checkout, &other).is_err());
}
