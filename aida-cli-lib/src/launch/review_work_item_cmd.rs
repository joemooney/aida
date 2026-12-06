//! Bounded host execution for user-configured `work_item_cmd` providers (`STORY-HOME-910`).
//!
//! Lives under `launch/` so dynamic argv child construction stays inside the audited
//! launcher boundary (`STORY-2326`), validates that the executable is an operator-owned
//! absolute non-symlink regular file, isolates execution outside the reviewed checkout,
//! enforces wall-clock timeout and stdout cap via `bounded_process`, and forwards only
//! an explicit minimal allowlist of environment variables (never `AIDA_*` grants).
// trace:STORY-b6b1278890774ef993d2ebc327862470-910 | ai:antigravity

use crate::bounded_process::{command_output_with_timeout_capped, BoundedCommandOutput};
use anyhow::{bail, Result};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const ALLOWED_EXACT_ENV_KEYS: &[&str] = &[
    "PATH",
    "HOME",
    "XDG_CONFIG_HOME",
    "LANG",
    "LC_ALL",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "NO_PROXY",
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GITLAB_TOKEN",
];

const ALLOWED_ENV_PREFIXES: &[&str] = &["JIRA_", "LINEAR_"];

fn is_allowed_provider_env(name: &str) -> bool {
    if name.starts_with("AIDA_") {
        return false;
    }
    ALLOWED_EXACT_ENV_KEYS.contains(&name)
        || ALLOWED_ENV_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

/// Resolve symlinks and refuse a path inside the project or any of its worktrees, where a
/// reviewed change could supply the file.
// trace:STORY-b6b1278890774ef993d2ebc327862470-910 | ai:claude
pub(crate) fn resolve_outside_project(project_root: &Path, path: &Path) -> Result<PathBuf> {
    let resolved = path.canonicalize()?;
    let worktrees = crate::status_prs::list_worktrees(project_root);
    for root in std::iter::once(project_root).chain(worktrees.iter().map(|w| w.path.as_path())) {
        // A worktree whose folder is gone cannot contain the file.
        if root.canonicalize().is_ok_and(|r| resolved.starts_with(r)) {
            bail!("`{}` is inside the project being reviewed", path.display());
        }
    }
    Ok(resolved)
}

/// Validate that a user-configured executable is an absolute, non-symlink regular file
/// owned by the current user (or root) and not group/world-writable.
// trace:STORY-b6b1278890774ef993d2ebc327862470-910 | ai:antigravity
pub(crate) fn validate_operator_executable(exe: &Path) -> Result<()> {
    if !exe.is_absolute() {
        bail!(
            "work_item_cmd executable `{}` must be an absolute path",
            exe.display()
        );
    }
    let meta = std::fs::symlink_metadata(exe)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        bail!(
            "work_item_cmd executable `{}` must be a regular non-symlink file",
            exe.display()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions and cannot fail.
        let my_uid = unsafe { libc::geteuid() };
        let file_uid = meta.uid();
        if file_uid != my_uid && file_uid != 0 {
            bail!(
                "work_item_cmd executable `{}` must be owned by current user or root",
                exe.display()
            );
        }
        let mode = meta.mode();
        if (mode & 0o111) == 0 {
            bail!(
                "work_item_cmd executable `{}` is not executable",
                exe.display()
            );
        }
        if (mode & 0o022) != 0 {
            bail!(
                "work_item_cmd executable `{}` must not be group- or world-writable",
                exe.display()
            );
        }
    }
    Ok(())
}

/// Execute a user-configured `work_item_cmd` argv with `key` appended as the last argument.
/// Runs isolated outside the reviewed checkout with an explicit minimal environment allowlist.
// trace:STORY-b6b1278890774ef993d2ebc327862470-910 | ai:antigravity
pub(crate) fn run_user_work_item_cmd(
    project_root: &Path,
    argv: &[String],
    key: &str,
    timeout: Duration,
    output_cap: usize,
) -> Result<Option<Vec<u8>>> {
    if argv.is_empty() {
        return Ok(None);
    }
    let exe = Path::new(&argv[0]);
    validate_operator_executable(exe)?;

    let env = aida_core::exec_context::Environment::capture();
    let isolated_cwd = aida_core::home::home_dir()
        .filter(|p| p.is_absolute() && p.is_dir())
        .unwrap_or_else(|| PathBuf::from("/"));

    let exe = resolve_outside_project(project_root, exe)?;
    // An interpreter's script is as dangerous as the executable itself.
    for arg in &argv[1..] {
        let path = isolated_cwd.join(arg);
        if path.exists() {
            resolve_outside_project(project_root, &path)?;
        }
    }

    let mut cmd = Command::new(exe);
    for arg in &argv[1..] {
        cmd.arg(arg);
    }
    cmd.arg(key).current_dir(&isolated_cwd).env_clear();
    for (k, v) in env.to_pairs() {
        if let Some(name) = k.to_str() {
            if is_allowed_provider_env(name) {
                cmd.env(k, v);
            }
        }
    }

    match command_output_with_timeout_capped(cmd, timeout, output_cap as u64) {
        BoundedCommandOutput::Completed(out) => {
            if !out.status.success() || out.stdout.is_empty() {
                return Ok(None);
            }
            if out.stdout.len() > output_cap {
                bail!(
                    "work-item custom provider output exceeded {} KiB cap",
                    output_cap / 1024
                );
            }
            Ok(Some(out.stdout))
        }
        BoundedCommandOutput::TimedOut => {
            bail!(
                "work-item custom provider timed out after {}s",
                timeout.as_secs()
            )
        }
        BoundedCommandOutput::SpawnFailed => Ok(None),
    }
}
