// trace:BUG-2844 | ai:codex
use std::{
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};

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

fn primary(path: &Path, project: &Path) -> io::Result<bool> {
    let Some(path) = absent(path.canonicalize())? else {
        return Ok(false);
    };
    if absent(project.canonicalize())?.as_ref() == Some(&path) {
        return Ok(true);
    }
    let git = path.join(".git");
    match absent(fs::symlink_metadata(&git))? {
        Some(meta) if meta.is_symlink() => Ok(absent(fs::metadata(&git))?.is_some()),
        Some(meta) if meta.is_dir() => directory(&git.join("worktrees")),
        _ => Ok(false),
    }
}

pub fn remove_checkout(path: &Path, project: &Path) -> anyhow::Result<()> {
    refuse_primary_checkout(path, project)?;
    Ok(fs::remove_dir_all(path)?)
}
