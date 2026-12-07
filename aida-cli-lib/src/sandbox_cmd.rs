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
use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::MetadataExt;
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
fn default_sandbox_path(destructive: bool) -> Option<PathBuf> {
    let user = std::env::var("USER").or_else(|err| {
        if destructive && matches!(err, std::env::VarError::NotUnicode(_)) {
            Err(err)
        } else {
            std::env::var("USERNAME")
        }
    });
    let user = match &user {
        Ok(user) if !user.contains('/') => user,
        Err(std::env::VarError::NotPresent) => "default",
        _ if !destructive => "default",
        _ => return None,
    };
    Some(std::env::temp_dir().join(format!("aida-sandbox-{user}")))
}

fn sandbox_path_or_default(path: Option<&Path>, default: &Path) -> PathBuf {
    path.map(|p| p.to_path_buf())
        .unwrap_or_else(|| default.to_path_buf())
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

/// [`remove_tree_retrying_dir_not_empty`] with this module's production
/// settings: the real recursive remove, three passes, a 50ms backoff.
// trace:BUG-1695 | ai:claude
fn remove_sandbox_tree(dir: &std::path::Path) -> std::io::Result<()> {
    remove_tree_retrying_dir_not_empty(
        dir,
        SANDBOX_REMOVE_ATTEMPTS,
        SANDBOX_REMOVE_BACKOFF,
        |p| std::fs::remove_dir_all(p),
        |msg| eprintln!("{} {msg}", "warning:".yellow().bold()),
    )
}

// Keep the marker out of the worktree and bind it to both directories so a
// copied marker or a transplanted Git directory cannot authorize deletion.
// trace:BUG-2844 | ai:codex
const SANDBOX_MARKER: &str = ".git/aida-sandbox-v1";

fn sandbox_identity(dir: &fs::Metadata, git: &fs::Metadata) -> String {
    let identity = [dir.dev(), dir.ino(), git.dev(), git.ino()];
    format!("AIDA sandbox v1 {identity:?}")
}

// trace:BUG-2844 | ai:codex
fn remove_existing_sandbox(path: &Path, default: &Path) -> Result<bool> {
    let refuse = |reason| anyhow::anyhow!("Nothing was deleted. {reason}");
    let dir = match path.symlink_metadata() {
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        result => result.context("Nothing was deleted. The folder could not be inspected.")?,
    };
    if !dir.is_dir() {
        return Err(refuse("The path must be a real folder."));
    }
    let resolve = |p: &Path| {
        p.canonicalize()
            .map_err(|_| refuse("A folder could not be resolved."))
    };
    let resolved = resolve(path)?;
    let project = crate::find_project_root().unwrap_or(std::env::current_dir()?);
    let home = crate::home_dir().ok_or_else(|| refuse("The home folder is unavailable."))?;
    for protected in [project, home] {
        if resolve(&protected)?.starts_with(&resolved) {
            return Err(refuse(
                "The folder contains the current project or home folder.",
            ));
        }
    }
    let allowed = match path.join(".git").symlink_metadata() {
        Ok(git) if git.is_dir() => {
            aida_core::seat_clone_detect::read_regular_file_result_with_limit(
                &path.join(SANDBOX_MARKER),
                128,
            )
            .is_ok_and(|marker| marker == sandbox_identity(&dir, &git))
        }
        Err(err) if err.kind() == ErrorKind::NotFound => path == default,
        _ => false,
    };
    if !allowed {
        return Err(refuse(
            "The folder needs a matching AIDA sandbox marker for deletion.",
        ));
    }
    remove_sandbox_tree(path)?;
    Ok(true)
}

pub(crate) fn handle_sandbox_command(cmd: &cli::SandboxCommand) -> Result<()> {
    let (path, destructive) = match cmd {
        cli::SandboxCommand::Create { path, force, .. } => (path, *force),
        cli::SandboxCommand::Reset { path, .. } | cli::SandboxCommand::Destroy { path } => {
            (path, true)
        }
        cli::SandboxCommand::Path { path, .. } => (path, false),
    };
    match default_sandbox_path(destructive) {
        Some(default) => handle_sandbox_command_at(cmd, &std::path::absolute(default)?),
        // An empty default cannot match the absolute target in the legacy removal check.
        None if path.is_some() => handle_sandbox_command_at(cmd, Path::new("")),
        None => anyhow::bail!(
            "Nothing was deleted. USER or USERNAME is malformed. Pass --path explicitly."
        ),
    }
}

fn handle_sandbox_command_at(cmd: &cli::SandboxCommand, default: &Path) -> Result<()> {
    let resolve = |path: Option<&Path>| {
        std::path::absolute(path.unwrap_or(default).components().collect::<PathBuf>())
    };
    match cmd {
        cli::SandboxCommand::Create { path, seed, force } => {
            sandbox_create(resolve(path.as_deref())?, *seed, *force, default)
        }
        cli::SandboxCommand::Reset { path, seed } => {
            sandbox_reset(resolve(path.as_deref())?, *seed, default)
        }
        cli::SandboxCommand::Destroy { path } => {
            sandbox_destroy(resolve(path.as_deref())?, default)
        }
        cli::SandboxCommand::Path { path, export } => {
            sandbox_path(sandbox_path_or_default(path.as_deref(), default), *export)
        }
    }
}

/// Print the shell line that retargets `aida` at the sandbox. Shown by
/// `create` / `reset` / `path --export` so the user can copy-paste-activate.
fn sandbox_export_line(store: &std::path::Path) -> String {
    format!("export AIDA_STORE={}", store.display())
}

/// Is `dir` already a usable sandbox store (a git repo holding `objects/`)?
fn sandbox_is_populated(dir: &std::path::Path) -> bool {
    aida_core::git_ops::is_git_repo(dir) && dir.join("objects").is_dir()
}

/// Create (or no-op on) the sandbox store at `store`. Initializes a git repo +
/// `GitBackend` (which lays down `objects/` and `metadata.yaml`), optionally
/// seeds curated scenario specs, and prints the activation export line.
// trace:SPIKE-48 | ai:claude
fn sandbox_create(store: PathBuf, seed: bool, force: bool, default: &Path) -> Result<()> {
    use aida_core::git_ops;

    if !force && sandbox_is_populated(&store) {
        println!(
            "{} sandbox store already exists at {}",
            "Note:".dimmed(),
            store.display().to_string().white().bold()
        );
        println!("  Use it:        {}", sandbox_export_line(&store).cyan());
        println!("  Re-seed:       {}", "aida sandbox reset --seed".cyan());
        println!("  Recreate:      {}", "aida sandbox create --force".cyan());
        return Ok(());
    }

    if force {
        remove_existing_sandbox(&store, default)?;
    }
    std::fs::create_dir_all(&store)
        .with_context(|| format!("failed to create sandbox dir {}", store.display()))?;

    let dir = store.symlink_metadata()?;
    anyhow::ensure!(
        dir.is_dir() && fs::read_dir(&store)?.next().is_none(),
        "Nothing was deleted. A sandbox can only be created in an empty real folder."
    );
    git_ops::init(&store)?;
    let git = store.join(".git").symlink_metadata()?;
    anyhow::ensure!(git.is_dir(), "Git did not create a local .git directory.");
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(store.join(SANDBOX_MARKER))?
        .write_all(sandbox_identity(&dir, &git).as_bytes())?;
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
    println!("  {}", sandbox_export_line(&store).cyan());
    println!(
        "Then `aida list` / `aida queue work` operate on the sandbox. {} when done.",
        "aida sandbox destroy".cyan()
    );
    Ok(())
}

/// Wipe the sandbox's contents and re-create it empty (or `--seed`-ed). The
/// directory path is reused so an exported `AIDA_STORE` stays valid.
// trace:SPIKE-48 | ai:claude
fn sandbox_reset(store: PathBuf, seed: bool, default: &Path) -> Result<()> {
    sandbox_create(store, seed, true, default)
}

/// Delete the sandbox store directory entirely. Idempotent.
// trace:SPIKE-48 | ai:claude
fn sandbox_destroy(store: PathBuf, default: &Path) -> Result<()> {
    if remove_existing_sandbox(&store, default)? {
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
        println!("{}", sandbox_export_line(&store));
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

    use cli::SandboxCommand::{Create, Destroy, Reset};

    fn replacement_commands(path: Option<PathBuf>, seed: bool) -> [cli::SandboxCommand; 3] {
        [
            Reset {
                path: path.clone(),
                seed,
            },
            Create {
                path: path.clone(),
                seed,
                force: true,
            },
            Destroy { path },
        ]
    }

    fn assert_preserved(target: &Path, default: &Path, reason: &str) {
        fs::write(target.join("keep"), b"keep").unwrap();
        for cmd in replacement_commands(Some(target.to_path_buf()), false) {
            let result = handle_sandbox_command_at(&cmd, default);
            let contents = fs::read(target.join("keep"))
                .unwrap_or_else(|err| panic!("{} after {cmd:?}: {err}", target.display()));
            assert_eq!(contents, b"keep");
            let err = result.unwrap_err().to_string();
            assert!(err.starts_with("Nothing was deleted."), "{err}");
            assert!(err.contains(reason), "{err}");
        }
    }

    fn marked_folder(path: &Path) {
        let git = path.join(".git");
        fs::create_dir_all(&git).unwrap();
        let marker = sandbox_identity(&path.metadata().unwrap(), &git.metadata().unwrap());
        fs::write(path.join(SANDBOX_MARKER), marker).unwrap();
    }

    // trace:BUG-2844 | ai:codex
    #[test]
    fn sandbox_malformed_default_and_protected_roots_refuse_replacement() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        use std::os::unix::ffi::OsStrExt;
        let tmp = TempDir::new().unwrap();
        let mut env = crate::test_env::EnvVarsGuard::snapshot(&[]);
        env.set_key("TMPDIR", tmp.path());
        let targets =
            ["aida-sandbox-default", "aida-sandbox-team/person"].map(|p| tmp.path().join(p));
        for target in &targets {
            fs::create_dir_all(target).unwrap();
            fs::write(target.join("keep"), b"keep").unwrap();
        }
        for key in ["USER", "USERNAME"] {
            env.unset_key("USER");
            env.unset_key("USERNAME");
            for name in [b"team/person".as_slice(), b"invalid-\xff"] {
                env.set_key(key, std::ffi::OsStr::from_bytes(name));
                for cmd in replacement_commands(None, false) {
                    let err = handle_sandbox_command(&cmd).unwrap_err().to_string();
                    assert!(err.starts_with("Nothing was deleted."), "{err}");
                    assert!(err.contains("--path"), "{err}");
                    for target in &targets {
                        assert_eq!(fs::read(target.join("keep")).unwrap(), b"keep");
                    }
                }
            }
        }

        let root = tmp.path();
        let parent = root.join("protected");
        let project = parent.join("project");
        let home = parent.join("home");
        let link = root.join("alias");
        std::os::unix::fs::symlink(root, &link).unwrap();
        let allowed = root.join("allowed");
        for target in [&parent, &project, &home, &allowed] {
            marked_folder(target);
        }
        env.set_key("HOME", &home);
        std::env::set_current_dir(&project).unwrap();
        for target in [&project, &home, &link.join("protected")] {
            assert_preserved(
                target,
                &allowed,
                "contains the current project or home folder",
            );
        }
        env.set_key("USER", "team/person");
        let cmd = Destroy {
            path: Some(allowed.clone()),
        };
        handle_sandbox_command(&cmd).unwrap();
        assert!(!allowed.exists());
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
        let template = TempDir::new().unwrap();
        crate::test_env::enroll_synthetic_home(template.path()).unwrap();
        let _template =
            crate::test_env::EnvVarGuard::set("GIT_TEMPLATE_DIR", template.path().join(".git"));
        let default = tmp.path().join("default");
        fs::create_dir(&default).unwrap();
        handle_sandbox_command_at(&Destroy { path: None }, &default).unwrap();
        assert!(!default.exists());
        sandbox_create(store.clone(), true, false, &default).expect("create+seed");
        assert!(store.join(SANDBOX_MARKER).is_file());
        let commands = replacement_commands(Some(store.clone()), true);
        for cmd in &commands[..2] {
            fs::write(store.join("old"), b"old").unwrap();
            handle_sandbox_command_at(cmd, &default).unwrap();
            assert!(!store.join("old").exists());
        }

        // Now it is a populated, override-acceptable store.
        assert!(sandbox_is_populated(&store));
        assert!(crate::aida_store_override_from(&store).is_some());
        assert!(store.join("objects").is_dir());

        let copied = tmp.path().join("copied");
        let moved = tmp.path().join("moved");
        aida_core::git_ops::init(&copied).unwrap();
        fs::create_dir(&moved).unwrap();
        fs::copy(store.join(SANDBOX_MARKER), copied.join(SANDBOX_MARKER)).unwrap();
        assert_preserved(&copied, &default, "matching AIDA sandbox marker");
        fs::rename(store.join(".git"), moved.join(".git")).unwrap();
        assert_preserved(&moved, &default, "matching AIDA sandbox marker");
        fs::rename(copied.join(".git"), store.join(".git")).unwrap();
        assert_preserved(&store, &default, "matching AIDA sandbox marker");
        fs::rename(store.join(".git"), copied.join(".git")).unwrap();
        fs::rename(moved.join(".git"), store.join(".git")).unwrap();

        // Destroy removes it; override no longer resolves.
        handle_sandbox_command_at(&commands[2], &default).expect("destroy");
        assert!(!store.exists());
        assert!(crate::aida_store_override_from(&store).is_none());
    }

    // trace:BUG-2844 | ai:codex
    #[test]
    fn sandbox_deletion_preserves_unproven_folders() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let default = tmp.path().join("default");
        let plain = tmp.path().join("plain");
        fs::create_dir(&plain).unwrap();
        fs::write(plain.join("keep"), b"keep").unwrap();
        assert!(sandbox_create(plain.clone(), false, false, &default).is_err());
        assert!(!plain.join(".git").exists());
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&plain, &link).unwrap();
        aida_core::git_ops::init(&default).unwrap();
        fs::write(default.join("keep"), b"keep").unwrap();
        let marker = default.join(SANDBOX_MARKER);
        for (case, target) in [
            ("plain", plain.clone()),
            ("link", link.join(".")),
            ("repo", default.clone()),
            ("fifo", default.clone()),
            ("large", default.clone()),
            ("wrong", default.clone()),
        ] {
            if case == "fifo" {
                let fifo = std::ffi::CString::new(marker.as_os_str().as_encoded_bytes()).unwrap();
                assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
                // A blocking open kills only the isolated test child.
                unsafe { libc::alarm(10) };
            } else if case == "large" {
                fs::remove_file(&marker).unwrap();
                fs::write(&marker, [b'x'; 129]).unwrap();
            } else if case == "wrong" {
                fs::write(&marker, b"wrong marker").unwrap();
            }
            assert_preserved(&target, &default, "");
            unsafe { libc::alarm(0) };
        }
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
