//! The git write set a contained implementer needs in a linked worktree, or
//! the refusal that names the first permission it cannot have. Pure: it reads
//! git metadata to classify the tree and never mounts, writes or spawns.
//! Not wired into a launch yet; the mounts and the host import come later.
// trace:TASK-HOME-2187 | ai:claude
use std::path::{Path, PathBuf};

/// How the agent's sandbox treats git metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LaneGitSandbox {
    /// The AIDA outer layer; `raw_git_writes` is the agent's declared policy.
    Outer { raw_git_writes: bool },
    /// The agent's own sandbox, which re-protects every `.git` at run time.
    Native,
}

pub(crate) struct WorktreeGitRequest<'a> {
    pub main: &'a Path,
    pub worktree: &'a Path,
    pub lane: &'a str,
    pub branch: &'a str,
    /// The agent's display name, as the refusal prints it.
    pub agent: &'a str,
    pub sandbox: LaneGitSandbox,
    /// False for a reviewer or other read-only role, which is never refused.
    pub publishes: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct WorktreeGitWriteSet {
    pub writable: Vec<PathBuf>,
    pub read_only: Vec<PathBuf>,
    pub env: Vec<(String, String)>,
    /// `aida-lane/<lane>/<branch>`; `None` for a read-only role.
    pub local_branch: Option<String>,
    /// The branch pushed to the remote, unchanged.
    pub remote_branch: String,
}

const ADMIN_PERMISSION: &str = "this worktree's git admin directory";
const LANE_PERMISSION: &str = "the lane branch directory";
const PINNED: [&str; 4] = ["commondir", "gitdir", "locked", "config.worktree"];

/// The write set for `req`, or the refusal text to print before anything starts.
// trace:TASK-HOME-2187 | ai:claude
pub(crate) fn linked_worktree_git_write_set(
    req: &WorktreeGitRequest<'_>,
) -> Result<WorktreeGitWriteSet, String> {
    let pointer = aida_core::git_ops::worktree_gitdir_path(req.worktree);
    let admin = pointer.clone().unwrap_or_else(|| req.worktree.join(".git"));
    if !req.publishes {
        let mut read_only = vec![req.worktree.join(".git")];
        read_only.extend(pointer.and_then(|a| std::fs::canonicalize(a).ok()));
        return Ok(WorktreeGitWriteSet {
            writable: Vec::new(),
            read_only,
            env: Vec::new(),
            local_branch: None,
            remote_branch: req.branch.to_string(),
        });
    }
    let refuse = |permission: &str, path: &Path, reason: &str| {
        Err(format!(
            "cannot start the {} implementer in {}: it needs write access to {permission} {}, \
             and {reason}.\nNothing was started. Give the seat a private clone (an `origin` \
             remote and `[contained] seat_tree = \"clone\"`), or start it from a normal terminal.",
            req.agent,
            req.worktree.display(),
            path.display()
        ))
    };
    let reason = match req.sandbox {
        LaneGitSandbox::Outer { raw_git_writes } if raw_git_writes => None,
        LaneGitSandbox::Outer { .. } => {
            Some("this agent's sandbox never grants git metadata writes".to_string())
        }
        LaneGitSandbox::Native => Some(format!(
            "{}'s own sandbox keeps every .git directory read-only",
            req.agent
        )),
    };
    if let Some(reason) = reason {
        return refuse(ADMIN_PERMISSION, &admin, &reason);
    }
    let common = std::fs::canonicalize(req.main.join(".git")).ok();
    let admin_ok = common.as_ref().is_some_and(|c| {
        pointer.is_some()
            && crate::contained_boundary::is_linked_worktree_gitdir(&admin)
            && std::fs::canonicalize(&admin).is_ok_and(|a| a.parent() == Some(&c.join("worktrees")))
    });
    let Some(common) = common.filter(|_| admin_ok) else {
        let reason = "the worktree's .git pointer does not lead to a worktree of this checkout";
        return refuse(ADMIN_PERMISSION, &admin, reason);
    };
    let unpinnable = "its path cannot be granted exactly";
    // A symlink anywhere in A's path, or a hard-linked pin, would grant or pin another file.
    let pins_ok = PINNED
        .iter()
        .all(|name| match std::fs::symlink_metadata(admin.join(name)) {
            Ok(md) => md.is_file() && std::os::unix::fs::MetadataExt::nlink(&md) == 1,
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        });
    if std::fs::canonicalize(&admin).ok().as_ref() != Some(&admin) || !exact(&admin) || !pins_ok {
        return refuse(ADMIN_PERMISSION, &admin, unpinnable);
    }
    // Spelled, not joined: an absolute lane name would replace a joined path.
    let lane_dir = |base: &str| PathBuf::from(format!("{}/{base}/{}", common.display(), req.lane));
    let (lane_refs, lane_logs) = (
        lane_dir("refs/heads/aida-lane"),
        lane_dir("logs/refs/heads/aida-lane"),
    );
    if !lane_component(req.lane) {
        return refuse(LANE_PERMISSION, &lane_refs, unpinnable);
    }
    if !matches!(ref_storage(&common).as_deref(), None | Some("files")) {
        let reason = "this repository stores branches in one reftable stack, so one lane's \
                      branch cannot be granted alone";
        return refuse(LANE_PERMISSION, &lane_refs, reason);
    }
    if !exact(&lane_refs) || !exact(&lane_logs) {
        return refuse(LANE_PERMISSION, &lane_refs, unpinnable);
    }
    let objects = admin.join("aida-objects");
    let env = [
        ("GIT_OBJECT_DIRECTORY", objects.display().to_string()),
        (
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            common.join("objects").display().to_string(),
        ),
        ("GIT_CONFIG_COUNT", "2".into()),
        ("GIT_CONFIG_KEY_0", "gc.auto".into()),
        ("GIT_CONFIG_VALUE_0", "0".into()),
        ("GIT_CONFIG_KEY_1", "maintenance.auto".into()),
        ("GIT_CONFIG_VALUE_1", "false".into()),
    ];
    Ok(WorktreeGitWriteSet {
        read_only: PINNED.iter().map(|name| admin.join(name)).collect(),
        writable: vec![admin, lane_refs, lane_logs],
        env: env.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
        local_branch: Some(format!("aida-lane/{}/{}", req.lane, req.branch)),
        remote_branch: req.branch.to_string(),
    })
}

/// Expressible as an exact sandbox rule, with no existing component a symlink.
fn exact(path: &Path) -> bool {
    crate::contained_boundary::root_rule_path(path).is_some()
        && path
            .ancestors()
            .all(|p| match std::fs::symlink_metadata(p) {
                Ok(md) => md.is_dir(),
                Err(e) => e.kind() == std::io::ErrorKind::NotFound,
            })
}

/// One plain ref component: no separator, dot prefix, `.lock` suffix or ref operator.
fn lane_component(lane: &str) -> bool {
    !lane.is_empty()
        && !lane.starts_with('.')
        && !lane.ends_with(".lock")
        && lane
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        && !lane.contains("..")
}

/// `extensions.refStorage` from the common config, lowercased. An unreadable
/// config reads as an unknown backend, which refuses (fails closed).
fn ref_storage(common: &Path) -> Option<String> {
    let Some(body) = aida_core::seat_clone_detect::read_regular_file(&common.join("config")) else {
        return Some("unreadable".into());
    };
    let mut in_extensions = false;
    let mut found = None;
    for line in body.lines().map(str::trim) {
        if let Some(header) = line.strip_prefix('[') {
            let name = header
                .trim_start()
                .split([']', ' ', '"'])
                .next()
                .unwrap_or_default();
            in_extensions = name.eq_ignore_ascii_case("extensions");
        } else if let Some((key, value)) = line.split_once('=').filter(|_| in_extensions) {
            if key.trim().eq_ignore_ascii_case("refstorage") {
                let value = value.split(['#', ';']).next().unwrap_or_default();
                found = Some(value.trim().trim_matches('"').to_ascii_lowercase());
            }
        }
    }
    found
}

#[cfg(test)]
#[path = "../tests/task_home_2187_worktree_git_tests.rs"]
mod task_home_2187_worktree_git_tests;
