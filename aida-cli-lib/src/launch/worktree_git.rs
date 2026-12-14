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
// trace:TASK-HOME-2187 | ai:claude
const RELATIVE: &str = "the worktree links to it by a relative path, which cannot be granted yet";

/// The write set for `req`, or the refusal text to print before anything starts.
// trace:TASK-HOME-2187 | ai:claude
pub(crate) fn linked_worktree_git_write_set(
    req: &WorktreeGitRequest<'_>,
) -> Result<WorktreeGitWriteSet, String> {
    let dot_git = req.worktree.join(".git");
    let pointer = read_pin(&dot_git).and_then(|body| gitfile_target(&body));
    let admin = pointer.clone().unwrap_or_else(|| dot_git.clone());
    if !req.publishes {
        let mut read_only = vec![dot_git];
        let admin = pointer.map(|a| req.worktree.join(a));
        read_only.extend(admin.and_then(|a| std::fs::canonicalize(a).ok()));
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
    // trace:TASK-HOME-2187 | ai:claude — relative-link worktrees are a follow-up.
    if pointer.as_ref().is_some_and(|p| p.is_relative()) {
        return refuse(ADMIN_PERMISSION, &admin, RELATIVE);
    }
    let foreign = "the worktree's .git pointer does not lead to a worktree of this checkout";
    let unpinnable = "its path cannot be granted exactly";
    // trace:TASK-HOME-2187 | ai:claude — the supplied common-dir spelling is
    // checked before canonicalising: a symlinked main/.git refuses.
    let main_git = req.main.join(".git");
    if !exact(&main_git) {
        return refuse(ADMIN_PERMISSION, &admin, unpinnable);
    }
    let in_worktrees = |c: &PathBuf| {
        std::fs::canonicalize(&admin).is_ok_and(|a| a.parent() == Some(&c.join("worktrees")))
    };
    let common = std::fs::canonicalize(&main_git).ok();
    let Some(common) = common.filter(|c| pointer.is_some() && in_worktrees(c)) else {
        return refuse(ADMIN_PERMISSION, &admin, foreign);
    };
    if common != main_git {
        return refuse(ADMIN_PERMISSION, &admin, unpinnable);
    }
    // A symlink anywhere in A's path, or a hard-linked or non-regular pin (a
    // FIFO would block a read), would grant or pin another file. Checked
    // before any pin is read.
    let pins_ok = PINNED
        .iter()
        .all(|name| match std::fs::symlink_metadata(admin.join(name)) {
            Ok(md) => md.is_file() && std::os::unix::fs::MetadataExt::nlink(&md) == 1,
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        });
    if std::fs::canonicalize(&admin).ok().as_ref() != Some(&admin) || !exact(&admin) || !pins_ok {
        return refuse(ADMIN_PERMISSION, &admin, unpinnable);
    }
    // trace:TASK-HOME-2187 | ai:claude — A's commondir leads back to C, and its
    // gitdir backlink names this worktree's own .git: a sibling's admin dir
    // (same checkout) is never granted.
    let pin =
        |name: &str| read_pin(&admin.join(name)).and_then(|b| one_line(&b).map(PathBuf::from));
    let resolved = pin("commondir").and_then(|c| std::fs::canonicalize(admin.join(c)).ok());
    if resolved.as_ref() != Some(&common) {
        return refuse(ADMIN_PERMISSION, &admin, foreign);
    }
    let backlink = pin("gitdir");
    if backlink.as_ref().is_some_and(|b| b.is_relative()) {
        return refuse(ADMIN_PERMISSION, &admin, RELATIVE);
    }
    let this = std::fs::canonicalize(&dot_git).ok();
    if this.is_none() || backlink.and_then(|b| std::fs::canonicalize(b).ok()) != this {
        let reason = "that admin directory belongs to another worktree";
        return refuse(ADMIN_PERMISSION, &admin, reason);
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
    // trace:TASK-HOME-2187 | ai:claude — only a confirmed files backend passes.
    if ref_storage(&common).as_deref() != Some("files") {
        let reason = "this repository stores branches in one reftable stack, so one lane's \
                      branch cannot be granted alone";
        return refuse(LANE_PERMISSION, &lane_refs, reason);
    }
    if !exact(&lane_refs) || !exact(&lane_logs) {
        return refuse(LANE_PERMISSION, &lane_refs, unpinnable);
    }
    // trace:TASK-HOME-2187 | ai:claude — an existing object dir must be a real,
    // private directory owned like A, never a link to shared storage.
    let objects = admin.join("aida-objects");
    let private = |md: &std::fs::Metadata| {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let owner = std::fs::symlink_metadata(&admin).map(|a| a.uid());
        md.is_dir() && md.permissions().mode() & 0o077 == 0 && owner.is_ok_and(|o| o == md.uid())
    };
    match std::fs::symlink_metadata(&objects) {
        Ok(md) if private(&md) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        _ => return refuse(ADMIN_PERMISSION, &objects, unpinnable),
    }
    // trace:TASK-HOME-2187 | ai:claude — git splits an alternate list on ':'.
    let alternate = common.join("objects").display().to_string();
    if alternate.contains([':', '\n']) {
        let reason = "its common object directory path contains ':' or a newline, which git \
                      would read as several directories";
        return refuse(ADMIN_PERMISSION, &admin, reason);
    }
    let env = [
        ("GIT_OBJECT_DIRECTORY", objects.display().to_string()),
        ("GIT_ALTERNATE_OBJECT_DIRECTORIES", alternate),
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

/// A small regular file read through a no-follow, non-blocking handle whose
/// own type and link count are checked before any byte is read: a symlink,
/// FIFO, device, hard link or oversized file reads as `None`.
// trace:TASK-HOME-2187 | ai:claude
fn read_pin(path: &Path) -> Option<String> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    const LIMIT: u64 = 4096;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let md = file.metadata().ok()?;
    if !md.is_file() || md.nlink() != 1 || md.len() > LIMIT {
        return None;
    }
    let mut body = String::new();
    file.take(LIMIT + 1).read_to_string(&mut body).ok()?;
    (body.len() as u64 <= LIMIT).then_some(body)
}

/// The whole body as one line: a single trailing newline allowed, nothing after it.
// trace:TASK-HOME-2187 | ai:claude
fn one_line(body: &str) -> Option<&str> {
    let line = body.strip_suffix('\n').unwrap_or(body);
    let line = line.strip_suffix('\r').unwrap_or(line);
    (!line.is_empty() && !line.contains(['\n', '\r'])).then_some(line)
}

/// A gitfile's target, as Git reads it: `gitdir: ` at the very start of the
/// file, on its only line.
// trace:TASK-HOME-2187 | ai:claude
fn gitfile_target(body: &str) -> Option<PathBuf> {
    one_line(body)?.strip_prefix("gitdir: ").map(PathBuf::from)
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

/// `extensions.refStorage` from the common config, lowercased, with `files`
/// when the key is absent. `None` when the config is unreadable or holds a
/// line this classifier cannot place (a continuation, a malformed header or
/// key): an unconfirmed backend refuses, never defaults to files.
// trace:TASK-HOME-2187 | ai:claude
fn ref_storage(common: &Path) -> Option<String> {
    let body = aida_core::seat_clone_detect::read_regular_file(&common.join("config"))?;
    let mut in_extensions = false;
    let mut found = "files".to_string();
    for raw in body.lines() {
        let mut line = raw.trim();
        if line.ends_with('\\') {
            return None;
        }
        if let Some(header) = line.strip_prefix('[') {
            // trace:TASK-HOME-2187 | ai:claude — the header ends where Git ends
            // it; the section's first `key = value` may follow on the same line.
            let (name, sub, rest) = section_header(header)?;
            in_extensions = !sub && name.eq_ignore_ascii_case("extensions");
            line = rest.trim();
        }
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        let (key, value) = line.split_once('=').unwrap_or((line, ""));
        let key = key.trim();
        let key_ok = key.starts_with(|c: char| c.is_ascii_alphabetic())
            && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        if !key_ok {
            return None;
        }
        if in_extensions && key.eq_ignore_ascii_case("refstorage") {
            // trace:TASK-HOME-2187 | ai:claude — a bare or fully quoted word, else unclassified.
            let value = value.split(['#', ';']).next().unwrap_or_default().trim();
            let word = value.strip_prefix('"').and_then(|v| v.strip_suffix('"'));
            let word = word.unwrap_or(value);
            if word.is_empty() || !word.chars().all(|c| c.is_ascii_alphanumeric()) {
                return None;
            }
            found = word.to_ascii_lowercase();
        }
    }
    Some(found)
}

/// A section header after its `[`, by Git's grammar (config.c `get_base_var`):
/// key characters and dots, then `]`, or whitespace and one quoted subsection
/// (backslash escapes the next character) then `]`. Returns the name, whether
/// a subsection followed, and the rest of the line; `None` for any other form.
// trace:TASK-HOME-2187 | ai:claude
fn section_header(header: &str) -> Option<(&str, bool, &str)> {
    let end = header
        .find(|c: char| !(c.is_ascii_alphanumeric() || "-.".contains(c)))
        .unwrap_or(header.len());
    let (name, mut rest) = header.split_at(end);
    let sub = rest.starts_with(|c: char| c.is_ascii_whitespace());
    if sub {
        rest = rest.trim_start().strip_prefix('"')?;
        let mut chars = rest.char_indices();
        rest = loop {
            match chars.next()? {
                (_, '\\') => _ = chars.next()?,
                (i, '"') => break &rest[i + 1..],
                _ => {}
            }
        };
    }
    Some((name, sub, rest.strip_prefix(']')?))
}

#[cfg(test)]
#[path = "../tests/task_home_2187_worktree_git_tests.rs"]
mod task_home_2187_worktree_git_tests;
