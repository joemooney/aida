//! `aida sandbox` command cluster (SPIKE-48) — the throwaway-store playground:
//! create / reset / destroy / path a per-user sandbox `GitBackend` store so a
//! user can exercise `aida list` / `queue work` / `graph` against curated
//! scenario specs without touching their real project.
//!
//! Extracted verbatim from `main.rs` (SPIKE-78; pure movement, no behavior
//! change). Note: the OS-level `bwrap`/firecracker sandbox detection
//! (`bwrap_status_line`) is a *separate* concern that stays in `main.rs` — it is
//! shared by `aida doctor` and `aida init`, and is unrelated to this
//! sandbox-store playground. This module reaches shared helpers (e.g.
//! `aida_store_override_from`) via `crate::`.

use aida_core::DatabaseBackend;
use anyhow::{Context, Result};
use colored::Colorize;
use rustix::fs::{fgetxattr, fsetxattr, XattrFlags};
use std::fs;
use std::io::{ErrorKind, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

// trace:STORY-1728 | ai:claude
#[path = "sandbox_cmd_args.rs"]
pub(crate) mod sandbox_cmd_args;
pub(crate) use sandbox_cmd_args::*;

use crate::cli;
use aida_core::{RelationshipType, Requirement, RequirementStatus, RequirementType};

/// Default sandbox store location: a stable per-user dir under the system temp
/// directory, so repeated `aida sandbox create` / `path` point at the same
/// playground without the user tracking a path. Per-user so two accounts on one
/// box don't collide.
// trace:SPIKE-48 | ai:claude
// trace:BUG-2844 | ai:codex
fn default_sandbox_path() -> Result<PathBuf> {
    let user = match std::env::var("USER") {
        Err(std::env::VarError::NotPresent) => std::env::var("USERNAME"),
        user => user,
    };
    let user = match user {
        Ok(user) if !user.is_empty() && !user.contains('/') => user,
        Err(std::env::VarError::NotPresent) => "default".to_owned(),
        _ => anyhow::bail!("USER or USERNAME is malformed. Pass --path explicitly."),
    };
    std::path::absolute(std::env::temp_dir().join(format!("aida-sandbox-{user}")))
        .context("cannot resolve the default sandbox path")
}

/// How many passes a sandbox removal makes before it gives up on ENOTEMPTY.
// trace:BUG-1695 | ai:claude
const SANDBOX_REMOVE_ATTEMPTS: u32 = 3;

/// How long to pause between those passes.
// trace:BUG-1695 | ai:claude
const SANDBOX_REMOVE_BACKOFF: std::time::Duration = std::time::Duration::from_millis(50);

/// How many surviving paths a removal diagnostic names. Enough to identify a
/// writer, few enough that the line stays readable.
// trace:BUG-1695 | ai:claude
const SANDBOX_REMOVE_REPORT_ENTRIES: usize = 10;

/// Recursively remove `dir`, retrying ONLY on `ENOTEMPTY`, and naming what
/// survived when it finally gives up.
///
/// BUG-1695: `aida sandbox destroy` failed a REQUIRED CI check with
/// `Directory not empty (os error 39)`. The bug was filed on the theory that
/// something was still writing under the store at teardown. That theory is
/// wrong, and the measurements are recorded here so a later reader neither
/// "simplifies" this retry away nor pays for the same investigation twice:
///
/// - Nothing outlives create+seed. Every git call in `aida_core::git_ops`
///   goes through `Command::output()`, which waits for the child. Snapshotting
///   the whole store (path + inode + mtime ns) the instant `sandbox_create`
///   returned and again 250ms later, under eight-thread contention, measured
///   zero drift across 80 stores.
/// - Nothing writes into an idle store. A built store parked under the shared
///   temp root for 900s while the full `aida-cli-lib` suite ran beside it
///   recorded no mutation at all.
/// - Nothing reappears in the race window. A teardown that empties a directory
///   level, pauses 30ms, then looks again before the `rmdir` -- run back to
///   back for 900s against that same suite -- never once saw an entry return.
///
/// So there is no writer to close; a later pass finds the tree empty. That is
/// why the remedy is a retry rather than a leak fix. It is deliberately narrow
/// in two ways. It retries only `ENOTEMPTY`, so an unrelated failure (a
/// permission error, a busy mount) still fails on the first pass instead of
/// being swallowed three times over. And because a bare retry WOULD hide a
/// genuine leak if one ever did appear, it is never silent: a retry that
/// eventually SUCCEEDS still reports the pass count and what had blocked the
/// failing pass, and a retry that gives up names the entries that survived.
/// Those two lists answer different questions -- "what blocked the removal"
/// versus "what is left now" -- and the difference is the tell between this
/// benign race and a real leak. Without the success report the common case
/// would pass silently, which is precisely the masking this bug's acceptance
/// rules out.
///
/// `remove`, `backoff`, and `report` are injected so the retry, its bound, its
/// diagnostics, and its error text are testable from fixtures, with no sleeping
/// and no polling.
// trace:BUG-1695 | ai:claude
fn remove_tree_retrying_dir_not_empty(
    dir: &std::path::Path,
    attempts: u32,
    backoff: std::time::Duration,
    mut remove: impl FnMut(&std::path::Path) -> std::io::Result<()>,
    mut report: impl FnMut(String),
) -> std::io::Result<()> {
    let attempts = attempts.max(1);
    let mut last: Option<std::io::Error> = None;
    let mut blocked_by: Option<Vec<String>> = None;
    for attempt in 0..attempts {
        match remove(dir) {
            Ok(()) => {
                // A silent successful retry is the masking BUG-1695's
                // acceptance forbids, so say what the failing pass hit.
                if let Some(blocked) = blocked_by {
                    let named = if blocked.is_empty() {
                        "an entry it could no longer see".to_string()
                    } else {
                        blocked.join(", ")
                    };
                    report(format!(
                        "sandbox removal at {} needed {} of {attempts} passes -- \
                         the failed pass was blocked by: {named}",
                        dir.display(),
                        attempt + 1,
                    ));
                }
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => {
                // Snapshot at the FIRST failure: that is what actually blocked
                // the removal, which a later pass would no longer show.
                if blocked_by.is_none() {
                    blocked_by = Some(surviving_entries(dir, SANDBOX_REMOVE_REPORT_ENTRIES));
                }
                last = Some(e);
                if attempt + 1 < attempts && !backoff.is_zero() {
                    std::thread::sleep(backoff);
                }
            }
            Err(e) => return Err(e),
        }
    }
    let survivors = surviving_entries(dir, SANDBOX_REMOVE_REPORT_ENTRIES);
    let detail = if survivors.is_empty() {
        "nothing is left under it now".to_string()
    } else {
        format!("still present: {}", survivors.join(", "))
    };
    let last = last.expect("the loop only falls through after a DirectoryNotEmpty");
    Err(std::io::Error::other(format!(
        "{last} after {attempts} attempts -- {detail}"
    )))
}

/// Up to `limit` paths still under `dir`, for the give-up diagnostic. Relative
/// to `dir` so the message stays readable, and best-effort: a directory we
/// cannot read contributes nothing rather than masking the real error.
// trace:BUG-1695 | ai:claude
fn surviving_entries(dir: &std::path::Path, limit: usize) -> Vec<String> {
    fn walk(dir: &std::path::Path, root: &std::path::Path, out: &mut Vec<String>, limit: usize) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            if out.len() >= limit {
                return;
            }
            let path = entry.path();
            out.push(
                path.strip_prefix(root)
                    .unwrap_or(&path)
                    .display()
                    .to_string(),
            );
            if path.is_dir() && !path.is_symlink() {
                walk(&path, root, out, limit);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out, limit);
    out
}

// trace:BUG-2844 | ai:codex
fn sandbox_entry(path: &std::path::Path) -> Result<Option<std::fs::Metadata>> {
    match path.symlink_metadata() {
        Ok(meta) => Ok(Some(meta)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("cannot inspect {}", path.display())),
    }
}

// Resolve the existing prefix as well, so ENOENT behind a dangling symlink
// does not turn an ambiguous home into an absent one.
fn resolve_home(home: &Path) -> Result<Option<PathBuf>> {
    match home.canonicalize() {
        Ok(path) => {
            anyhow::ensure!(path.metadata()?.is_dir(), "home is not a directory");
            Ok(Some(path))
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            if sandbox_entry(home)?.is_some() {
                return Err(err).context("cannot resolve home");
            }
            let parent = home.parent().context("cannot resolve home")?;
            resolve_home(parent)?;
            Ok(None)
        }
        Err(err) => Err(err).context("cannot resolve home"),
    }
}

fn check_sandbox_location(dir: &Path, anchored: &Path) -> Result<()> {
    use anyhow::ensure;
    let cwd = std::env::current_dir()?;
    let project = crate::find_project_root().unwrap_or_else(|_| cwd.clone());
    ensure!(
        !project.canonicalize()?.starts_with(dir) && !cwd.starts_with(dir),
        "target contains the current project or working directory"
    );
    for root in cwd.ancestors() {
        if sandbox_entry(&root.join(".git"))?.is_some() {
            let main = aida_core::gate_ledger_read::store_root(root)?;
            ensure!(!main.starts_with(dir), "target contains the main checkout");
            break;
        }
    }
    let home = aida_core::home::home_dir().context("the home directory is unavailable")?;
    if let Some(home) = resolve_home(&std::path::absolute(home)?)? {
        ensure!(!home.starts_with(dir), "target contains home");
    }
    let marker = sandbox_entry(&anchored.join(".aida-store"))?;
    ensure!(marker.is_none(), "target has .aida-store");
    let aida = anchored.join(".aida");
    if let Some(meta) = sandbox_entry(&aida)? {
        ensure!(meta.is_dir(), ".aida is not a real folder");
        aida.read_dir().context("cannot read .aida")?;
        let config = sandbox_entry(&aida.join("config.toml"))?;
        ensure!(config.is_none(), "found project configuration");
    }
    Ok(())
}

fn sandbox_git(git: &Path, args: &[&str]) -> Result<std::process::Output> {
    std::process::Command::new("git")
        .env("GIT_DIR", git)
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_WORK_TREE")
        .args(args)
        .output()
        .context("cannot run Git")
}

fn check_sandbox_remotes(git: &Path) -> Result<()> {
    let out = sandbox_git(git, &["remote"])?;
    anyhow::ensure!(
        out.status.success() && out.stderr.is_empty(),
        "cannot read Git remotes"
    );
    anyhow::ensure!(out.stdout.is_empty(), "target has a Git remote");
    Ok(())
}

// The original marker binds a sandbox to both its root and its Git directory.
const SANDBOX_MARKER: &str = ".git/aida-sandbox-v1";

fn sandbox_identity(dir: &fs::Metadata, git: &fs::Metadata) -> String {
    let identity = [dir.dev(), dir.ino(), git.dev(), git.ino()];
    format!("AIDA sandbox v1 {identity:?}")
}

fn sandbox_marker_matches(path: &Path, dir: &fs::Metadata, git: &fs::Metadata) -> bool {
    aida_core::seat_clone_detect::read_regular_file_result_with_limit(
        &path.join(SANDBOX_MARKER),
        128,
    )
    .is_ok_and(|marker| marker == sandbox_identity(dir, git))
}

// Recursive removal can delete .git first. A receipt on the pinned root
// survives loss of any child and goes away with the root, including on retry.
const SANDBOX_REMOVAL: &str = "user.aida-sandbox-removal-v1";

fn removal_identity(dir: &fs::Metadata, git: Option<&fs::Metadata>) -> Vec<u8> {
    let mut identity = [dir.dev().to_le_bytes(), dir.ino().to_le_bytes()].concat();
    if let Some(git) = git {
        identity.extend(git.dev().to_le_bytes());
        identity.extend(git.ino().to_le_bytes());
    }
    identity
}

fn prepare_sandbox_removal(
    path: &Path,
    legacy_default: bool,
) -> Result<Option<(PathBuf, fs::File)>> {
    let Some(entry) = sandbox_entry(path)? else {
        return Ok(None);
    };
    anyhow::ensure!(entry.is_dir(), "the path must be a real folder");
    let resolved = path.canonicalize()?;
    let root = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(&resolved)?;
    let dir = root.metadata()?;
    anyhow::ensure!(
        (dir.dev(), dir.ino()) == (entry.dev(), entry.ino()),
        "the target directory changed"
    );

    let anchored = sandbox_root_path(&root);
    check_sandbox_location(&resolved, &anchored)?;
    let dot_git = anchored.join(".git");
    let git = sandbox_entry(&dot_git)?;
    anyhow::ensure!(
        git.as_ref().is_none_or(fs::Metadata::is_dir),
        ".git is not a real directory"
    );
    let identity = removal_identity(&dir, git.as_ref());
    let mut receipt = [0; 32];
    match fgetxattr(&root, SANDBOX_REMOVAL, &mut receipt[..]) {
        Ok(len) => {
            anyhow::ensure!(
                receipt[..len] == identity
                    || (git.is_none() && len == 32 && receipt[..16] == identity),
                "sandbox removal receipt does not match the directory"
            );
        }
        Err(rustix::io::Errno::NODATA) => {
            if let Some(git) = &git {
                anyhow::ensure!(
                    sandbox_marker_matches(&anchored, &dir, git),
                    "the folder needs a matching AIDA sandbox marker for deletion"
                );
                let git_path = resolved.join(".git");
                let pinned_git = (git.dev(), git.ino());
                check_sandbox_identity(&git_path, pinned_git)?;
                check_sandbox_remotes(&git_path)?;
                check_sandbox_identity(&git_path, pinned_git)?;
            } else {
                anyhow::ensure!(
                    legacy_default,
                    "the folder needs a matching AIDA sandbox marker for deletion"
                );
                let bare =
                    ["HEAD", "objects", "refs"].map(|name| sandbox_entry(&anchored.join(name)));
                let [head, objects, refs] = bare;
                let (head, objects, refs) = (head?, objects?, refs?);
                anyhow::ensure!(
                    !(head.is_some() && objects.is_some() && refs.is_some()),
                    "target looks like a bare Git repository"
                );
            }
            fsetxattr(&root, SANDBOX_REMOVAL, &identity, XattrFlags::CREATE)
                .context("cannot write the sandbox removal receipt")?;
        }
        Err(err) => return Err(err).context("cannot read the sandbox removal receipt"),
    }
    Ok(Some((resolved, root)))
}

fn sandbox_root_path(root: &fs::File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", root.as_raw_fd()))
}

fn check_sandbox_identity(path: &Path, pinned: (u64, u64)) -> std::io::Result<()> {
    let dir = path.symlink_metadata()?;
    if !dir.is_dir() || (dir.dev(), dir.ino()) != pinned {
        return Err(std::io::Error::other(
            "sandbox directory was replaced after it was checked",
        ));
    }
    Ok(())
}

fn remove_sandbox_tree(dir: &Path, root: &fs::File) -> std::io::Result<()> {
    let meta = root.metadata()?;
    let pinned = (meta.dev(), meta.ino());
    let anchored = sandbox_root_path(root);
    remove_tree_retrying_dir_not_empty(
        dir,
        SANDBOX_REMOVE_ATTEMPTS,
        SANDBOX_REMOVE_BACKOFF,
        |p| {
            check_sandbox_identity(p, pinned)?;
            // Recursion starts at the opened directory even if its path moves.
            for entry in fs::read_dir(&anchored)? {
                let entry = entry?;
                if entry.file_type()?.is_dir() {
                    fs::remove_dir_all(entry.path())?;
                } else {
                    fs::remove_file(entry.path())?;
                }
            }
            check_sandbox_identity(p, pinned)?;
            fs::remove_dir(p)
        },
        |msg| eprintln!("{} {msg}", "warning:".yellow().bold()),
    )
}

fn remove_existing_sandbox(path: &Path, legacy_default: bool) -> Result<bool> {
    let prepared = prepare_sandbox_removal(path, legacy_default)
        .context("Nothing was deleted. Sandbox removal was refused")?;
    let Some((path, root)) = prepared else {
        return Ok(false);
    };
    remove_sandbox_tree(&path, &root)?;
    Ok(true)
}

pub(crate) fn handle_sandbox_command(cmd: &cli::SandboxCommand) -> Result<()> {
    let path = match cmd {
        cli::SandboxCommand::Create { path, .. }
        | cli::SandboxCommand::Reset { path, .. }
        | cli::SandboxCommand::Destroy { path }
        | cli::SandboxCommand::Path { path, .. } => path,
    };
    let default = default_sandbox_path();
    let store = match path {
        Some(path) => path.clone(),
        None => default
            .as_ref()
            .map_err(|err| anyhow::anyhow!("{err}"))?
            .clone(),
    };
    if let cli::SandboxCommand::Path { export, .. } = cmd {
        return sandbox_path(store, *export);
    }

    let store = std::path::absolute(store.components().collect::<PathBuf>())?;
    let legacy_default = default.is_ok_and(|default| store == default);
    match cmd {
        cli::SandboxCommand::Create { seed, force, .. } => {
            sandbox_create(store, *seed, *force, legacy_default)
        }
        cli::SandboxCommand::Reset { seed, .. } => {
            sandbox_create(store, *seed, true, legacy_default)
        }
        cli::SandboxCommand::Destroy { .. } => sandbox_destroy(store, legacy_default),
        cli::SandboxCommand::Path { .. } => unreachable!(),
    }
}

/// Print the shell line that retargets `aida` at the sandbox. Shown by
/// `create` / `reset` / `path --export` so the user can copy-paste-activate.
fn sandbox_export_line(store: &Path) -> Result<String> {
    let path = store
        .to_str()
        .context("cannot export a non-UTF-8 sandbox path")?;
    Ok(format!(
        "export AIDA_STORE={}",
        aida_core::work_binding::shell_quote(path)
    ))
}

/// Is `dir` already a usable sandbox store (a git repo holding `objects/`)?
fn sandbox_is_populated(dir: &std::path::Path) -> bool {
    aida_core::git_ops::is_git_repo(dir) && dir.join("objects").is_dir()
}

/// Create (or no-op on) the sandbox store at `store`. Initializes a git repo +
/// `GitBackend` (which lays down `objects/` and `metadata.yaml`), optionally
/// seeds curated scenario specs, and prints the activation export line.
// trace:SPIKE-48 | ai:claude
fn sandbox_create(store: PathBuf, seed: bool, force: bool, legacy_default: bool) -> Result<()> {
    use aida_core::git_ops;

    let export = sandbox_export_line(&store)?;
    if !force && sandbox_is_populated(&store) {
        println!(
            "{} sandbox store already exists at {}",
            "Note:".dimmed(),
            store.display().to_string().white().bold()
        );
        println!("  Use it:        {}", export.cyan());
        println!("  Re-seed:       {}", "aida sandbox reset --seed".cyan());
        println!("  Recreate:      {}", "aida sandbox create --force".cyan());
        return Ok(());
    }

    if force {
        remove_existing_sandbox(&store, legacy_default)?;
    }

    fs::create_dir_all(&store)
        .with_context(|| format!("failed to create sandbox dir {}", store.display()))?;
    let dir = store.symlink_metadata()?;
    anyhow::ensure!(dir.is_dir(), "a sandbox needs a real directory");
    let mut entries = fs::read_dir(&store)?;
    let dot_git = store.join(".git");
    if let Some(entry) = entries.next().transpose()? {
        anyhow::ensure!(
            entry.file_name() == ".git"
                && entries.next().transpose()?.is_none()
                && entry.file_type()?.is_dir(),
            "a sandbox needs an empty directory or an empty, pre-enrolled Git repository"
        );
        for name in ["commondir", "worktrees", "index"] {
            anyhow::ensure!(
                sandbox_entry(&dot_git.join(name))?.is_none(),
                "Git repository is in use"
            );
        }
        check_sandbox_remotes(&dot_git)?;
        let refs = sandbox_git(&dot_git, &["for-each-ref", "--count=1"])?;
        let head = sandbox_git(&dot_git, &["symbolic-ref", "HEAD"])?;
        anyhow::ensure!(
            head.status.success()
                && refs.status.success()
                && refs.stderr.is_empty()
                && refs.stdout.is_empty(),
            "a sandbox needs an empty Git repository"
        );
        aida_core::allocation_authority::require_global(&store)?;
    } else {
        git_ops::init(&store)?;
    }
    let git = dot_git.symlink_metadata()?;
    anyhow::ensure!(git.is_dir(), "Git did not create a local .git directory");
    if !sandbox_marker_matches(&store, &dir, &git) {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(store.join(SANDBOX_MARKER))?
            .write_all(sandbox_identity(&dir, &git).as_bytes())?;
    }
    // A throwaway store still needs an identity for commits to succeed.
    let git_name =
        git_ops::git_config_get("user.name").unwrap_or_else(|_| "AIDA Sandbox".to_string());
    let git_email =
        git_ops::git_config_get("user.email").unwrap_or_else(|_| "sandbox@localhost".to_string());
    git_ops::configure_user(&store, &git_name, &git_email)?;

    // Initialize the backend (creates objects/ + metadata.yaml) and seed META
    // prompts so the playground behaves like a real project.
    let backend = aida_core::GitBackend::new(&store)?;
    let mut rs = aida_core::models::RequirementsStore::new();
    rs.name = "AIDA Sandbox".to_string();
    rs.title = "AIDA Sandbox".to_string();
    aida_core::meta::seed_meta_requirements(&mut rs)?;
    backend.save(&rs)?;

    std::fs::write(store.join("objects/.gitkeep"), "")?;
    git_ops::add_all(&store, "objects")?;
    if store.join("metadata.yaml").exists() {
        git_ops::add(&store, &["metadata.yaml"])?;
    }
    let _ = git_ops::commit(&store, "chore: initialize AIDA sandbox store");

    println!(
        "{} sandbox store at {}",
        "Created".green(),
        store.display().to_string().white().bold()
    );

    if seed {
        sandbox_seed(&store)?;
    }

    println!();
    println!("Activate it in this shell:");
    println!("  {}", export.cyan());
    println!(
        "Then `aida list` / `aida queue work` operate on the sandbox. {} when done.",
        "aida sandbox destroy".cyan()
    );
    Ok(())
}

/// Delete the sandbox store directory entirely. Idempotent.
// trace:SPIKE-48 | ai:claude
fn sandbox_destroy(store: PathBuf, legacy_default: bool) -> Result<()> {
    if remove_existing_sandbox(&store, legacy_default)? {
        println!(
            "{} sandbox store at {}",
            "Removed".green(),
            store.display().to_string().white().bold()
        );
        println!("  Unset the override: {}", "unset AIDA_STORE".cyan());
    } else {
        println!(
            "{} no sandbox store at {}",
            "Note:".dimmed(),
            store.display()
        );
    }
    Ok(())
}

/// Print the sandbox path (and existence), or the `export AIDA_STORE=...` line
/// with `--export`.
// trace:SPIKE-48 | ai:claude
fn sandbox_path(store: std::path::PathBuf, export: bool) -> Result<()> {
    if export {
        println!("{}", sandbox_export_line(&store)?);
        return Ok(());
    }
    let state = if sandbox_is_populated(&store) {
        "exists".green()
    } else {
        "not created".dimmed()
    };
    println!("{} ({})", store.display(), state);
    Ok(())
}

/// Seed a small, deterministic set of curated scenario specs into the sandbox:
/// a short lifecycle walk plus a blocked-by chain (so `aida graph blocked-by`
/// and a drain have something to chew on). Deterministic + offline by design —
/// AI-generated scenarios are a deferred nicety.
// trace:SPIKE-48 | ai:claude
fn sandbox_seed(store: &std::path::Path) -> Result<()> {
    use aida_core::models::{RelationshipType, Requirement, RequirementStatus, RequirementType};

    let backend = aida_core::GitBackend::new(store)?;

    // Build the scenario specs in memory first so we can wire a blocked-by edge
    // by UUID (each Requirement gets its id at construction).
    let mut lifecycle = Requirement::new(
        "Sandbox: a lifecycle walk".to_string(),
        "Approved task to walk Draft -> Approved -> Planned -> In Progress -> Done. \
         Edit its status with `aida edit <id> --status ...` to feel the state machine."
            .to_string(),
    );
    lifecycle.req_type = RequirementType::Task;
    lifecycle.status = RequirementStatus::Approved;
    lifecycle.tags.insert("sandbox".to_string());

    let mut blocker = Requirement::new(
        "Sandbox: the blocker".to_string(),
        "This task blocks the dependent below. Try `aida graph blocked-by <dependent-id>`."
            .to_string(),
    );
    blocker.req_type = RequirementType::Task;
    blocker.status = RequirementStatus::Approved;
    blocker.tags.insert("sandbox".to_string());

    let mut dependent = Requirement::new(
        "Sandbox: the dependent".to_string(),
        "Blocked by 'the blocker' — it won't be pickable until the blocker is Done.".to_string(),
    );
    dependent.req_type = RequirementType::Task;
    dependent.status = RequirementStatus::Approved;
    dependent.tags.insert("sandbox".to_string());
    dependent
        .relationships
        .push(aida_core::models::Relationship {
            rel_type: RelationshipType::BlockedBy,
            target_id: blocker.id,
            created_at: Some(chrono::Utc::now()),
            created_by: Some("sandbox".to_string()),
        });
    // Inverse edge on the blocker so the graph reads cleanly both ways.
    blocker.relationships.push(aida_core::models::Relationship {
        rel_type: RelationshipType::Blocks,
        target_id: dependent.id,
        created_at: Some(chrono::Utc::now()),
        created_by: Some("sandbox".to_string()),
    });

    let mut writer = backend.bulk_writer()?;
    writer.add(lifecycle)?;
    writer.add(blocker)?;
    writer.add(dependent)?;
    let count = writer.finish("chore: seed sandbox scenario specs")?;

    println!("  {} {} scenario specs", "Seeded".green(), count);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn sandbox_removal_guard() {
        use aida_testkit::test_env::{run_path_isolated_test_in_scratch, EnvVarGuard};
        if run_path_isolated_test_in_scratch() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let store = tmp.path().to_owned();
        let home = store.join("home");
        let _env = EnvVarGuard::set("HOME", home.to_str().unwrap());
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(store.join("keep"), "sandbox").unwrap();
        assert!(sandbox_destroy(store.clone(), true).is_err() && home.is_dir());
        std::fs::remove_dir(home).unwrap();
        for entry in [".aida-store", ".git"] {
            let path = store.join(entry);
            std::fs::write(&path, "").unwrap();
            assert!(
                format!("{:#}", sandbox_destroy(store.clone(), true).unwrap_err()).contains(entry)
            );
            if entry == ".aida-store" {
                assert!(sandbox_create(store.clone(), false, true, true).is_err());
            }
            assert!(store.join("keep").is_file() && path.is_file());
            std::fs::remove_file(path).unwrap();
        }
        sandbox_destroy(store.clone(), true).unwrap();
        assert!(!store.exists());
    }

    /// SPIKE-48: `sandbox_is_populated` is true only for a git repo holding
    /// `objects/`; the seed/scenario round-trip produces an override-acceptable
    /// store.
    // trace:SPIKE-48 | ai:claude
    #[test]
    fn sandbox_create_and_seed_round_trip() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let store = tmp.path().join("sb");

        // Fresh dir is not yet a populated sandbox.
        assert!(!sandbox_is_populated(&store));

        // trace:BUG-2017 | ai:codex — positive seed fixture models HOME.
        std::fs::create_dir_all(&store).unwrap();
        crate::test_env::enroll_synthetic_home(&store).unwrap();
        sandbox_create(store.clone(), true, false, false).expect("create+seed");

        // Now it is a populated, override-acceptable store.
        assert!(sandbox_is_populated(&store));
        assert!(crate::aida_store_override_from(&store).is_some());
        assert!(store.join("objects").is_dir());
        let seeded = aida_core::GitBackend::new(&store).unwrap().load().unwrap();
        assert!(seeded
            .requirements
            .iter()
            .any(|req| req.req_type == RequirementType::Meta));
        assert_eq!(
            seeded
                .requirements
                .iter()
                .filter(|req| req.tags.contains("sandbox"))
                .count(),
            3
        );

        // Destroy removes it; override no longer resolves.
        sandbox_destroy(store.clone(), false).expect("destroy");
        assert!(!store.exists());
        assert!(crate::aida_store_override_from(&store).is_none());
    }

    fn sandbox_fixture(store: &Path) {
        fs::create_dir_all(store).unwrap();
        crate::test_env::enroll_synthetic_home(store).unwrap();
        sandbox_create(store.to_owned(), false, false, false).expect("create sandbox fixture");
    }

    #[test]
    fn sandbox_missing_home_allows_each_destructive_verb() {
        use crate::test_env::{run_path_isolated_test, EnvVarsGuard};
        if run_path_isolated_test() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let project = tmp.path().join("project");
        aida_core::git_ops::init(&project).unwrap();
        std::env::set_current_dir(&project).unwrap();
        let template = tmp.path().join("template");
        fs::create_dir(&template).unwrap();
        crate::test_env::enroll_synthetic_home(&template).unwrap();
        let mut env = EnvVarsGuard::snapshot(&[]);
        env.set_key("HOME", tmp.path().join("missing/home"));
        env.set_key("GIT_TEMPLATE_DIR", template.join(".git"));

        let store = tmp.path().join("sb");
        sandbox_fixture(&store);
        let path = Some(store.clone());
        for cmd in [
            cli::SandboxCommand::Reset {
                path: path.clone(),
                seed: false,
            },
            cli::SandboxCommand::Create {
                path: path.clone(),
                seed: false,
                force: true,
            },
        ] {
            fs::write(store.join("old"), b"old").unwrap();
            handle_sandbox_command(&cmd).unwrap();
            assert!(sandbox_is_populated(&store));
            assert!(!store.join("old").exists());
        }
        handle_sandbox_command(&cli::SandboxCommand::Destroy { path }).unwrap();
        assert!(!store.exists());
    }

    #[test]
    fn sandbox_dangling_home_is_a_refusal() {
        use crate::test_env::{run_path_isolated_test, EnvVarGuard};
        if run_path_isolated_test() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("dangling");
        std::os::unix::fs::symlink(tmp.path().join("missing"), &home).unwrap();
        let store = tmp.path().join("sb");
        sandbox_fixture(&store);
        for path in [home.clone(), home.join("child")] {
            let _home = EnvVarGuard::set("HOME", path);
            let err = sandbox_destroy(store.clone(), false).unwrap_err();
            assert!(format!("{err:#}").contains("cannot resolve home"));
            assert!(store.join(SANDBOX_MARKER).is_file());
        }
    }

    #[test]
    fn sandbox_malformed_implicit_path_refuses_create_and_export() {
        use crate::test_env::{run_path_isolated_test, EnvVarsGuard};
        if run_path_isolated_test() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let targets =
            ["aida-sandbox-team/person", "aida-sandbox-default"].map(|p| tmp.path().join(p));
        for target in &targets {
            sandbox_fixture(target);
            fs::write(target.join("keep"), b"keep").unwrap();
        }
        let mut env = EnvVarsGuard::snapshot(&[]);
        env.set_key("TMPDIR", tmp.path());
        env.set_key("USER", "team/person");
        env.set_key("USERNAME", "default");
        for path in [None, Some(targets[0].clone())] {
            for cmd in [
                cli::SandboxCommand::Create {
                    path: path.clone(),
                    seed: false,
                    force: false,
                },
                cli::SandboxCommand::Path {
                    path: path.clone(),
                    export: true,
                },
            ] {
                let result = handle_sandbox_command(&cmd);
                if path.is_some() {
                    result.unwrap();
                } else {
                    assert!(result
                        .unwrap_err()
                        .to_string()
                        .contains("Pass --path explicitly"));
                }
            }
        }
        for target in &targets {
            assert_eq!(fs::read(target.join("keep")).unwrap(), b"keep");
        }
    }

    #[test]
    fn sandbox_retry_after_partial_removal_keeps_proof_on_the_original_root() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let store = tmp.path().join("sb");
        sandbox_fixture(&store);
        let (path, root) = prepare_sandbox_removal(&store, false).unwrap().unwrap();
        let dir = root.metadata().unwrap();
        fs::write(store.join("keep"), b"keep").unwrap();

        // Inject a failure after deleting .git. Permission-based fixtures
        // cannot reliably fail when the test runner is root.
        let err = remove_tree_retrying_dir_not_empty(
            &path,
            SANDBOX_REMOVE_ATTEMPTS,
            std::time::Duration::ZERO,
            |_| {
                fs::remove_dir_all(sandbox_root_path(&root).join(".git"))?;
                Err(ErrorKind::PermissionDenied.into())
            },
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        assert!(!store.join(SANDBOX_MARKER).exists());
        assert!(store.join("objects").is_dir());

        let original = tmp.path().join("original");
        fs::rename(&store, &original).unwrap();
        fs::create_dir(&store).unwrap();
        fs::write(store.join("keep"), b"replacement").unwrap();
        assert!(remove_sandbox_tree(&store, &root).is_err());
        // A fresh invocation needs to rediscover the receipt.
        drop(root);
        rustix::fs::setxattr(
            &store,
            SANDBOX_REMOVAL,
            &removal_identity(&dir, None),
            XattrFlags::CREATE,
        )
        .unwrap();
        let cmd = cli::SandboxCommand::Destroy {
            path: Some(store.clone()),
        };
        assert!(format!("{:#}", handle_sandbox_command(&cmd).unwrap_err())
            .contains("receipt does not match"));
        assert_eq!(fs::read(store.join("keep")).unwrap(), b"replacement");

        fs::remove_dir_all(&store).unwrap();
        fs::rename(original, &store).unwrap();
        handle_sandbox_command(&cmd).unwrap();
        assert!(!store.exists());
    }

    #[cfg(unix)]
    #[test]
    fn sandbox_relative_create_prints_a_shell_safe_export() {
        if let Some(output) = crate::test_env::run_path_isolated_test_output() {
            let stdout = String::from_utf8(output.stdout).unwrap();
            assert!(
                stdout
                    .lines()
                    .any(|line| line.trim().starts_with("export AIDA_STORE='")),
                "{stdout}"
            );
            let export = stdout
                .lines()
                .find(|line| line.trim().starts_with("export AIDA_STORE="))
                .unwrap();
            let shell = std::process::Command::new("sh")
                .arg("-ec")
                .arg(format!("{export}\nprintf '%s' \"$AIDA_STORE\""))
                .output()
                .unwrap();
            assert!(shell.status.success(), "{:?}", shell);
            assert!(String::from_utf8(shell.stdout)
                .unwrap()
                .ends_with("/demo 'run $HOME/sb"));
            return;
        }
        let tmp = TempDir::new().unwrap();
        let cwd = tmp.path().join("demo 'run $HOME");
        let store = cwd.join("sb");
        fs::create_dir_all(&store).unwrap();
        crate::test_env::enroll_synthetic_home(&store).unwrap();
        std::env::set_current_dir(cwd).unwrap();
        handle_sandbox_command(&cli::SandboxCommand::Create {
            path: Some(PathBuf::from("sb")),
            seed: false,
            force: false,
        })
        .unwrap();
    }

    /// BUG-1695: the retry exists for the ENOTEMPTY teardown race, so a pass
    /// that fails with it must be followed by another pass -- and the moment
    /// one succeeds, no further pass is made.
    // trace:BUG-1695 | ai:claude
    #[test]
    fn remove_tree_retries_dir_not_empty_and_stops_at_the_first_success() {
        let tmp = TempDir::new().unwrap();
        let mut calls = 0u32;
        let result = remove_tree_retrying_dir_not_empty(
            tmp.path(),
            SANDBOX_REMOVE_ATTEMPTS,
            std::time::Duration::ZERO,
            |_| {
                calls += 1;
                if calls == 1 {
                    Err(std::io::Error::from(std::io::ErrorKind::DirectoryNotEmpty))
                } else {
                    Ok(())
                }
            },
            |_| {},
        );

        assert!(result.is_ok(), "the second pass succeeded: {result:?}");
        assert_eq!(
            calls, 2,
            "one retry after the ENOTEMPTY, then it stops -- not {calls} passes"
        );
    }

    /// BUG-1695: the retry is scoped to ENOTEMPTY on purpose. Any other
    /// failure -- a permission error, a busy mount -- must surface on the
    /// first pass rather than be attempted three times and reported late.
    // trace:BUG-1695 | ai:claude
    #[test]
    fn remove_tree_does_not_retry_an_unrelated_error() {
        let tmp = TempDir::new().unwrap();
        let mut calls = 0u32;
        let result = remove_tree_retrying_dir_not_empty(
            tmp.path(),
            SANDBOX_REMOVE_ATTEMPTS,
            std::time::Duration::ZERO,
            |_| {
                calls += 1;
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            },
            |_| {},
        );

        let err = result.expect_err("a permission error is not retried away");
        assert_eq!(
            err.kind(),
            std::io::ErrorKind::PermissionDenied,
            "the caller still sees the real error kind, not a wrapped one"
        );
        assert_eq!(calls, 1, "it gave up immediately, not after {calls} passes");
    }

    /// BUG-1695: a bare retry would hide a genuine leak, so the give-up error
    /// names what survived. Pins the bound as well: exactly `attempts` passes,
    /// never an unbounded loop.
    // trace:BUG-1695 trace:BUG-1777 | ai:claude+codex
    #[test]
    fn remove_tree_is_bounded_and_names_what_survived() {
        let tmp = TempDir::new().unwrap();
        let store = tmp.path().join("sb");
        std::fs::create_dir_all(store.join("objects")).unwrap();
        std::fs::write(store.join("objects/leftover.yaml"), "x").unwrap();

        let mut calls = 0u32;
        let result = remove_tree_retrying_dir_not_empty(
            &store,
            SANDBOX_REMOVE_ATTEMPTS,
            std::time::Duration::ZERO,
            |_| {
                calls += 1;
                Err(std::io::Error::from(std::io::ErrorKind::DirectoryNotEmpty))
            },
            |_| {},
        );

        let err = result.expect_err("an ENOTEMPTY that never clears must fail");
        assert_eq!(
            calls, SANDBOX_REMOVE_ATTEMPTS,
            "bounded at {SANDBOX_REMOVE_ATTEMPTS} passes, not {calls}"
        );
        let msg = err.to_string().replace('\\', "/");
        assert!(
            msg.contains("still present:"),
            "the give-up error must diagnose itself, got: {msg}"
        );
        assert!(
            msg.contains("objects/leftover.yaml"),
            "it must name the entry that survived, got: {msg}"
        );
    }

    /// BUG-1695: and when nothing survived, the diagnostic says so rather than
    /// printing an empty list -- that difference is the tell between "a writer
    /// is leaking" and "the removal itself needed another pass".
    // trace:BUG-1695 | ai:claude
    #[test]
    fn remove_tree_says_so_when_the_tree_is_already_gone() {
        let tmp = TempDir::new().unwrap();
        let absent = tmp.path().join("gone");
        let result = remove_tree_retrying_dir_not_empty(
            &absent,
            SANDBOX_REMOVE_ATTEMPTS,
            std::time::Duration::ZERO,
            |_| Err(std::io::Error::from(std::io::ErrorKind::DirectoryNotEmpty)),
            |_| {},
        );

        let msg = result
            .expect_err("still an error -- the remove never succeeded")
            .to_string();
        assert!(msg.contains("nothing is left under it now"), "got: {msg}");
    }
    /// BUG-1695 acceptance: "a bare retry loop ... would equally mask a genuine
    /// leak". A retry that GIVES UP already diagnoses itself, but the common
    /// case is a retry that succeeds -- and if that were silent, a real leak
    /// that happened to clear within three passes would leave no trace at all.
    /// So a successful retry reports the pass count and names what blocked the
    /// pass that failed.
    // trace:BUG-1695 trace:BUG-1777 | ai:claude+codex
    #[test]
    fn a_successful_retry_is_not_silent_and_names_what_blocked_it() {
        let tmp = TempDir::new().unwrap();
        let store = tmp.path().join("sb");
        std::fs::create_dir_all(store.join("objects")).unwrap();
        std::fs::write(store.join("objects/leftover.yaml"), "x").unwrap();

        let mut calls = 0u32;
        let mut reports: Vec<String> = Vec::new();
        let result = remove_tree_retrying_dir_not_empty(
            &store,
            SANDBOX_REMOVE_ATTEMPTS,
            std::time::Duration::ZERO,
            |_| {
                calls += 1;
                if calls == 1 {
                    Err(std::io::Error::from(std::io::ErrorKind::DirectoryNotEmpty))
                } else {
                    Ok(())
                }
            },
            |msg| reports.push(msg),
        );

        assert!(result.is_ok(), "the second pass succeeded: {result:?}");
        assert_eq!(
            reports.len(),
            1,
            "exactly one diagnostic for the one race, got {reports:?}"
        );
        let msg = reports[0].replace('\\', "/");
        assert!(
            msg.contains("needed 2 of 3 passes"),
            "it must state how many passes the removal took, got: {msg}"
        );
        assert!(
            msg.contains("objects/leftover.yaml"),
            "it must name what blocked the failed pass, got: {msg}"
        );
    }

    /// BUG-1695: the flip side -- a removal that succeeds on its FIRST pass is
    /// the overwhelmingly common path, and it must stay silent. A warning on
    /// every `sandbox destroy` would train readers to ignore the one that
    /// matters.
    // trace:BUG-1695 | ai:claude
    #[test]
    fn a_first_pass_success_reports_nothing() {
        let tmp = TempDir::new().unwrap();
        let mut reports: Vec<String> = Vec::new();
        let result = remove_tree_retrying_dir_not_empty(
            tmp.path(),
            SANDBOX_REMOVE_ATTEMPTS,
            std::time::Duration::ZERO,
            |_| Ok(()),
            |msg| reports.push(msg),
        );

        assert!(result.is_ok());
        assert!(
            reports.is_empty(),
            "no race, so nothing to report -- got {reports:?}"
        );
    }
}

/// Throwaway sandbox store for drain-testing / scenario play. Creates a
/// discardable git-canonical store under a temp dir; point `aida` at it
/// with the printed `AIDA_STORE=...` export so drains and test specs never
/// touch the project's real store. `reset` re-seeds, `destroy` removes it.
// trace:SPIKE-48 | ai:claude
#[derive(clap::Parser, Debug)]
#[clap(name = "sandbox")]
pub(crate) struct SandboxArgs {
    #[clap(subcommand)]
    pub inner: crate::cli::SandboxCommand,
}

// Sandbox commands MANAGE a throwaway store directory; they don't read the
// project's store, so dispatch before store detection (and so they work
// even from a non-AIDA cwd). trace:SPIKE-48 | ai:claude
fn run_sandbox(
    matches: &clap::ArgMatches,
    _ctx: &crate::cmdkit::DispatchCtx,
) -> anyhow::Result<()> {
    let args = <SandboxArgs as clap::FromArgMatches>::from_arg_matches(matches)?;
    let sandbox_cmd = &args.inner;
    return self::handle_sandbox_command(sandbox_cmd);
}

// trace:STORY-1728 | ai:claude
pub(crate) static SANDBOX: crate::cmdkit::CommandReg = crate::cmdkit::CommandReg {
    name: "sandbox",
    help_after: "protocol",
    command: <SandboxArgs as clap::CommandFactory>::command,
    policy: |_| crate::cmdkit::CmdPolicy {
        stakeholder: crate::stakeholder_role::StakeholderAction::Write,
        per_write_auto_push: false,
        skip_role_restore_prompt: false,
        team_identity_write: false,
    },
    run: crate::cmdkit::Handler::Early(run_sandbox),
};
