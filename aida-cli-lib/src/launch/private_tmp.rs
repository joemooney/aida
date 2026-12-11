//! The private temp folder of one headless launch, `/tmp/claude-UID/l-ID`: the
//! vendor default is one folder per user, where lanes overwrite each other's
//! files. Nothing here deletes; the agent scratch reclaim already lists idle
//! children of that root.
// trace:BUG-2932 | ai:claude
use std::ffi::OsStr;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

type TmpEnv = Vec<(&'static str, PathBuf)>;

/// The temp variables of a headless launch of `program` in session `id`; the
/// folder is created here. Empty when the launch has its own rule: `own_tmp`
/// (the contained wrapper), `bwrap` (its `/tmp` is a private tmpfs, and it has
/// no vendor row) and the `AIDA_AGENT_CMD` fixture.
pub(crate) fn env(program: &OsStr, id: &str, own_tmp: bool) -> Result<TmpEnv> {
    let vendor = super::contained::ContainedVendor::for_program(program).ok();
    let (Some(vendor), Some(root), false) = (vendor, launch_root(), own_tmp) else {
        return Ok(Vec::new());
    };
    let dir = folder(&root, id)?;
    let names = match vendor.private_tmp_env {
        [] => &["TMPDIR"],
        names => names,
    };
    Ok(names.iter().map(|name| (*name, dir.clone())).collect())
}

/// ID is a digest, so a resume finds its files again. Never a prefix of the
/// session id: launches close together share its leading timestamp.
fn folder(root: &Path, id: &str) -> Result<PathBuf> {
    let random = uuid::Uuid::new_v4().to_string();
    let id = if id.is_empty() { &random } else { id };
    let digest = format!("{:x}", Sha256::digest(id.as_bytes()));
    let dir = root.join(format!("l-{}", &digest[..16]));
    ensure_private(root)?;
    ensure_private(&dir)?;
    Ok(dir)
}

/// Create `dir` with mode 0700, or accept an existing real directory of this
/// user that nobody else can enter. Anything else refuses the launch.
fn ensure_private(dir: &Path) -> Result<()> {
    let refused = || format!("cannot use the private temp folder {}", dir.display());
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        created => created.with_context(refused)?,
    }
    let meta = std::fs::symlink_metadata(dir).with_context(refused)?;
    anyhow::ensure!(
        meta.is_dir() && meta.uid() == uid() && meta.mode() & 0o077 == 0,
        "{}: it must be a real directory of this user with mode 0700",
        refused()
    );
    Ok(())
}

fn uid() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

fn user_root(uid: u32) -> PathBuf {
    format!("/tmp/claude-{uid}").into()
}

#[cfg(not(test))]
fn launch_root() -> Option<PathBuf> {
    let fixture = !crate::session::resolve_agent_program("").is_empty();
    (!fixture).then(|| user_root(uid()))
}

/// Tests never write to the real root: a thread opts in with its own.
#[cfg(test)]
fn launch_root() -> Option<PathBuf> {
    tests::ROOT.with_borrow(Clone::clone)
}

#[cfg(test)]
#[path = "../tests/bug_2932_private_launch_tmp_tests.rs"]
mod tests;
