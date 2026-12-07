//! Bounded host execution for user-configured `work_item_cmd` providers (`STORY-HOME-910`).
//!
//! Lives under `launch/` so dynamic argv child construction stays inside the audited
//! launcher boundary (`STORY-2326`), validates that the executable is an operator-owned
//! absolute non-symlink regular file, isolates execution outside the reviewed checkout,
//! enforces wall-clock timeout and stdout cap via `bounded_process`, and forwards only
//! an explicit minimal allowlist of environment variables (never `AIDA_*` grants).
// trace:STORY-b6b1278890774ef993d2ebc327862470-910 | ai:antigravity

use crate::bounded_process::{command_output_with_timeout_capped, BoundedCommandOutput};
use anyhow::{bail, Context, Result};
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

fn validate_leaf_file(path: &Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        bail!(
            "work_item_cmd executable `{}` must be a regular non-symlink file",
            path.display()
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
                path.display()
            );
        }
        let mode = meta.mode();
        if (mode & 0o111) == 0 {
            bail!(
                "work_item_cmd executable `{}` is not executable",
                path.display()
            );
        }
        if (mode & 0o022) != 0 {
            bail!(
                "work_item_cmd executable `{}` must not be group- or world-writable",
                path.display()
            );
        }
    }
    Ok(())
}

#[cfg(unix)]
fn check_dir_metadata_safe(
    dir: &Path,
    me: u32,
    system_owner: u32,
    private_gid: Option<u32>,
    sticky_ancestor_allowed: bool,
) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let md = std::fs::symlink_metadata(dir).with_context(|| {
        format!(
            "work_item_cmd ancestor directory not readable: {}",
            dir.display()
        )
    })?;
    if !md.file_type().is_dir() {
        bail!(
            "work_item_cmd ancestor `{}` is not a real directory",
            dir.display()
        );
    }
    super::review_runner::check_owner_and_mode(
        "parent directory",
        dir,
        md.uid(),
        md.gid(),
        md.mode(),
        me,
        system_owner,
        private_gid,
        sticky_ancestor_allowed,
    )
}

/// Resolve `exe` component-by-component, following intermediate directory symlinks
/// (up to 40 hops) while validating EVERY real directory traversed — including the
/// lexical chain, every intermediate symlink hop's parent/ancestors, and the final
/// canonical parent chain — before returning the canonical executable path.
// trace:STORY-b6b1278890774ef993d2ebc327862470-910 | ai:antigravity
#[cfg(unix)]
fn resolve_and_validate_ancestors(exe: &Path) -> Result<PathBuf> {
    use std::collections::VecDeque;
    use std::ffi::OsString;
    use std::os::unix::fs::MetadataExt;
    use std::path::Component;

    // SAFETY: geteuid(2) has no preconditions and cannot fail.
    let me = unsafe { libc::geteuid() };
    let system_owner = Path::new("/").metadata()?.uid();
    let private_gid = super::review_runner::current_private_primary_gid();

    let mut cur = PathBuf::from("/");
    check_dir_metadata_safe(&cur, me, system_owner, private_gid, true)?;

    let mut queue: VecDeque<OsString> = VecDeque::new();
    for comp in exe.components() {
        match comp {
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => queue.push_back(OsString::from("..")),
            Component::Normal(s) => queue.push_back(s.to_os_string()),
            Component::Prefix(_) => bail!("unexpected path prefix in `{}`", exe.display()),
        }
    }
    if queue.is_empty() {
        bail!(
            "work_item_cmd executable `{}` has no file name",
            exe.display()
        );
    }

    let mut hops = 0usize;
    const MAX_SYMLINK_HOPS: usize = 40;

    while let Some(part) = queue.pop_front() {
        if part == "." {
            continue;
        }
        if part == ".." {
            // Leaving a directory via `..` still depended on that directory's integrity.
            check_dir_metadata_safe(&cur, me, system_owner, private_gid, true)?;
            cur.pop();
            if cur.as_os_str().is_empty() {
                cur.push("/");
            }
            check_dir_metadata_safe(&cur, me, system_owner, private_gid, true)?;
            continue;
        }

        let is_leaf = queue.is_empty();
        let next = cur.join(&part);
        let meta = std::fs::symlink_metadata(&next).with_context(|| {
            format!(
                "work_item_cmd path component not readable: `{}`",
                next.display()
            )
        })?;

        if meta.file_type().is_symlink() {
            if is_leaf {
                bail!(
                    "work_item_cmd executable `{}` must be a regular non-symlink file",
                    next.display()
                );
            }
            // The directory containing ANY traversed symlink controlled resolution; refuse if unsafe.
            check_dir_metadata_safe(&cur, me, system_owner, private_gid, false)?;
            hops += 1;
            if hops > MAX_SYMLINK_HOPS {
                bail!(
                    "work_item_cmd executable `{}` exceeded symlink resolution limit",
                    exe.display()
                );
            }
            let target = std::fs::read_link(&next)
                .with_context(|| format!("read work_item_cmd symlink `{}`", next.display()))?;
            let mut target_parts: Vec<OsString> = Vec::new();
            let target_is_abs = target.is_absolute();
            for tc in target.components() {
                match tc {
                    Component::RootDir | Component::CurDir => {}
                    Component::ParentDir => target_parts.push(OsString::from("..")),
                    Component::Normal(s) => target_parts.push(s.to_os_string()),
                    Component::Prefix(_) => {
                        bail!("unexpected symlink target prefix in `{}`", target.display())
                    }
                }
            }
            if target_is_abs {
                cur = PathBuf::from("/");
            }
            for tp in target_parts.into_iter().rev() {
                queue.push_front(tp);
            }
            continue;
        }

        if is_leaf {
            // Immediate parent of the executable must never be world-writable (even sticky)
            // or shared-group-writable.
            check_dir_metadata_safe(&cur, me, system_owner, private_gid, false)?;
            validate_leaf_file(&next)?;
            return Ok(next);
        }

        if !meta.file_type().is_dir() {
            bail!(
                "work_item_cmd ancestor `{}` is not a directory",
                next.display()
            );
        }
        check_dir_metadata_safe(&next, me, system_owner, private_gid, true)?;
        cur = next;
    }

    bail!(
        "work_item_cmd executable `{}` did not resolve to a regular file",
        exe.display()
    )
}

/// Validate that a user-configured executable is an absolute, non-symlink regular file
/// owned by the current user (or root), not group/world-writable, and that every real
/// directory encountered along its lexical, intermediate symlink-chain, and canonical
/// resolution paths is safe. Returns the validated canonical path to execute.
// trace:STORY-b6b1278890774ef993d2ebc327862470-910 | ai:antigravity
pub(crate) fn validate_operator_executable(exe: &Path) -> Result<PathBuf> {
    if !exe.is_absolute() {
        bail!(
            "work_item_cmd executable `{}` must be an absolute path",
            exe.display()
        );
    }
    #[cfg(unix)]
    let canon = resolve_and_validate_ancestors(exe)?;
    #[cfg(not(unix))]
    let canon = {
        validate_leaf_file(exe)?;
        let c = std::fs::canonicalize(exe).with_context(|| {
            format!("canonicalize work_item_cmd executable `{}`", exe.display())
        })?;
        validate_leaf_file(&c)?;
        c
    };
    Ok(canon)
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
    let exe = validate_operator_executable(Path::new(&argv[0]))?;

    let env = aida_core::exec_context::Environment::capture();
    let isolated_cwd = aida_core::home::home_dir()
        .filter(|p| p.is_absolute() && p.is_dir())
        .unwrap_or_else(|| PathBuf::from("/"));

    let exe = resolve_outside_project(project_root, &exe)?;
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
